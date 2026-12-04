// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bounded journal-disk checks through the frontend loader; persistent-media.md § Memory and hashing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static MEASUREMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn add(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            add(layout.size());
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) };
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let result = unsafe { System.realloc(pointer, layout, size) };
        if !result.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            add(size);
        }
        result
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Directory(std::path::PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(directory: &Directory, cylinders: u64) -> std::path::PathBuf {
    std::fs::create_dir_all(&directory.0).unwrap();
    std::fs::write(directory.0.join("bios.bin"), [0xF4; 0x8000]).unwrap();
    File::create(directory.0.join("base.img"))
        .unwrap()
        .set_len(cylinders * 16 * 63 * 512)
        .unwrap();
    let path = directory.0.join("machine.toml");
    std::fs::write(&path, format!("schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\nprovides=['fixed-disk']\n[[card]]\nkind='ide'\n[[card.drives]]\nchannel='master'\ngeometry={{cylinders={cylinders},heads=16,sectors=63}}\nimage='base.img'\nwrite='journal'\njournal='disk.upfj'\n")).unwrap();
    path
}

fn load(path: &std::path::Path) -> machine_file::LoadedMachine {
    machine_file::load_for_assembly(
        path,
        assembly::AssemblyOptions {
            allow_unlisted_firmware: true,
        },
    )
    .unwrap()
}

#[test]
fn check_reuses_verified_bases_without_whole_disk_allocations() {
    let _measurement = MEASUREMENT.lock().unwrap();
    use journal_files::{ClosingReason, Frame, Header, Record, SECTOR_LEN};
    let directory =
        Directory(std::env::temp_dir().join(format!("sparse-check-{}", std::process::id())));
    let path = fixture(&directory, 128);
    let journal = directory.0.join("disk.upfj");
    let lock = directory.0.join("disk.upfj.lock");
    let hashes = journal_files::hash_passes();
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let loaded = load(&path);
    let note = loaded.check().unwrap().join("\n");
    assert!(note.contains("note: journal will be created"));
    assert!(!journal.exists());
    assert!(!lock.exists());
    let base = journal_files::VerifiedBase::open(&directory.0.join("base.img")).unwrap();
    let mut bytes = Header {
        anchor_generation: 1,
        ..base.identity().clone()
    }
    .encode()
    .unwrap()
    .to_vec();
    for (index, record) in [
        Record::Sector {
            lba: 0,
            bytes: Box::new([0x55; SECTOR_LEN]),
        },
        Record::CommandEnd { sectors: 1 },
        Record::GenerationEnd {
            reason: ClosingReason::RetentionAnchor,
        },
    ]
    .into_iter()
    .enumerate()
    {
        bytes.extend(
            Frame {
                sequence: index as u64 + 1,
                generation: 1,
                record,
            }
            .encode()
            .unwrap(),
        );
    }
    std::fs::write(&journal, &bytes).unwrap();
    assert!(loaded
        .check()
        .unwrap()
        .join("\n")
        .contains("inspected without a lock"));
    assert!(!lock.exists());
    File::create(&lock).unwrap();
    let notes = loaded.check().unwrap().join("\n");
    assert!(!notes.contains("journal"), "{notes}");
    assert_eq!(std::fs::read(&journal).unwrap(), bytes);
    assert_eq!(
        journal_files::hash_passes() - hashes,
        2,
        "one lowering pass and one fixture-creation pass"
    );
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    assert!(peak < 32 * 1024 * 1024, "whole-disk allocation: {peak}");

    let mut changed = OpenOptions::new()
        .write(true)
        .open(directory.0.join("base.img"))
        .unwrap();
    changed.seek(SeekFrom::Start(0)).unwrap();
    changed.write_all(&[1; 512]).unwrap();
    changed
        .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    assert!(loaded
        .check()
        .unwrap_err()
        .to_string()
        .contains("base file changed after verification"));
}

#[test]
fn check_discards_replayed_payloads_with_and_without_a_lock() {
    let _measurement = MEASUREMENT.lock().unwrap();
    use journal_files::{ClosingReason, Frame, Header, Record, SECTOR_LEN};
    let directory =
        Directory(std::env::temp_dir().join(format!("check-payloads-{}", std::process::id())));
    let path = fixture(&directory, 256);
    let loaded = load(&path);
    let base = journal_files::VerifiedBase::open(&directory.0.join("base.img")).unwrap();
    let sectors = 131_072;
    let mut output = std::io::BufWriter::new(File::create(directory.0.join("disk.upfj")).unwrap());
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
    for lba in 0..sectors {
        output
            .write_all(
                &Frame {
                    sequence: lba + 1,
                    generation: 1,
                    record: Record::Sector {
                        lba,
                        bytes: Box::new([0x55; SECTOR_LEN]),
                    },
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
    }
    for (sequence, record) in [
        (sectors + 1, Record::CommandEnd { sectors }),
        (
            sectors + 2,
            Record::GenerationEnd {
                reason: ClosingReason::RetentionAnchor,
            },
        ),
    ] {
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
    let hashes = journal_files::hash_passes();
    for locked in [false, true] {
        if locked {
            File::create(directory.0.join("disk.upfj.lock")).unwrap();
        }
        let baseline = LIVE.load(Ordering::Relaxed);
        PEAK.store(baseline, Ordering::Relaxed);
        loaded.check().unwrap();
        let peak = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
        eprintln!("check payload regression: locked={locked} peak additional live heap={peak}");
        assert!(peak < 32 * 1024 * 1024, "retained journal payloads: {peak}");
    }
    assert_eq!(journal_files::hash_passes() - hashes, 0);
}

#[test]
#[ignore = "synthetic check timing; requires UNEMUPC_JOURNAL_MEASURE=1"]
fn journal_check_measurement() {
    let _measurement = MEASUREMENT.lock().unwrap();
    use journal_files::{ClosingReason, Frame, Header, Record, SECTOR_LEN};
    use std::time::Instant;
    if std::env::var("UNEMUPC_JOURNAL_MEASURE").as_deref() != Ok("1") {
        return;
    }
    let directory = Directory(
        std::env::temp_dir().join(format!("journal-check-measure-{}", std::process::id())),
    );
    let path = fixture(&directory, 15500);
    let base = journal_files::VerifiedBase::open(&directory.0.join("base.img")).unwrap();
    let journal = directory.0.join("disk.upfj");
    let sectors = 1_600_000u64;
    let mut output =
        std::io::BufWriter::with_capacity(1024 * 1024, File::create(&journal).unwrap());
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
    for lba in 0..sectors {
        output
            .write_all(
                &Frame {
                    sequence: lba + 1,
                    generation: 1,
                    record: Record::Sector {
                        lba,
                        bytes: Box::new([0x55; SECTOR_LEN]),
                    },
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
    }
    for (sequence, record) in [
        (sectors + 1, Record::CommandEnd { sectors }),
        (
            sectors + 2,
            Record::GenerationEnd {
                reason: ClosingReason::RetentionAnchor,
            },
        ),
    ] {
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
    drop(base);
    let base_size = std::fs::metadata(directory.0.join("base.img"))
        .unwrap()
        .len();
    let journal_size = std::fs::metadata(&journal).unwrap().len();
    for locked in [false, true] {
        if locked {
            File::create(directory.0.join("disk.upfj.lock")).unwrap();
        }
        let baseline = LIVE.load(Ordering::Relaxed);
        PEAK.store(baseline, Ordering::Relaxed);
        let hashes = journal_files::hash_passes();
        let start = Instant::now();
        let loaded = load(&path);
        let lowered = start.elapsed();
        let notes = loaded.check().unwrap();
        eprintln!("check measurement: base={base_size} journal={journal_size} locked={locked} load={lowered:?} total={:?} streamed_hash_passes={} peak additional live heap={} notes={notes:?}", start.elapsed(), journal_files::hash_passes() - hashes, PEAK.load(Ordering::Relaxed).saturating_sub(baseline));
    }
}
