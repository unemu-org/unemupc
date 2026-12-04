// SPDX-License-Identifier: AGPL-3.0-or-later
//! Record-backed durable journal lifecycle; persistent-media.md § Persist at command
//! completion, § Open and tail recovery and § Host errors and determinism.
//!
//! This is a disk-format service, not controller hardware. Assembly can adapt its
//! complete-sector batches to `device::SectorMedia` without exposing this status
//! channel to the controller. Reads consult sparse replacements, then the verified base.
//! No wall clock, worker thread or host failure becomes a guest input.
//!
//! The journal is kept in one record of the contract (`unemu_core_api::Record`,
//! core-contract.md §12.5): it reads the record, appends the frames of a
//! command and requests durability at command completion, cuts an invalid tail at mount,
//! creates a new journal by committing a replacement that holds only the header,
//! and rewrites retained history through a verified replacement. It opens no
//! file. File publication, paths and locking belong to the host adapter.
//! Tests measure ordering and recovery; physical durability assumes honest barriers.

use crate::durability::{DeferredSync, SyncProgress};
use crate::scan::scan_record_with_frames;
use crate::store::{io_error, Cursor};
use crate::{
    ClosingReason, Error, Frame, FrameSource, Header, Record, Refusal, SectorSource, SparseOverlay,
    Status, VerificationReport, VerifiedBase, FRAME_LEN, SECTOR_LEN,
};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::io;
use std::rc::Rc;
use unemu_core_api as contract;

/// A replacement supplied by a host adapter for one retention operation.
/// The callback changes storage only; all byte encoding and verification stays here.
pub type ReplaceRecord<'a> = dyn FnMut(&mut dyn contract::Record) -> Result<Box<dyn contract::Replacement + 'a>, contract::Error>
    + 'a;

/// First host output failure, retained independently of the mounted media.
/// A confirmed sequence is a successful barrier, not inferred crash survival.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{operation}: {message} (last confirmed sequence {last_confirmed_sequence})")]
pub struct SinkFailure {
    pub operation: &'static str,
    pub message: String,
    pub last_confirmed_sequence: u64,
}

/// Frontend-owned status, polled only at host cooperation/finalization boundaries.
/// Clones share a first-error latch; there is deliberately no clear operation.
#[derive(Clone, Debug, Default)]
pub struct SinkStatus(
    Rc<RefCell<Option<SinkFailure>>>,
    Rc<RefCell<Option<MaintenanceFailure>>>,
    Rc<RefCell<Option<Rc<dyn SyncProgress>>>>,
);

/// Retention failure after the guest generation was already synchronized.
/// Uncertain publication requires a fresh mount before further host appends.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("retention maintenance {state}: {message}", state = if *.uncertain { "completion uncertain; reopen required" } else { "failed before publication" })]
pub struct MaintenanceFailure {
    pub uncertain: bool,
    pub message: String,
    pub last_confirmed_sequence: u64,
}

impl SinkStatus {
    /// Record an immutable source failure through the existing host-only latch.
    pub fn latch_host_error(&self, operation: &'static str, message: String) {
        self.latch(SinkFailure {
            operation,
            message,
            last_confirmed_sequence: 0,
        });
    }

    pub fn maintenance_failure(&self) -> Option<MaintenanceFailure> {
        self.1.borrow().clone()
    }

    pub fn failure(&self) -> Option<SinkFailure> {
        if let Some(progress) = self.2.borrow().as_ref() {
            if let Some(failure) = progress.snapshot().1 {
                self.0.borrow_mut().get_or_insert(failure);
            }
        }
        self.0.borrow().clone()
    }

