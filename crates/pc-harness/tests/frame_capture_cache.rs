// SPDX-License-Identifier: AGPL-3.0-or-later
//! Retrace capture equivalence over IBM VGA/XGA Technical Reference Manual,
//! Graphics and Alphanumeric Modes, and Bochs VBE DISPI (`vbe.h`), including
//! compiled and interpreted framebuffer stores.

use assembly::CpuEngine;
use assembly::{DeviceId, DeviceKind, OutputKind};
use devices::bochs_vbe::{DATA_PORT, ENABLED, INDEX_PORT, LFB_BASE, NO_CLEAR_MEM};
use std::{cell::Cell, rc::Rc};
use unemu_core_api::{DisplayId, Machine, RunLimit, Stop};
use unemu_pc_core::PcMachine;

fn raster_pc_with_engine(
    program: Vec<u8>,
    mode_480: bool,
    graphics: bool,
    rate: (u64, u64),
    linear: bool,
    engine: assembly::CpuEngine,
) -> PcMachine {
    let mut config = assembly::at_vga_text(program);
    config.clock.retired_per_pit_clock = rate.0;
    config.clock.retired_per_pit_clock_denominator = rate.1;
    config.memory.address_space_bytes = 0xc0000;
    config.memory.ram = vec![assembly::RamRegion::new(0, 0xa0000)];
    config.memory.mmio = vec![assembly::MmioWindow::new(0xa0000, 0x20000, DeviceId::Vga)];
    let card = config
        .devices
        .iter_mut()
        .find(|card| card.id == DeviceId::Vga)
        .unwrap();
    card.kind = DeviceKind::VgaRegisters(assembly::VgaCfg {});
    card.ports = assembly::VgaCfg::port_windows();
    if linear {
        card.kind = DeviceKind::BochsVbe(assembly::BochsVbeCfg { memory_mib: 4 });
        card.ports = assembly::BochsVbeCfg::port_windows();
        config.cpu.chip = assembly::CpuChip::I80386;
    }
    config.cpu.engine = engine;
    if engine == assembly::CpuEngine::Jit {
        config.cpu.chip = assembly::CpuChip::I80386;
    }
    let mut assembled = assembly::assemble_mounted_with_jit(
        &config,
        &assembly::ObservationPolicy {
            routes: vec![assembly::ObservationRequest {
                device: DeviceId::Vga,
                output: OutputKind::TextScanout,
                byte_limit: 0,
            }],
            ..Default::default()
        },
        assembly::AssemblyOptions {
            allow_unlisted_firmware: true,
        },
        Rc::new(assembly::InlineMount),
        Some(assembly::JitBackendFactory(|| {
            Box::new(
                x86jit_cranelift::JitBackend::with_opt_level(x86jit_cranelift::OptLevel::None)
                    .with_compile_workers(1),
            )
        })),
    )
    .unwrap();
    assembled.machine.set_jit_tier_up_background(false);
    let mut machine = PcMachine::from_assembled(&config, assembled).unwrap();
    let bus = machine.assembled_mut_for_test().machine.bus_mut();
    bus.port_write(0x3c2, 1, 0x63).unwrap();
    let (total, overflow, start, end, display) = if mode_480 {
        (0x0b, 0x3e, 0xea, 0x0c, 0xdf)
    } else {
        (0xbf, 0x1f, 0x9c, 0x0e, 0x8f)
    };
    for (port, index, value) in [
        (0x3c4, 1, 1),
        (0x3c4, 2, 15),
        (0x3c4, 4, if mode_480 { 6 } else { 14 }),
        (0x3ce, 5, if graphics && !mode_480 { 0x40 } else { 0 }),
        (0x3ce, 6, if graphics { 5 } else { 4 }),
        (0x3ce, 8, 255),
        (0x3d4, 0, 95),
        (0x3d4, 1, 79),
        (0x3d4, 6, total),
        (0x3d4, 7, overflow),
        (0x3d4, 9, if mode_480 { 0 } else { 0x41 }),
        (0x3d4, 0x10, start),
        (0x3d4, 0x11, end),
        (0x3d4, 0x12, display),
        (0x3d4, 0x13, 0x28),
        (0x3d4, 0x14, if mode_480 { 0 } else { 0x40 }),
        (0x3d4, 0x17, 0xa3),
    ] {
        bus.port_write(port, 2, index | value << 8).unwrap();
    }
    for index in 0..16 {
        bus.port_read(0x3da, 1).unwrap();
        bus.port_write(0x3c0, 1, index).unwrap();
        bus.port_write(0x3c0, 1, index).unwrap();
    }
    for (index, value) in [
        (
            0x10,
            if graphics {
                if mode_480 {
                    1
                } else {
                    0x41
                }
            } else {
                0
            },
        ),
        (0x12, 15),
    ] {
        bus.port_read(0x3da, 1).unwrap();
        bus.port_write(0x3c0, 1, index).unwrap();
        bus.port_write(0x3c0, 1, value).unwrap();
    }
    bus.port_read(0x3da, 1).unwrap();
    bus.port_write(0x3c0, 1, 0x20).unwrap();
    bus.port_write(0x3c6, 1, 255).unwrap();
    for (index, rgb) in [(1, [63, 0, 0]), (2, [0, 63, 0])] {
        bus.port_write(0x3c8, 1, index).unwrap();
        for component in rgb {
            bus.port_write(0x3c9, 1, component).unwrap();
        }
    }
    machine
}

