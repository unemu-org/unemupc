// SPDX-License-Identifier: AGPL-3.0-or-later
//! Immutable sector sources and a sparse writable top; persistent-media.md
//! § Memory and hashing. This disk-format seam can also back hash-linked layers.

use crate::{Frame, Header, Record, FRAME_LEN, HEADER_LEN, SECTOR_LEN};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

/// One immutable parent in a sector-overlay chain. Host errors remain outside
/// controller state; the assembly adapter latches them at its host boundary.
/// See persistent-media.md § Memory and hashing.
pub trait SectorSource {
    fn byte_len(&self) -> u64;
    fn read_sector(&self, lba: u64) -> io::Result<[u8; SECTOR_LEN]>;
    fn check_unchanged(&self) -> io::Result<()>;
    /// Optional view for a bounded maintenance operation. The caller must check
    /// this original source before acquiring the view and again before publication.
    /// A file source can then avoid metadata syscalls on every sector read.
    /// The view must never outlive that operation or become the mounted base.
    fn read_batch(&self) -> Option<Rc<dyn SectorSource>> {
        None
    }
    /// Read an aligned range for bounded streaming exports. The final short CMOS
    /// block is permitted; layer implementations need only supply sector reads.
    fn read_range(&self, first_lba: u64, bytes: &mut [u8]) -> io::Result<()> {
        for (index, chunk) in bytes.chunks_mut(SECTOR_LEN).enumerate() {
            chunk.copy_from_slice(&self.read_sector(first_lba + index as u64)?[..chunk.len()]);
        }
        self.check_unchanged()
    }
}

/// A verified immutable sector source; persistent-media.md § Memory and hashing.
#[derive(Clone, Debug)]
pub struct VerifiedBase {
    source: Rc<dyn SectorSource>,
    identity: Header,
}

impl std::fmt::Debug for dyn SectorSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectorSource")
            .field("byte_len", &self.byte_len())
            .finish()
    }
}

impl VerifiedBase {
    /// Wrap an immutable source whose complete identity the caller has already
    /// established, such as an all-zero blank disk or a verified layer chain.
    /// Reads go straight to the source; nothing is copied, hashed or materialized.
    pub fn from_verified_source(
        source: Rc<dyn SectorSource>,
        identity: Header,
    ) -> io::Result<Self> {
        if identity.base_length != source.byte_len() {
            return Err(io::Error::other("verified base length mismatch"));
        }
        identity.encode().map_err(io::Error::other)?;
        source.check_unchanged()?;
        Ok(Self { source, identity })
    }

