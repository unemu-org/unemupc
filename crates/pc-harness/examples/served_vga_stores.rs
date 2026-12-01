// SPDX-License-Identifier: AGPL-3.0-or-later
//! Deterministic, project-owned VGA store probe; no firmware or guest media.
//! IBM VGA Technical Reference, mode 13h, Sequencer Memory Mode / Map Mask,
//! Graphics Controller Mode / Miscellaneous and CRTC Underline / Mode Control
//! describe the switch from chained mode 13h to unchained 256-colour memory.
//! Intel 80386 Programmer's Reference Manual §10.3 defines protected-mode entry.
//! See `backlog/docs/design/scheduler.md` §Served VGA stores.

use assembly::{
    AssemblyOptions, BoardModel, CpuEngine, DeviceConfig, DeviceId, DeviceKind, JitBackendFactory,
    MmioWindow, ObservationPolicy, VgaCfg,
};
use cpu::Cpu;
use machine::RunOutcome;
use std::rc::Rc;
use std::time::Instant;
#[path = "../tests/support/speed.rs"]
mod speed;

pub const STORES: u64 = 1024 * 16_384 * 2;

/// A flat protected-mode ROM, assembled here from documented x86 encodings.
/// Each iteration writes a byte and a word, then advances four bytes. Every
/// 64 KiB sweep selects another plane mask, exercising all four VGA maps.
pub fn program(sweeps: u32) -> Vec<u8> {
    let mut rom = vec![0; 0x8000];
    let entry = [
        0xFA, // CLI
        0x2E, 0x0F, 0x01, 0x16, 0x98, 0x00, // LGDT [CS:0098]
        0x0F, 0x01, 0xE0, // SMSW AX
        0x83, 0xC8, 0x01, // OR AX,1
        0x0F, 0x01, 0xF0, // LMSW AX
        0x66, 0xEA, 0x00, 0x81, 0x0F, 0x00, 0x08, 0x00, // JMP 8:000F8100
    ];
    rom[..entry.len()].copy_from_slice(&entry);
    rom[0x88..0x90].copy_from_slice(&0x00CF_9A00_0000_FFFFu64.to_le_bytes());
    rom[0x90..0x98].copy_from_slice(&0x00CF_9200_0000_FFFFu64.to_le_bytes());
    rom[0x98..0x9E].copy_from_slice(&[23, 0, 0x80, 0x80, 0x0F, 0]);
    let mut code = vec![
        0x66, 0xB8, 0x10, 0, // MOV AX,10h
        0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0, // MOV DS/ES/SS,AX
        0xBC, 0, 0, 9, 0, // MOV ESP,90000h
    ];
    // Mode 13h without a BIOS: sequencer, graphics controller and CRTC.
    code.extend_from_slice(&[0x66, 0xBA, 0xC2, 3, 0xB0, 0x63, 0xEE]);
    for (port, regs) in [
        (0x3C4u16, &[(0, 3), (1, 1), (2, 15), (3, 0), (4, 14)][..]),
        (
            0x3CE,
            &[
                (0, 0),
                (1, 0),
                (3, 0),
                (4, 0),
                (5, 0x40),
                (6, 5),
                (7, 15),
                (8, 255),
            ][..],
        ),
        (
            0x3D4,
            &[
                (0, 0x5F),
                (1, 0x4F),
                (2, 0x50),
                (3, 0x82),
                (4, 0x54),
                (5, 0x80),
                (6, 0xBF),
                (7, 0x1F),
                (9, 0x41),
                (0x10, 0x9C),
                (0x11, 0x0E),
                (0x12, 0x8F),
                (0x13, 0x28),
                (0x14, 0x40),
                (0x15, 0x96),
                (0x16, 0xB9),
                (0x17, 0xA3),
            ][..],
        ),
    ] {
        code.extend_from_slice(&[0x66, 0xBA]); // MOV DX,port
        code.extend_from_slice(&port.to_le_bytes());
        for &(index, value) in regs {
            code.extend_from_slice(&[0x66, 0xB8, index, value, 0x66, 0xEF]); // MOV AX; OUT DX,AX
        }
    }
    // Attribute mode 13h: graphics, 256-colour serializer, all maps enabled.
    code.extend_from_slice(&[0x66, 0xBA, 0xDA, 3, 0xEC, 0x66, 0xBA, 0xC0, 3]);
    for (index, value) in
        (0u8..16)
            .map(|i| (i, i))
            .chain([(0x10, 0x41), (0x11, 0), (0x12, 15), (0x13, 0), (0x14, 0)])
    {
        code.extend_from_slice(&[0xB0, index, 0xEE, 0xB0, value, 0xEE]);
    }
    code.extend_from_slice(&[0xB0, 0x20, 0xEE]);
    // Unchain memory and use byte addressing: Sequencer 04h and CRTC 14h/17h.
    for (port, word) in [(0x3C4u16, 0x0604u16), (0x3D4, 0x0014), (0x3D4, 0xE317)] {
        code.extend_from_slice(&[0x66, 0xBA]);
        code.extend_from_slice(&port.to_le_bytes());
        code.extend_from_slice(&[0x66, 0xB8]);
        code.extend_from_slice(&word.to_le_bytes());
        code.extend_from_slice(&[0x66, 0xEF]);
    }
    code.extend_from_slice(&[0xBB]); // MOV EBX,sweeps
    code.extend_from_slice(&sweeps.to_le_bytes());
    code.extend_from_slice(&[0x66, 0xBE, 0x02, 0x01]); // MOV SI,0102h (map mask 1)
    let outer = code.len();
    code.extend_from_slice(&[
        0x66, 0xBA, 0xC4, 3, 0x66, 0x89, 0xF0, 0x66, 0xEF, // OUT sequencer map mask
        0xB8, 0x5A, 0xA5, 0, 0, // MOV EAX,A55Ah
        0xBF, 0, 0, 0x0A, 0, // MOV EDI,A0000h
        0xB9, 0, 0x40, 0, 0, // MOV ECX,16384
    ]);
    let inner = code.len();
    code.extend_from_slice(&[
        0x88, 0x07, // MOV [EDI],AL
        0x66, 0x89, 0x47, 2, // MOV [EDI+2],AX
        0x83, 0xC7, 4,    // ADD EDI,4
        0x49, // DEC ECX
        0x75, 0xF4, // JNZ inner (-12)
    ]);
    assert_eq!(code.len() - inner, 12);
    code.extend_from_slice(&[
        0x66, 0xC1, 0xC6, 1, // ROL SI,1
        0x66, 0x81, 0xE6, 0, 0x0F, // AND SI,0F00h
        0x66, 0x83, 0xFE, 0, // CMP SI,0
        0x75, 4, // JNZ mask_ready
        0x66, 0xBE, 0, 1, // MOV SI,0100h
        0x66, 0x83, 0xCE, 2,    // OR SI,2
        0x4B, // DEC EBX
        0x0F, 0x85, // JNZ outer
    ]);
    let relative = outer as i32 - (code.len() + 4) as i32;
    code.extend_from_slice(&relative.to_le_bytes());
    code.push(0xF4); // HLT
    rom[0x100..0x100 + code.len()].copy_from_slice(&code);
    rom[0x7FF0..0x7FF5].copy_from_slice(&[0xEA, 0, 0, 0, 0xF8]);
    rom
}