fn dispi(machine: &mut PcMachine, index: u16, value: u16) {
    let bus = machine.assembled_mut_for_test().machine.bus_mut();
    bus.port_write(INDEX_PORT, 2, u32::from(index)).unwrap();
    bus.port_write(DATA_PORT, 2, u32::from(value)).unwrap();
}

fn mode(machine: &mut PcMachine, bpp: u16, width: u16, height: u16) {
    for (index, value) in [(4, 0), (3, bpp), (1, width), (2, height), (4, ENABLED)] {
        dispi(machine, index, value);
    }
}

/// A flat protected-mode guest uses the UART scratch register as a command
/// mailbox, so the host need not mutate a running CPU. Low bits select a target,
/// high bits supply the pixel. Intel 80386 Programmer's Reference Manual,
/// Chapter 10, Initialization, defines the GDT and PE transition.
/// Repeating each store makes its block hot on the JIT.
fn store_program() -> Vec<u8> {
    let mut code = vec![
        0xfa, 0x31, 0xc0, 0x8e, 0xd8, 0x0f, 0x01, 0x16, 0, 0, 0x0f, 0x20, 0xc0, 0x0c, 1, 0x0f,
        0x22, 0xc0, 0x66, 0xea,
    ];
    code.extend_from_slice(&(0x7c00u32 + 26).to_le_bytes());
    code.extend_from_slice(&[8, 0]);
    code.extend_from_slice(&[0x66, 0xb8, 0x10, 0, 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xd0]);
    code.extend_from_slice(&[0x66, 0xba, 0xff, 3]);
    let poll = code.len();
    code.extend_from_slice(&[0xec, 0x84, 0xc0, 0x74, 0xfb]);
    code.extend_from_slice(&[0x0f, 0xb6, 0xc0, 0x89, 0xc1, 0x83, 0xe1, 7, 0x49]);
    code.extend_from_slice(&[0x8b, 0x1c, 0x8d]);
    let targets_patch = code.len();
    code.extend_from_slice(&[0; 4]);
    code.extend_from_slice(&[0xc1, 0xe8, 3, 0xb9, 0, 2, 0, 0]);
    code.extend_from_slice(&[0x88, 0x03, 0x49, 0x75, 0xfb]);
    code.extend_from_slice(&[0x31, 0xc0, 0xee, 0xeb]);
    code.push((poll as isize - code.len() as isize - 1) as u8);
    let targets = 0x7c00 + code.len() as u32;
    code[targets_patch..targets_patch + 4].copy_from_slice(&targets.to_le_bytes());
    for target in [
        LFB_BASE,
        LFB_BASE + 64 * 20 + 7,
        LFB_BASE + 64 * 48,
        0xa0000,
        LFB_BASE + 0x300000,
    ] {
        code.extend_from_slice(&(target as u32).to_le_bytes());
    }
    let gdt = 0x7c00 + code.len() as u32;
    for descriptor in [0u64, 0x00cf9a000000ffff, 0x00cf92000000ffff] {
        code.extend_from_slice(&descriptor.to_le_bytes());
    }
    let gdtr = (0x7c00 + code.len() as u32) as u16;
    code[8..10].copy_from_slice(&gdtr.to_le_bytes());
    code.extend_from_slice(&23u16.to_le_bytes());
    code.extend_from_slice(&gdt.to_le_bytes());
    code
}

fn rig(engine: CpuEngine, full: bool) -> PcMachine {
    let mut machine = raster_pc_with_engine(store_program(), false, true, (1, 1), true, engine);
    machine.set_full_frame_capture_for_test(full);
    machine
}

