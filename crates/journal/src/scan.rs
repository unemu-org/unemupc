// SPDX-License-Identifier: AGPL-3.0-or-later
//! Command-atomic replay and fixed-stride recovery; persistent-media.md § Open and
//! tail recovery. Both entry points share grammar and recovery classification.
//! Streaming retains sparse replacements, one bounded command and generation summaries,
//! rather than retaining journal payload history.

use crate::codec::intact_generation_end;
use crate::overlay::Stored;
use crate::{ClosingReason, Error, Frame, Header, Record, FRAME_LEN, HEADER_LEN, SECTOR_LEN};
use crate::{FrameSource, SectorSource, SparseOverlay, VerifiedBase};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    pub id: u64,
    pub reason: ClosingReason,
    /// Exclusive end offset, suitable for selecting a validated closed prefix.
    pub end_offset: usize,
    pub commands: u64,
    pub sectors: u64,
    pub last_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tip {
    pub generation: u64,
    pub commands: u64,
    pub sectors: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tail {
    pub failure_offset: usize,
    pub reason: Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub failure_offset: usize,
    pub reason: Error,
    pub later_generation_end: Option<usize>,
    pub incomplete_anchor: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Valid,
    /// Under the append-crash assumption, not proof of the discarded bytes' cause.
    TornTail(Tail),
    Refused(Refusal),
}

/// Read-only evidence and proposed recovery actions, not a durability receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationReport {
    pub header: Option<Header>,
    pub status: Status,
    pub generations: Vec<Generation>,
    pub unsealed_tip: Option<Tip>,
    /// No prefix is mountable on refusal, even if diagnostics describe earlier data.
    pub safe_offset: usize,
    pub discarded_bytes: usize,
    /// Last command/generation marker in the retained prefix. Host acknowledgments
    /// cannot be inferred from file contents; a pending SECTOR never advances this.
    pub last_durable_sequence: u64,
    /// Generation zero is available only without a retention anchor.
    pub last_closed_generation: Option<u64>,
}

impl VerificationReport {
    pub fn needs_recovery(&self) -> bool {
        matches!(self.status, Status::TornTail(_))
            || (matches!(self.status, Status::Valid) && self.unsealed_tip.is_some())
    }

    /// Proposed reason-3 marker after truncation to `safe_offset`. The caller must
    /// perform locking, truncation and durability operations before using it.
    pub fn recovery_seal(&self) -> Result<Option<Frame>, Error> {
        if matches!(self.status, Status::Refused(_)) {
            return Ok(None);
        }
        self.unsealed_tip
            .as_ref()
            .map(|tip| {
                Ok(Frame {
                    sequence: self
                        .last_durable_sequence
                        .checked_add(1)
                        .ok_or(Error::IntegerExhausted)?,
                    generation: tip.generation,
                    record: Record::GenerationEnd {
                        reason: ClosingReason::Recovered,
                    },
                })
            })
            .transpose()
    }
}

/// The reconstructed command-complete image is withheld on every refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    pub report: VerificationReport,
    pub image: Option<Vec<u8>>,
}

/// Sparse replay evidence; a refused history never exposes its replacements.
#[derive(Debug)]
pub struct SparseScan {
    pub report: VerificationReport,
    pub overlay: Option<SparseOverlay>,
}

enum Replay {
    Copy,
    Frames(Rc<dyn FrameSource>),
    Offsets,
    Verify,
}

fn materialized(scan: SparseScan) -> Scan {
    Scan {
        report: scan.report,
        image: scan.overlay.and_then(|s| s.materialize().ok()),
    }
}

/// Validate a journal against the exact loaded base and configured image length.
/// Valid unsealed commands are replayed; pending commands and torn suffixes are
/// excluded. No bytes are repaired or sealed by this function.
pub fn scan(journal: &[u8], base: &[u8], geometry_length: u64) -> Scan {
    let base = VerifiedBase::memory(base);
    let result = scan_source(
        journal.len(),
        &base,
        &base,
        geometry_length,
        Replay::Copy,
        |offset, bytes| {
            bytes.copy_from_slice(&journal[offset..offset + bytes.len()]);
            Ok::<_, std::convert::Infallible>(())
        },
    );
    match result {
        Ok(scan) => materialized(scan),
        Err(never) => match never {},
    }
}

