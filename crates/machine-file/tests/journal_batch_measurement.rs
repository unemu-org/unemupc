// SPDX-License-Identifier: AGPL-3.0-or-later
//! Synthetic journal mount and finish timing; persistent-media.md § Retention anchor.

use assembly::*;
use journal_files::{ClosingReason, Frame, Header, Record, VerifiedBase, SECTOR_LEN};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

struct Directory(std::path::PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "synthetic journal timing; requires UNEMUPC_JOURNAL_MEASURE=1"]
fn journal_mount_and_finish_measurement() {
    // Golden runners include ignored tests; fixture creation needs a separate opt-in.
    if std::env::var("UNEMUPC_JOURNAL_MEASURE").as_deref() != Ok("1") {
        return;
    }
    let sectors: u64 =
        std::env::var("UNEMUPC_JOURNAL_MEASURE_SECTORS").map_or(8193, |n| n.parse().unwrap());
    let dir = Directory(
        std::env::temp_dir().join(format!("journal-batch-measure-{}", std::process::id())),
    );
    std::fs::create_dir(&dir.0).unwrap();
    let base_path = dir.0.join("base.img");
    let path = dir.0.join("disk.upfj");
    let cylinders = if sectors >= 1_000_000 { 15500 } else { 16 };
    let size = u64::from(cylinders) * 16 * 63 * 512;
    File::create(&base_path).unwrap().set_len(size).unwrap();
    let start = Instant::now();
    let base = VerifiedBase::open(&base_path).unwrap();
    let hash = start.elapsed();
    let mut output = BufWriter::with_capacity(1024 * 1024, File::create(&path).unwrap());
    output
        .write_all(
            &Header {
                anchor_generation: 1,
                ..base.identity().clone()
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
    let mut sequence = 0;
    let mut emit = |generation, record| {
        sequence += 1;
        output
            .write_all(
                &Frame {
                    sequence,
                    generation,
                    record,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
    };
    for lba in 0..sectors {
        emit(
            1,
            Record::Sector {
                lba,
                bytes: Box::new([0x55; SECTOR_LEN]),
            },
        );
    }
    emit(1, Record::CommandEnd { sectors });
    emit(
        1,
        Record::GenerationEnd {
            reason: ClosingReason::RetentionAnchor,
        },
    );
    let restored = sectors / 20;
    for lba in 0..restored {
        emit(
            2,
            Record::Sector {
                lba,
                bytes: Box::new([0; SECTOR_LEN]),
            },
        );
    }
    emit(2, Record::CommandEnd { sectors: restored });
    emit(
        2,
        Record::GenerationEnd {
            reason: ClosingReason::Checkpoint,
        },
    );
    output.flush().unwrap();
    drop(output);
    let start = Instant::now();
    let mounted = journal_files::JournalMedia::open_verified(
        &path,
        &base,
        size,
        journal_files::SinkStatus::default(),
    )
    .unwrap();
    let verified_mount = start.elapsed();
    drop(mounted);
    drop(base);
    let input = std::fs::metadata(&path).unwrap().len();
    let mut config = at_boot(vec![0xfa, 0xf4]);
    let cfg = IdeCfg {
        model: AtaControllerModel::Ata,
        base: 0x1f0,
        control: 0x3f6,
    };
    config.devices.push(
        DeviceConfig::new(DeviceId::Ide, DeviceKind::Ide(cfg), cfg.port_windows())
            .with_irq(cfg.irq()),
    );
    config.drives.push(DriveConfig {
        media: None,
        controller: DeviceId::Ide,
        unit: 0,
        kind: DriveKind::HardDisk {
            geometry: HardDiskGeometry {
                cylinders,
                heads: 16,
                sectors_per_track: 63,
                bytes_per_sector: 512,
            },
        },
        image: ImageSource::File(base_path),
        expected_sha256: None,
        write: WriteMode::Journal {
            path: path.clone(),
            keep_generations: 2,
        },
    });
    let start = Instant::now();
    let mut machine = machine_file::assemble(&config).unwrap();
    let mount = start.elapsed();
    let written = std::env::var("UNEMUPC_JOURNAL_MEASURE_WRITES").as_deref() == Ok("1");
    if written {
        let bus = machine.machine.bus_mut();
        for (port, byte) in [
            (0x1f6, 0xe0),
            (0x1f2, 1),
            (0x1f3, 0),
            (0x1f4, 0),
            (0x1f5, 0),
            (0x1f7, 0x30),
        ] {
            bus.port_write(port, 1, byte).unwrap();
        }
        for _ in 0..256 {
            bus.port_write(0x1f0, 2, 0x7373).unwrap();
        }
    }
    let start = Instant::now();
    machine.finish_persistence().unwrap();
    let finish = start.elapsed();
    for handle in &machine.persistence {
        assert!(handle.status().is_none());
        assert!(handle.maintenance_failure().is_none());
    }
    let output = std::fs::metadata(&path).unwrap().len();
    if written {
        assert_eq!(
            output,
            journal_files::HEADER_LEN as u64
                + (sectors - restored + 5) * journal_files::FRAME_LEN as u64
        );
    } else {
        assert_eq!(output, input);
    }
    eprintln!("journal_measure sectors={sectors} written={written} restored={restored} base_bytes={size} input_bytes={input} output_bytes={output} standalone_full_hash_ms={:.3} verified_journal_mount_ms={:.3} assemble_including_hash_ms={:.3} finish_persistence_ms={:.3}", hash.as_secs_f64()*1000.0, verified_mount.as_secs_f64()*1000.0, mount.as_secs_f64()*1000.0, finish.as_secs_f64()*1000.0);
    drop(machine);
}