    /// Build a generated zero base without allocating its capacity. The full
    /// hash is required because journals bind bytes, not source descriptors.
    pub fn zero(size: u64) -> Result<Self, crate::Error> {
        let mut identity = Header {
            base_length: size,
            base_digest: [0; 32],
            anchor_generation: 0,
        };
        identity.encode()?;
        let buffer = [0; 65536];
        let mut hash = Sha256::new();
        let mut remaining = size;
        while remaining != 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            hash.update(&buffer[..count]);
            remaining -= count as u64;
        }
        identity.base_digest = hash.finalize().into();
        Ok(Self {
            source: Rc::new(ZeroSource(size)),
            identity,
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, crate::Error> {
        let base = Self::memory(bytes);
        base.identity.encode()?;
        Ok(base)
    }

    pub(crate) fn memory(bytes: &[u8]) -> Self {
        Self {
            identity: Header {
                base_length: bytes.len() as u64,
                base_digest: crate::codec::digest(bytes),
                anchor_generation: 0,
            },
            source: Rc::new(MemorySource(bytes.to_vec())),
        }
    }

    pub(crate) fn read_batch(&self) -> io::Result<Self> {
        self.check_unchanged()?;
        Ok(Self {
            source: self
                .source
                .read_batch()
                .unwrap_or_else(|| self.source.clone()),
            identity: self.identity.clone(),
        })
    }

    pub fn identity(&self) -> &Header {
        &self.identity
    }
}

impl SectorSource for VerifiedBase {
    fn read_batch(&self) -> Option<Rc<dyn SectorSource>> {
        self.source.read_batch()
    }
    fn byte_len(&self) -> u64 {
        self.identity.base_length
    }
    fn read_sector(&self, lba: u64) -> io::Result<[u8; SECTOR_LEN]> {
        self.source.read_sector(lba)
    }
    fn check_unchanged(&self) -> io::Result<()> {
        self.source.check_unchanged()
    }
    fn read_range(&self, first_lba: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.source.read_range(first_lba, bytes)
    }
}

struct ZeroSource(u64);
impl SectorSource for ZeroSource {
    fn byte_len(&self) -> u64 {
        self.0
    }
    fn read_sector(&self, _: u64) -> io::Result<[u8; SECTOR_LEN]> {
        Ok([0; SECTOR_LEN])
    }
    fn check_unchanged(&self) -> io::Result<()> {
        Ok(())
    }
}

struct MemorySource(Vec<u8>);
impl SectorSource for MemorySource {
    fn byte_len(&self) -> u64 {
        self.0.len() as u64
    }
    fn check_unchanged(&self) -> io::Result<()> {
        Ok(())
    }
    fn read_sector(&self, lba: u64) -> io::Result<[u8; SECTOR_LEN]> {
        let mut bytes = [0; SECTOR_LEN];
        if let Some(start) = usize::try_from(lba)
            .ok()
            .and_then(|n| n.checked_mul(SECTOR_LEN))
            .filter(|&n| n < self.0.len())
        {
            let end = (start + SECTOR_LEN).min(self.0.len());
            bytes[..end - start].copy_from_slice(&self.0[start..end]);
        }
        Ok(bytes)
    }
}

/// Read-only positional access to the journal an overlay was replayed from;
/// persistent-media.md § Memory and hashing.
///
/// A file-backed mount supplies one so that replayed sectors stay in the
/// journal file instead of being copied into memory: the overlay then keeps
/// only each sector's frame offset. The source must go on reading the bytes
/// the scan read. A descriptor of its own does that on a host where a
/// retention commit renames a new file into place: the descriptor keeps the
/// old file. While the session holds the journal's lock, only that session
/// changes the file, and only after the replayed frames: it appends, and it
/// cuts a torn tail beyond them. Once the session has released the lock,
/// `seal` is called; from then on a source must refuse to read a file that
/// changed in any way, since another holder may rewrite it in place.
pub trait FrameSource {
    /// Fill `frame` with the `FRAME_LEN` bytes at `offset` of the journal.
    fn read_frame(&self, offset: u64, frame: &mut [u8; FRAME_LEN]) -> io::Result<()>;
    /// The session released the journal; record its state for later checks.
    fn seal(&self) {}
}

/// Where one replacement sector's bytes live: in memory, or in the frame at
/// a byte offset of the journal the overlay was replayed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stored {
    Bytes(Box<[u8; SECTOR_LEN]>),
    Frame(u64),
}

/// A replayed sector could not be read back from its journal frame: the read
/// failed, or the frame no longer is the one the scan replayed. Callers latch
/// it as a host failure, as they do a failed base read.
#[derive(Debug)]
pub struct FrameReadError {
    /// Sector whose failed read must stay zero even if a later retry succeeds.
    pub lba: u64,
    pub offset: u64,
    pub message: String,
}

impl std::fmt::Display for FrameReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "replayed journal frame at offset {}: {}",
            self.offset, self.message
        )
    }
}

impl std::error::Error for FrameReadError {}

impl FrameReadError {
    /// The host operation to latch for a failed overlay read: `journal read`
    /// for a replayed frame, `base read` for anything else. Every adapter that
    /// latches overlay read errors uses this, during and after the session.
    pub fn operation(error: &io::Error) -> &'static str {
        if Self::failed_lba(error).is_some() {
            "journal read"
        } else {
            "base read"
        }
    }

    /// Identify the failed sector so batch recovery never retries away its error.
    pub fn failed_lba(error: &io::Error) -> Option<u64> {
        error
            .get_ref()?
            .downcast_ref::<Self>()
            .map(|error| error.lba)
    }
}

fn frame_error(lba: u64, offset: u64, message: impl std::fmt::Display) -> io::Error {
    io::Error::other(FrameReadError {
        lba,
        offset,
        message: message.to_string(),
    })
}