fn command(machine: &mut PcMachine, target: u32, value: u8) {
    let index = [
        LFB_BASE,
        LFB_BASE + 64 * 20 + 7,
        LFB_BASE + 64 * 48,
        0xa0000,
        LFB_BASE + 0x300000,
    ]
    .iter()
    .position(|&addr| addr == u64::from(target))
    .unwrap() as u8
        + 1;
    machine
        .assembled_mut_for_test()
        .machine
        .bus_mut()
        .port_write(0x3ff, 1, u32::from((value & 31) << 3 | index))
        .unwrap();
}

fn retrace(machine: &mut PcMachine) -> (u32, u32, Vec<u32>, u64) {
    assert_eq!(
        machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
        Ok(Stop::Frame(DisplayId(0)))
    );
    let frame = machine.frame(DisplayId(0)).unwrap();
    let picture = (frame.width, frame.height, frame.pixels.to_vec());
    (
        picture.0,
        picture.1,
        picture.2,
        machine.picture_serial_for_test(),
    )
}

fn script(machine: &mut PcMachine, step: usize) {
    match step {
        0 => {
            mode(machine, 8, 64, 48);
            command(machine, LFB_BASE as u32, 1);
        }
        2 => {
            let bus = machine.assembled_mut_for_test().machine.bus_mut();
            bus.port_write(0x3c8, 1, 1).unwrap();
            for value in [63, 24, 8] {
                bus.port_write(0x3c9, 1, value).unwrap();
            }
        }
        4 => {
            command(machine, (LFB_BASE + 64 * 20 + 7) as u32, 2);
        }
        6 => {
            dispi(machine, 9, 48);
            command(machine, (LFB_BASE + 64 * 48) as u32, 1);
        }
        8 => {
            dispi(machine, 6, 96);
            dispi(machine, 8, 8);
        }
        10 => {
            mode(machine, 32, 64, 48);
            command(machine, LFB_BASE as u32, 0x37);
        }
        12 => {
            command(machine, 0xa0000, 0x71);
        }
        14 => {
            dispi(machine, 4, 0);
            command(machine, 0xa0000, 1);
        }
        16 => {
            let bus = machine.assembled_mut_for_test().machine.bus_mut();
            bus.port_write(0x3d4, 2, 0x010d).unwrap();
            bus.port_read(0x3da, 1).unwrap();
            bus.port_write(0x3c0, 1, 0x33).unwrap();
            bus.port_write(0x3c0, 1, 3).unwrap();
        }
        18 => {
            mode(machine, 16, 80, 60);
            command(machine, LFB_BASE as u32, 0x1f);
        }
        20 => {
            dispi(machine, 4, ENABLED | NO_CLEAR_MEM);
        }
        22 => {
            command(machine, (LFB_BASE + 0x300000) as u32, 2);
        }
        _ => {}
    }
}

#[test]
fn cached_retraces_match_full_capture_pixels_and_serials_on_both_engines() {
    let mut reference = Vec::new();
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        let mut cached = rig(engine, false);
        let mut full = rig(engine, true);
        let mut pictures = Vec::new();
        for step in 0..24 {
            let served_before = cached.assembled_for_test().machine.served_accesses().mmio;
            script(&mut cached, step);
            script(&mut full, step);
            let picture = retrace(&mut cached);
            if step == 12 {
                assert!(
                    cached.assembled_for_test().machine.served_accesses().mmio > served_before,
                    "banked framebuffer stores must use the served path"
                );
            }
            assert_eq!(
                picture,
                retrace(&mut full),
                "{engine:?}, script step {step}"
            );
            assert_eq!((cached.now(), cached.steps()), (full.now(), full.steps()));
            assert!(
                !cached
                    .assembled_for_test()
                    .capture_display_if_changed(DeviceId::Vga)
                    .unwrap(),
                "unchanged boundary must not present again"
            );
            pictures.push(picture);
        }
        assert_eq!(pictures[0], pictures[1], "idle serial stays fixed");
        for step in [2, 4, 6, 8, 10, 12, 14, 18] {
            assert_ne!(
                pictures[step].2,
                pictures[step - 1].2,
                "script step {step} must change visible pixels"
            );
        }
        assert_eq!(
            pictures[22], pictures[23],
            "off-screen writes keep the serial"
        );
        if engine == CpuEngine::Jit {
            #[cfg(feature = "jit-counters")]
            assert!(
                cached
                    .assembled_for_test()
                    .machine
                    .cpu()
                    .compiled_counters()
                    .compiled_retired
                    > 0
            );
            assert_eq!(
                pictures, reference,
                "engine-independent pictures and serials"
            );
        } else {
            reference = pictures;
        }
    }
}

