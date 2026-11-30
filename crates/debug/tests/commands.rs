// SPDX-License-Identifier: AGPL-3.0-or-later
//! Command contract on project-owned programs and open firmware only.
//! Intel 80386 PRM §§5–7; see debugger.md §§4–9.

use assembly::{AssemblyOptions, BoardModel, CpuChip, FpuChip, RamRegion};
use cpu::{Cpu, CpuEngine, DebugMode, JitBackendFactory};
use debug::{Debugger, OutputClass, Position};
use machine::RunOutcome;

fn program_rig(code: &[u8]) -> assembly::AssembledMachine {
    let mut rom = vec![0x90; 131072];
    rom[0x1fff0..0x1fff0 + code.len()].copy_from_slice(code);
    assembly::assemble_with_options(
        &paging_config(rom),
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
    )
    .unwrap()
}

fn own_program() -> assembly::AssembledMachine {
    program_rig(&[0xfa, 0xb8, 0x34, 0x12, 0x90, 0x90, 0x90, 0xeb, 0xfd])
}

fn debugger() -> Debugger {
    let mut debug = Debugger::new();
    debug.set_guest_content(true);
    debug
}

#[test]
fn content_is_refused_by_default_and_replies_are_classified() {
    let mut rig = own_program();
    let mut debug = Debugger::new();
    let before = rig.machine.cpu().debug_registers();
    for command in ["regs", "tss", "xp 0 16", "x 0 16", "u cs:fff0 1"] {
        let reply = debug.execute(&mut rig.machine, command);
        assert!(!reply.success, "{command}");
        assert_eq!(reply.class, OutputClass::GuestContent);
        assert_eq!(reply.text, "error: guest content is disabled\n");
    }
    for command in [
        "pos",
        "gdt",
        "idt",
        "ldt",
        "pt 0",
        "xlat f000:fff0",
        "dev",
        "help",
    ] {
        assert_eq!(
            debug.execute(&mut rig.machine, command).class,
            OutputClass::Structural
        );
    }
    assert_eq!(rig.machine.cpu().debug_registers(), before);
    debug.set_guest_content(true);
    assert!(debug.execute(&mut rig.machine, "u cs:fff0 1").success);
    debug.set_guest_content(false);
    assert!(!debug.execute(&mut rig.machine, "regs").success);
}

#[test]
fn exact_steps_match_normal_machine_execution_without_an_observer() {
    let mut stepped = own_program();
    let mut ordinary = own_program();
    let debug = debugger();
    let reply = debug.execute(&mut stepped.machine, "step 5");
    assert!(reply.success, "{}", reply.text);
    assert_eq!(
        reply.position,
        Position {
            steps: 5,
            retired: 5
        }
    );
    ordinary.machine.run_bounded(Some(5)).unwrap();
    assert_eq!(
        stepped.machine.cpu().debug_registers(),
        ordinary.machine.cpu().debug_registers()
    );
    assert_eq!(stepped.machine.clock(), ordinary.machine.clock());
    assert_eq!(
        debug.execute(&mut stepped.machine, "pos").text,
        "step=5 retired=5\n"
    );
}

#[test]
fn rep_iterations_and_halt_keep_the_machine_step_coordinate() {
    let mut rig = program_rig(&[0xfa, 0x31, 0xff, 0xb9, 3, 0, 0xf3, 0xaa, 0xf4, 0x90]);
    let debug = debugger();
    let reply = debug.execute(&mut rig.machine, "step 4");
    assert!(reply.success, "{}", reply.text);
    assert_eq!(
        reply.position,
        Position {
            steps: 4,
            retired: 3
        }
    );
    let reply = debug.execute(&mut rig.machine, "step 2");
    assert_eq!(
        reply.position,
        Position {
            steps: 6,
            retired: 4
        }
    );
    let reply = debug.execute(&mut rig.machine, "step");
    assert!(reply.success, "{}", reply.text);
    assert_eq!(
        reply.position,
        Position {
            steps: 7,
            retired: 5
        }
    );
    assert!(rig.machine.halted());
}

