// SPDX-License-Identifier: AGPL-3.0-or-later
//! The generic ISA boards' shadow RAM control (`devices::shadow_ram`) seen
//! from guest code on both CPU engines: a write-protected granule drops CPU
//! stores, string stores and stores by compiled code warmed up before the
//! lock; a CPU-only reset and a shutdown-code resume keep the protection; a
//! device reset or a restored snapshot changes it before the next
//! instruction; and a firmware that never writes the register keeps the
//! area writable. With the `jit-counters` feature the JIT case also shows,
//! through the core's counters, that compiled code ran the dropped stores.
//! See firmware-and-machine-classes.md §3.6.

use assembly::{CpuEngine, DeviceId, JitBackendFactory};

const ENGINES: [CpuEngine; 2] = [CpuEngine::Interpreter, CpuEngine::Jit];

fn cranelift() -> JitBackendFactory {
    JitBackendFactory(|| Box::new(pc_harness::jit_backend()))
}

/// A few real-mode instruction encodings with label fix-ups.
#[derive(Default)]
struct Asm {
    code: Vec<u8>,
}

impl Asm {
    fn op(&mut self, bytes: &[u8]) -> &mut Self {
        self.code.extend_from_slice(bytes);
        self
    }
    fn here(&self) -> usize {
        self.code.len()
    }
    fn imm16(&mut self, opcode: &[u8], value: u16) -> &mut Self {
        self.op(opcode).op(&value.to_le_bytes())
    }
    /// A short jump or LOOP back to `target`.
    fn back(&mut self, opcode: u8, target: usize) -> &mut Self {
        let rel = target as isize - (self.here() as isize + 2);
        self.op(&[opcode, rel as i8 as u8])
    }
    /// A short forward jump; returns the byte to patch with [`Self::land`].
    fn forward(&mut self, opcode: u8) -> usize {
        self.op(&[opcode, 0]);
        self.here() - 1
    }
    fn land(&mut self, patch: usize) {
        self.code[patch] = (self.here() - patch - 1) as u8;
    }
    /// MOV DX,51Ch; MOV AX,mask; OUT DX,AX.
    fn protect(&mut self, mask: u16) -> &mut Self {
        self.imm16(&[0xBA], 0x51C).imm16(&[0xB8], mask).op(&[0xEF])
    }
}

/// A 128 KiB synthetic BIOS for E0000h–FFFFFh whose reset vector jumps to
/// `main` at F000:1000, with `extra` blocks at their F000 offsets.
fn bios(main: &[u8], extra: &[(usize, &[u8])]) -> Vec<u8> {
    let mut rom = vec![0xF4; 0x20000];
    // JMP FAR F000:1000.
    rom[0x1FFF0..0x1FFF5].copy_from_slice(&[0xEA, 0x00, 0x10, 0x00, 0xF0]);
    rom[0x11000..0x11000 + main.len()].copy_from_slice(main);
    for (offset, code) in extra {
        rom[0x10000 + offset..0x10000 + offset + code.len()].copy_from_slice(code);
    }
    rom
}

fn machine(
    temp: &machine_file::test_support::TempDir,
    rom: &[u8],
    engine: CpuEngine,
) -> assembly::AssembledMachine {
    std::fs::write(temp.path().join("bios.bin"), rom).unwrap();
    let path = temp.path().join("machine.toml");
    std::fs::write(
        &path,
        "schema = 1\n[board]\nmodel = \"generic-486-isa\"\n[cpu]\nmodel = \"80486dx\"\n\
         fpu = \"integrated\"\n[memory]\nconventional_kib = 640\nextended_kib = 1024\n\
         [firmware.bios]\nimage = \"bios.bin\"\n[[card]]\nkind = \"uart-16550\"\nport = 0x3F8\nirq = 4\n",
    )
    .unwrap();
    let options = || assembly::AssemblyOptions {
        allow_unlisted_firmware: true,
    };
    let mut config = machine_file::load_with_options(&path, options()).unwrap();
    config.cpu.engine = engine;
    let assembled = assembly::assemble_mounted_with_jit(
        &config,
        &Default::default(),
        options(),
        std::rc::Rc::new(machine_file::FileMount::new()),
        Some(cranelift()),
    )
    .unwrap();
    assert_eq!(assembled.machine.cpu().engine(), engine);
    assert!(assembled.device_index.contains_key(&DeviceId::ShadowRam));
    assembled
}