fn host_instructions() -> u64 {
    let counter = std::env::var_os("CAPTURE_COUNTER").unwrap();
    let output = std::process::Command::new(counter)
        .arg(std::process::id().to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "host instruction counter unavailable"
    );
    std::str::from_utf8(&output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
#[ignore = "host instruction benchmark; run explicitly with capture workload variables"]
fn capture_instruction_workload() {
    let full = std::env::var("CAPTURE_FULL").as_deref() == Ok("1");
    let updating = std::env::var("CAPTURE_UPDATING").as_deref() == Ok("1");
    let bpp = std::env::var("CAPTURE_BPP")
        .unwrap_or_else(|_| "8".into())
        .parse()
        .unwrap();
    let width = std::env::var("CAPTURE_WIDTH")
        .unwrap_or_else(|_| "640".into())
        .parse()
        .unwrap();
    let height = std::env::var("CAPTURE_HEIGHT")
        .unwrap_or_else(|_| "480".into())
        .parse()
        .unwrap();
    let mut machine = rig(CpuEngine::Jit, full);
    mode(&mut machine, bpp, width, height);
    for index in 0..32 {
        let bus = machine.assembled_mut_for_test().machine.bus_mut();
        bus.port_write(0x3c8, 1, index).unwrap();
        for value in [index * 2, 0, 0] {
            bus.port_write(0x3c9, 1, value).unwrap();
        }
    }
    let before = std::env::var_os("CAPTURE_COUNTER").map(|_| {
        let floor = (0..8)
            .map(|_| {
                let before = host_instructions();
                host_instructions() - before
            })
            .min()
            .unwrap();
        eprintln!("counter_pair_floor_instructions={floor}");
        machine.set_capture_meter_for_test(host_instructions);
        host_instructions()
    });
    for step in 0..120 {
        if updating || step == 0 {
            command(&mut machine, LFB_BASE as u32, (step % 254 + 1) as u8);
        }
        assert_eq!(
            machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
            Ok(Stop::Frame(DisplayId(0)))
        );
        machine.frame(DisplayId(0)).unwrap();
    }
    #[cfg(feature = "jit-counters")]
    assert!(
        machine
            .assembled_for_test()
            .machine
            .cpu()
            .compiled_counters()
            .compiled_retired
            > 0
    );
    assert_eq!(
        machine.picture_serial_for_test(),
        if updating { 120 } else { 1 }
    );
    if let Some(before) = before {
        eprintln!(
            "loop_instructions={} capture_instructions={}",
            host_instructions() - before,
            machine.capture_instructions_for_test().unwrap()
        );
    }
    eprintln!("full={full} updating={updating} bpp={bpp} size={width}x{height} frames=120 serial={} retired={}", machine.picture_serial_for_test(), machine.steps());
}

#[derive(Clone, Copy)]
struct Transfer {
    target: u32,
    source: u32,
    count: u32,
    value: u8,
    operation: u8,
}

fn fill(target: u32, count: u32, value: u8) -> Transfer {
    Transfer {
        target,
        source: 0,
        count,
        value,
        operation: 1,
    }
}

/// Intel 80386 Programmer's Reference Manual, MOVS/STOS: ES:EDI is the
/// destination, DS:ESI the source and ECX the REP count in a 32-bit segment.
/// A command table keeps the instruction stream identical across A/B runs.
fn transfer_program(transfers: &[Transfer]) -> Vec<u8> {
    let mut code = store_program()[..40].to_vec();
    let poll = code.len();
    code.extend_from_slice(&[0xec, 0x84, 0xc0, 0x74, 0xfb, 0x0f, 0xb6, 0xd8]);
    code.extend_from_slice(&[0x4b, 0x6b, 0xdb, 20, 0x81, 0xc3]);
    let table_patch = code.len();
    code.extend_from_slice(&[0; 4]);
    code.extend_from_slice(&[0x8b, 0x3b, 0x8b, 0x73, 4, 0x8b, 0x4b, 8, 0x8b, 0x43, 12]);
    code.extend_from_slice(&[0x80, 0x7b, 16, 2, 0x74, 18]);
    code.extend_from_slice(&[0x80, 0x7b, 16, 1, 0x74, 8]);
    code.extend_from_slice(&[0x88, 0x07, 0x47, 0x49, 0x75, 0xfa, 0xeb, 6]);
    code.extend_from_slice(&[0xf3, 0xaa, 0xeb, 2, 0xf3, 0xa4]);
    code.extend_from_slice(&[
        0x31, 0xc0, 0xee, 0xb9, 0, 1, 0, 0, 0xa2, 0, 0, 1, 0, 0x49, 0x75, 0xf8, 0xe9,
    ]);
    let jump_end = code.len() + 4;
    code.extend_from_slice(&((poll as i32) - jump_end as i32).to_le_bytes());
    let table = 0x7c00 + code.len() as u32;
    code[table_patch..table_patch + 4].copy_from_slice(&table.to_le_bytes());
    for transfer in transfers {
        for value in [
            transfer.target,
            transfer.source,
            transfer.count,
            u32::from(transfer.value),
            u32::from(transfer.operation),
        ] {
            code.extend_from_slice(&value.to_le_bytes());
        }
    }
    let gdt = 0x7c00 + code.len() as u32;
    for descriptor in [0u64, 0x00cf9a000000ffff, 0x00cf92000000ffff] {
        code.extend_from_slice(&descriptor.to_le_bytes());
    }
    let gdtr = (0x7c00 + code.len() as u32) as u16;
    code[8..10].copy_from_slice(&gdtr.to_le_bytes());
    code.extend_from_slice(&23u16.to_le_bytes());
    code.extend_from_slice(&gdt.to_le_bytes());
    code
}

fn transfer_rig(
    engine: CpuEngine,
    full: bool,
    graphics: bool,
    transfers: &[Transfer],
) -> PcMachine {
    let mut machine = raster_pc_with_engine(
        transfer_program(transfers),
        true,
        graphics,
        (1, 1),
        true,
        engine,
    );
    machine.set_full_frame_capture_for_test(full);
    machine
}

fn transfer(machine: &mut PcMachine, index: usize, count: u32) {
    machine
        .assembled_mut_for_test()
        .machine
        .bus_mut()
        .port_write(0x3ff, 1, index as u32 + 1)
        .unwrap();
    // A fixed retirement budget includes completion and a short polling tail;
    // there is no frame capture inside the measured guest execution interval.
    let until = machine.steps() + u64::from(count) * 5 + 1024;
    assert_eq!(machine.run(RunLimit::steps(until)), Ok(Stop::Steps));
    assert_eq!(
        machine
            .assembled_mut_for_test()
            .machine
            .bus_mut()
            .port_read(0x3ff, 1)
            .unwrap(),
        0,
        "guest command must complete"
    );
}

fn register(machine: &mut PcMachine, port: u16, index: u8, value: u8) {
    machine
        .assembled_mut_for_test()
        .machine
        .bus_mut()
        .port_write(port, 2, u32::from(index) | u32::from(value) << 8)
        .unwrap();
}

type Picture = (u32, u32, Vec<u32>, u64);

fn changed_pair(
    cached: &mut PcMachine,
    full: &mut PcMachine,
    previous: &Picture,
    label: &str,
) -> Picture {
    let picture = retrace(cached);
    assert!(
        picture == retrace(full),
        "{label}: full/cached pixels and serial"
    );
    assert!(
        picture.2 != previous.2,
        "{label}: must change visible pixels"
    );
    assert_eq!(picture.3, previous.3 + 1, "{label}: serial advances once");
    assert_eq!((cached.now(), cached.steps()), (full.now(), full.steps()));
    let idle = retrace(cached);
    assert_eq!(idle, picture, "{label}: cache warm and stable");
    assert_eq!(idle, retrace(full));
    picture
}

#[test]
fn cached_text_character_attribute_font_cursor_and_restore_match_full_capture() {
    let transfers = [
        fill(0xa0000, 1, 65),
        fill(0xa0000, 1, 1),
        fill(0xa0000 + 65 * 32, 16, 0xff),
        fill(0xa0000, 1, 66),
        fill(0xa0000 + 66 * 32, 16, 0x55),
        fill(0xa0000, 1, 2),
        fill(0xa0000 + 66 * 32, 16, 0xaa),
    ];
    let mut reference = Vec::new();
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        let mut cached = transfer_rig(engine, false, false, &transfers);
        let mut full = transfer_rig(engine, true, false, &transfers);
        for machine in [&mut cached, &mut full] {
            register(machine, 0x3d4, 9, 15);
            register(machine, 0x3d4, 0x0a, 0x20);
            register(machine, 0x3ce, 6, 4);
            register(machine, 0x3c4, 4, 6);
            for (index, mask) in [(0, 1), (1, 2), (2, 4), (4, 4)] {
                register(machine, 0x3c4, 2, mask);
                transfer(machine, index, transfers[index].count);
            }
        }
        let mut previous = retrace(&mut cached);
        assert_eq!(previous, retrace(&mut full));
        assert_eq!(previous, retrace(&mut cached));
        assert_eq!(previous, retrace(&mut full));
        let mut pictures = Vec::new();
        for (index, mask, label) in [
            (3, 1, "character"),
            (5, 2, "attribute"),
            (2, 4, "font plane"),
        ] {
            for machine in [&mut cached, &mut full] {
                register(machine, 0x3c4, 2, mask);
                // The second glyph is visible after the character command.
                let selected = if label == "font plane" { 6 } else { index };
                assert_eq!(
                    retrace(machine),
                    previous,
                    "register setup must leave the picture stable"
                );
                transfer(machine, selected, transfers[selected].count);
            }
            previous = changed_pair(&mut cached, &mut full, &previous, label);
            pictures.push(previous.clone());
        }
        for machine in [&mut cached, &mut full] {
            register(machine, 0x3d4, 0x0a, 0);
            register(machine, 0x3d4, 0x0b, 15);
        }
        previous = changed_pair(&mut cached, &mut full, &previous, "cursor enable/shape");
        pictures.push(previous.clone());
        let snapshots: Vec<_> = [&cached, &full]
            .iter()
            .map(|machine| {
                let index = machine.assembled_for_test().observation.routes()[0].device_index;
                machine
                    .assembled_for_test()
                    .machine
                    .bus()
                    .device(index)
                    .unwrap()
                    .save()
            })
            .collect();
        for machine in [&mut cached, &mut full] {
            register(machine, 0x3d4, 0x0f, 1);
        }
        previous = changed_pair(&mut cached, &mut full, &previous, "cursor position");
        pictures.push(previous.clone());
        for (machine, snapshot) in [&mut cached, &mut full].into_iter().zip(snapshots) {
            let index = machine.assembled_for_test().observation.routes()[0].device_index;
            machine
                .assembled_mut_for_test()
                .machine
                .bus_mut()
                .device_mut(index)
                .unwrap()
                .restore(&snapshot)
                .unwrap();
        }
        previous = changed_pair(
            &mut cached,
            &mut full,
            &previous,
            "VGA restore between captures",
        );
        pictures.push(previous);
        if engine == CpuEngine::Interpreter {
            reference = pictures;
        } else {
            assert_eq!(pictures, reference);
        }
    }
}

#[test]
fn cached_planar_write_modes_and_latch_copy_match_full_capture() {
    let transfers = [
        fill(0xa0000, 1, 0xff),
        fill(0xa0008, 1, 2),
        fill(0xa0010, 1, 0xff),
        Transfer {
            target: 0xa0018,
            source: 0xa0000,
            count: 1,
            value: 0,
            operation: 2,
        },
    ];
    let mut reference = Vec::new();
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        let mut cached = transfer_rig(engine, false, true, &transfers);
        let mut full = transfer_rig(engine, true, true, &transfers);
        let mut previous = retrace(&mut cached);
        assert_eq!(previous, retrace(&mut full));
        assert_eq!(previous, retrace(&mut cached));
        assert_eq!(previous, retrace(&mut full));
        let mut pictures = Vec::new();
        for (index, write_mode, colour, label) in [
            (0, 0, 1, "write mode zero"),
            (1, 2, 0, "write mode two"),
            (2, 3, 2, "write mode three"),
            (3, 1, 0, "write mode one latch copy"),
        ] {
            for machine in [&mut cached, &mut full] {
                register(machine, 0x3ce, 0, colour);
                register(machine, 0x3ce, 1, if write_mode == 0 { 15 } else { 0 });
                register(machine, 0x3ce, 5, write_mode);
                assert_eq!(
                    retrace(machine),
                    previous,
                    "write-mode setup must leave the picture stable"
                );
                transfer(machine, index, 1);
            }
            previous = changed_pair(&mut cached, &mut full, &previous, label);
            pictures.push(previous.clone());
        }
        if engine == CpuEngine::Interpreter {
            reference = pictures;
        } else {
            assert_eq!(pictures, reference);
        }
    }
}