#[test]
fn parser_rejects_bad_syntax_counts_and_overflow_without_execution() {
    let mut rig = own_program();
    let debug = debugger();
    for command in [
        "",
        "unknown",
        "pos extra",
        "regs extra",
        "step 0",
        "step 1000001",
        "step -1",
        "xp 0 4097",
        "u 0 257",
        "x 100000000",
        "xlat 10000:0",
        "pt p:0",
        "u cs:0 1 extra",
        "xp 0 1 extra",
        "step 1\nstep 1",
    ] {
        let reply = debug.execute(&mut rig.machine, command);
        assert!(!reply.success, "{command}: {}", reply.text);
        assert_eq!(reply.position.steps, 0);
    }
    let reply = debug.execute(&mut rig.machine, "xp ffffffff 2");
    assert!(!reply.success);
    assert!(
        !reply.text.contains("physical="),
        "no partial bytes may escape on failure"
    );
}

#[test]
fn disassembly_uses_intel_syntax_and_stops_fetching_safely_at_a_boundary() {
    let mut rig = own_program();
    let debug = debugger();
    let reply = debug.execute(&mut rig.machine, "u cs:fff0 3");
    assert!(reply.success, "{}", reply.text);
    assert!(
        reply.text.contains("bytes=b83412 mov ax,1234h"),
        "{}",
        reply.text
    );
    let reply = debug.execute(&mut rig.machine, "u f000:ffff 1");
    assert!(reply.success, "{}", reply.text);
    let before = Position::of(&rig.machine);
    assert!(debug.execute(&mut rig.machine, "xp ffff0 8").success);
    assert_eq!(Position::of(&rig.machine), before);
}

fn fixture_root() -> std::path::PathBuf {
    match std::env::var_os("UNEMUPC_FIXTURE_ROOT") {
        Some(root) => {
            let root = std::path::PathBuf::from(root);
            assert!(root.is_absolute() && root.is_dir(), "invalid fixture root");
            root
        }
        None => std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
    }
}

fn fixture(name: &str) -> Option<Vec<u8>> {
    match std::fs::read(fixture_root().join("vendor").join(name)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            assert!(
                std::env::var_os("UNEMUPC_REQUIRE_FIXTURES").as_deref()
                    != Some(std::ffi::OsStr::new("1")),
                "required open fixture missing: {name}"
            );
            eprintln!("skipping missing open fixture: {name}");
            None
        }
        Err(error) => panic!("cannot read open fixture {name}: {error}"),
    }
}

fn paging_config(rom: Vec<u8>) -> assembly::MachineConfig {
    let mut config = assembly::bios(rom, None);
    let uart = config
        .devices
        .iter()
        .find(|device| device.id == assembly::DeviceId::Uart)
        .unwrap()
        .clone();
    config.images[0].base = 0xe0000;
    config.board = BoardModel::Generic486Isa;
    config.clock = config.board.default_clock();
    config.cpu.chip = CpuChip::I80486Dx;
    config.cpu.fpu = FpuChip::Integrated;
    config.devices = config.board.motherboard_devices();
    config.devices.push(uart);
    config.drives.clear();
    config.memory.address_space_bytes = 0x1000000;
    config.memory.mmio.clear();
    config.memory.ram = vec![
        RamRegion::new(0, 0xa0000),
        RamRegion::new(0xc0000, 0x40000),
        RamRegion::new(0x100000, 15 << 20),
    ];
    config
}

fn transcript(rig: &mut assembly::AssembledMachine, commands: &[&str]) -> String {
    let debug = debugger();
    let before = rig.machine.cpu().debug_registers();
    let clock = rig.machine.clock();
    let position = Position::of(&rig.machine);
    let mut text = String::new();
    for command in commands {
        let reply = debug.execute(&mut rig.machine, command);
        assert!(reply.success, "{command}: {}", reply.text);
        text.push_str(&format!("> {command}\n{}", reply.text));
    }
    assert_eq!(rig.machine.cpu().debug_registers(), before);
    assert_eq!(rig.machine.clock(), clock);
    assert_eq!(Position::of(&rig.machine), position);
    text
}