/// Deterministically ordered replacements over an immutable parent. A future
/// layer can implement `SectorSource` and become this top's parent unchanged.
/// Replacements written in this process are held in memory; replacements
/// replayed from a file-backed journal may be held as frame offsets and read
/// back, checked, on each access. See persistent-media.md § Memory and hashing.
pub struct SparseOverlay {
    parent: Rc<dyn SectorSource>,
    sectors: BTreeMap<u64, Box<[u8; SECTOR_LEN]>>,
    replayed: Box<[(u64, u64)]>,
    frames: Option<Rc<dyn FrameSource>>,
}
impl std::fmt::Debug for SparseOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SparseOverlay")
            .field("byte_len", &self.byte_len())
            .field("sectors", &self.sectors)
            .field("replayed", &self.replayed)
            .finish()
    }
}
impl SparseOverlay {
    pub fn new(parent: Rc<dyn SectorSource>) -> Self {
        Self::with_frames(parent, None)
    }
    /// An overlay whose replayed replacements may refer to frames of `frames`.
    pub fn with_frames(parent: Rc<dyn SectorSource>, frames: Option<Rc<dyn FrameSource>>) -> Self {
        Self {
            parent,
            sectors: BTreeMap::new(),
            replayed: Box::default(),
            frames,
        }
    }
    /// Whether replayed replacements are kept as journal frame offsets.
    pub(crate) fn keeps_frames(&self) -> bool {
        self.frames.is_some()
    }
    /// Test only written sectors; an unchanged disk needs no full comparison pass.
    pub fn has_changes(&self) -> io::Result<bool> {
        for (lba, stored) in self.entries(&self.replayed, ..) {
            if self.parent.read_sector(lba)? != *self.stored_bytes(lba, stored)? {
                return Ok(true);
            }
        }
        self.check_unchanged()?;
        Ok(false)
    }
    pub fn written_sectors(&self) -> usize {
        self.replayed.len()
            + self
                .sectors
                .keys()
                .filter(|&&lba| {
                    self.replayed
                        .binary_search_by_key(&lba, |&(key, _)| key)
                        .is_err()
                })
                .count()
    }
    /// Every replacement in LBA order. Bytes held in memory are borrowed;
    /// replayed bytes are read back from their journal frame.
    pub fn replacements(
        &self,
    ) -> impl Iterator<Item = io::Result<(u64, Cow<'_, [u8; SECTOR_LEN]>)>> + '_ {
        self.entries(&self.replayed, ..)
            .map(|(lba, stored)| self.stored_bytes(lba, stored).map(|bytes| (lba, bytes)))
    }
    /// Only closed scans may use this view: every indexed frame was validated,
    /// and retention leaves both readers unchanged until comparison finishes.
    /// Rereading their payloads avoids hashing the same frame at every recovery
    /// point. Mounted reads still decode and check their frames on every access.
    pub(crate) fn replacements_from<'a>(
        &'a self,
        frames: &'a dyn FrameSource,
    ) -> impl Iterator<Item = io::Result<(u64, Cow<'a, [u8; SECTOR_LEN]>)>> + 'a {
        self.entries(&self.replayed, ..).map(move |(lba, stored)| {
            let bytes = match stored {
                Entry::Bytes(bytes) => Cow::Borrowed(bytes),
                Entry::Frame(offset) => {
                    let mut raw = [0; FRAME_LEN];
                    frames.read_frame(offset, &mut raw)?;
                    Cow::Owned(crate::codec::validated_sector_payload(&raw))
                }
            };
            Ok((lba, bytes))
        })
    }
    pub fn replace(&mut self, lba: u64, bytes: Box<[u8; SECTOR_LEN]>) {
        self.sectors.insert(lba, bytes);
    }
    /// Compact only at replay boundaries, never on a session write. The builder
    /// bounds repeated writes by distinct LBAs; the mounted index has no node or
    /// enum overhead, and closed scans can merge the next generation linearly.
    pub(crate) fn merge_replayed(&mut self, updates: BTreeMap<u64, u64>) {
        if updates.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.replayed).into_vec();
        let mut compact = Vec::with_capacity(old.len() + updates.len());
        compact.extend(merge(old.into_iter(), updates.into_iter()));
        self.replayed = compact.into_boxed_slice();
    }