type DmaPending = Rc<Cell<Option<(u32, u8)>>>;

/// Synthetic bus master: tests the machine's DMA-to-CPU seam without media.
/// The address is host-controlled so the same probe reaches banked and linear
/// video memory; it does not model an additional hardware controller.
#[derive(Default)]
struct DmaProbe {
    pending: DmaPending,
    completed: Rc<Cell<usize>>,
    address: u32,
}

impl device::Device for DmaProbe {
    fn name(&self) -> &'static str {
        "capture-dma-probe"
    }
    fn port_read(&mut self, _: u16, _: u8) -> Result<u32, device::DeviceError> {
        Ok(0)
    }
    fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), device::DeviceError> {
        Ok(())
    }
    fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, device::DeviceError> {
        Ok(0)
    }
    fn mmio_write(&mut self, _: u64, _: u8, _: u64) -> Result<(), device::DeviceError> {
        Ok(())
    }
    fn tick(&mut self, _: device::VClock) {}
    fn irq_pending(&self) -> bool {
        false
    }
    fn reset(&mut self) {}
    fn save(&self) -> Vec<u8> {
        Vec::new()
    }
    fn restore(&mut self, _: &[u8]) -> Result<(), device::DeviceError> {
        Ok(())
    }
    fn dma_request_pending(&self) -> bool {
        self.pending.get().is_some()
    }
    fn take_dma_request(&mut self) -> Option<device::DmaRequest> {
        let (address, value) = self.pending.take()?;
        self.address = address;
        Some(device::DmaRequest {
            channel: 0,
            op: device::DmaOp::ToMemory(vec![value]),
        })
    }
    fn dma_service_write(
        &mut self,
        _: u8,
        memory: &mut dyn device::DmaMemory,
        data: &[u8],
    ) -> device::DmaTransfer {
        for (offset, value) in data.iter().enumerate() {
            memory.dma_write(self.address + offset as u32, *value);
        }
        device::DmaTransfer {
            transferred: data.len(),
            terminal_count: true,
        }
    }
    fn dma_complete(&mut self, outcome: device::DmaOutcome) {
        assert_eq!(
            outcome,
            device::DmaOutcome::ToMemory {
                transferred: 1,
                terminal_count: true
            }
        );
        self.completed.set(self.completed.get() + 1);
    }
}

