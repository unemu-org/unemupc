// SPDX-License-Identifier: AGPL-3.0-or-later
//! Allocation-bounded large-image lifecycle; persistent-media.md § Memory and hashing.

use journal_files::{JournalMedia, SectorSource, SinkStatus, VerifiedBase};
use sha2::{Digest, Sha256};
use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::io::{Read, Write};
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

fn hash_passes() -> usize {
    #[cfg(feature = "test-support")]
    {
        journal_files::hash_passes()
    }
    #[cfg(not(feature = "test-support"))]
    {
        0
    }
}

fn journal_read_bytes() -> (u64, u64) {
    #[cfg(feature = "test-support")]
    {
        journal_files::journal_read_bytes()
    }
    #[cfg(not(feature = "test-support"))]
    {
        (0, 0)
    }
}

fn prune(sectors: u64) -> usize {
    let _measurement = MEASUREMENT.lock().unwrap();
    use journal_files::{ClosingReason, Frame, Header, Record, SECTOR_LEN};
    let directory =
        Directory(std::env::temp_dir().join(format!("retention-memory-{}", std::process::id())));
    std::fs::create_dir_all(&directory.0).unwrap();
    let base_path = directory.0.join("base.img");
    let size = sectors * SECTOR_LEN as u64;
    File::create(&base_path).unwrap().set_len(size).unwrap();
    let hashes = hash_passes();
    let base = VerifiedBase::open(&base_path).unwrap();
    let journal = directory.0.join("disk.upfj");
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
    emit(
        2,
        Record::Sector {
            lba: 0,
            bytes: Box::new([0x66; SECTOR_LEN]),
        },
    );
    emit(2, Record::CommandEnd { sectors: 1 });
    emit(
        2,
        Record::GenerationEnd {
            reason: ClosingReason::Checkpoint,
        },
    );
    output.flush().unwrap();
    drop(output);
    let input_length = std::fs::metadata(&journal).unwrap().len();
    let mut disk = JournalMedia::open_verified(&journal, &base, size, SinkStatus::default())
        .unwrap()
        .with_retention(2);
    disk.write_batch(&[(sectors - 1, [0x77; SECTOR_LEN])]);
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let finish_hashes = hash_passes();
    let (source_before, replacement_before) = journal_read_bytes();
    let start = std::time::Instant::now();
    let finished = disk.finish_overlay().unwrap();
    let elapsed = start.elapsed();
    let (source_after, replacement_after) = journal_read_bytes();
    let source_read_bytes = source_after - source_before;
    let replacement_read_bytes = replacement_after - replacement_before;
    let absolute_peak = PEAK.load(Ordering::Relaxed);
    let peak = absolute_peak.saturating_sub(baseline);
    assert_eq!(finished.read_sector(0).unwrap(), [0x66; SECTOR_LEN]);
    assert_eq!(
        finished.read_sector(sectors / 2).unwrap(),
        [0x55; SECTOR_LEN]
    );
    assert_eq!(
        finished.read_sector(sectors - 1).unwrap(),
        [0x77; SECTOR_LEN]
    );
    assert_eq!(base.read_sector(0).unwrap(), [0; SECTOR_LEN]);
    assert_eq!(hash_passes() - finish_hashes, 0);
    #[cfg(feature = "test-support")]
    assert_eq!(hash_passes() - hashes, 1);
    let mut input = File::open(&journal).unwrap();
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = input.read(&mut buffer).unwrap();
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let digest = hash.finalize();
    let expected = match sectors {
        32_768 => "6cd917e0c8cce2a34fded3697a9f754a43acda6bcdd296baad7d0525109de8b8",
        1_600_000 => "3aa1d26d93e229636f7faa1430cdfb743488417a8c2b6272a350254dedbbbc3f",
        _ => unreachable!(),
    };
    assert_eq!(format!("{digest:x}"), expected, "canonical retention bytes");
    eprintln!("retention measurement: base={size} journal={input_length} finish={elapsed:?} hash_counters_enabled={} streamed_hash_passes={} finish_hash_passes={} peak live heap={absolute_peak} peak additional live heap={peak} source_read_bytes={source_read_bytes} replacement_read_bytes={replacement_read_bytes} total_journal_read_bytes={} output_sha256={digest:x}", cfg!(feature = "test-support"), hash_passes() - hashes, hash_passes() - finish_hashes, source_read_bytes + replacement_read_bytes);
    peak
}

#[test]
#[cfg(unix)]
fn retention_scans_keep_offsets_instead_of_sector_payloads() {
    assert!(prune(32_768) < 16 * 1024 * 1024);
}

#[test]
#[ignore = "synthetic retention timing; requires UNEMUPC_JOURNAL_MEASURE=1"]
fn journal_retention_measurement() {
    if std::env::var("UNEMUPC_JOURNAL_MEASURE").as_deref() == Ok("1") {
        prune(1_600_000);
    }
}