fn bytes(assembled: &assembly::AssembledMachine, address: u64, count: usize) -> Vec<u8> {
    let mut value = vec![0; count];
    assembled
        .machine
        .cpu()
        .read_mem(address, &mut value)
        .unwrap();
    value
}

fn byte(assembled: &assembly::AssembledMachine, address: u64) -> u8 {
    bytes(assembled, address, 1)[0]
}

fn mask(assembled: &mut assembly::AssembledMachine) -> u32 {
    assembled.machine.bus_mut().port_read(0x51C, 2).unwrap()
}

fn run_to(assembled: &mut assembly::AssembledMachine, outcome: machine::RunOutcome) {
    let cap = assembled.machine.virtual_time() + 5_000_000;
    assert_eq!(assembled.machine.run_bounded(Some(cap)).unwrap(), outcome);
}

fn shadow(assembled: &mut assembly::AssembledMachine) -> &mut dyn device::Device {
    let index = assembled.device_index[&DeviceId::ShadowRam];
    assembled
        .machine
        .bus_mut()
        .device_mut(index)
        .unwrap()
        .as_mut()
}

/// CLI; DS = C000h; when `lock`, protect granule 0; INC [0010h]; HLT.
fn count_once(lock: bool) -> Vec<u8> {
    let mut asm = Asm::default();
    asm.op(&[0xFA]).imm16(&[0xB8], 0xC000).op(&[0x8E, 0xD8]);
    if lock {
        asm.protect(1);
    }
    asm.op(&[0xFE, 0x06, 0x10, 0x00, 0xF4]);
    asm.code
}

#[test]
fn a_cpu_reset_keeps_the_mask_and_a_device_reset_or_restore_sets_it() {
    let temp = machine_file::test_support::TempDir::new("shadow-ram-reset");
    for engine in ENGINES {
        let mut assembled = machine(&temp, &bios(&count_once(true), &[]), engine);
        run_to(&mut assembled, machine::RunOutcome::Halted);
        assert_eq!(byte(&assembled, 0xC0010), 0, "{engine:?}: locked first");
        assert_eq!(mask(&mut assembled), 1);
        // The 8042's reset pulse, port 92h and a shutdown only reset the CPU.
        assembled.machine.reset_cpu().unwrap();
        assert_eq!(mask(&mut assembled), 1);
        run_to(&mut assembled, machine::RunOutcome::Halted);
        assert_eq!(
            byte(&assembled, 0xC0010),
            0,
            "{engine:?}: after a CPU reset"
        );
        // Host changes between runs apply at the next run start.
        let mut unlocked = machine(&temp, &bios(&count_once(false), &[]), engine);
        let clear = shadow(&mut unlocked).save();
        unlocked.machine.bus_mut().port_write(0x51C, 2, 1).unwrap();
        let locked = shadow(&mut unlocked).save();
        run_to(&mut unlocked, machine::RunOutcome::Halted);
        assert_eq!(
            byte(&unlocked, 0xC0010),
            0,
            "{engine:?}: a host lock holds from the first instruction"
        );
        // A device reset clears it.
        shadow(&mut unlocked).reset();
        unlocked.machine.reset_cpu().unwrap();
        run_to(&mut unlocked, machine::RunOutcome::Halted);
        assert_eq!(
            byte(&unlocked, 0xC0010),
            1,
            "{engine:?}: after a device reset"
        );
        // Restored snapshots set it either way.
        shadow(&mut unlocked).restore(&locked).unwrap();
        unlocked.machine.reset_cpu().unwrap();
        run_to(&mut unlocked, machine::RunOutcome::Halted);
        assert_eq!(byte(&unlocked, 0xC0010), 1, "{engine:?}: restored lock");
        shadow(&mut unlocked).restore(&clear).unwrap();
        unlocked.machine.reset_cpu().unwrap();
        run_to(&mut unlocked, machine::RunOutcome::Halted);
        assert_eq!(byte(&unlocked, 0xC0010), 2, "{engine:?}: restored clear");
    }
}