/// Scan from offset zero without loading journal history into memory. I/O errors
/// abort inspection, never masquerade as a discardable tail. Offsets must fit
/// `usize`; larger files are refused before replay. The cursor position on return
/// is unspecified. The caller must exclude concurrent writers.
pub fn scan_reader<R: Read + Seek>(
    journal: &mut R,
    base: &[u8],
    geometry_length: u64,
) -> io::Result<Scan> {
    scan_overlay_reader(journal, &VerifiedBase::memory(base), geometry_length).map(materialized)
}

/// Sparse command-complete replay, with no base copy or additional base hash.
/// The caller supplies the identity verified once when opening the base.
pub fn scan_overlay_reader<R: Read + Seek>(
    journal: &mut R,
    base: &VerifiedBase,
    geometry_length: u64,
) -> io::Result<SparseScan> {
    base.check_unchanged()?;
    let length = journal.seek(SeekFrom::End(0))?;
    scan_sized(
        length,
        base,
        geometry_length,
        Replay::Copy,
        |offset, bytes| {
            journal.seek(SeekFrom::Start(offset as u64))?;
            journal.read_exact(bytes)
        },
    )
}

/// Validate every frame with the replay grammar, retaining only pending LBA
/// metadata and generation summaries. Completed sector payloads are discarded.
/// The caller must exclude concurrent writers, as for `scan_overlay_reader`.
pub fn verify_reader<R: Read + Seek>(
    journal: &mut R,
    base: &VerifiedBase,
    geometry_length: u64,
) -> io::Result<VerificationReport> {
    base.check_unchanged()?;
    let length = journal.seek(SeekFrom::End(0))?;
    scan_sized(
        length,
        base,
        geometry_length,
        Replay::Verify,
        |offset, bytes| {
            journal.seek(SeekFrom::Start(offset as u64))?;
            journal.read_exact(bytes)
        },
    )
    .map(|scan| scan.report)
}

/// The same replay over a record of the contract: its length, then reads at
/// offsets, in the order `scan_overlay_reader` seeks and reads a file.
pub fn scan_record(
    journal: &mut (impl unemu_core_api::Record + ?Sized),
    base: &VerifiedBase,
    geometry_length: u64,
) -> io::Result<SparseScan> {
    scan_record_with_frames(journal, base, geometry_length, None)
}

/// Replay a record whose bytes `frames` can read back later: the returned
/// overlay keeps replayed sectors as frame offsets rather than copies, so its
/// memory does not grow with the journal's history. The caller guarantees that
/// `frames` reads the same journal; every read back is still checked.
/// See persistent-media.md § Memory and hashing.
pub fn scan_record_with_frames(
    journal: &mut (impl unemu_core_api::Record + ?Sized),
    base: &VerifiedBase,
    geometry_length: u64,
    frames: Option<Rc<dyn FrameSource>>,
) -> io::Result<SparseScan> {
    base.check_unchanged()?;
    let length = journal
        .size()
        .map_err(|error| io::Error::other(error.message))?;
    scan_sized(
        length,
        base,
        geometry_length,
        frames.map_or(Replay::Copy, Replay::Frames),
        |offset, bytes| {
            journal
                .read_at(offset as u64, bytes)
                .map_err(|error| io::Error::other(error.message))
        },
    )
}