fn install_dma_probe(machine: &mut PcMachine) -> (DmaPending, Rc<Cell<usize>>) {
    let index = machine
        .config_for_test()
        .devices
        .iter()
        .position(|device| device.id == DeviceId::Rtc)
        .unwrap();
    let probe = DmaProbe::default();
    let handles = (probe.pending.clone(), probe.completed.clone());
    *machine
        .assembled_mut_for_test()
        .machine
        .bus_mut()
        .device_mut(index)
        .unwrap() = Box::new(probe);
    // Move the owned machine through the builder without borrowing its CPU.
    let spare = rig(CpuEngine::Interpreter, true);
    let owned = std::mem::replace(
        &mut machine.assembled_mut_for_test().machine,
        spare.into_assembled_for_test().machine,
    );
    machine.assembled_mut_for_test().machine = owned.with_dma_wirings(vec![::machine::DmaWiring {
        requester: index,
        controller: index,
    }]);
    handles
}

#[test]
fn cached_rep_stores_copies_and_dma_match_full_capture() {
    let transfers = [
        fill(LFB_BASE as u32, 256, 1),
        Transfer {
            target: LFB_BASE as u32 + 256,
            source: LFB_BASE as u32,
            count: 256,
            value: 0,
            operation: 2,
        },
    ];
    let mut reference = Vec::new();
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        let mut cached = transfer_rig(engine, false, true, &transfers);
        let mut full = transfer_rig(engine, true, true, &transfers);
        let probes = [install_dma_probe(&mut cached), install_dma_probe(&mut full)];
        for machine in [&mut cached, &mut full] {
            mode(machine, 8, 64, 48);
        }
        let mut previous = retrace(&mut cached);
        assert_eq!(previous, retrace(&mut full));
        assert_eq!(previous, retrace(&mut cached));
        assert_eq!(previous, retrace(&mut full));
        let mut pictures = Vec::new();
        for (index, label) in [(0, "REP STOSB"), (1, "REP MOVSB")] {
            for machine in [&mut cached, &mut full] {
                transfer(machine, index, 256);
            }
            previous = changed_pair(&mut cached, &mut full, &previous, label);
            pictures.push(previous.clone());
        }
        for (target, label) in [(LFB_BASE as u32, "linear DMA"), (0xa0001, "banked DMA")] {
            for (pending, _) in &probes {
                pending.set(Some((target, 2)));
            }
            previous = changed_pair(&mut cached, &mut full, &previous, label);
            pictures.push(previous.clone());
        }
        for (_, completed) in probes {
            assert_eq!(completed.get(), 2);
        }
        if engine == CpuEngine::Interpreter {
            reference = pictures;
        } else {
            assert_eq!(pictures, reference);
        }
    }
}