/// IBM Personal Computer AT Technical Reference, BIOS listing, shutdown
/// status byte (CMOS 0Fh): with 0Ah the BIOS resumes at the far pointer in
/// 40:0067h without POST, as SeaBIOS's handle_resume does. The guest locks
/// granule 0, sets that up and pulses the 8042's reset line; after the
/// resume its store into the granule must still be dropped.
#[test]
fn a_shutdown_code_resume_without_post_finds_the_area_still_protected() {
    let temp = machine_file::test_support::TempDir::new("shadow-ram-resume");
    let mut asm = Asm::default();
    // CLI; AL = CMOS 0Fh; CMP AL,0Ah.
    asm.op(&[0xFA, 0xB0, 0x0F, 0xE6, 0x70, 0xE4, 0x71, 0x3C, 0x0A]);
    let resume = asm.forward(0x74); // JE resume
    asm.op(&[0x31, 0xC0, 0x8E, 0xD8]) // DS = 0
        .op(&[0xC7, 0x06, 0x67, 0x04, 0x00, 0x20]) // [0467h] = 2000h
        .op(&[0xC7, 0x06, 0x69, 0x04, 0x00, 0xF0]) // [0469h] = F000h
        .op(&[0xB0, 0x0F, 0xE6, 0x70, 0xB0, 0x0A, 0xE6, 0x71]) // CMOS 0Fh = 0Ah
        .protect(1)
        .op(&[0xB0, 0xFE, 0xE6, 0x64, 0xF4]); // 8042 reset pulse
    asm.land(resume);
    asm.op(&[0xB0, 0x0F, 0xE6, 0x70, 0x30, 0xC0, 0xE6, 0x71]) // CMOS 0Fh = 0
        .op(&[0x31, 0xC0, 0x8E, 0xD8]) // DS = 0
        .op(&[0xFF, 0x2E, 0x67, 0x04]); // JMP FAR [0467h]
                                        // F000:2000: DS = C000h; INC [0010h]; HLT.
    let resumed = [0xB8, 0x00, 0xC0, 0x8E, 0xD8, 0xFE, 0x06, 0x10, 0x00, 0xF4];
    for engine in ENGINES {
        let rom = bios(&asm.code, &[(0x2000, &resumed)]);
        let mut assembled = machine(&temp, &rom, engine);
        run_to(&mut assembled, machine::RunOutcome::ResetRequested);
        assert_eq!(mask(&mut assembled), 1);
        run_to(&mut assembled, machine::RunOutcome::Halted);
        assert_eq!(
            assembled.machine.cpu().diagnostic_state().cs().selector,
            0xF000
        );
        assert_eq!(
            byte(&assembled, 0xC0010),
            0,
            "{engine:?}: the resumed store is dropped"
        );
        assert_eq!(mask(&mut assembled), 1);
    }
}

const CALLS: u32 = 3000;