fn scan_sized(
    length: u64,
    base: &VerifiedBase,
    geometry_length: u64,
    replay: Replay,
    read: impl FnMut(usize, &mut [u8]) -> io::Result<()>,
) -> io::Result<SparseScan> {
    let length = usize::try_from(length)
        .map_err(|_| io::Error::other("journal offsets exceed address space"))?;
    let read_base = base.read_batch()?;
    let scan = scan_source(length, base, &read_base, geometry_length, replay, read)?;
    base.check_unchanged()?;
    let reason = match &scan.report.status {
        Status::TornTail(tail) => Some(&tail.reason),
        Status::Refused(refusal) => Some(&refusal.reason),
        Status::Valid => None,
    };
    if let Some(Error::BaseRead(message)) = reason {
        return Err(io::Error::other(message.clone()));
    }
    Ok(scan)
}

fn scan_source<E>(
    length: usize,
    base: &VerifiedBase,
    read_base: &VerifiedBase,
    geometry_length: u64,
    replay: Replay,
    mut read: impl FnMut(usize, &mut [u8]) -> Result<(), E>,
) -> Result<SparseScan, E> {
    let mut report = VerificationReport {
        header: None,
        status: Status::Valid,
        generations: Vec::new(),
        unsealed_tip: None,
        safe_offset: 0,
        discarded_bytes: 0,
        last_durable_sequence: 0,
        last_closed_generation: None,
    };
    let mut header_bytes = [0; HEADER_LEN];
    let header_bytes = &mut header_bytes[..length.min(HEADER_LEN)];
    read(0, header_bytes)?;
    let header = match Header::decode_identity(header_bytes, base.identity(), geometry_length) {
        Ok(header) => header,
        Err(reason) => {
            report.status = Status::Refused(Refusal {
                failure_offset: 0,
                reason,
                later_generation_end: None,
                incomplete_anchor: false,
            });
            return Ok(SparseScan {
                report,
                overlay: None,
            });
        }
    };
    let mut state = State::new(&header, base, read_base, replay);
    if header.anchor_generation == 0 {
        report.safe_offset = HEADER_LEN;
        report.last_closed_generation = Some(0);
    }
    report.header = Some(header);
    let mut offset = HEADER_LEN;
    let mut buffer = [0; FRAME_LEN];
    while offset < length {
        let bytes = &mut buffer[..(length - offset).min(FRAME_LEN)];
        read(offset, bytes)?;
        let outcome = if bytes.len() != FRAME_LEN {
            Err(Error::PartialFrame)
        } else {
            Frame::decode(bytes)
                .and_then(|frame| state.accept(frame, offset + FRAME_LEN, &mut report))
        };
        if let Err(reason) = outcome {
            classify_failure(length, &mut read, offset, reason, &state, &mut report)?;
            return Ok(finish(state, report));
        }
        offset += FRAME_LEN;
    }
    if state.anchor_pending {
        classify_failure(
            length,
            &mut read,
            offset,
            Error::Anchor("incomplete anchor"),
            &state,
            &mut report,
        )?;
    } else if !state.pending.is_empty() {
        classify_failure(
            length,
            &mut read,
            offset,
            Error::PendingCommand,
            &state,
            &mut report,
        )?;
    }
    Ok(finish(state, report))
}

fn classify_failure<E>(
    length: usize,
    read: &mut impl FnMut(usize, &mut [u8]) -> Result<(), E>,
    offset: usize,
    reason: Error,
    state: &State,
    report: &mut VerificationReport,
) -> Result<(), E> {
    let mut later_generation_end = None;
    let mut buffer = [0; FRAME_LEN];
    let mut later = offset.checked_add(FRAME_LEN);
    while let Some(position) = later.filter(|&p| p <= length.saturating_sub(FRAME_LEN)) {
        read(position, &mut buffer)?;
        if intact_generation_end(&buffer) {
            later_generation_end = Some(position);
            break;
        }
        later = position.checked_add(FRAME_LEN);
    }
    if state.anchor_pending || later_generation_end.is_some() {
        report.status = Status::Refused(Refusal {
            failure_offset: offset,
            reason,
            later_generation_end,
            incomplete_anchor: state.anchor_pending,
        });
        report.safe_offset = 0;
    } else {
        report.status = Status::TornTail(Tail {
            failure_offset: offset,
            reason,
        });
        report.discarded_bytes = length - report.safe_offset;
    }
    Ok(())
}