pub fn rig(engine: CpuEngine, sweeps: u32) -> assembly::AssembledMachine {
    let mut config = speed::board(&program(sweeps), BoardModel::Generic486Isa);
    config.cpu.engine = engine;
    config.devices.push(DeviceConfig::new(
        DeviceId::Vga,
        DeviceKind::VgaRegisters(VgaCfg {}),
        VgaCfg::port_windows(),
    ));
    config
        .memory
        .mmio
        .push(MmioWindow::new(0xA0000, 0x20000, DeviceId::Vga));
    assembly::assemble_mounted_with_jit(
        &config,
        &ObservationPolicy::default(),
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
        Rc::new(assembly::InlineMount),
        Some(JitBackendFactory(|| Box::new(pc_harness::jit_backend()))),
    )
    .unwrap()
}

fn main() {
    let engine = match std::env::args().nth(1).as_deref() {
        None | Some("interpreter") => CpuEngine::Interpreter,
        Some("jit") => CpuEngine::Jit,
        _ => panic!("expected interpreter or jit"),
    };
    let mut rig = rig(engine, 1024);
    let start = Instant::now();
    assert_eq!(
        rig.machine.run_bounded(Some(100_000_000)).unwrap(),
        RunOutcome::Halted
    );
    let elapsed = start.elapsed().as_secs_f64();
    let served = rig.machine.served_accesses();
    assert!(served.mmio > STORES * 99 / 100);
    let state = rig
        .machine
        .bus()
        .device(rig.device_index[&DeviceId::Vga])
        .unwrap()
        .save();
    let hash = state.iter().fold(0xCBF29CE484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001B3)
    });
    println!("{engine:?} stores={STORES} retired={} served={} plain={} state_hash={hash:016x} seconds={elapsed:.6}", rig.machine.cpu().retired(), served.mmio, served.plain_mmio);
}
