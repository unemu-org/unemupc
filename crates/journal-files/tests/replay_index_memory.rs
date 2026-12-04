// SPDX-License-Identifier: AGPL-3.0-or-later
//! Replay index heap and checked-read measurements; persistent-media.md § Memory and hashing.
#![cfg(unix)]

use journal_files::{
    ClosingReason, Frame, Header, JournalMedia, Record, SinkStatus, VerifiedBase, SECTOR_LEN,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

static MEASUREMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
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

fn measure(sectors: u64) -> usize {
    let _measurement = MEASUREMENT.lock().unwrap();
    let directory = Directory(
        std::env::temp_dir().join(format!("replay-index-{}-{sectors}", std::process::id())),
    );
    std::fs::create_dir(&directory.0).unwrap();
    let size = sectors * SECTOR_LEN as u64;
    let base_path = directory.0.join("base.img");
    File::create(&base_path).unwrap().set_len(size).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    let path = directory.0.join("disk.upfj");
    let mut output = std::io::BufWriter::with_capacity(1024 * 1024, File::create(&path).unwrap());
    output
        .write_all(
            &Header {
                anchor_generation: 0,
                ..base.identity().clone()
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
    let mut sequence = 0;
    let mut emit = |record| {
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
    };
    for first in (0..sectors).step_by(256) {
        let count = (sectors - first).min(256);
        for lba in first..first + count {
            emit(Record::Sector {
                lba,
                bytes: Box::new([lba as u8; SECTOR_LEN]),
            });
        }
        emit(Record::CommandEnd { sectors: count });
    }
    emit(Record::GenerationEnd {
        reason: ClosingReason::SessionEnd,
    });
    output.flush().unwrap();
    drop(output);
    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let disk = JournalMedia::open_verified(&path, &base, size, SinkStatus::default()).unwrap();
    let heap = LIVE.load(Ordering::Relaxed).saturating_sub(baseline);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    assert_eq!(disk.written_sectors(), sectors as usize);
    let reads = 65_536u64;
    let start = std::time::Instant::now();
    for index in 0..reads {
        let lba = (index * 104_729) % sectors;
        assert_eq!(
            std::hint::black_box(disk.read_sector(lba)),
            [lba as u8; SECTOR_LEN]
        );
    }
    let ns = start.elapsed().as_nanos() as f64 / reads as f64;
    eprintln!("replay index: entries={sectors} mounted_heap={heap} bytes_per_entry={:.3} mount_peak_heap={peak} checked_sector_read_ns={ns:.1} reads={reads}", heap as f64 / sectors as f64);
    heap
}

#[test]
fn replay_index_uses_sixteen_bytes_per_entry() {
    let count = 32_768;
    assert!(measure(count) <= count as usize * 16 + 64 * 1024);
}

#[test]
#[ignore = "synthetic replay index measurement; requires UNEMUPC_JOURNAL_MEASURE=1"]
fn journal_replay_index_measurement() {
    if std::env::var("UNEMUPC_JOURNAL_MEASURE").as_deref() == Ok("1") {
        let count = 1_550_000;
        assert!(measure(count) <= count as usize * 16 + 64 * 1024);
    }
}