fn finish(mut state: State, mut report: VerificationReport) -> SparseScan {
    if state.commands != 0 {
        report.unsealed_tip = Some(Tip {
            generation: state.generation,
            commands: state.commands,
            sectors: state.sectors,
        });
    }
    let overlay = if !state.retain_image || matches!(report.status, Status::Refused(_)) {
        None
    } else {
        state.compact_replayed();
        Some(state.image)
    };
    SparseScan { report, overlay }
}

struct State {
    retain_image: bool,
    offsets: bool,
    base: VerifiedBase,
    image: SparseOverlay,
    pending: BTreeMap<u64, Stored>,
    replayed: BTreeMap<u64, u64>,
    sequence: u64,
    generation: u64,
    commands: u64,
    sectors: u64,
    anchor_pending: bool,
    anchor_command_ended: bool,
}

impl State {
    fn new(header: &Header, base: &VerifiedBase, read_base: &VerifiedBase, replay: Replay) -> Self {
        let retain_image = !matches!(replay, Replay::Verify);
        let offsets = matches!(replay, Replay::Offsets | Replay::Verify);
        let frames = match replay {
            Replay::Frames(frames) => Some(frames),
            _ => None,
        };
        Self {
            retain_image,
            offsets,
            base: read_base.clone(),
            // Replay may omit per-sector checks, but the mounted overlay must
            // keep checking its original parent after the scan ends.
            image: SparseOverlay::with_frames(Rc::new(base.clone()), frames),
            pending: BTreeMap::new(),
            replayed: BTreeMap::new(),
            sequence: 1,
            generation: if header.anchor_generation == 0 {
                1
            } else {
                header.anchor_generation
            },
            commands: 0,
            sectors: 0,
            anchor_pending: header.anchor_generation != 0,
            anchor_command_ended: false,
        }
    }

    fn compact_replayed(&mut self) {
        self.image
            .merge_replayed(std::mem::take(&mut self.replayed));
    }