/// The warm-up program, in flat 32-bit protected mode (Intel 80386
/// Programmer's Reference Manual, §10.3 Switching to Protected Mode), where
/// the JIT compiles the routine. Real mode at F000:1000 loads the GDT at
/// F4000h and jumps to F5000h. There: copy the routine from F6000h to
/// 8000h, outside the shadow area; fill 0500h with 77h; call the routine
/// CALLS times; signal 11h on port 80h and wait for the host's AAh there;
/// protect granule 0; fill 0500h with 99h; call it CALLS times again; HLT.
/// The routine stores [0500h] to C0020h with REP STOSB (64 bytes), copies
/// 0500h to C0100h with REP MOVSB (64 bytes), then INCs C0010h 100 times.
fn warm_then_lock() -> Vec<u8> {
    let real_mode = [
        0xFA, // cli
        0x2E, 0x0F, 0x01, 0x16, 0x00, 0x40, // lgdt cs:[4000h]
        0x0F, 0x20, 0xC0, // mov eax, cr0
        0x0C, 0x01, // or al, 1
        0x0F, 0x22, 0xC0, // mov cr0, eax
        0x66, 0xEA, 0x00, 0x50, 0x0F, 0x00, 0x08, 0x00, // jmp dword 0008:000F5000
    ];
    let mut tables = vec![0x17, 0x00, 0x08, 0x40, 0x0F, 0x00, 0, 0];
    tables.extend_from_slice(&[0; 8]);
    tables.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x9A, 0xCF, 0]); // flat code
    tables.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x92, 0xCF, 0]); // flat data
    let imm32 = |opcode: u8, value: u32| {
        let mut bytes = vec![opcode];
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes
    };
    let mut asm = Asm::default();
    asm.op(&[0x66, 0xB8, 0x10, 0x00, 0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0])
        .op(&imm32(0xBC, 0x7000))
        .op(&[0xFC])
        .op(&imm32(0xBE, 0xF6000))
        .op(&imm32(0xBF, 0x8000))
        .op(&imm32(0xB9, 0x100))
        .op(&[0xF3, 0xA4]);
    let fill = |asm: &mut Asm, value: u8| {
        asm.op(&imm32(0xBF, 0x500))
            .op(&[0xB0, value])
            .op(&imm32(0xB9, 64))
            .op(&[0xF3, 0xAA]);
    };
    let calls = |asm: &mut Asm| {
        asm.op(&imm32(0xBB, CALLS));
        let top = asm.here();
        asm.op(&imm32(0xB8, 0x8000)).op(&[0xFF, 0xD0, 0x4B]); // call eax; dec ebx
        asm.back(0x75, top);
    };
    fill(&mut asm, 0x77);
    calls(&mut asm);
    asm.op(&[0xB0, 0x11, 0xE6, 0x80]);
    let wait = asm.here();
    asm.op(&[0xE4, 0x80, 0x3C, 0xAA]);
    asm.back(0x75, wait);
    asm.op(&[0x66, 0xBA, 0x1C, 0x05, 0x66, 0xB8, 0x01, 0x00, 0x66, 0xEF]);
    fill(&mut asm, 0x99);
    calls(&mut asm);
    asm.op(&[0xF4]);

    let mut routine = Asm::default();
    routine
        .op(&[0xA0, 0x00, 0x05, 0x00, 0x00]) // mov al, [500h]
        .op(&imm32(0xBF, 0xC0020))
        .op(&imm32(0xB9, 64))
        .op(&[0xF3, 0xAA])
        .op(&imm32(0xBE, 0x500))
        .op(&imm32(0xBF, 0xC0100))
        .op(&imm32(0xB9, 64))
        .op(&[0xF3, 0xA4])
        .op(&imm32(0xB9, 100));
    let top = routine.here();
    routine.op(&[0xFE, 0x05, 0x10, 0x00, 0x0C, 0x00]); // inc byte [C0010h]
    routine.back(0xE2, top);
    routine.op(&[0xC3]);
    bios(
        &real_mode,
        &[
            (0x4000, &tables),
            (0x5000, &asm.code),
            (0x6000, &routine.code),
        ],
    )
}

#[cfg(feature = "jit-counters")]
type Counters = cpu::MachineJitCounters;
/// Without the feature there are no counters to read.
#[cfg(not(feature = "jit-counters"))]
struct Counters;

#[cfg(feature = "jit-counters")]
fn counters(assembled: &assembly::AssembledMachine) -> Counters {
    assembled.machine.cpu().compiled_counters()
}

#[cfg(not(feature = "jit-counters"))]
fn counters(_: &assembly::AssembledMachine) -> Counters {
    Counters
}

/// The JIT ran the warm-up's stores as compiled code, string stores
/// included; after the lock it still entered that code, and each store
/// into the protected granule reached the core's access helper, which
/// handed it back ("device or hole") instead of writing through any
/// translation obtained while the granule was RAM.
#[cfg(feature = "jit-counters")]
fn check_compiled(warm: &Counters, end: &Counters) {
    let hole = Counters::DEFER_CAUSE_NAMES
        .iter()
        .position(|name| *name == "device or hole")
        .unwrap();
    let stores = u64::from(CALLS) * 100;
    eprintln!(
        "compiled: warm-up retired {} string steps {}; locked entries {} device-or-hole defers {}",
        warm.compiled_retired,
        warm.string_steps,
        end.entries - warm.entries,
        end.defer_causes[hole] - warm.defer_causes[hole]
    );
    assert!(
        warm.compiled_retired > stores,
        "the warm-up ran interpreted"
    );
    assert!(
        warm.string_steps > 0,
        "no compiled string stores in the warm-up"
    );
    assert!(
        end.entries - warm.entries >= stores,
        "the locked phase ran interpreted"
    );
    assert!(
        end.defer_causes[hole] - warm.defer_causes[hole] >= stores,
        "a locked store did not reach the access helper"
    );
}

