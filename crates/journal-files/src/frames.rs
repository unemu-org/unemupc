// SPDX-License-Identifier: AGPL-3.0-or-later
//! Replayed journal sectors read back from the journal file instead of being
//! copied into memory; persistent-media.md § Memory and hashing.
//!
//! A mounted journal used to hold every sector its history replays, so a
//! machine with large journaled disks kept a copy of both journals in RAM.
//! The mount now opens a read-only descriptor of its own on the journal file,
//! under the session's exclusive lock, and the overlay keeps a frame offset
//! per replayed sector. The `journal` crate checks every frame it reads back
//! (checksum, record kind, LBA and the sequence its offset implies).
//!
//! Why the descriptor keeps reading the bytes the scan read:
//! - While the session holds the lock, only the session writes the file. It
//!   appends after the replayed frames, cuts a torn tail beyond them at mount,
//!   and rolls back a failed append to the length before it.
//! - Retention and compaction publish a new file by renaming a temporary over
//!   the journal's name. On Unix the descriptor still reaches the old file,
//!   whose bytes nothing changes. Hosts without that guarantee keep copies.
//! - After the session ends it releases the lock, and offline tools such as
//!   `media rollback` may cut the same file in place. `seal` records the
//!   file's identity, length and change times at that moment. Every later
//!   read compares them before and again after reading, and refuses a file
//!   that differs: a rewrite during the read could otherwise leave a
//!   well-formed frame of the same LBA and sequence at the same offset.

use journal::{FrameSource, FRAME_LEN};
use std::cell::RefCell;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// The journal file's identity, length and change times.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot([u64; 7]);

impl Snapshot {
    fn of(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        // Casts keep the bits; only equality is ever asked of them.
        Self([
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ])
    }
}

enum Seal {
    /// The session still holds the journal's lock.
    Open,
    Sealed(Snapshot),
    /// The file could not be inspected when the session ended.
    Unknown,
}

/// A read-only descriptor of one journal file; see the module comment.
/// It is a plain host file, not opened through the record's injectable
/// filesystem, so it never becomes the record's durability target.
pub(crate) struct JournalFrames {
    file: File,
    seal: RefCell<Seal>,
    /// Runs between the first seal check and the read, so a test can change
    /// the file inside that window.
    #[cfg(test)]
    before_read: RefCell<Option<Box<dyn FnMut()>>>,
}

impl JournalFrames {
    /// Open the journal at `path` for reading. The caller holds the journal's
    /// exclusive lock and has opened its record, so this is the same file.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Ok(Self::new(File::open(path)?))
    }

    fn new(file: File) -> Self {
        Self {
            file,
            seal: RefCell::new(Seal::Open),
            #[cfg(test)]
            before_read: RefCell::new(None),
        }
    }

    /// Refuse a sealed file that changed since its session ended.
    fn check_seal(&self) -> io::Result<()> {
        match &*self.seal.borrow() {
            Seal::Open => Ok(()),
            Seal::Sealed(snapshot) => {
                if Snapshot::of(&self.file.metadata()?) == *snapshot {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        "the journal file changed after its session ended",
                    ))
                }
            }
            Seal::Unknown => Err(io::Error::other(
                "the journal file could not be inspected when its session ended",
            )),
        }
    }
}

impl FrameSource for JournalFrames {
    fn read_frame(&self, offset: u64, frame: &mut [u8; FRAME_LEN]) -> io::Result<()> {
        self.check_seal()?;
        #[cfg(test)]
        if let Some(hook) = self.before_read.borrow_mut().as_mut() {
            hook();
        }
        #[cfg(feature = "test-support")]
        crate::journal_file::MEDIA_READ_WORK.with(|work| {
            let (reads, checks, frames) = work.get();
            work.set((reads, checks, frames + 1));
        });
        self.file.read_exact_at(frame, offset)?;
        // Check again after the read: a holder that rolled the file back and
        // wrote new history while the read ran may have left a well-formed
        // frame of the same LBA and sequence at this offset, which no frame
        // check can tell apart. Its writes changed the length or change times.
        self.check_seal()
    }

    fn seal(&self) {
        let snapshot = self.file.metadata().map(|m| Snapshot::of(&m));
        *self.seal.borrow_mut() = snapshot.map_or(Seal::Unknown, Seal::Sealed);
    }
}

#[cfg(test)]
#[path = "frames_tests.rs"]
mod tests;