    fn entries<'a>(
        &'a self,
        replayed: &'a [(u64, u64)],
        range: impl std::ops::RangeBounds<u64>,
    ) -> impl Iterator<Item = (u64, Entry<'a>)> + 'a {
        merge(
            replayed
                .iter()
                .map(|&(lba, offset)| (lba, Entry::Frame(offset))),
            self.sectors
                .range(range)
                .map(|(&lba, bytes)| (lba, Entry::Bytes(bytes))),
        )
    }
    /// Structural equality of two overlays held in memory. Frame offsets of
    /// two journals say nothing about equal bytes, so an overlay that keeps
    /// frames never compares equal here; callers then compare bytes.
    pub fn same_replacements(&self, other: &Self) -> bool {
        self.frames.is_none()
            && other.frames.is_none()
            && self.replayed.is_empty()
            && other.replayed.is_empty()
            && self.sectors == other.sectors
    }
    /// The session that owned the journal released it: from now on the frame
    /// source refuses a journal file that changed. See [`FrameSource::seal`].
    pub(crate) fn seal_frames(&self) {
        if let Some(frames) = &self.frames {
            frames.seal();
        }
    }
    /// Explicit capture helper for small callers; mount and maintenance never
    /// materialize an image. Export streams sectors instead.
    pub fn materialize(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for lba in 0..self.byte_len().div_ceil(SECTOR_LEN as u64) {
            bytes.extend_from_slice(&self.read_sector(lba)?);
        }
        bytes.truncate(self.byte_len() as usize);
        Ok(bytes)
    }

    /// Observe a bounded aligned range without changing mounted guest reads.
    /// The original parent is checked on both sides of its maintenance view.
    pub fn read_batch(&self, first_lba: u64, bytes: &mut [u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.parent.check_unchanged()?;
        let parent = self
            .parent
            .read_batch()
            .unwrap_or_else(|| self.parent.clone());
        let result = self.read_range_from(parent.as_ref(), first_lba, bytes);
        let unchanged = self.parent.check_unchanged();
        match result {
            Err(error) if FrameReadError::failed_lba(&error).is_some() => Err(error),
            result => unchanged.and(result),
        }
    }

    fn read_range_from(
        &self,
        parent: &dyn SectorSource,
        first_lba: u64,
        bytes: &mut [u8],
    ) -> io::Result<()> {
        parent.read_range(first_lba, bytes)?;
        let end = first_lba + bytes.len().div_ceil(SECTOR_LEN) as u64;
        let first = self.replayed.partition_point(|&(lba, _)| lba < first_lba);
        let last = self.replayed.partition_point(|&(lba, _)| lba < end);
        for (lba, stored) in self.entries(&self.replayed[first..last], first_lba..end) {
            let sector = self.stored_bytes(lba, stored)?;
            let start = (lba - first_lba) as usize * SECTOR_LEN;
            let count = (bytes.len() - start).min(SECTOR_LEN);
            bytes[start..start + count].copy_from_slice(&sector[..count]);
        }
        parent.check_unchanged()
    }

    fn stored_bytes<'a>(
        &'a self,
        lba: u64,
        stored: Entry<'a>,
    ) -> io::Result<Cow<'a, [u8; SECTOR_LEN]>> {
        match stored {
            Entry::Bytes(bytes) => Ok(Cow::Borrowed(bytes)),
            Entry::Frame(offset) => self.frame_bytes(lba, offset).map(Cow::Owned),
        }
    }

    /// Read a replayed sector back from its frame. The frame must still decode
    /// with a valid checksum, be the sector record of this LBA, and carry the
    /// sequence number its offset implies (frames are numbered from one,
    /// directly after the header), so a moved or rewritten frame is refused
    /// rather than returned.
    fn frame_bytes(&self, lba: u64, offset: u64) -> io::Result<[u8; SECTOR_LEN]> {
        let source = self
            .frames
            .as_ref()
            .ok_or_else(|| frame_error(lba, offset, "no journal reader"))?;
        let mut raw = [0; FRAME_LEN];
        source
            .read_frame(offset, &mut raw)
            .map_err(|error| frame_error(lba, offset, error))?;
        let frame = Frame::decode(&raw).map_err(|error| frame_error(lba, offset, error))?;
        let sequence = offset
            .checked_sub(HEADER_LEN as u64)
            .map(|position| position / FRAME_LEN as u64 + 1);
        match frame.record {
            Record::Sector { lba: found, bytes }
                if found == lba && Some(frame.sequence) == sequence =>
            {
                Ok(*bytes)
            }
            _ => Err(frame_error(
                lba,
                offset,
                "the frame is no longer the replayed sector",
            )),
        }
    }
}
impl SectorSource for SparseOverlay {
    fn byte_len(&self) -> u64 {
        self.parent.byte_len()
    }
    fn check_unchanged(&self) -> io::Result<()> {
        self.parent.check_unchanged()
    }
    fn read_range(&self, first_lba: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.read_range_from(self.parent.as_ref(), first_lba, bytes)
    }
    fn read_sector(&self, lba: u64) -> io::Result<[u8; SECTOR_LEN]> {
        self.check_unchanged()?;
        match self.sectors.get(&lba) {
            Some(bytes) => Ok(**bytes),
            None => match self.replayed.binary_search_by_key(&lba, |&(key, _)| key) {
                Ok(index) => self.frame_bytes(lba, self.replayed[index].1),
                Err(_) => self.parent.read_sector(lba),
            },
        }
    }
}

