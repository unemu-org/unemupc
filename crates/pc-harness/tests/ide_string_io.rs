// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bulk ATA port strings preserve guest state and time on both CPU engines.
//! ATA-2 §§8.3–8.4; see scheduler.md §Bulk string port transfers.
#[allow(dead_code)]
#[path = "../examples/ide_string_io.rs"]
mod probe;

use assembly::CpuEngine;
use machine::RunOutcome;

#[test]
fn protected_rep_insw_four_mib_matches_without_chunks_on_both_engines_and_channels() {
    let mut reference = None;
    for base in [0x1F0, 0x170] {
        let mut channel_reference = None;
        for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
            for chunked in [false, true] {
                let mut rig = probe::rig(engine, chunked, base);
                assert_eq!(
                    rig.machine.run_bounded(Some(3_000_000)).unwrap(),
                    RunOutcome::Halted
                );
                probe::verify_data(&rig);
                let drive = rig
                    .machine
                    .bus_mut()
                    .device_mut(rig.device_index[&assembly::DeviceId::Ide])
                    .unwrap()
                    .as_any_mut()
                    .unwrap()
                    .downcast_mut::<devices::Ata>()
                    .unwrap()
                    .drive(0)
                    .unwrap();
                // Equal hashes could hide lost writes in both paths, so check
                // the overlay against values independent of the guest buffer.
                for lba in 0..8192 {
                    for (offset, byte) in drive.read_sector(lba).into_iter().enumerate() {
                        let expected = if lba < 4 {
                            let word = 0xA500 + (lba as u16) * 256 + (offset / 2) as u16;
                            word.to_le_bytes()[offset % 2]
                        } else {
                            (offset as u8).wrapping_add(lba as u8)
                        };
                        assert_eq!(
                            byte, expected,
                            "disk {engine:?} chunked={chunked} base={base:x} lba={lba} offset={offset}"
                        );
                    }
                }
                let result = probe::fingerprint(&mut rig);
                if let Some(expected) = &channel_reference {
                    assert_eq!(
                        &result, expected,
                        "{engine:?} chunked={chunked} base={base:x}"
                    );
                } else {
                    channel_reference = Some(result.clone());
                }
                if base == 0x1F0 {
                    if let Some(expected) = &reference {
                        assert_eq!(&result, expected);
                    } else {
                        reference = Some(result);
                    }
                }
                let served = rig.machine.string_accesses();
                if chunked {
                    assert!(
                        served.elements > 2_000_000,
                        "{engine:?} base={base:x} {served:?}"
                    );
                    assert!(served.calls < 30_000);
                } else {
                    assert_eq!(served.calls, 0);
                }
            }
        }
    }
}

#[test]
fn protected_chunks_preserve_every_cap_at_fractional_and_multi_clock_rates() {
    use std::num::NonZeroU64;
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        for (num, den) in [(1, 1), (3, 2), (2, 5)] {
            let mut off = probe::rig_sectors(engine, false, 0x1F0, 8);
            let mut on = probe::rig_sectors(engine, true, 0x1F0, 8);
            off.machine = off
                .machine
                .with_cpu_rate(NonZeroU64::new(num).unwrap(), NonZeroU64::new(den).unwrap());
            on.machine = on
                .machine
                .with_cpu_rate(NonZeroU64::new(num).unwrap(), NonZeroU64::new(den).unwrap());
            for cap in [
                1, 50, 80, 100, 200, 300, 400, 511, 512, 513, 800, 1000, 1800, 2200, 2900, 4000,
                6000,
            ] {
                assert_eq!(
                    off.machine.run_bounded(Some(cap)).unwrap(),
                    on.machine.run_bounded(Some(cap)).unwrap()
                );
                assert_eq!(
                    probe::fingerprint(&mut off),
                    probe::fingerprint(&mut on),
                    "{engine:?} rate={num}/{den} cap={cap}"
                );
            }
        }
    }
}

#[test]
fn protected_ide_fixture_reassembles_identically() {
    let tmp = machine_file::test_support::TempDir::new("ide-string-fixture");
    let output = tmp.path().join("probe.bin");
    let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/ide-string/rep-insw.asm");
    assert!(std::process::Command::new("nasm")
        .args(["-f", "bin"])
        .arg(input)
        .arg("-o")
        .arg(&output)
        .status()
        .unwrap()
        .success());
    assert_eq!(
        std::fs::read(output).unwrap(),
        include_bytes!("../../../tools/ide-string/rep-insw.bin")
    );
}