    fn accept(
        &mut self,
        frame: Frame,
        end_offset: usize,
        report: &mut VerificationReport,
    ) -> Result<(), Error> {
        if frame.sequence != self.sequence {
            return Err(Error::Sequence {
                expected: self.sequence,
                actual: frame.sequence,
            });
        }
        if frame.generation != self.generation {
            return Err(Error::Generation {
                expected: self.generation,
                actual: frame.generation,
            });
        }
        let next_sequence = self
            .sequence
            .checked_add(1)
            .ok_or(Error::IntegerExhausted)?;
        match frame.record {
            Record::Sector { lba, bytes } => {
                if self.anchor_pending && self.anchor_command_ended {
                    return Err(Error::Anchor("more than one synthetic command"));
                }
                if lba >= self.base.byte_len().div_ceil(SECTOR_LEN as u64) {
                    return Err(Error::SectorBounds(lba));
                }
                if self.base.byte_len() == 64
                    && !crate::codec::valid_nvram_block(
                        &self
                            .base
                            .read_sector(0)
                            .map_err(|e| Error::BaseRead(e.to_string()))?,
                        &bytes,
                    )
                {
                    return Err(Error::Encoding("NVRAM immutable bytes or padding"));
                }
                if self.pending.contains_key(&lba) {
                    return Err(Error::DuplicateSector(lba));
                }
                if self.anchor_pending {
                    if self
                        .pending
                        .last_key_value()
                        .is_some_and(|(&last, _)| lba <= last)
                    {
                        return Err(Error::Anchor("sectors must be in increasing LBA order"));
                    }
                    if self
                        .base
                        .read_sector(lba)
                        .map_err(|e| Error::BaseRead(e.to_string()))?
                        == *bytes
                    {
                        return Err(Error::Anchor("unchanged base sector"));
                    }
                }
                // Validation needs only the pending LBA set. Retention and
                // mounted frame sources can read the payload back when needed.
                let stored = if self.offsets || self.image.keeps_frames() {
                    Stored::Frame((end_offset - FRAME_LEN) as u64)
                } else {
                    Stored::Bytes(bytes)
                };
                self.pending.insert(lba, stored);
            }
            Record::CommandEnd { sectors } => {
                if self.anchor_pending && self.anchor_command_ended {
                    return Err(Error::Anchor("more than one synthetic command"));
                }
                let expected = self.pending.len() as u64;
                if sectors != expected {
                    return Err(Error::CommandCount {
                        expected,
                        actual: sectors,
                    });
                }
                if sectors == 0 && !self.anchor_pending {
                    return Err(Error::EmptyCommand);
                }
                let commands = self
                    .commands
                    .checked_add(1)
                    .ok_or(Error::IntegerExhausted)?;
                let total_sectors = self
                    .sectors
                    .checked_add(sectors)
                    .ok_or(Error::IntegerExhausted)?;
                for (lba, stored) in std::mem::take(&mut self.pending) {
                    if self.retain_image {
                        match stored {
                            Stored::Bytes(bytes) => self.image.replace(lba, bytes),
                            Stored::Frame(offset) => {
                                self.replayed.insert(lba, offset);
                            }
                        }
                    }
                }
                self.commands = commands;
                self.sectors = total_sectors;
                if self.anchor_pending {
                    self.anchor_command_ended = true;
                } else {
                    report.safe_offset = end_offset;
                    report.last_durable_sequence = frame.sequence;
                }
            }
            Record::GenerationEnd { reason } => {
                if !self.pending.is_empty() {
                    return Err(Error::GenerationInsideCommand);
                }
                if self.anchor_pending {
                    if !self.anchor_command_ended || reason != ClosingReason::RetentionAnchor {
                        return Err(Error::Anchor("missing synthetic command or anchor reason"));
                    }
                } else if reason == ClosingReason::RetentionAnchor {
                    return Err(Error::Anchor("anchor reason outside initial anchor"));
                }
                let next_generation = self
                    .generation
                    .checked_add(1)
                    .ok_or(Error::IntegerExhausted)?;
                report.generations.push(Generation {
                    id: self.generation,
                    reason,
                    end_offset,
                    commands: self.commands,
                    sectors: self.sectors,
                    last_sequence: frame.sequence,
                });
                report.last_closed_generation = Some(self.generation);
                report.safe_offset = end_offset;
                report.last_durable_sequence = frame.sequence;
                self.anchor_pending = false;
                self.commands = 0;
                self.sectors = 0;
                self.generation = next_generation;
            }
        }
        self.sequence = next_sequence;
        Ok(())
    }
}

/// Strict closed-history replay for retention. Both construction and readback
/// use the recovery scanner's grammar; unlike recovery, retention refuses any
/// invalid or open suffix. Only two current sparse states need coexist when
/// comparing all retained recovery points.
pub(crate) struct ClosedScan {
    state: State,
    pub(crate) report: VerificationReport,
    length: usize,
    offset: usize,
}

impl ClosedScan {
    pub(crate) fn new(source: &mut (impl Read + Seek), base: &VerifiedBase) -> io::Result<Self> {
        let length = usize::try_from(source.seek(SeekFrom::End(0))?)
            .map_err(|_| io::Error::other("journal offsets exceed address space"))?;
        source.seek(SeekFrom::Start(0))?;
        let mut bytes = [0; HEADER_LEN];
        source.read_exact(&mut bytes)?;
        let header = Header::decode_identity(&bytes, base.identity(), base.byte_len())
            .map_err(io::Error::other)?;
        let mut report = VerificationReport {
            header: Some(header.clone()),
            status: Status::Valid,
            generations: Vec::new(),
            unsealed_tip: None,
            safe_offset: 0,
            discarded_bytes: 0,
            last_durable_sequence: 0,
            last_closed_generation: None,
        };
        if header.anchor_generation == 0 {
            report.safe_offset = HEADER_LEN;
            report.last_closed_generation = Some(0);
        }
        Ok(Self {
            state: State::new(&header, base, base, Replay::Offsets),
            report,
            length,
            offset: HEADER_LEN,
        })
    }