/// Borrow copied sectors without adding an enum tag to every map value.
enum Entry<'a> {
    Bytes(&'a [u8; SECTOR_LEN]),
    Frame(u64),
}

/// Merge ordered unique keys, suppressing the older entry before reading it.
/// A session write must remain readable even if its shadowed frame is damaged.
fn merge<T>(
    older: impl Iterator<Item = (u64, T)>,
    newer: impl Iterator<Item = (u64, T)>,
) -> impl Iterator<Item = (u64, T)> {
    let mut older = older.peekable();
    let mut newer = newer.peekable();
    std::iter::from_fn(move || match (older.peek(), newer.peek()) {
        (Some((a, _)), Some((b, _))) if a < b => older.next(),
        (Some((a, _)), Some((b, _))) if a == b => {
            older.next();
            newer.next()
        }
        (_, Some(_)) => newer.next(),
        _ => older.next(),
    })
}

#[cfg(test)]
mod zero_tests {
    use super::*;
    use unemu_core_api::{test_support::MemoryStorage, Storage};

    #[test]
    fn zero_identity_is_the_full_byte_hash_and_replacements_stay_sparse() {
        let size = 3 * SECTOR_LEN;
        let base = VerifiedBase::zero(size as u64).unwrap();
        assert_eq!(
            base.identity().base_digest,
            <[u8; 32]>::from(Sha256::digest(vec![0; size]))
        );
        assert_eq!(base.read_sector(0).unwrap(), [0; SECTOR_LEN]);
        assert_eq!(base.read_sector(2).unwrap(), [0; SECTOR_LEN]);
        let mut overlay = SparseOverlay::new(Rc::new(base.clone()));
        overlay.replace(2, Box::new([0xa5; SECTOR_LEN]));
        assert_eq!(overlay.written_sectors(), 1);
        assert_eq!(overlay.read_sector(2).unwrap(), [0xa5; SECTOR_LEN]);
        assert_eq!(base.read_sector(2).unwrap(), [0; SECTOR_LEN]);
        assert_eq!(
            SparseOverlay::new(Rc::new(base)).read_sector(2).unwrap(),
            [0; SECTOR_LEN]
        );
    }

    #[test]
    fn large_zero_base_has_no_capacity_sized_storage() {
        let base = VerifiedBase::zero(504 * 1024 * 1024).unwrap();
        assert_eq!(base.byte_len(), 528482304);
        assert_eq!(
            base.read_sector(base.byte_len() / 512 - 1).unwrap(),
            [0; SECTOR_LEN]
        );
        let mut overlay = SparseOverlay::new(Rc::new(base));
        assert_eq!(overlay.written_sectors(), 0);
        overlay.replace(1032191, Box::new([7; SECTOR_LEN]));
        assert_eq!(overlay.written_sectors(), 1);
        assert_eq!(
            std::mem::size_of::<ZeroSource>(),
            std::mem::size_of::<u64>()
        );
    }