#[cfg(not(feature = "jit-counters"))]
fn check_compiled(_: &Counters, _: &Counters) {}

#[test]
fn stores_warmed_up_before_the_lock_are_dropped_after_it() {
    let temp = machine_file::test_support::TempDir::new("shadow-ram-warm");
    let rom = warm_then_lock();
    let warm_count = ((CALLS * 100) % 256) as u8;
    for engine in ENGINES {
        let mut assembled = machine(&temp, &rom, engine);
        assembled.machine.set_jit_tier_up_background(false);
        let mut slices = 0;
        while assembled.machine.bus_mut().port_read(0x80, 1).unwrap() != 0x11 {
            let cap = assembled.machine.virtual_time() + 100_000;
            assembled.machine.run_bounded(Some(cap)).unwrap();
            slices += 1;
            assert!(slices < 400, "{engine:?}: the warm-up never finished");
        }
        assert_eq!(byte(&assembled, 0xC0010), warm_count, "{engine:?}");
        assert_eq!(bytes(&assembled, 0xC0020, 64), vec![0x77; 64]);
        assert_eq!(bytes(&assembled, 0xC0100, 64), vec![0x77; 64]);
        let warm = counters(&assembled);
        assembled
            .machine
            .bus_mut()
            .port_write(0x80, 1, 0xAA)
            .unwrap();
        run_to(&mut assembled, machine::RunOutcome::Halted);
        assert_eq!(mask(&mut assembled), 1);
        assert_eq!(bytes(&assembled, 0x500, 64), vec![0x99; 64]);
        assert_eq!(
            byte(&assembled, 0xC0010),
            warm_count,
            "{engine:?}: locked INC"
        );
        assert_eq!(
            bytes(&assembled, 0xC0020, 64),
            vec![0x77; 64],
            "{engine:?}: locked REP STOSB"
        );
        assert_eq!(
            bytes(&assembled, 0xC0100, 64),
            vec![0x77; 64],
            "{engine:?}: locked REP MOVSB"
        );
        let end = counters(&assembled);
        if engine == CpuEngine::Jit {
            check_compiled(&warm, &end);
        }
    }
}

#[test]
fn a_firmware_that_never_writes_the_register_keeps_the_area_writable() {
    let temp = machine_file::test_support::TempDir::new("shadow-ram-untouched");
    for engine in ENGINES {
        let mut assembled = machine(&temp, &bios(&count_once(false), &[]), engine);
        run_to(&mut assembled, machine::RunOutcome::Halted);
        assert_eq!(byte(&assembled, 0xC0010), 1, "{engine:?}");
        assert_eq!(mask(&mut assembled), 0);
        assert_eq!(
            assembled.machine.bus_mut().port_read(0x51E, 2).unwrap(),
            0x5355
        );
    }
}

#[test]
#[ignore = "differential engine campaign: stores compiled before shadow lock"]
fn diff_engines_shadow_ram() {
    use pc_harness::differential::{Campaign, Prepared, ScriptedEvent};
    let temp = machine_file::test_support::TempDir::new("differential-shadow");
    let rom = warm_then_lock();
    let mut campaign = Campaign::new(std::num::NonZeroU64::new(100_000).unwrap(), 10_000_000);
    campaign.events.push((
        5_000_000,
        ScriptedEvent::PortWrite {
            port: 0x80,
            size: 1,
            value: 0xaa,
        },
    ));
    let summary = pc_harness::differential::compare(
        |engine| {
            let assembled = machine(&temp, &rom, engine);
            let config = machine_file::load_with_options(
                temp.path().join("machine.toml"),
                assembly::AssemblyOptions {
                    allow_unlisted_firmware: true,
                },
            )?;
            Ok(Prepared::new(config, assembled))
        },
        &campaign,
    )
    .unwrap();
    summary.require_compiled().unwrap();
    eprintln!(
        "DIFF_RESULT|shadow-ram|{}|{}|{}|{}|compiled_retired={:?}|controls={:?}",
        summary.instructions,
        summary.checkpoints,
        summary.compiled_blocks,
        summary.outcome,
        summary.compiled_retired,
        summary.control_compiled_retired
    );
    assert_eq!(summary.outcome, "Halted");
}