fn golden(actual: &str, name: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("UPDATE_DEBUG_GOLDENS").is_some() {
        std::fs::write(&path, actual).unwrap();
    }
    let expected = std::fs::read_to_string(path).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn open_paging_rom_text_golden_and_two_runs_are_identical() {
    assert!(
        include_str!("../../../Cargo.lock").contains("ed6e439f20e4c558bf9d21ce35a10205ddafaac7"),
        "review debug goldens when moving the CPU pin"
    );
    let Some(rom) = fixture("i386-paging-test/i386-paging-test.bin") else {
        return;
    };
    assert_eq!(
        assembly::test_support::fixture_sha256(&rom),
        "a3d80f6e361719cb5b82da7fee983652f4a91b9fedee20f704b70f41f66881bf"
    );
    let config = paging_config(rom);
    let mut first = assembly::assemble_with_options(
        &config,
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
    )
    .unwrap();
    let mut second = assembly::assemble_with_options(
        &config,
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
    )
    .unwrap();
    for rig in [&mut first, &mut second] {
        assert_eq!(
            rig.machine.run_bounded(Some(12_000)).unwrap(),
            RunOutcome::RetiredCapReached
        );
        let regs = rig.machine.cpu().debug_registers().unwrap();
        assert_eq!(regs.mode, DebugMode::Protected32);
        assert!(regs.paging, "{}", rig.machine.cpu().diagnostic_state());
    }
    let commands = [
        "pos",
        "regs",
        "gdt",
        "ldt",
        "tss",
        "pt 400000",
        "xlat 0008:f0000",
        "xlat cs:f0000",
        "xp 20000 8",
        "x 400000 8",
        "u",
        "dev",
        "help",
    ];
    let text = transcript(&mut first, &commands);
    assert_eq!(text, transcript(&mut second, &commands));
    golden(&text, "paging.txt");
    let debug = debugger();
    let idt = debug.execute(&mut first.machine, "idt");
    assert!(idt.success, "{}", idt.text);
    assert!(idt.text.contains("selector=0008"));
    golden(&idt.text, "paging-idt.txt");
    let mut tables_before = vec![0; 0x4000];
    first
        .machine
        .cpu()
        .read_mem(0x10000, &mut tables_before)
        .unwrap();
    for command in ["pt 400000", "pt 401000", "xlat 0010:400000", "u 8:f0000 2"] {
        debug.execute(&mut first.machine, command);
    }
    let mut tables_after = vec![0; 0x4000];
    first
        .machine
        .cpu()
        .read_mem(0x10000, &mut tables_after)
        .unwrap();
    assert_eq!(tables_after, tables_before);
    let stepped = debug.execute(&mut first.machine, "step 17");
    assert!(stepped.success, "{}", stepped.text);
    golden(&stepped.text, "paging-step.txt");
    second.machine.run_bounded(Some(12_017)).unwrap();
    assert_eq!(
        first.machine.cpu().debug_registers(),
        second.machine.cpu().debug_registers()
    );
    assert_eq!(first.machine.clock(), second.machine.clock());
}

#[test]
fn jit_configured_machine_refuses_stepping_before_any_guest_effect() {
    let Some(rom) = fixture("i386-paging-test/i386-paging-test.bin") else {
        return;
    };
    let mut config = paging_config(rom);
    config.cpu.engine = CpuEngine::Jit;
    let mut rig = assembly::assemble_mounted_with_jit(
        &config,
        &assembly::ObservationPolicy::default(),
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
        std::rc::Rc::new(assembly::InlineMount),
        Some(JitBackendFactory(|| {
            Box::new(x86jit_cranelift::JitBackend::new())
        })),
    )
    .unwrap();
    let before = rig.machine.cpu().debug_registers();
    let clock = rig.machine.clock();
    let debug = debugger();
    let reply = debug.execute(&mut rig.machine, "step");
    assert!(!reply.success);
    assert!(reply.text.contains("requires an interpreter"));
    assert_eq!(reply.position.steps, 0);
    assert_eq!(rig.machine.cpu().debug_registers(), before);
    assert_eq!(rig.machine.clock(), clock);
    assert!(debug.execute(&mut rig.machine, "regs").success);
}

#[test]
fn seabios_post_debug_text_golden() {
    if fixture("seabios/bios-1.17.0-isa.bin").is_none() {
        return;
    }
    let config =
        machine_file::load(fixture_root().join("machines/generic-486-seabios.toml")).unwrap();
    let mut rig = assembly::assemble(&config).unwrap();
    assert_eq!(
        rig.machine.run_bounded(Some(10_000)).unwrap(),
        RunOutcome::RetiredCapReached
    );
    golden(
        &transcript(
            &mut rig,
            &["pos", "regs", "gdt", "pt f0000", "xlat cs:0", "u"],
        ),
        "seabios.txt",
    );
}

#[test]
#[ignore = "slow: complete open BIOS POST and FreeDOS boot to a fixed step"]
fn freedos_boot_debug_text_golden() {
    if fixture("freedos/freedos.img").is_none() || fixture("kiselev-bios/bios-xi8088.bin").is_none()
    {
        return;
    }
    let config = machine_file::load(fixture_root().join("machines/at-freedos.toml")).unwrap();
    let mut rig = assembly::assemble(&config).unwrap();
    assert_eq!(
        rig.machine.run_bounded(Some(20_000_000)).unwrap(),
        RunOutcome::RetiredCapReached
    );
    golden(
        &transcript(
            &mut rig,
            &["pos", "regs", "gdt", "pt 7c00", "xlat cs:0", "u"],
        ),
        "freedos.txt",
    );
}

fn rom_rig(mut rom: Vec<u8>) -> assembly::AssembledMachine {
    rom[0x1fff0..0x1fff5].copy_from_slice(&[0xea, 0, 0, 0, 0xf0]);
    assembly::assemble_with_options(
        &paging_config(rom),
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
    )
    .unwrap()
}

#[test]
fn disassembly_retains_cs_d_after_leaving_protected_mode() {
    let mut rom = vec![0x90; 0x20000];
    let code = [
        0xfa, 0x2e, 0x0f, 0x01, 0x16, 0, 1, 0x0f, 0x20, 0xc0, 0x0c, 1, 0x0f, 0x22, 0xc0, 0xea,
        0x20, 0, 8, 0,
    ];
    rom[0x10000..0x10000 + code.len()].copy_from_slice(&code);
    rom[0x10020..0x1002d].copy_from_slice(&[
        0x0f, 0x20, 0xc0, 0x24, 0xfe, 0x0f, 0x22, 0xc0, 0xb8, 0x78, 0x56, 0x34, 0x12,
    ]);
    rom[0x10100..0x10106].copy_from_slice(&[15, 0, 0, 2, 0x0f, 0]);
    rom[0x10200..0x10208].fill(0);
    rom[0x10208..0x10210].copy_from_slice(&[0xff, 0xff, 0, 0, 0x0f, 0x9b, 0x40, 0]);
    let mut rig = rom_rig(rom);
    rig.machine.run_bounded(Some(10)).unwrap();
    let state = rig.machine.cpu().debug_registers().unwrap();
    assert_eq!(state.mode, DebugMode::Real);
    assert_eq!(state.cr0 & 1, 0);
    assert_ne!(state.segments[0].attributes & 0x4000, 0);
    let debug = debugger();
    assert!(debug
        .execute(&mut rig.machine, "regs")
        .text
        .contains("mode=real bits=32"));
    for command in ["u", "u f0028 1", "u cs:28 1"] {
        let reply = debug.execute(&mut rig.machine, command);
        assert!(reply.success, "{command}: {}", reply.text);
        assert!(
            reply.text.contains("bytes=b878563412 mov eax,12345678h"),
            "{command}: {}",
            reply.text
        );
    }
}

/// Intel 80386 PRM §§3.6 (REP), 9.2 (IRQ shadow and HLT); Intel 8259A
/// datasheet, Initialization/EOI; Intel 8254 datasheet, Mode 2. The timer
/// first becomes pending under CLI, then raises another edge during HLT.
#[test]
fn single_steps_match_ram_devices_and_irq_deliveries_through_rep_and_halt() {
    let mut rom = vec![0x90; 0x20000];
    let mut code = vec![
        0xfa, 0x31, 0xc0, 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xd0, 0xbc, 0, 0x70, 0xc7, 6, 0x20, 0, 0,
        1, 0xc7, 6, 0x22, 0, 0, 0xf0, 0xb0, 0x11, 0xe6, 0x20, 0xb0, 8, 0xe6, 0x21, 0xb0, 4, 0xe6,
        0x21, 0xb0, 1, 0xe6, 0x21, 0xb0, 0xfe, 0xe6, 0x21, 0xb0, 0x34, 0xe6, 0x43, 0xb0, 0x40,
        0xe6, 0x40, 0xb0, 0, 0xe6, 0x40, 0xb0, 1, 0xe6, 0x61, 0xe4, 0x61, 0xa2, 0, 5, 0xbf, 0,
        0x20, 0xb9, 0, 0x20, 0xb0, 0x5a, 0xf3, 0xaa,
    ];
    let halt_ip = code.len() as u32 + 2;
    code.extend_from_slice(&[0xfb, 0x90, 0xf4, 0xfa, 0xf4]);
    rom[0x10000..0x10000 + code.len()].copy_from_slice(&code);
    rom[0x10100..0x1010c].copy_from_slice(&[
        0x50, 0xfe, 6, 1, 5, 0xb0, 0x20, 0xe6, 0x20, 0x58, 0xcf, 0x90,
    ]);
    let mut stepped = rom_rig(rom.clone());
    let mut ordinary = rom_rig(rom);
    for rig in [&mut stepped, &mut ordinary] {
        rig.machine.set_idle_limit(Some(u64::MAX));
        rig.start_delivery_recording().unwrap();
        rig.enable_delivery_log().unwrap();
    }
    let debug = Debugger::new();
    let mut saw_halt = false;
    for _ in 0..100_000 {
        let reply = debug.execute(&mut stepped.machine, "step");
        assert!(reply.success, "{}", reply.text);
        if stepped.machine.halted() {
            if !stepped.machine.cpu().interrupts_enabled() {
                break;
            }
            saw_halt = true;
        }
    }
    assert!(saw_halt && stepped.machine.halted());
    assert!(!stepped.machine.cpu().interrupts_enabled());
    assert_eq!(
        ordinary.machine.run_bounded(Some(100_000)).unwrap(),
        RunOutcome::Halted
    );
    assert_eq!(
        Position::of(&stepped.machine),
        Position::of(&ordinary.machine)
    );
    assert_eq!(
        stepped.machine.cpu().debug_registers(),
        ordinary.machine.cpu().debug_registers()
    );
    assert_eq!(stepped.machine.clock(), ordinary.machine.clock());
    let ram_hashes = |rig: &assembly::AssembledMachine| {
        [(0, 0xa0000), (0xc0000, 0x40000), (0x100000, 15 << 20)].map(|(base, size)| {
            let mut bytes = vec![0; size];
            rig.machine.cpu().read_mem(base, &mut bytes).unwrap();
            assembly::test_support::fixture_sha256(&bytes)
        })
    };
    assert_eq!(ram_hashes(&stepped), ram_hashes(&ordinary));
    let mut written = [0; 0x2000];
    stepped
        .machine
        .cpu()
        .read_mem(0x2000, &mut written)
        .unwrap();
    assert_eq!(written, [0x5a; 0x2000]);
    let mut irq_count = [0];
    stepped
        .machine
        .cpu()
        .read_mem(0x501, &mut irq_count)
        .unwrap();
    assert_eq!(irq_count, [2]);
    let device_states = |rig: &mut assembly::AssembledMachine| {
        let bus = rig.machine.bus_mut();
        bus.settle();
        (0..)
            .map_while(|index| bus.device(index).map(|device| device.save()))
            .collect::<Vec<_>>()
    };
    assert_eq!(device_states(&mut stepped), device_states(&mut ordinary));
    let stepped_report = stepped.diagnostic_report("halted");
    let ordinary_report = ordinary.diagnostic_report("halted");
    assert_eq!(stepped_report, ordinary_report);
    assert_eq!(stepped_report.pit.unwrap().channels[0].reload, 0x40);
    let deliveries = stepped_report.deliveries.unwrap();
    assert_eq!(deliveries.total, 2);
    let ips: Vec<_> = deliveries
        .entries
        .iter()
        .map(|entry| {
            let machine::DeliveryEntry::Deliveries { last, .. } = entry else {
                panic!("{entry}")
            };
            assert_eq!(last.name(), cpu::DeliveryName::Irq(0));
            last.ip
        })
        .collect();
    assert_eq!(ips, [halt_ip, halt_ip + 1]);
    assert_eq!(
        stepped.machine.delivery_recording(),
        ordinary.machine.delivery_recording()
    );
}