    /// Retain the first failure, including its confirmed sequence.
    pub fn latch(&self, failure: SinkFailure) -> SinkFailure {
        // A worker may have failed after the command's initial status check.
        self.failure();
        self.0.borrow_mut().get_or_insert(failure).clone()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Usage(contract::Error),
    #[error(transparent)]
    Host(#[from] SinkFailure),
    #[error(transparent)]
    Format(#[from] Error),
    #[error("journal recovery refused: {0:?}")]
    Refused(Refusal),
}

/// Sparse host media and its exclusive journal session.
///
/// The assembly adapter supplies in-range LBAs in controller transfer order.
/// Duplicate LBAs use their last bytes and last occurrence order; out-of-range
/// batches are ignored in full, matching the volatile media contract.
/// `finish` consumes the session; dropping without it drains durability and releases handles,
/// leaving complete commands to be recovered on the next mount. Retention runs
/// only after a synchronized close, under the same stable lock.
pub struct JournalMedia {
    image: SparseOverlay,
    // Drain and join before the record releases its stable lock.
    durability: Option<Box<dyn DeferredSync>>,
    record: Box<dyn contract::Record>,
    status: SinkStatus,
    sequence: u64,
    generation: u64,
    confirmed: u64,
    mount_report: VerificationReport,
    base: VerifiedBase,
    keep_generations: u32,
    closed_count: usize,
    session_wrote: bool,
}

impl JournalMedia {
    /// Enable host-only background command syncs after synchronous mount/recovery.
    /// Records without this optional capability keep synchronous command barriers.
    pub fn with_deferred_sync(
        mut self,
        handle: Box<dyn DeferredSync>,
    ) -> Result<Self, SinkFailure> {
        self.durability_barrier()?;
        self.confirmed = self.confirmed_sequence();
        drop(self.durability.take());
        handle.reset(self.confirmed);
        *self.status.2.borrow_mut() = Some(handle.progress());
        self.durability = Some(handle);
        Ok(self)
    }

    /// Drain all requested command durability before destructive host operations.
    pub fn durability_barrier(&self) -> Result<(), SinkFailure> {
        if let Some(worker) = &self.durability {
            worker.drain();
        }
        self.status.failure().map_or(Ok(()), Err)
    }

    /// Update the positive retention policy before execution.
    pub fn set_retention_policy(&mut self, keep: u32) {
        self.keep_generations = keep.max(1);
    }

    /// Set the positive assembly retention policy before executing the session.
    pub fn with_retention(mut self, keep_generations: u32) -> Self {
        self.keep_generations = keep_generations.max(1);
        self
    }

    /// Mount the journal kept in `record`, a record of the contract: a
    /// journal file supplied by the host, a buffer in memory or any record
    /// a front end's storage hands over. An empty record becomes a new journal
    /// whose header is committed through a replacement, so a journal with half
    /// a header never exists; a record with bytes is recovered exactly as a
    /// journal file is. The record is held until the session ends.
    ///
    /// Host failures are latched in `status`, named by the journal's step
    /// ("scan", "mount sync", "write", ...) with the record's message.
    pub fn open_record(
        record: Box<dyn contract::Record>,
        base: &VerifiedBase,
        geometry_length: u64,
        status: SinkStatus,
    ) -> Result<Self, OpenError> {
        base.check_unchanged().map_err(|e| {
            OpenError::Host(status.latch(SinkFailure {
                operation: "verify base",
                message: e.to_string(),
                last_confirmed_sequence: 0,
            }))
        })?;
        Self::check_open(base, geometry_length, &status)?;
        let host = |operation, error: contract::Error| {
            OpenError::Host(status.latch(SinkFailure {
                operation,
                message: error.to_string(),
                last_confirmed_sequence: 0,
            }))
        };
        let mut record = record;
        let created = record.size().map_err(|e| host("open", e))? == 0;
        if created {
            let header = base.identity().encode()?;
            let mut replacement = record
                .replace()
                .map_err(|e| host("create temporary header", e))?;
            replacement
                .append(&header)
                .map_err(|e| host("header write", e))?;
            replacement
                .commit()
                .map_err(|e| host("publish header", e))?;
        }
        Self::mount(record, base, geometry_length, status, created)
    }

    /// Inject a failing write sink after a successful real mount. This optional
    /// test seam lets consumers verify their boundary policy without process-wide
    /// resource limits or filesystem-specific quotas. Memory updates stay real.
    #[cfg(feature = "test-support")]
    pub fn with_failing_output(mut self) -> Self {
        self.record = Box::new(FailingAppends(self.record));
        self
    }

    /// Refuse a mount on a latched status or a base of another length, before
    /// any storage is touched.
    fn check_open(
        base: &VerifiedBase,
        geometry_length: u64,
        status: &SinkStatus,
    ) -> Result<(), OpenError> {
        if let Some(failure) = status.failure() {
            return Err(failure.into());
        }
        if base.identity().base_length != geometry_length {
            return Err(Error::GeometryLength.into());
        }
        Ok(())
    }

    /// Recover the journal in `record` and make it ready for appends: replay
    /// it, cut an invalid tail, confirm the surviving history with a barrier
    /// of our own, and seal an interrupted session.
    #[doc(hidden)]
    pub fn mount(
        record: Box<dyn contract::Record>,
        base: &VerifiedBase,
        geometry_length: u64,
        status: SinkStatus,
        created: bool,
    ) -> Result<Self, OpenError> {
        Self::mount_with_frames(record, base, geometry_length, status, created, None)
    }

    /// `mount`, keeping replayed sectors in the journal: `frames` reads the
    /// same journal as `record` through a handle of its own, and the overlay
    /// keeps frame offsets in place of sector copies. Sectors written by this
    /// session stay in memory. See persistent-media.md § Memory and hashing.
    #[doc(hidden)]
    pub fn mount_with_frames(
        mut record: Box<dyn contract::Record>,
        base: &VerifiedBase,
        geometry_length: u64,
        status: SinkStatus,
        created: bool,
        frames: Option<Rc<dyn FrameSource>>,
    ) -> Result<Self, OpenError> {
        let confirmed = Cell::new(0);
        let host = |operation, message: String| {
            OpenError::Host(status.latch(SinkFailure {
                operation,
                message,
                last_confirmed_sequence: confirmed.get(),
            }))
        };
        let scan = scan_record_with_frames(record.as_mut(), base, geometry_length, frames)
            .map_err(|e| host("scan", e.to_string()))?;
        let image = match scan.overlay {
            Some(image) => image,
            None => match scan.report.status {
                Status::Refused(ref refusal) => return Err(OpenError::Refused(refusal.clone())),
                _ => return Err(Error::HeaderLength.into()),
            },
        };
        let recovered_command = if scan.report.unsealed_tip.is_some() {
            scan.report.last_durable_sequence
        } else {
            scan.report
                .generations
                .iter()
                .rev()
                .find(|g| g.commands != 0)
                .map_or(0, |g| g.last_sequence - 1)
        };
        let mut sequence = scan.report.last_durable_sequence;
        let mut closed = scan.report.last_closed_generation.unwrap_or(0);
        if scan.report.discarded_bytes != 0 {
            record
                .truncate(scan.report.safe_offset as u64)
                .map_err(|e| host("recovery truncate", e.to_string()))?;
            record
                .sync()
                .map_err(|e| host("recovery sync", e.to_string()))?;
        }
        if !created && scan.report.discarded_bytes == 0 {
            // Confirm surviving history with our own barrier; file contents alone
            // cannot reveal whether a previous process acknowledged its sync.
            record
                .sync()
                .map_err(|e| host("mount sync", e.to_string()))?;
        }
        confirmed.set(recovered_command);
        // Appends go to the end of the record, which is the safe offset now.
        // For a journal file this asks the host for the length, which also
        // places the file's cursor there.
        let end = record
            .size()
            .map_err(|e| host("append seek", e.to_string()))?;
        if end != scan.report.safe_offset as u64 {
            return Err(host(
                "append seek",
                format!(
                    "record holds {end} bytes after recovery, expected {}",
                    scan.report.safe_offset
                ),
            ));
        }
        if let Some(seal) = scan.report.recovery_seal()? {
            // Do not publish a marker that prevents any subsequent session id.
            seal.generation
                .checked_add(1)
                .ok_or(Error::IntegerExhausted)?;
            seal.sequence
                .checked_add(1)
                .ok_or(Error::IntegerExhausted)?;
            record
                .append(&seal.encode()?)
                .map_err(|e| host("recovery seal", e.to_string()))?;
            record
                .sync()
                .map_err(|e| host("recovery seal sync", e.to_string()))?;
            sequence = seal.sequence;
            closed = seal.generation;
        }
        let generation = closed.checked_add(1).ok_or(Error::IntegerExhausted)?;
        sequence.checked_add(1).ok_or(Error::IntegerExhausted)?;
        Ok(Self {
            image,
            durability: None,
            record,
            status,
            sequence,
            generation,
            confirmed: confirmed.get(),
            closed_count: scan.report.generations.len()
                + usize::from(scan.report.unsealed_tip.is_some()),
            mount_report: scan.report,
            base: base.clone(),
            keep_generations: 10,
            session_wrote: false,
        })
    }

    /// Consume the session after an adapter has closed it through `close_with`.
    #[doc(hidden)]
    pub fn into_overlay(self) -> SparseOverlay {
        // The record, and with it the journal's lock, is released right after.
        self.image.seal_frames();
        self.image
    }

    /// The current frame sequence, including generation markers.
    #[doc(hidden)]
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The last command confirmed by a successful barrier.
    pub fn confirmed_sequence(&self) -> u64 {
        self.status
            .2
            .borrow()
            .as_ref()
            .map_or(self.confirmed, |p| p.snapshot().0)
    }

    /// Original read-only recovery evidence, including discarded byte count and
    /// interrupted tip. Successful open has already performed these actions.
    pub fn mount_report(&self) -> &VerificationReport {
        &self.mount_report
    }

    pub fn status(&self) -> SinkStatus {
        self.check_base();
        self.status.clone()
    }

    /// Check host integrity at frontend boundaries even without a sector read.
    pub fn check_base(&self) {
        if let Err(error) = self.base.check_unchanged() {
            self.status.latch(self.failure("base changed", error));
        }
    }

    /// Explicit full-image capture for small tools/tests. Mount, finish and
    /// maintenance use sector access instead, so disk size does not set their RAM use.
    pub fn image(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for lba in 0..self.byte_len().div_ceil(SECTOR_LEN as u64) {
            bytes.extend_from_slice(&self.read_sector(lba));
        }
        bytes.truncate(self.byte_len() as usize);
        bytes
    }

    pub fn byte_len(&self) -> u64 {
        self.image.byte_len()
    }
    pub fn written_sectors(&self) -> usize {
        self.image.written_sectors()
    }

    pub fn read_sector(&self, lba: u64) -> [u8; SECTOR_LEN] {
        match self.image.read_sector(lba) {
            Ok(bytes) => bytes,
            Err(error) => {
                let operation = crate::FrameReadError::operation(&error);
                self.status.latch(self.failure(operation, error));
                [0; SECTOR_LEN]
            }
        }
    }

    /// Bounded observation recovers readable neighbours through sector reads.
    /// Frame failures are latched immediately and their sectors remain zero;
    /// range-only limitations may retry without poisoning journal output.
    pub fn read_batch(&self, first_lba: u64, sectors: &mut [[u8; SECTOR_LEN]]) {
        if let Err(error) = self.image.read_batch(first_lba, sectors.as_flattened_mut()) {
            let failed_lba = crate::FrameReadError::failed_lba(&error);
            if failed_lba.is_some()
                || !matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::Unsupported
                )
            {
                let operation = crate::FrameReadError::operation(&error);
                self.status.latch(self.failure(operation, error));
            }
            // Retrying the failed frame could hide a transient host error.
            for (index, sector) in sectors.iter_mut().enumerate() {
                let lba = first_lba + index as u64;
                *sector = if Some(lba) == failed_lba {
                    [0; SECTOR_LEN]
                } else {
                    self.read_sector(lba)
                };
            }
        }
    }

    pub fn write_protected(&self) -> bool {
        false
    }

    fn in_range(&self, lba: u64) -> bool {
        lba < self.byte_len().div_ceil(SECTOR_LEN as u64)
    }

    /// Apply a completed nonempty command before attempting host output. The
    /// assembly adapter maps its sector records to these `(LBA, bytes)` pairs.
    /// Host failures have no result channel here and never undo memory writes.
    /// Malformed CMOS batches latch an error before touching memory or output.
    pub fn write_batch(&mut self, sectors: &[(u64, [u8; SECTOR_LEN])]) {
        if sectors.is_empty() || sectors.iter().any(|(lba, _)| !self.in_range(*lba)) {
            return;
        }
        if self.base.byte_len() == 64
            && sectors
                .iter()
                .any(|(_, bytes)| !crate::codec::valid_nvram_block(&self.read_sector(0), bytes))
        {
            self.status
                .latch(self.failure("write", "NVRAM immutable bytes or padding"));
            return;
        }
        if let Err(error) = self.base.check_unchanged() {
            self.status.latch(self.failure("base changed", error));
            return;
        }
        self.session_wrote = true;
        for (lba, bytes) in sectors {
            self.image.replace(*lba, Box::new(*bytes));
        }
        if self.status.failure().is_some() {
            return;
        }
        if let Some(failure) = self.status.maintenance_failure().filter(|f| f.uncertain) {
            self.status
                .latch(self.failure("journal appends disabled", failure));
            return;
        }
        let mut seen = BTreeSet::new();
        let mut replacements: Vec<_> = sectors
            .iter()
            .rev()
            .filter(|(lba, _)| seen.insert(*lba))
            .collect();
        replacements.reverse();
        let result = (|| {
            self.reserve(replacements.len() as u64 + 1)?;
            for (lba, bytes) in &replacements {
                self.append(Record::Sector {
                    lba: *lba,
                    bytes: Box::new(*bytes),
                })?;
            }
            self.append(Record::CommandEnd {
                sectors: replacements.len() as u64,
            })?;
            self.sync(true)
        })();
        if let Err(failure) = result {
            self.status.latch(failure);
        }
    }

    /// Caller must be at a completed machine service boundary. Empty generations
    /// are intentional recovery points; no automatic checkpoint cadence exists.
    pub fn checkpoint(&mut self) -> Result<(), SinkFailure> {
        self.close_generation(ClosingReason::Checkpoint)
    }

    /// Explicit successful session termination. On execution failure, drop the
    /// media instead so recovery can identify its commands as interrupted.
    /// A session with no writes since mount synchronizes without adding history.
    pub fn finish(self) -> Result<(), SinkFailure> {
        self.finish_overlay().map(|_| ())
    }

    /// Release the writer and lock while moving readable media to the owner.
    pub fn finish_overlay(self) -> Result<SparseOverlay, SinkFailure> {
        let (overlay, result) = self.finish_readable();
        result.map(|()| overlay)
    }

    /// Preserve readable completed writes even when the closing barrier fails.
    pub fn finish_readable(mut self) -> (SparseOverlay, Result<(), SinkFailure>) {
        let result = self.close_generation(ClosingReason::SessionEnd);
        (self.into_overlay(), result)
    }

    fn close_generation(&mut self, reason: ClosingReason) -> Result<(), SinkFailure> {
        self.close_with(reason, &mut |record| record.replace())
    }

    /// Close a generation using the supplied replacement factory for retention.
    /// A file adapter can inject its host operations without putting them in the journal.
    pub fn close_with<'a>(
        &mut self,
        reason: ClosingReason,
        replace: &mut ReplaceRecord<'a>,
    ) -> Result<(), SinkFailure> {
        self.durability_barrier()?;
        if let Err(error) = self.base.check_unchanged() {
            return Err(self.status.latch(self.failure("base changed", error)));
        }
        if let Some(failure) = self.status.maintenance_failure().filter(|f| f.uncertain) {
            return Err(self.failure("retention", failure));
        }
        if let Some(failure) = self.status.failure() {
            return Err(failure);
        }
        if reason == ClosingReason::SessionEnd && !self.session_wrote {
            return self
                .sync(false)
                .map_err(|failure| self.status.latch(failure));
        }
        let result = (|| {
            self.reserve(1)?;
            let next = self
                .generation
                .checked_add(1)
                .ok_or_else(|| self.failure("generation", Error::IntegerExhausted))?;
            self.append(Record::GenerationEnd { reason })?;
            self.sync(false)?;
            self.generation = next;
            Ok(())
        })();
        result.map_err(|failure| self.status.latch(failure))?;
        self.closed_count += 1;
        if self.closed_count > self.keep_generations as usize {
            let _ = self.prune_with(replace);
        }
        if reason == ClosingReason::Checkpoint {
            if let Some(failure) = self.status.maintenance_failure().filter(|f| f.uncertain) {
                self.status
                    .latch(self.failure("journal appends disabled", failure));
            }
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn prune_with<'a>(&mut self, replace: &mut ReplaceRecord<'a>) -> Result<(), SinkFailure> {
        if self.status.failure().is_some() {
            return Ok(());
        }
        self.durability_barrier()?;
        // A failed temporary-write rollback poisons the record before commit too.
        let uncertain = Cell::new(false);
        let storage_error = |error: contract::Error| {
            if error.kind == contract::ErrorKind::StorageUncertain {
                uncertain.set(true);
            }
            io_error(error)
        };
        let result = (|| -> io::Result<()> {
            let base = self.base.read_batch()?;
            let length = self.record.size().map_err(storage_error)?;
            // Refuse an open boundary before creating a temporary. Full grammar
            // and checksum validation still follows over the entire source.
            let mut last = [0; FRAME_LEN];
            let last_offset = length
                .checked_sub(FRAME_LEN as u64)
                .ok_or_else(|| io::Error::other("retention requires a valid closed boundary"))?;
            self.record
                .read_at(last_offset, &mut last)
                .map_err(storage_error)?;
            if !matches!(
                Frame::decode(&last).map_err(io::Error::other)?.record,
                Record::GenerationEnd { .. }
            ) {
                return Err(io::Error::other(
                    "retention requires a valid closed boundary",
                ));
            }
            let discard = self
                .closed_count
                .checked_sub(self.keep_generations as usize)
                .ok_or_else(|| io::Error::other("retention requires enough closed generations"))?;
            let mut replacement = replace(self.record.as_mut()).map_err(storage_error)?;
            let mut reader = Cursor::new(self.record.as_mut())?;
            let mut old = crate::scan::ClosedScan::new(&mut reader, &base)?;
            let mut sequence = 0;
            // Bound temporary write overhead without publishing buffered bytes or
            // weakening the complete readback before the commit barriers.
            const CHUNK_LEN: usize = (1024 * 1024 / FRAME_LEN) * FRAME_LEN;
            let mut chunk = Vec::with_capacity(CHUNK_LEN);
            let mut emit = |record,
                            generation,
                            replacement: &mut dyn contract::Replacement|
             -> io::Result<()> {
                sequence += 1;
                if chunk.len() == CHUNK_LEN {
                    replacement.append(&chunk).map_err(storage_error)?;
                    chunk.clear();
                }
                chunk.extend_from_slice(
                    &Frame {
                        sequence,
                        generation,
                        record,
                    }
                    .encode()
                    .map_err(io::Error::other)?,
                );
                Ok(())
            };
            let mut new_header = None;
            // The validated frame is still in memory here. Re-encoding it needs
            // its new sequence checksum, but no second source decode/hash.
            loop {
                let copying = new_header.is_some();
                if !old.next_generation(&mut reader, |frame| {
                    if copying {
                        emit(frame.record, frame.generation, replacement.as_mut())?;
                    }
                    Ok(())
                })? {
                    break;
                }
                if old.report.generations.len() == discard + 1 {
                    let anchor = old.report.generations[discard].id;
                    let header = Header {
                        anchor_generation: anchor,
                        ..base.identity().clone()
                    }
                    .encode()
                    .map_err(io::Error::other)?;
                    replacement.append(&header).map_err(storage_error)?;
                    new_header = Some(header);
                    let mut sectors = 0;
                    let frames = crate::scan::ReaderFrames(RefCell::new(&mut reader));
                    for replacement_sector in old.replacements(&frames) {
                        let (lba, bytes) = replacement_sector?;
                        if *bytes != base.read_sector(lba)? {
                            emit(
                                Record::Sector {
                                    lba,
                                    bytes: Box::new(*bytes),
                                },
                                anchor,
                                replacement.as_mut(),
                            )?;
                            sectors += 1;
                        }
                    }
                    emit(Record::CommandEnd { sectors }, anchor, replacement.as_mut())?;
                    emit(
                        Record::GenerationEnd {
                            reason: ClosingReason::RetentionAnchor,
                        },
                        anchor,
                        replacement.as_mut(),
                    )?;
                }
            }
            if old.report.generations.len() != self.closed_count {
                return Err(io::Error::other("retention source history changed"));
            }
            let new_header =
                new_header.ok_or_else(|| io::Error::other("retention anchor missing"))?;
            drop(old);
            drop(reader);
            if !chunk.is_empty() {
                replacement.append(&chunk).map_err(storage_error)?;
            }

            // Read back only after ALL writes. Replay the source alongside the
            // replacement, retaining just two sparse states. Comparing each
            // closed point catches an omitted sector even if a later command
            // overwrites it; a final-image-only check cannot do that.
            let mut before_reader = Cursor::new(self.record.as_mut())?;
            let mut before = crate::scan::ClosedScan::new(&mut before_reader, &base)?;
            let mut after_reader = Cursor::new(replacement.as_mut())?;
            let mut after = crate::scan::ClosedScan::new(&mut after_reader, &base)?;
            while before.next_generation(&mut before_reader, |_| Ok(()))? {
                if before.report.generations.len() <= discard {
                    continue;
                }
                if !after
                    .next_generation(&mut after_reader, |_| Ok(()))
                    .map_err(|error| {
                        io::Error::other(format!("retention state verification failed: {error}"))
                    })?
                    || !equivalent(
                        after.replacements(&crate::scan::ReaderFrames(RefCell::new(
                            &mut after_reader,
                        ))),
                        before.replacements(&crate::scan::ReaderFrames(RefCell::new(
                            &mut before_reader,
                        ))),
                        &base,
                    )?
                {
                    return Err(io::Error::other("retention state verification failed"));
                }
                let original = before
                    .report
                    .generations
                    .last()
                    .ok_or_else(|| io::Error::other("missing source generation"))?;
                let rewritten = after
                    .report
                    .generations
                    .last()
                    .ok_or_else(|| io::Error::other("missing replacement generation"))?;
                let reason = if after.report.generations.len() == 1 {
                    ClosingReason::RetentionAnchor
                } else {
                    original.reason
                };
                if rewritten.id != original.id || rewritten.reason != reason {
                    return Err(io::Error::other("retention history verification failed"));
                }
            }
            if before.report.generations.len() != self.closed_count
                || after.next_generation(&mut after_reader, |_| Ok(()))?
                || after.report.generations.len() != self.keep_generations as usize
            {
                return Err(io::Error::other("retention history verification failed"));
            }
            let check = after.report;
            drop(after_reader);
            // The batch view omits per-sector metadata checks. The original
            // descriptor is checked again before any publication barrier.
            self.base.check_unchanged()?;
            let new_length = replacement.size().map_err(storage_error)?;
            // A commit that fails after its new contents are in place leaves the
            // record holding them: their numbers count from then on. Reads
            // still work after an uncertain failure, so the record itself
            // says which contents it holds: the new ones have the new length
            // and the new anchor in their header, which the old ones cannot
            // have, as the anchor is a generation the old history retained.
            let committed = replacement.commit();
            if let Err(error) = &committed {
                uncertain.set(error.kind == contract::ErrorKind::StorageUncertain);
                if !(uncertain.get() && self.holds(new_length, &new_header)) {
                    return committed.map_err(storage_error);
                }
            }
            self.sequence = check.last_durable_sequence;
            self.confirmed = check
                .generations
                .iter()
                .rev()
                .find(|g| g.commands != 0)
                .map_or(0, |g| g.last_sequence - 1);
            if let Some(worker) = &self.durability {
                worker.reset(self.confirmed);
            }
            self.closed_count = check.generations.len();
            committed.map_err(storage_error)
        })();
        // Resolve an uncertain length even after a failed rewrite. Appends use
        // positional offsets and never depend on a scan's cursor.
        let seek = self.record.size();
        if seek.is_err() {
            uncertain.set(true);
        }
        match result.and(seek.map(|_| ()).map_err(storage_error)) {
            Ok(()) => {
                *self.status.1.borrow_mut() = None;
                Ok(())
            }
            Err(error) => {
                let failure = MaintenanceFailure {
                    uncertain: uncertain.get(),
                    message: error.to_string(),
                    last_confirmed_sequence: self.confirmed_sequence(),
                };
                *self.status.1.borrow_mut() = Some(failure.clone());
                let host = self.failure("retention", failure);
                Err(host)
            }
        }
    }

    /// Whether the record now holds `length` bytes that start with `header`.
    /// A record that cannot be read is taken to hold its old contents.
    fn holds(&mut self, length: u64, header: &[u8]) -> bool {
        let mut start = vec![0; header.len()];
        self.record.size().is_ok_and(|size| size == length)
            && self.record.read_at(0, &mut start).is_ok()
            && start == header
    }

    fn reserve(&self, frames: u64) -> Result<(), SinkFailure> {
        // The scanner needs a representable next sequence even at a clean EOF.
        self.sequence
            .checked_add(frames)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| self.failure("sequence", Error::IntegerExhausted))?;
        Ok(())
    }

    fn append(&mut self, record: Record) -> Result<(), SinkFailure> {
        let sequence = self.sequence + 1;
        let bytes = Frame {
            sequence,
            generation: self.generation,
            record,
        }
        .encode()
        .map_err(|e| self.failure("encode", e))?;
        self.record
            .append(&bytes)
            .map_err(|e| self.failure("write", e))?;
        self.sequence = sequence;
        Ok(())
    }

    fn sync(&mut self, command: bool) -> Result<(), SinkFailure> {
        if command {
            if let Some(worker) = &self.durability {
                worker.request(self.sequence);
                return self.status.failure().map_or(Ok(()), Err);
            }
        }
        self.durability_barrier()?;
        self.record
            .sync()
            .map_err(|e| self.failure("command/end sync", e))?;
        if command {
            self.confirmed = self.sequence;
        }
        Ok(())
    }

    fn failure(&self, operation: &'static str, error: impl std::fmt::Display) -> SinkFailure {
        SinkFailure {
            operation,
            message: error.to_string(),
            last_confirmed_sequence: self.confirmed_sequence(),
        }
    }
}

fn equivalent<'a>(
    mut a_items: impl Iterator<Item = io::Result<(u64, Cow<'a, [u8; SECTOR_LEN]>)>>,
    mut b_items: impl Iterator<Item = io::Result<(u64, Cow<'a, [u8; SECTOR_LEN]>)>>,
    base: &VerifiedBase,
) -> io::Result<bool> {
    // A restore may be present in only one map. Read its missing value from
    // the operation's batch base, never through an overlay's mounted parent.
    let mut a_next = a_items.next().transpose()?;
    let mut b_next = b_items.next().transpose()?;
    loop {
        // Which sides advance: decided while borrowing, applied after.
        let (advance_a, advance_b) = match (&a_next, &b_next) {
            (None, None) => break,
            (Some((a_lba, a_bytes)), Some((b_lba, b_bytes))) if a_lba == b_lba => {
                if a_bytes != b_bytes {
                    return Ok(false);
                }
                (true, true)
            }
            (Some((a_lba, a_bytes)), Some((b_lba, _))) if a_lba < b_lba => {
                if **a_bytes != base.read_sector(*a_lba)? {
                    return Ok(false);
                }
                (true, false)
            }
            (_, Some((b_lba, b_bytes))) => {
                if **b_bytes != base.read_sector(*b_lba)? {
                    return Ok(false);
                }
                (false, true)
            }
            (Some((a_lba, a_bytes)), None) => {
                if **a_bytes != base.read_sector(*a_lba)? {
                    return Ok(false);
                }
                (true, false)
            }
        };
        if advance_a {
            a_next = a_items.next().transpose()?;
        }
        if advance_b {
            b_next = b_items.next().transpose()?;
        }
    }
    base.check_unchanged()?;
    Ok(true)
}

/// The test seam of `with_failing_output`: every append fails, as a host
/// write that runs out of space does; everything else reaches the record.
#[cfg(feature = "test-support")]
struct FailingAppends(Box<dyn contract::Record>);

#[cfg(feature = "test-support")]
impl contract::Record for FailingAppends {
    fn size(&self) -> Result<u64, contract::Error> {
        self.0.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), contract::Error> {
        self.0.read_at(offset, buf)
    }
    fn append(&mut self, _bytes: &[u8]) -> Result<(), contract::Error> {
        Err(contract::Error::new(
            contract::ErrorKind::StorageUncertain,
            "injected journal output failure",
        ))
    }
    fn truncate(&mut self, size: u64) -> Result<(), contract::Error> {
        self.0.truncate(size)
    }
    fn sync(&mut self) -> Result<(), contract::Error> {
        self.0.sync()
    }
    fn replace(&mut self) -> Result<Box<dyn contract::Replacement>, contract::Error> {
        self.0.replace()
    }
}

#[cfg(test)]
mod comparison_tests {
    use super::*;

    #[test]
    fn equivalence_uses_ordered_replacements_and_the_supplied_batch_base() {
        #[derive(Clone)]
        struct CountingBase {
            checks: Rc<Cell<usize>>,
            reads: Rc<Cell<usize>>,
            batch: bool,
        }
        impl SectorSource for CountingBase {
            fn byte_len(&self) -> u64 {
                4096 * SECTOR_LEN as u64
            }
            fn check_unchanged(&self) -> io::Result<()> {
                if !self.batch {
                    self.checks.set(self.checks.get() + 1);
                }
                Ok(())
            }
            fn read_sector(&self, _: u64) -> io::Result<[u8; SECTOR_LEN]> {
                self.check_unchanged()?;
                self.reads.set(self.reads.get() + 1);
                Ok([0; SECTOR_LEN])
            }
            fn read_batch(&self) -> Option<Rc<dyn SectorSource>> {
                Some(Rc::new(Self {
                    batch: true,
                    ..self.clone()
                }))
            }
        }
        let source = CountingBase {
            checks: Rc::new(Cell::new(0)),
            reads: Rc::new(Cell::new(0)),
            batch: false,
        };
        let base = VerifiedBase::from_verified_source(
            Rc::new(source.clone()),
            Header::new(&vec![0; 4096 * SECTOR_LEN], 0).unwrap(),
        )
        .unwrap();
        let mut a = SparseOverlay::new(Rc::new(base.clone()));
        let mut b = SparseOverlay::new(Rc::new(base.clone()));
        for lba in 0..4096 {
            if lba != 4095 {
                a.replace(lba, Box::new([0x55; SECTOR_LEN]));
            }
            if lba != 1 {
                b.replace(lba, Box::new([0x55; SECTOR_LEN]));
            }
        }
        // Both directions must accept explicit restores omitted by an anchor.
        a.replace(1, Box::new([0; SECTOR_LEN]));
        b.replace(4095, Box::new([0; SECTOR_LEN]));
        let batch = base.read_batch().unwrap();
        source.checks.set(0);
        assert!(equivalent(a.replacements(), b.replacements(), &batch).unwrap());
        assert_eq!(source.checks.get(), 0);
        assert_eq!(source.reads.get(), 2);
        b.replace(2048, Box::new([0x66; SECTOR_LEN]));
        assert!(!equivalent(a.replacements(), b.replacements(), &batch).unwrap());
    }
}