#[test]
#[ignore = "host instruction benchmark; run explicitly with capture guest workload variables"]
fn capture_guest_instruction_workload() {
    if std::env::var_os("CAPTURE_COUNTER").is_none() {
        return;
    }
    let full = std::env::var("CAPTURE_FULL").as_deref() == Ok("1");
    let workload = std::env::var("CAPTURE_WORKLOAD").unwrap_or_else(|_| "ram".into());
    let engine = if std::env::var("CAPTURE_ENGINE").as_deref() == Ok("interpreter") {
        CpuEngine::Interpreter
    } else {
        CpuEngine::Jit
    };
    let count = 640 * 480;
    let target = if workload == "ram" {
        0x20000
    } else {
        LFB_BASE as u32
    };
    let mut transfers = vec![fill(target, count, 1), fill(target, count, 2)];
    for transfer in &mut transfers {
        if workload != "fill" {
            transfer.operation = 0;
        }
    }
    if workload == "copy" {
        transfers = vec![
            fill(LFB_BASE as u32, count, 1),
            fill(LFB_BASE as u32 + count, count, 2),
            Transfer {
                target: LFB_BASE as u32,
                source: LFB_BASE as u32 + count,
                count,
                value: 0,
                operation: 2,
            },
            Transfer {
                target: LFB_BASE as u32,
                source: LFB_BASE as u32 + count * 2,
                count,
                value: 0,
                operation: 2,
            },
        ];
    }
    let mut machine = transfer_rig(engine, full, true, &transfers);
    mode(&mut machine, 8, 640, 480);
    for step in 0..8 {
        transfer(&mut machine, step % 2, count);
    }
    machine.frame(DisplayId(0)).unwrap();
    let floor = (0..8)
        .map(|_| {
            let before = host_instructions();
            host_instructions() - before
        })
        .min()
        .unwrap();
    #[cfg(feature = "jit-counters")]
    if engine == CpuEngine::Jit {
        assert!(
            machine
                .assembled_for_test()
                .machine
                .cpu()
                .compiled_counters()
                .compiled_retired
                > 0,
            "benchmark must execute compiled code"
        );
    }
    let retired = machine.steps();
    let mut guest = 0;
    let mut capture = 0;
    let mut serial = machine.picture_serial_for_test();
    for step in 0..12 {
        let before = host_instructions();
        transfer(
            &mut machine,
            if workload == "copy" {
                2 + (step + 1) % 2
            } else {
                step % 2
            },
            count,
        );
        guest += host_instructions() - before;
        let before = host_instructions();
        machine.frame(DisplayId(0)).unwrap();
        capture += host_instructions() - before;
        assert_eq!(
            machine.picture_serial_for_test(),
            serial + u64::from(workload != "ram")
        );
        serial = machine.picture_serial_for_test();
    }
    eprintln!("full={full} workload={workload} engine={engine:?} frames=12 bytes_per_frame={count} guest_instructions={guest} capture_instructions={capture} counter_pair_floor={floor} retired={}", machine.steps() - retired);
}

#[test]
fn identical_and_same_page_offscreen_stores_do_not_present_linear_frames() {
    let transfers = [
        fill(LFB_BASE as u32, 1, 1),
        fill(LFB_BASE as u32 + 64 * 48, 1, 2),
    ];
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        let mut machine = transfer_rig(engine, false, true, &transfers);
        mode(&mut machine, 8, 64, 48);
        transfer(&mut machine, 0, 1);
        retrace(&mut machine);
        retrace(&mut machine);
        for (index, label) in [
            (0, "identical visible store"),
            (1, "off-screen byte in the same page"),
        ] {
            transfer(&mut machine, index, 1);
            assert!(
                !machine
                    .assembled_for_test()
                    .capture_display_if_changed(DeviceId::Vga)
                    .unwrap(),
                "{label}: unchanged visible bytes must not present"
            );
            assert!(!machine.has_pending_frame_for_test(DisplayId(0)));
        }
    }
}
