// SPDX-License-Identifier: AGPL-3.0-or-later
//! Real-file checks of replayed sectors read back through the mount's own
//! journal descriptor; persistent-media.md § Memory and hashing.

use super::JournalFrames;
use crate::{
    Frame, JournalMedia, Record, SectorSource, SinkStatus, VerifiedBase, FRAME_LEN, HEADER_LEN,
};
use journal::FrameSource;
use journal::SECTOR_LEN;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SECTORS: u64 = 8;

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "journal-frames-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A base whose sector N holds byte N, and a journal of one finished session
/// that wrote LBAs 1, 2 and 3 in that order, so LBA n's frame is the n-th.
fn journal(dir: &TempDir) -> (PathBuf, VerifiedBase) {
    let base_path = dir.0.join("disk.img");
    let bytes: Vec<u8> = (0..SECTORS).flat_map(|n| [n as u8; SECTOR_LEN]).collect();
    std::fs::write(&base_path, bytes).unwrap();
    let base = VerifiedBase::open(&base_path).unwrap();
    let path = dir.0.join("disk.upfj");
    let mut media = mount(&path, &base);
    media.write_batch(&[
        (1, [0x11; SECTOR_LEN]),
        (2, [0x22; SECTOR_LEN]),
        (3, [0x33; SECTOR_LEN]),
    ]);
    media.finish().unwrap();
    (path, base)
}

fn mount(path: &Path, base: &VerifiedBase) -> JournalMedia {
    JournalMedia::open_verified(path, base, base.byte_len(), SinkStatus::default()).unwrap()
}

fn frame_offset(lba: u64) -> u64 {
    HEADER_LEN as u64 + (lba - 1) * FRAME_LEN as u64
}

fn damage(path: &Path, offset: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.write_all_at(&[0xEE], offset + 100).unwrap();
}

#[test]
fn a_mounted_journal_reads_replayed_sectors_as_a_copied_replay_does() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let media = mount(&path, &base);
    let copied = crate::scan_overlay_reader(
        &mut std::fs::File::open(&path).unwrap(),
        base.core(),
        base.byte_len(),
    )
    .unwrap()
    .overlay
    .unwrap();
    for lba in 0..SECTORS {
        assert_eq!(media.read_sector(lba), copied.read_sector(lba).unwrap());
    }
    assert_eq!(media.read_sector(2), [0x22; SECTOR_LEN]);
    assert!(media.status().failure().is_none());
}

#[test]
fn a_damaged_frame_latches_a_journal_read_failure_and_reads_zeros() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let media = mount(&path, &base);
    damage(&path, frame_offset(2));
    assert_eq!(media.read_sector(2), [0; SECTOR_LEN]);
    let failure = media.status().failure().unwrap();
    assert_eq!(failure.operation, "journal read");
    assert!(failure.message.contains("checksum"), "{}", failure.message);
}

#[test]
fn a_cut_journal_file_latches_a_journal_read_failure() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let media = mount(&path, &base);
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(frame_offset(2)).unwrap();
    assert_eq!(media.read_sector(1), [0x11; SECTOR_LEN]);
    assert_eq!(media.read_sector(3), [0; SECTOR_LEN]);
    let failure = media.status().failure().unwrap();
    assert_eq!(failure.operation, "journal read");
}

#[test]
fn replayed_sectors_survive_a_retention_commit_of_their_journal() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let before = std::fs::metadata(&path).unwrap().ino();
    let mut media = mount(&path, &base).with_retention(1);
    media.write_batch(&[(4, [0x44; SECTOR_LEN])]);
    // Two closed generations with one kept: retention renames a new file in.
    media.checkpoint().unwrap();
    assert_ne!(std::fs::metadata(&path).unwrap().ino(), before);
    // The old file is now unlinked; damaging the new one must not matter.
    damage(&path, frame_offset(2));
    for (lba, value) in [(1, 0x11), (2, 0x22), (3, 0x33), (4, 0x44)] {
        assert_eq!(media.read_sector(lba), [value; SECTOR_LEN]);
    }
    assert!(media.status().failure().is_none());
}

#[test]
fn a_session_write_wins_over_its_replayed_frame() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let mut media = mount(&path, &base);
    media.write_batch(&[(2, [0x99; SECTOR_LEN])]);
    damage(&path, frame_offset(2));
    assert_eq!(media.read_sector(2), [0x99; SECTOR_LEN]);
    assert!(media.status().failure().is_none());
}

#[test]
fn after_the_session_ends_a_changed_journal_file_is_refused() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let overlay = mount(&path, &base).finish_overlay().unwrap();
    assert_eq!(overlay.read_sector(1).unwrap(), [0x11; SECTOR_LEN]);
    // Another holder may now rewrite the same file in place.
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[0; FRAME_LEN])
        .unwrap();
    assert!(overlay.read_sector(1).is_err());
    assert_eq!(overlay.read_sector(5).unwrap(), [5; SECTOR_LEN]);
}

#[test]
fn a_rewrite_between_the_seal_check_and_the_read_is_refused() {
    let dir = TempDir::new();
    let (path, _base) = journal(&dir);
    let frames = JournalFrames::open(&path).unwrap();
    frames.seal();
    // Another holder rewrites LBA 2's frame in place with a well-formed frame
    // of the same LBA, sequence and generation but other bytes, after the
    // first seal check and before the read.
    let offset = frame_offset(2);
    let target = path.clone();
    *frames.before_read.borrow_mut() = Some(Box::new(move || {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        let mut raw = [0; FRAME_LEN];
        file.read_exact_at(&mut raw, offset).unwrap();
        let mut frame = Frame::decode(&raw).unwrap();
        if let Record::Sector { bytes, .. } = &mut frame.record {
            bytes.fill(0x77);
        }
        file.write_all_at(&frame.encode().unwrap(), offset).unwrap();
    }));
    let mut raw = [0; FRAME_LEN];
    let error = frames.read_frame(offset, &mut raw).unwrap_err();
    assert!(error.to_string().contains("changed"), "{error}");
    // Every frame check would have accepted the new frame.
    let mut now = [0; FRAME_LEN];
    std::fs::File::open(&path)
        .unwrap()
        .read_exact_at(&mut now, offset)
        .unwrap();
    let frame = Frame::decode(&now).unwrap();
    assert_eq!(frame.sequence, 2);
    assert!(matches!(
        frame.record,
        Record::Sector { lba: 2, ref bytes } if **bytes == [0x77; SECTOR_LEN]
    ));
}

#[test]
fn a_failed_journal_read_stops_all_later_journal_output() {
    let dir = TempDir::new();
    let (path, base) = journal(&dir);
    let mut media = mount(&path, &base);
    damage(&path, frame_offset(2));
    let damaged = std::fs::read(&path).unwrap();
    // The guest gets zeros and writes them back, as a copy program would.
    let zeros = media.read_sector(2);
    assert_eq!(zeros, [0; SECTOR_LEN]);
    media.write_batch(&[(2, zeros)]);
    assert_eq!(media.status().failure().unwrap().operation, "journal read");
    assert!(media.checkpoint().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
    assert!(media.finish().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
}