    #[test]
    fn zero_journal_reopens_replacements_against_the_generated_identity() {
        let base = VerifiedBase::zero(2048).unwrap();
        let storage = MemoryStorage::new();
        let mut media = crate::JournalMedia::open_record(
            storage.open("zero.upfj").unwrap(),
            &base,
            2048,
            crate::SinkStatus::default(),
        )
        .unwrap();
        media.write_batch(&[(3, [0x5a; 512])]);
        media.finish().unwrap();
        let reopened = crate::JournalMedia::open_record(
            storage.open("zero.upfj").unwrap(),
            &base,
            2048,
            crate::SinkStatus::default(),
        )
        .unwrap();
        assert_eq!(reopened.read_sector(0), [0; 512]);
        assert_eq!(reopened.read_sector(3), [0x5a; 512]);
        assert_eq!(reopened.written_sectors(), 1);
        assert_eq!(
            crate::Header::decode(
                &storage.contents("zero.upfj").unwrap()[..crate::HEADER_LEN],
                &[0; 2048],
                2048
            )
            .unwrap()
            .base_digest,
            base.identity().base_digest
        );
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use std::cell::RefCell;
    use unemu_core_api::{test_support::MemoryStorage, Storage};

    /// A journal's bytes held in memory, standing in for a file descriptor.
    struct MemoryFrames(RefCell<Vec<u8>>);
    impl FrameSource for MemoryFrames {
        fn read_frame(&self, offset: u64, frame: &mut [u8; FRAME_LEN]) -> io::Result<()> {
            let bytes = self.0.borrow();
            let start = usize::try_from(offset).map_err(io::Error::other)?;
            let source = bytes
                .get(start..start + FRAME_LEN)
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
            frame.copy_from_slice(source);
            Ok(())
        }
    }

    const SECTORS: u64 = 8;

    /// A journal over an all-zero base holding two sessions: LBAs 1, 2 and 3,
    /// then LBA 2 again, so replay must keep the later frame.
    fn journal() -> (VerifiedBase, Vec<u8>) {
        let base = VerifiedBase::zero(SECTORS * SECTOR_LEN as u64).unwrap();
        let storage = MemoryStorage::new();
        for batch in [
            vec![
                (1, [0x11; SECTOR_LEN]),
                (2, [0x22; SECTOR_LEN]),
                (3, [0x33; SECTOR_LEN]),
            ],
            vec![(2, [0x44; SECTOR_LEN])],
        ] {
            let mut media = crate::JournalMedia::open_record(
                storage.open("disk.upfj").unwrap(),
                &base,
                base.byte_len(),
                crate::SinkStatus::default(),
            )
            .unwrap();
            media.write_batch(&batch);
            media.finish().unwrap();
        }
        let bytes = storage.contents("disk.upfj").unwrap();
        (base, bytes)
    }

    fn replay(
        base: &VerifiedBase,
        bytes: &[u8],
        frames: Option<Rc<MemoryFrames>>,
    ) -> SparseOverlay {
        let storage = MemoryStorage::new();
        let mut record = storage.open("copy.upfj").unwrap();
        let mut copy = record.replace().unwrap();
        copy.append(bytes).unwrap();
        copy.commit().unwrap();
        crate::scan::scan_record_with_frames(
            record.as_mut(),
            base,
            base.byte_len(),
            frames.map(|frames| frames as Rc<dyn FrameSource>),
        )
        .unwrap()
        .overlay
        .unwrap()
    }

    fn frame_error_of(result: io::Result<[u8; SECTOR_LEN]>) -> FrameReadError {
        let error = result.unwrap_err();
        let inner = error.into_inner().unwrap();
        *inner.downcast::<FrameReadError>().unwrap()
    }

    #[test]
    fn frame_backed_replay_reads_the_same_bytes_as_copied_replay() {
        let (base, bytes) = journal();
        let copied = replay(&base, &bytes, None);
        let frames = Rc::new(MemoryFrames(RefCell::new(bytes.clone())));
        let kept = replay(&base, &bytes, Some(frames.clone()));
        assert!(kept.keeps_frames() && !copied.keeps_frames());
        assert_eq!(kept.written_sectors(), copied.written_sectors());
        for lba in 0..SECTORS {
            assert_eq!(
                kept.read_sector(lba).unwrap(),
                copied.read_sector(lba).unwrap()
            );
        }
        assert_eq!(kept.read_sector(2).unwrap(), [0x44; SECTOR_LEN]);
        let mut range = vec![0; 4 * SECTOR_LEN];
        let mut expected = range.clone();
        kept.read_range(0, &mut range).unwrap();
        copied.read_range(0, &mut expected).unwrap();
        assert_eq!(range, expected);
        let kept_all: Vec<_> = kept.replacements().map(|r| r.unwrap()).collect();
        let copied_all: Vec<_> = copied.replacements().map(|r| r.unwrap()).collect();
        assert_eq!(kept_all, copied_all);
        assert!(!kept.same_replacements(&copied));
        assert!(kept.has_changes().unwrap());
        // The bytes come from the frames: damage the frame of LBA 1 (the first
        // frame after the header) and its read is refused, never returned.
        frames.0.borrow_mut()[HEADER_LEN + 40] ^= 1;
        assert!(kept.read_sector(1).is_err());
        assert_eq!(copied.read_sector(1).unwrap(), [0x11; SECTOR_LEN]);
    }

    #[test]
    fn a_damaged_or_moved_frame_is_refused_rather_than_returned() {
        let (base, bytes) = journal();
        let frames = Rc::new(MemoryFrames(RefCell::new(bytes.clone())));
        let kept = replay(&base, &bytes, Some(frames.clone()));
        // Checksum: one flipped payload bit.
        frames.0.borrow_mut()[HEADER_LEN + 100] ^= 0x80;
        let error = frame_error_of(kept.read_sector(1));
        assert_eq!(error.offset, HEADER_LEN as u64);
        assert!(error.message.contains("checksum"), "{}", error.message);
        // Moved: valid frames swapped, so each offset holds another sequence and LBA.
        let mut swapped = bytes.clone();
        let (first, second) = (HEADER_LEN, HEADER_LEN + FRAME_LEN);
        swapped.copy_within(first..first + FRAME_LEN, second);
        swapped[first..first + FRAME_LEN].copy_from_slice(&bytes[second..second + FRAME_LEN]);
        *frames.0.borrow_mut() = swapped;
        let error = frame_error_of(kept.read_sector(1));
        assert!(error.message.contains("no longer"), "{}", error.message);
        // Cut: the frame is past the end of the journal.
        frames.0.borrow_mut().truncate(HEADER_LEN);
        let error = frame_error_of(kept.read_sector(3));
        assert_eq!(error.offset, (HEADER_LEN + 2 * FRAME_LEN) as u64);
    }

    #[test]
    fn session_writes_shadow_frames_in_every_ordered_view() {
        let (base, bytes) = journal();
        let frames = Rc::new(MemoryFrames(RefCell::new(bytes.clone())));
        let mut kept = replay(&base, &bytes, Some(frames.clone()));
        assert_eq!(kept.replayed.len(), 3);
        assert!(kept.sectors.is_empty());
        assert_eq!(std::mem::size_of_val(&*kept.replayed), 3 * 16);
        for lba in [7, 2, 0, 3, 1, 2] {
            kept.replace(lba, Box::new([lba as u8 + 0x50; SECTOR_LEN]));
        }
        frames.0.borrow_mut().clear();
        assert_eq!(kept.written_sectors(), 5);
        let expected: Vec<_> = [0, 1, 2, 3, 7]
            .into_iter()
            .map(|lba| (lba, Cow::Owned([lba as u8 + 0x50; SECTOR_LEN])))
            .collect();
        assert_eq!(
            kept.replacements().collect::<io::Result<Vec<_>>>().unwrap(),
            expected
        );
        assert_eq!(
            kept.replacements_from(frames.as_ref())
                .collect::<io::Result<Vec<_>>>()
                .unwrap(),
            expected
        );
        let mut range = vec![0; 7 * SECTOR_LEN + 13];
        kept.read_range(0, &mut range).unwrap();
        let mut middle = [0; SECTOR_LEN + 13];
        kept.read_range(2, &mut middle).unwrap();
        assert_eq!(&middle[..SECTOR_LEN], &[0x52; SECTOR_LEN]);
        assert_eq!(&middle[SECTOR_LEN..], &[0x53; 13]);
        for lba in 0..SECTORS {
            let expected = if [0, 1, 2, 3, 7].contains(&lba) {
                [lba as u8 + 0x50; SECTOR_LEN]
            } else {
                [0; SECTOR_LEN]
            };
            assert_eq!(kept.read_sector(lba).unwrap(), expected);
            let start = lba as usize * SECTOR_LEN;
            let count = (range.len() - start).min(SECTOR_LEN);
            assert_eq!(&range[start..start + count], &expected[..count]);
        }
        assert!(kept.has_changes().unwrap());
    }

    #[test]
    fn replay_boundaries_merge_sorted_unique_offsets_with_newer_frames_winning() {
        let mut kept = SparseOverlay::new(Rc::new(VerifiedBase::zero(4096).unwrap()));
        kept.merge_replayed([(5, 50), (1, 10), (3, 30)].into());
        kept.merge_replayed([(3, 300), (0, 0), (7, 70)].into());
        assert_eq!(
            &*kept.replayed,
            &[(0, 0), (1, 10), (3, 300), (5, 50), (7, 70)]
        );
        assert_eq!(std::mem::size_of_val(&*kept.replayed), 5 * 16);
        assert!(kept.sectors.is_empty());
    }

    #[test]
    #[ignore = "synthetic lookup timing; requires UNEMUPC_JOURNAL_MEASURE=1"]
    fn journal_replay_lookup_measurement() {
        if std::env::var("UNEMUPC_JOURNAL_MEASURE").as_deref() != Ok("1") {
            return;
        }
        let count = 1_550_000u64;
        let old: BTreeMap<_, _> = (0..count)
            .map(|lba| (lba * 2, Stored::Frame(lba * FRAME_LEN as u64)))
            .collect();
        let compact: Box<[_]> = (0..count)
            .map(|lba| (lba * 2, lba * FRAME_LEN as u64))
            .collect();
        let reads = 1_000_000u64;
        let start = std::time::Instant::now();
        for index in 0..reads {
            let lba = std::hint::black_box((index * 104_729) % (count * 2));
            std::hint::black_box(old.get(&lba));
        }
        let old_ns = start.elapsed().as_nanos() as f64 / reads as f64;
        let start = std::time::Instant::now();
        for index in 0..reads {
            let lba = std::hint::black_box((index * 104_729) % (count * 2));
            std::hint::black_box(
                compact
                    .binary_search_by_key(&lba, |&(key, _)| key)
                    .ok()
                    .map(|index| compact[index].1),
            );
        }
        let compact_ns = start.elapsed().as_nanos() as f64 / reads as f64;
        eprintln!("replay lookup: entries={count} reads={reads} half_hits=true btree_ns={old_ns:.1} compact_ns={compact_ns:.1} compact_heap={}", std::mem::size_of_val(&*compact));
    }

    #[test]
    fn a_session_write_replaces_a_replayed_frame() {
        let (base, bytes) = journal();
        let frames = Rc::new(MemoryFrames(RefCell::new(bytes.clone())));
        let mut kept = replay(&base, &bytes, Some(frames.clone()));
        kept.replace(3, Box::new([0x55; SECTOR_LEN]));
        frames.0.borrow_mut().clear();
        assert_eq!(kept.read_sector(3).unwrap(), [0x55; SECTOR_LEN]);
        assert!(kept.read_sector(1).is_err());
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn batch_preserves_integrity_errors_over_range_limitations() {
        struct Parent {
            frame_failure: bool,
            read: Cell<bool>,
        }
        impl SectorSource for Parent {
            fn byte_len(&self) -> u64 {
                512
            }
            fn check_unchanged(&self) -> io::Result<()> {
                if self.read.get() {
                    Err(io::Error::other("parent changed during range read"))
                } else {
                    Ok(())
                }
            }
            fn read_sector(&self, _: u64) -> io::Result<[u8; 512]> {
                unreachable!("range read is implemented")
            }
            fn read_range(&self, lba: u64, _: &mut [u8]) -> io::Result<()> {
                self.read.set(true);
                Err(if self.frame_failure {
                    frame_error(lba, HEADER_LEN as u64, "frame read failed")
                } else {
                    io::ErrorKind::UnexpectedEof.into()
                })
            }
        }
        for frame_failure in [false, true] {
            let overlay = SparseOverlay::new(Rc::new(Parent {
                frame_failure,
                read: Cell::new(false),
            }));
            let error = overlay.read_batch(0, &mut [0; 512]).unwrap_err();
            if frame_failure {
                assert_eq!(FrameReadError::failed_lba(&error), Some(0));
            } else {
                assert!(error.to_string().contains("parent changed"));
            }
        }
    }

    #[test]
    fn batch_checks_original_parent_before_and_after_the_view() {
        #[derive(Clone)]
        struct Parent {
            changed: Rc<Cell<bool>>,
            reads: Rc<Cell<usize>>,
            view: bool,
        }
        impl SectorSource for Parent {
            fn byte_len(&self) -> u64 {
                512
            }
            fn check_unchanged(&self) -> io::Result<()> {
                if !self.view && self.changed.get() {
                    Err(io::Error::other("changed"))
                } else {
                    Ok(())
                }
            }
            fn read_batch(&self) -> Option<Rc<dyn SectorSource>> {
                Some(Rc::new(Self {
                    view: true,
                    ..self.clone()
                }))
            }
            fn read_sector(&self, _: u64) -> io::Result<[u8; 512]> {
                assert!(self.view);
                self.reads.set(self.reads.get() + 1);
                self.changed.set(true);
                Ok([0; 512])
            }
        }
        let changed = Rc::new(Cell::new(false));
        let reads = Rc::new(Cell::new(0));
        let overlay = SparseOverlay::new(Rc::new(Parent {
            changed: changed.clone(),
            reads: reads.clone(),
            view: false,
        }));
        assert!(overlay.read_batch(0, &mut [0; 512]).is_err());
        assert_eq!(
            reads.get(),
            1,
            "the final check must catch a change during the view"
        );
        assert!(overlay.read_batch(0, &mut [0; 512]).is_err());
        assert_eq!(
            reads.get(),
            1,
            "an already changed source must be refused before reading"
        );
    }
}