    pub(crate) fn replacements<'a>(
        &'a self,
        frames: &'a dyn FrameSource,
    ) -> impl Iterator<Item = io::Result<(u64, Cow<'a, [u8; SECTOR_LEN]>)>> + 'a {
        self.state.image.replacements_from(frames)
    }

    pub(crate) fn next_generation(
        &mut self,
        source: &mut (impl Read + Seek),
        mut visit: impl FnMut(Frame) -> io::Result<()>,
    ) -> io::Result<bool> {
        // Resume at the scanner's boundary, independent of the reader's position.
        source.seek(SeekFrom::Start(self.offset as u64))?;
        while self.offset < self.length {
            let mut bytes = [0; FRAME_LEN];
            source.read_exact(&mut bytes)?;
            let frame = Frame::decode(&bytes).map_err(io::Error::other)?;
            let closed = matches!(frame.record, Record::GenerationEnd { .. });
            self.offset += FRAME_LEN;
            self.state
                .accept(frame.clone(), self.offset, &mut self.report)
                .map_err(io::Error::other)?;
            visit(frame)?;
            if closed {
                self.state.compact_replayed();
                return Ok(true);
            }
        }
        if self.state.anchor_pending || !self.state.pending.is_empty() || self.state.commands != 0 {
            return Err(io::Error::other(
                "retention requires a valid closed boundary",
            ));
        }
        Ok(false)
    }
}

/// An operation-local reader borrowed from retention, never an escaping file
/// descriptor. Both histories stay unchanged after their closed scans validate
/// each frame, so comparison can reread payloads without repeating their hashes.
pub(crate) struct ReaderFrames<'a, R>(pub(crate) RefCell<&'a mut R>);

impl<T: crate::store::ReadAt + ?Sized> FrameSource
    for ReaderFrames<'_, crate::store::Cursor<'_, T>>
{
    fn read_frame(&self, offset: u64, frame: &mut [u8; FRAME_LEN]) -> io::Result<()> {
        self.0.borrow_mut().read_frame_at(offset, frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_counters_never_wrap() {
        let base = [0; SECTOR_LEN];
        let header = Header::new(&base, 0).unwrap();
        let mut report = scan(&header.encode().unwrap(), &base, SECTOR_LEN as u64).report;
        let base = VerifiedBase::memory(&base);
        let mut state = State::new(&header, &base, &base, Replay::Copy);
        state.sequence = u64::MAX;
        let mut frame = Frame {
            sequence: u64::MAX,
            generation: 1,
            record: Record::GenerationEnd {
                reason: ClosingReason::Checkpoint,
            },
        };
        assert_eq!(
            state.accept(frame.clone(), 768, &mut report),
            Err(Error::IntegerExhausted)
        );
        state.sequence = 1;
        state.generation = u64::MAX;
        frame.sequence = 1;
        frame.generation = u64::MAX;
        assert_eq!(
            state.accept(frame, 768, &mut report),
            Err(Error::IntegerExhausted)
        );
        state.generation = 1;
        state.commands = u64::MAX;
        state
            .pending
            .insert(0, Stored::Bytes(Box::new([1; SECTOR_LEN])));
        let frame = Frame {
            sequence: 1,
            generation: 1,
            record: Record::CommandEnd { sectors: 1 },
        };
        assert_eq!(
            state.accept(frame.clone(), 768, &mut report),
            Err(Error::IntegerExhausted)
        );
        state.commands = 0;
        state.sectors = u64::MAX;
        assert_eq!(
            state.accept(frame, 768, &mut report),
            Err(Error::IntegerExhausted)
        );
    }
}
