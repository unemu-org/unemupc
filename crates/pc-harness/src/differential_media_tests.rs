// SPDX-License-Identifier: AGPL-3.0-or-later
//! Synthetic media observation checks; persistent-media.md § Memory and hashing.

use super::*;
use assembly::Mount;
use device::{Device, SectorWrite};
use journal_files::{ClosingReason, Frame, Record};
use std::io::{BufWriter, Seek, SeekFrom, Write};

fn replacement(lba: u64) -> [u8; 512] {
    let mut bytes = [0x5a; 512];
    bytes[..8].copy_from_slice(&lba.to_le_bytes());
    bytes
}

fn journaled(capacity: u32) -> (Prepared, machine_file::test_support::TempDir, usize) {
    let temp = machine_file::test_support::TempDir::new("differential-media");
    let path = temp.path().join("base.img");
    let mut file = std::fs::File::create(&path).unwrap();
    file.set_len(u64::from(capacity) * 512).unwrap();
    file.write_all(&[0x11; 512]).unwrap();
    file.seek(SeekFrom::Start(u64::from(capacity - 1) * 512))
        .unwrap();
    file.write_all(&[0x22; 512]).unwrap();
    drop(file);
    let mount = machine_file::FileMount::new();
    let base = mount.disk_base(&path, &|_| Ok(())).unwrap();
    let journal = temp.path().join("disk.upfj");
    let mut output = BufWriter::new(std::fs::File::create(&journal).unwrap());
    output
        .write_all(&base.verified().identity().encode().unwrap())
        .unwrap();
    let mut sequence = 0;
    for lba in (0..u64::from(capacity)).step_by(5) {
        sequence += 1;
        output
            .write_all(
                &Frame {
                    sequence,
                    generation: 1,
                    record: Record::Sector {
                        lba,
                        bytes: Box::new(replacement(lba)),
                    },
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
    }
    let count = sequence;
    for record in [
        Record::CommandEnd { sectors: count },
        Record::GenerationEnd {
            reason: ClosingReason::SessionEnd,
        },
    ] {
        sequence += 1;
        output
            .write_all(
                &Frame {
                    sequence,
                    generation: 1,
                    record,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
    }
    output.flush().unwrap();
    drop(output);
    let (handle, mut media) = assembly::PersistenceHandle::mount_journal(
        0,
        &mount,
        &journal,
        &base,
        u64::from(capacity) * 512,
        2,
    )
    .unwrap();
    media.write_batch(&[
        SectorWrite {
            lba: 10,
            bytes: [0x33; 512],
        },
        SectorWrite {
            lba: 17,
            bytes: [0x44; 512],
        },
    ]);
    let drive =
        devices::AtaDrive::with_media(devices::AtaGeometry::new(1, 1, 1).unwrap(), capacity, media)
            .unwrap();
    let mut controller = devices::Ata::with_drives([Some(drive), None]).unwrap();
    let pending = capacity - 2;
    for (offset, value) in [
        (6, 0xe0 | ((pending >> 24) & 15)),
        (2, 2),
        (3, pending & 255),
        (4, (pending >> 8) & 255),
        (5, (pending >> 16) & 255),
        (7, 0x30),
    ] {
        controller.port_write(0x1f0 + offset, 1, value).unwrap();
    }
    for _ in 0..256 {
        controller.port_write(0x1f0, 2, 0x5555).unwrap();
    }
    controller.port_write(0x1f0, 2, 0x1234).unwrap();
    let config = assembly::bios(vec![0xf4; 32768], None);
    let mut prepared = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
    let index = prepared.assembled.device_index[&DeviceId::Uart];
    *prepared
        .assembled
        .machine
        .bus_mut()
        .device_mut(index)
        .unwrap() = Box::new(controller);
    prepared.assembled.persistence.push(handle);
    (prepared, temp, index)
}

fn expected(lba: u32, capacity: u32) -> [u8; 512] {
    match lba {
        10 => [0x33; 512],
        17 => [0x44; 512],
        n if n == capacity - 2 => [0x55; 512],
        n if n.is_multiple_of(5) => replacement(u64::from(n)),
        n if n == capacity - 1 => [0x22; 512],
        _ => [0; 512],
    }
}

#[test]
fn journaled_fingerprints_keep_every_sector_digest_and_bound_base_reads() {
    let capacity = 4099;
    let (prepared, _temp, index) = journaled(capacity);
    let before = journal_files::media_read_work();
    let actual = media_state(&prepared.assembled, &mut BTreeMap::new());
    let after = journal_files::media_read_work();
    let expected: Vec<[u8; 32]> = (0..capacity)
        .map(|lba| Sha256::digest(expected(lba, capacity)).into())
        .collect();
    assert_eq!(actual[&(index, 0, 0)], expected);
    assert!(
        after.0 - before.0 <= 4,
        "base read calls: {}",
        after.0 - before.0
    );
}

#[test]
#[ignore = "synthetic 500 MiB media checkpoint measurement"]
fn measure_journaled_media_checkpoint() {
    let capacity = 1_024_000;
    let (prepared, _temp, index) = journaled(capacity);
    for trial in 0..3 {
        let before = journal_files::media_read_work();
        let start = std::time::Instant::now();
        let actual = media_state(&prepared.assembled, &mut BTreeMap::new());
        let elapsed = start.elapsed();
        let after = journal_files::media_read_work();
        let digests = &actual[&(index, 0, 0)];
        for (lba, digest) in digests.iter().enumerate() {
            assert_eq!(
                *digest,
                <[u8; 32]>::from(Sha256::digest(expected(lba as u32, capacity)))
            );
        }
        eprintln!("MEDIA_CHECKPOINT|trial={trial}|bytes={}|replayed_sectors={}|seconds={:.6}|base_reads={}|base_metadata={}|frame_reads={}|digest={:x}", u64::from(capacity) * 512, capacity / 5, elapsed.as_secs_f64(), after.0 - before.0, after.1 - before.1, after.2 - before.2, Sha256::digest(digests.as_flattened()));
    }
}
