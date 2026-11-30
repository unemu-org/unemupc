// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--jitdump` is host-only: a JIT run of the SeaBIOS 486 POST gives the
//! same guest results with the writer on and off, and the file names the
//! compiled units without their code. See backlog/docs/commands.md
//! § Naming compiled guest code (jitdump).
//!
//! This binary holds a single test: enabling the writer is process-wide and
//! lasts until the process ends, so the run without it must come first.

use cpu::{Cpu, CpuReg};
use std::path::Path;

#[path = "../../pc-harness/tests/support/fixtures.rs"]
mod fixtures;

/// Per checkpoint the outcome, the retired count and a few registers, then
/// the serial and debug-console bytes and the text screen.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    checkpoints: Vec<(machine::RunOutcome, u64, u64, u64, u64)>,
    serial: Vec<u8>,
    debug: Vec<u8>,
    screen: Vec<String>,
}

fn jit_post(machine: &Path, jitdump: Option<&Path>) -> Observed {
    let mut errors = Vec::new();
    let mut loaded =
        unemupc::run::load_machine(machine, Default::default(), &[], &mut errors).unwrap();
    unemupc::run::select_cpu_engine(&mut loaded, Some(assembly::CpuEngine::Jit)).unwrap();
    unemupc::run::enable_jitdump(&loaded, jitdump, &mut errors).unwrap();
    let policy = assembly::ObservationPolicy {
        routes: vec![
            assembly::ObservationRequest {
                device: assembly::DeviceId::Vga,
                output: assembly::OutputKind::TextScanout,
                byte_limit: 0,
            },
            assembly::ObservationRequest {
                device: assembly::DeviceId::Uart,
                output: assembly::OutputKind::Bytes(device::ByteStreamKind::SerialTx),
                byte_limit: 65536,
            },
            assembly::ObservationRequest {
                device: assembly::DeviceId::DebugConsole,
                output: assembly::OutputKind::Bytes(device::ByteStreamKind::DebugConsole),
                byte_limit: 65536,
            },
        ],
        ..Default::default()
    };
    let mut assembled = loaded.assemble(&policy).unwrap();
    assert_eq!(
        assembled.machine.cpu().engine(),
        assembly::CpuEngine::Jit,
        "{}",
        String::from_utf8_lossy(&errors)
    );
    // SeaBIOS reaches "No bootable device." and halts within 24M steps; its
    // 32-bit set-up runs long enough for hot blocks to compile.
    let mut checkpoints = Vec::new();
    for slice in 1..=12 {
        let outcome = assembled
            .machine
            .run_bounded(Some(slice * 2_000_000))
            .unwrap();
        let cpu = assembled.machine.cpu();
        checkpoints.push((
            outcome,
            cpu.retired(),
            cpu.reg(CpuReg::Rip),
            cpu.reg(CpuReg::Rsp),
            cpu.reg(CpuReg::Rax),
        ));
        if outcome == machine::RunOutcome::Halted {
            break;
        }
    }
    let serial = assembled
        .observation
        .drain_bytes(assembly::DeviceId::Uart, device::ByteStreamKind::SerialTx)
        .unwrap();
    let debug = assembled
        .observation
        .drain_bytes(
            assembly::DeviceId::DebugConsole,
            device::ByteStreamKind::DebugConsole,
        )
        .unwrap();
    let video::Frame::Text(grid) = assembled
        .capture_text(assembly::DeviceId::Vga)
        .unwrap()
        .frame
    else {
        panic!("POST must leave a text screen");
    };
    Observed {
        checkpoints,
        serial,
        debug,
        screen: grid.rows_as_strings(),
    }
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// The names of the file's code-load records, after checking the header,
/// that the records tile the file, that their times never go back, and
/// that every record's code bytes are zeros.
fn loads(file: &[u8]) -> Vec<String> {
    assert_eq!(u32_at(file, 0), 0x4a69_5444, "jitdump magic");
    assert_eq!(u32_at(file, 4), 1, "version");
    assert_eq!(u32_at(file, 8), 40, "header size");
    assert_eq!(u32_at(file, 20), std::process::id());
    let mut time = u64_at(file, 24);
    let mut names = Vec::new();
    let mut at = 40;
    while at < file.len() {
        let (id, size, stamp) = (
            u32_at(file, at),
            u32_at(file, at + 4) as usize,
            u64_at(file, at + 8),
        );
        assert!(stamp >= time, "record at {at} goes back in time");
        time = stamp;
        assert!(size >= 57, "code-load record at {at} is too short");
        let record = &file[at..at + size];
        assert_eq!(id, 0, "only code-load records are written");
        assert_eq!(u64_at(record, 24), u64_at(record, 32), "vma is code_addr");
        let code_size = u64_at(record, 40) as usize;
        let name_end = 56 + record[56..].iter().position(|&b| b == 0).unwrap();
        names.push(String::from_utf8(record[56..name_end].to_vec()).unwrap());
        let code = &record[name_end + 1..];
        assert_eq!(code.len(), code_size);
        assert!(code.iter().all(|&b| b == 0), "code bytes must be zeros");
        at += size;
    }
    assert_eq!(at, file.len());
    names
}

#[test]
fn jitdump_leaves_guest_results_unchanged_and_names_compiled_units() {
    let (Some(_), Some(_)) = (
        fixtures::fixture("seabios/bios-1.17.0-isa.bin"),
        fixtures::fixture("seabios/build/vgabios-1.17.0-stdvga.bin"),
    ) else {
        return;
    };
    let machine =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../machines/generic-486-seabios.toml");
    let temp = machine_file::test_support::TempDir::new("jitdump-equal");
    let without = jit_post(&machine, None);
    let with = jit_post(&machine, Some(temp.path()));
    assert!(
        without
            .screen
            .iter()
            .any(|line| line.starts_with("No bootable device.")),
        "{:?}",
        without.screen
    );
    assert_eq!(with, without);
    let file = std::fs::read(temp.path().join(format!("jit-{}.dump", std::process::id()))).unwrap();
    let names = loads(&file);
    eprintln!(
        "{} compiled units named, first {:?}",
        names.len(),
        names.first()
    );
    assert!(!names.is_empty(), "the writer recorded no compiled unit");
    for name in &names {
        let fields = name.split_whitespace().collect::<Vec<_>>();
        assert!(
            matches!(fields[0], "real" | "bigreal" | "v86" | "pm16" | "pm32"),
            "missing machine mode in {name:?}"
        );
        assert!(matches!(fields[1], "r0" | "r1" | "r2" | "r3"), "{name:?}");
        let address = match fields.as_slice() {
            [_, _, address] => address,
            [_, _, "pg", address] => address,
            _ => panic!("unexpected context in {name:?}"),
        };
        assert_eq!(address.len(), 10, "{name:?}");
        assert!(address.starts_with("0x"), "{name:?}");
        u32::from_str_radix(&address[2..], 16).expect("linear address");
    }
    assert!(names.iter().any(|name| name.starts_with("pm32 r0 ")));
    let mut errors = Vec::new();
    unemupc::jitdump::report_lost(&mut errors).unwrap();
    assert!(errors.is_empty(), "{}", String::from_utf8_lossy(&errors));
}
