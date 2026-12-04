// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host journal ownership for NEC µPD765 media (WRITE DATA, N=2), ATA-2 §7
//! WRITE SECTORS / WRITE MULTIPLE (512-byte sectors), and
//! Motorola MC146818 general RAM (0Eh–3Fh, excluding the transient AT shutdown
//! byte 0Fh). See `backlog/docs/design/persistent-media.md`, §Integration and
//! §Host errors and determinism. Only frontend boundaries observe host errors.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use device::{SectorMedia, SectorWrite};
use journal::{
    SectorSource, SinkFailure, SinkStatus, SparseOverlay, VerificationReport, VerifiedBase,
};

use crate::mount::{DiskBase, Mount, MountError};
use crate::{ConfigError, MachineConfig, WriteMode};

/// What a removable medium needs to open its journal again at each insert:
/// the machine's mount, the journal's key in it and the medium's base.
struct Remount {
    mount: Rc<dyn Mount>,
    path: PathBuf,
    base: DiskBase,
}

enum Session {
    Active(Box<dyn journal::JournalSession>),
    Finished(SparseOverlay, SinkStatus),
    Empty,
}

/// One medium's persistence failure, identifying a drive or CMOS RAM.
#[derive(Debug, thiserror::Error)]
#[error("{} persistence: {source}", if *.nvram { "NVRAM".into() } else { format!("drive {}", .drive_index) })]
pub struct PersistenceError {
    /// Drive configuration index, or RTC device configuration index for NVRAM.
    pub drive_index: usize,
    /// This failure belongs to CMOS rather than a drive.
    pub nvram: bool,
    #[source]
    pub source: SinkFailure,
}

/// Frontend ownership of a journal session. Call `finish` only after successful
/// execution; dropping this handle never writes a clean generation marker.
#[must_use = "journal sessions must be checked and explicitly finished"]
pub struct PersistenceHandle {
    /// Drive configuration index, or RTC device configuration index for NVRAM.
    pub drive_index: usize,
    /// Validated closed-generation retention setting (including the anchor).
    pub keep_generations: u32,
    pub(crate) ata_index: Option<usize>,
    session: Rc<RefCell<Session>>,
    status: SinkStatus,
    maintenance: Option<journal::MaintenanceFailure>,
    report: VerificationReport,
    nvram: Option<devices::cmos_rtc::NvramStore>,
    remount: Option<Remount>,
    ejected: bool,
    pub floppy: Option<(crate::DeviceId, u8, usize)>,
}

impl PersistenceHandle {
    /// Open the journal that `mount` keeps under `path` over `base`, and
    /// replay it. The mount supplies the session and its publication policy.
    pub fn mount_journal(
        drive_index: usize,
        mount: &dyn Mount,
        path: &Path,
        base: &DiskBase,
        geometry_length: u64,
        keep_generations: u32,
    ) -> Result<(Self, Box<dyn SectorMedia>), crate::AssemblyError> {
        let status = SinkStatus::default();
        let store = match mount.journal(path) {
            Ok(store) => store,
            Err(MountError::Config(error)) => return Err(error.into()),
            Err(MountError::Host(error)) => {
                return Err(crate::AssemblyError::Journal {
                    drive_index,
                    source: journal::OpenError::Host(SinkFailure {
                        operation: "open journal record",
                        message: error.to_string(),
                        last_confirmed_sequence: 0,
                    }),
                })
            }
        };
        let mut journal = store
            .open(base, geometry_length, status.clone())
            .map_err(|source| crate::AssemblyError::Journal {
                drive_index,
                source,
            })?;
        journal.set_retention(keep_generations);
        let report = journal.mount_report().clone();
        let session = Rc::new(RefCell::new(Session::Active(journal)));
        let adapter = Box::new(JournalAdapter(session.clone()));
        Ok((
            Self {
                drive_index,
                keep_generations,
                ata_index: None,
                session,
                status,
                maintenance: None,
                report,
                nvram: None,
                remount: None,
                ejected: false,
                floppy: None,
            },
            adapter,
        ))
    }

    pub fn prepare_mounted(
        drive_index: usize,
        mount: Rc<dyn Mount>,
        path: &Path,
        base: DiskBase,
        keep_generations: u32,
    ) -> (Self, Box<dyn SectorMedia>) {
        let session = Rc::new(RefCell::new(Session::Empty));
        let status = SinkStatus::default();
        let adapter = Box::new(JournalAdapter(session.clone()));
        let handle = Self {
            drive_index,
            keep_generations,
            ata_index: None,
            session,
            status,
            maintenance: None,
            report: journal::scan(&[], &[], 0).report,
            nvram: None,
            remount: Some(Remount {
                mount,
                path: path.into(),
                base,
            }),
            ejected: true,
            floppy: None,
        };
        (handle, adapter)
    }

    pub fn insert(&mut self) -> Result<(), crate::AssemblyError> {
        let Some(remount) = &self.remount else {
            return Ok(());
        };
        self.check().map_err(|e| {
            crate::AssemblyError::Config(ConfigError::Journal {
                drive_index: self.drive_index,
                message: e.to_string(),
            })
        })?;
        let (mounted, _) = Self::mount_journal(
            self.drive_index,
            remount.mount.as_ref(),
            &remount.path,
            &remount.base,
            remount.base.len(),
            self.keep_generations,
        )?;
        let state = std::mem::replace(&mut *mounted.session.borrow_mut(), Session::Empty);
        *self.session.borrow_mut() = state;
        self.maintenance = self.maintenance_failure();
        self.status = mounted.status;
        self.report = mounted.report;
        self.ejected = false;
        Ok(())
    }

    pub fn eject(
        &mut self,
        machine: &mut machine::Machine<cpu::X86JitCpu>,
    ) -> Result<(), PersistenceError> {
        self.finish(machine)?;
        self.ejected = true;
        Ok(())
    }

    /// Reopen a removable session consumed by a failed closing attempt.
    /// The caller must first classify the host error as recoverable; uncertain
    /// storage errors require terminating the running machine instead.
    pub fn restore_failed_eject(&mut self) -> Result<(), crate::AssemblyError> {
        if self.remount.is_some()
            && !self.ejected
            && matches!(*self.session.borrow(), Session::Finished(..))
        {
            self.status = SinkStatus::default();
            self.insert()?;
        }
        Ok(())
    }

    pub(crate) fn cancel_insert(&mut self) {
        *self.session.borrow_mut() = Session::Empty;
        self.ejected = true;
    }

    pub(crate) fn mount_nvram(
        device_index: usize,
        mount: &dyn Mount,
        path: &Path,
        base: &[u8; 64],
        keep_generations: u32,
        origin: Option<&Rc<dyn std::any::Any>>,
        rtc: &mut devices::CmosRtc,
    ) -> Result<Self, crate::AssemblyError> {
        let (mut handle, _) = VerifiedBase::from_bytes(base)
            .map_err(|source| crate::AssemblyError::Journal {
                drive_index: device_index,
                source: source.into(),
            })
            .and_then(|base| {
                Self::mount_journal(
                    device_index,
                    mount,
                    path,
                    &DiskBase::from(base).with_origin(origin.cloned()),
                    64,
                    keep_generations,
                )
            })
            .map_err(|error| match error {
                crate::AssemblyError::Journal { source, .. } => {
                    crate::AssemblyError::NvramJournal { source }
                }
                other => other,
            })?;
        let mut bytes = [0; 64];
        if let Session::Active(journal) = &*handle.session.borrow() {
            bytes[14..].copy_from_slice(&journal.read_sector(0)[14..64]);
        }
        // Clock, alarm and control registers belong to the RTC model on each run.
        *rtc = std::mem::take(rtc).with_general_nvram(std::array::from_fn(|i| bytes[14 + i]));
        handle.nvram = Some(rtc.nvram_store());
        Ok(handle)
    }

    /// Human-readable owner used by frontend diagnostics.
    pub fn owner(&self) -> String {
        if self.nvram.is_some() {
            "NVRAM".into()
        } else {
            format!("drive {}", self.drive_index)
        }
    }

    /// The IBM PC AT Technical Reference, CMOS shutdown status byte, assigns
    /// 0Fh to the live reset protocol; it must not become persistent setup data.
    fn persist_nvram(&self) -> Result<(), PersistenceError> {
        let Some(store) = &self.nvram else {
            return Ok(());
        };
        let bytes = store.snapshot();
        if let Session::Active(journal) = &mut *self.session.borrow_mut() {
            if journal.read_sector(0)[14] != bytes[0]
                || journal.read_sector(0)[16..64] != bytes[2..]
            {
                let mut block = journal.read_sector(0);
                block[14] = bytes[0];
                block[16..64].copy_from_slice(&bytes[2..]);
                journal.write_batch(&[(0, block)]);
            }
        }
        self.check()
    }

    /// Inject host write failures while retaining real in-memory media updates.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_output(&mut self) {
        let mut session = self.session.borrow_mut();
        let Session::Active(journal) = std::mem::replace(&mut *session, Session::Empty) else {
            panic!("active session required")
        };
        *session = Session::Active(journal.fail_output());
    }

    /// Inject retention publication failures without altering guest commands.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_retention(&mut self, operation: &'static str) {
        let mut session = self.session.borrow_mut();
        let Session::Active(journal) = std::mem::replace(&mut *session, Session::Empty) else {
            panic!("active session required")
        };
        *session = Session::Active(journal.fail_retention(operation));
    }

    /// First latched host error; the guest never observes this channel.
    pub fn status(&self) -> Option<SinkFailure> {
        match &*self.session.borrow() {
            Session::Active(journal) => journal.check_base(),
            Session::Finished(overlay, status) => {
                if let Err(error) = overlay.check_unchanged() {
                    status.latch_host_error("base changed", error.to_string());
                }
            }
            Session::Empty => {}
        }
        self.status.failure()
    }

    /// First maintenance diagnostic, retained across removable remounts and
    /// separate from the guest-command error latch.
    pub fn maintenance_failure(&self) -> Option<journal::MaintenanceFailure> {
        self.maintenance
            .clone()
            .or_else(|| self.status.maintenance_failure())
    }

    /// Recovery evidence from before mount repaired or sealed the tip.
    pub fn mount_report(&self) -> &VerificationReport {
        &self.report
    }

    /// Report the first latched host error without changing guest-visible state.
    pub fn check(&self) -> Result<(), PersistenceError> {
        self.status().map_or(Ok(()), |source| {
            Err(PersistenceError {
                drive_index: self.drive_index,
                nvram: self.nvram.is_some(),
                source,
            })
        })
    }

    pub fn check_running(&self) -> Result<(), PersistenceError> {
        self.check()?;
        if !self.ejected && matches!(*self.session.borrow(), Session::Finished(..)) {
            return Err(PersistenceError {
                drive_index: self.drive_index,
                nvram: self.nvram.is_some(),
                source: SinkFailure {
                    operation: "run",
                    message: "session already finished".into(),
                    last_confirmed_sequence: 0,
                },
            });
        }
        Ok(())
    }

    /// Append changed CMOS RAM before the guest CPU reset, without closing its
    /// session generation. Host-paced run boundaries only check error latches.
    pub fn before_cpu_reset(&self) -> Result<(), PersistenceError> {
        self.check_running()?;
        self.persist_nvram()
    }

    /// Flush this ATA controller's completed sectors before closing a generation.
    /// Supply the owning assembly's machine; ordinary run stops must not flush.
    /// For CMOS, only validate the session: its generation closes at finish.
    pub fn checkpoint(
        &mut self,
        machine: &mut machine::Machine<cpu::X86JitCpu>,
    ) -> Result<(), PersistenceError> {
        flush_ata(machine, std::slice::from_ref(self));
        self.check()?;
        if self.nvram.is_some() && matches!(*self.session.borrow(), Session::Active(_)) {
            return Ok(());
        }
        match &mut *self.session.borrow_mut() {
            Session::Active(journal) => journal.checkpoint().map_err(|source| PersistenceError {
                drive_index: self.drive_index,
                nvram: self.nvram.is_some(),
                source,
            }),
            Session::Finished(..) | Session::Empty => Err(PersistenceError {
                drive_index: self.drive_index,
                nvram: self.nvram.is_some(),
                source: SinkFailure {
                    operation: "checkpoint",
                    message: "session already finished".into(),
                    last_confirmed_sequence: 0,
                },
            }),
        }
    }

    /// Flush this ATA controller's completed sectors and explicitly finish once.
    /// Supply the owning assembly's machine, after successful execution only.
    /// Readable bytes remain available for capture; the sink releases its lock
    /// only after attempting the closing marker. Partial sectors are excluded.
    pub fn finish(
        &mut self,
        machine: &mut machine::Machine<cpu::X86JitCpu>,
    ) -> Result<(), PersistenceError> {
        flush_ata(machine, std::slice::from_ref(self));
        self.check()?;
        self.ejected = false;
        self.persist_nvram()?;
        let mut session = self.session.borrow_mut();
        if !matches!(*session, Session::Active(_)) {
            return Ok(());
        }
        let old = std::mem::replace(&mut *session, Session::Empty);
        if let Session::Active(journal) = old {
            let (overlay, result) = journal.finish_readable();
            *session = Session::Finished(overlay, self.status.clone());
            result.map_err(|source| PersistenceError {
                drive_index: self.drive_index,
                nvram: self.nvram.is_some(),
                source,
            })?;
        }
        Ok(())
    }
}

struct JournalAdapter(Rc<RefCell<Session>>);

impl SectorMedia for JournalAdapter {
    fn sector_count(&self) -> u64 {
        match &*self.0.borrow() {
            Session::Active(journal) => journal.byte_len() / 512,
            Session::Finished(image, _) => image.byte_len() / 512,
            Session::Empty => 0,
        }
    }

    fn read_sector(&self, lba: u64) -> [u8; 512] {
        match &*self.0.borrow() {
            Session::Active(journal) => journal.read_sector(lba),
            Session::Finished(image, status) => image.read_sector(lba).unwrap_or_else(|error| {
                status.latch_host_error(
                    journal::FrameReadError::operation(&error),
                    error.to_string(),
                );
                [0; 512]
            }),
            Session::Empty => [0; 512],
        }
    }

    fn read_batch(&self, first_lba: u64, sectors: &mut [[u8; 512]]) {
        match &*self.0.borrow() {
            Session::Active(journal) => {
                journal.read_batch(first_lba, sectors);
            }
            Session::Finished(image, status) => {
                if let Err(error) = image.read_batch(first_lba, sectors.as_flattened_mut()) {
                    let failed_lba = journal::FrameReadError::failed_lba(&error);
                    if failed_lba.is_some()
                        || !matches!(
                            error.kind(),
                            std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::InvalidInput
                                | std::io::ErrorKind::Unsupported
                        )
                    {
                        status.latch_host_error(
                            journal::FrameReadError::operation(&error),
                            error.to_string(),
                        );
                    }
                    // A retry must not turn a failed frame into successful bytes.
                    for (index, sector) in sectors.iter_mut().enumerate() {
                        let lba = first_lba + index as u64;
                        *sector = if Some(lba) == failed_lba {
                            [0; 512]
                        } else {
                            self.read_sector(lba)
                        };
                    }
                }
            }
            Session::Empty => sectors.fill([0; 512]),
        }
    }

    fn write_batch(&mut self, sectors: &[SectorWrite]) {
        match &mut *self.0.borrow_mut() {
            Session::Active(journal) => {
                journal.write_batch(&sectors.iter().map(|s| (s.lba, s.bytes)).collect::<Vec<_>>())
            }
            Session::Finished(..) | Session::Empty => {}
        }
    }

    fn write_protected(&self) -> bool {
        false
    }
}

/// ATA-2 §8.4 commits sectors after their final word. An explicit persistence
/// boundary submits that prefix; ordinary host pacing must not split commands.
pub(crate) fn flush_ata(
    machine: &mut machine::Machine<cpu::X86JitCpu>,
    handles: &[PersistenceHandle],
) {
    for index in handles.iter().filter_map(|handle| handle.ata_index) {
        let ata = machine
            .bus_mut()
            .device_mut(index)
            .and_then(|device| device.as_any_mut())
            .and_then(|device| device.downcast_mut::<devices::Ata>())
            .expect("journal ATA controller must exist and expose Ata");
        ata.flush_pending();
    }
}

fn path_error(config: &MachineConfig, index: usize, message: String) -> ConfigError {
    if index >= config.drives.len() {
        ConfigError::Nvram { message }
    } else {
        ConfigError::Journal {
            drive_index: index,
            message,
        }
    }
}

/// NVRAM journals keep at least one closed generation, whatever holds them.
pub(crate) fn check_nvram_retention(config: &MachineConfig) -> Result<(), ConfigError> {
    let zero = config.devices.iter().any(|device| {
        matches!(
            &device.kind,
            crate::DeviceKind::Rtc(crate::CmosCfg {
                nvram: crate::NvramSource::Journal {
                    keep_generations: 0,
                    ..
                },
                ..
            })
        )
    });
    if zero {
        return Err(ConfigError::Nvram {
            message: "keep_generations must be positive".into(),
        });
    }
    Ok(())
}

/// No two journal outputs (fixed drives, catalogue entries, NVRAM journals)
/// name the same key, whatever the mount: two media would share one journal.
/// `config` has one drive per catalogue entry.
pub(crate) fn check_distinct_journals(config: &MachineConfig) -> Result<(), ConfigError> {
    let drives = config.drives.iter().map(|drive| match &drive.write {
        WriteMode::Journal { path, .. } => Some(path),
        _ => None,
    });
    let nvram = config.devices.iter().map(|device| match &device.kind {
        crate::DeviceKind::Rtc(crate::CmosCfg {
            nvram: crate::NvramSource::Journal { journal, .. },
            ..
        }) => Some(journal),
        _ => None,
    });
    let mut seen = std::collections::BTreeSet::new();
    for (index, path) in drives.chain(nvram).enumerate() {
        if let Some(path) = path {
            if !seen.insert(path) {
                return Err(path_error(
                    config,
                    index,
                    format!(
                        "journal {} is also another medium's journal",
                        path.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod finished_read_tests {
    use super::*;
    use unemu_core_api::{test_support::MemoryStorage, Storage};

    #[test]
    fn journal_adapter_batches_active_and_finished_media_with_identical_sectors() {
        #[derive(Clone)]
        struct Base(
            std::rc::Rc<std::cell::Cell<usize>>,
            std::rc::Rc<std::cell::Cell<Option<std::io::ErrorKind>>>,
        );
        impl SectorSource for Base {
            fn byte_len(&self) -> u64 {
                4 * 512
            }
            fn check_unchanged(&self) -> std::io::Result<()> {
                Ok(())
            }
            fn read_sector(&self, lba: u64) -> std::io::Result<[u8; 512]> {
                Ok([lba as u8; 512])
            }
            fn read_range(&self, first: u64, bytes: &mut [u8]) -> std::io::Result<()> {
                self.0.set(self.0.get() + 1);
                if let Some(kind) = self.1.get() {
                    return Err(std::io::Error::new(kind, "range unavailable"));
                }
                for (index, sector) in bytes.chunks_mut(512).enumerate() {
                    sector.fill((first + index as u64) as u8);
                }
                Ok(())
            }
        }
        let ranges = std::rc::Rc::new(std::cell::Cell::new(0));
        let fail_range = std::rc::Rc::new(std::cell::Cell::new(None));
        let bytes: Vec<_> = (0..4).flat_map(|lba| [lba as u8; 512]).collect();
        let base = VerifiedBase::from_verified_source(
            Rc::new(Base(ranges.clone(), fail_range.clone())),
            VerifiedBase::from_bytes(&bytes).unwrap().identity().clone(),
        )
        .unwrap();
        let storage = MemoryStorage::new();
        let mut media = journal::JournalMedia::open_record(
            storage.open("batch.upfj").unwrap(),
            &base,
            4 * 512,
            SinkStatus::default(),
        )
        .unwrap();
        media.write_batch(&[(1, [0x55; 512])]);
        media.finish().unwrap();
        let status = SinkStatus::default();
        let mut media = journal::JournalMedia::open_record(
            storage.open("batch.upfj").unwrap(),
            &base,
            4 * 512,
            status.clone(),
        )
        .unwrap();
        media.write_batch(&[(2, [0x66; 512])]);
        let session = Rc::new(RefCell::new(Session::Active(Box::new(media))));
        let adapter = JournalAdapter(session.clone());
        for finished in [false, true] {
            if finished {
                let Session::Active(media) =
                    std::mem::replace(&mut *session.borrow_mut(), Session::Empty)
                else {
                    panic!("active")
                };
                let (image, result) = media.finish_readable();
                result.unwrap();
                *session.borrow_mut() = Session::Finished(image, status.clone());
            }
            for fallback in [
                None,
                Some(std::io::ErrorKind::Unsupported),
                Some(std::io::ErrorKind::UnexpectedEof),
                Some(std::io::ErrorKind::InvalidInput),
            ] {
                fail_range.set(fallback);
                let before = ranges.get();
                let mut sectors = [[0xff; 512]; 4];
                adapter.read_batch(0, &mut sectors);
                assert_eq!(ranges.get() - before, 1);
                for (lba, sector) in sectors.iter().enumerate() {
                    assert_eq!(*sector, adapter.read_sector(lba as u64));
                }
                assert_eq!(sectors, [[0; 512], [0x55; 512], [0x66; 512], [3; 512]]);
                assert!(status.failure().is_none());
            }
        }
        fail_range.set(Some(std::io::ErrorKind::PermissionDenied));
        let mut sectors = [[0xff; 512]; 4];
        adapter.read_batch(0, &mut sectors);
        assert_eq!(sectors, [[0; 512], [0x55; 512], [0x66; 512], [3; 512]]);
        assert_eq!(status.failure().unwrap().operation, "base read");
    }

    #[derive(Clone, Copy, Debug)]
    enum TransientFrameFault {
        Read,
        Checksum,
        Kind,
        Lba,
        Sequence,
        Seal,
    }

    struct FailOnceFrames {
        bytes: Vec<u8>,
        fault: TransientFrameFault,
        fail: std::cell::Cell<bool>,
        sealed: std::cell::Cell<bool>,
    }

    impl journal::FrameSource for FailOnceFrames {
        fn read_frame(
            &self,
            offset: u64,
            raw: &mut [u8; journal::FRAME_LEN],
        ) -> std::io::Result<()> {
            let start = offset as usize;
            raw.copy_from_slice(&self.bytes[start..start + journal::FRAME_LEN]);
            let mut frame = journal::Frame::decode(raw).unwrap();
            if !matches!(frame.record, journal::Record::Sector { lba: 2, .. })
                || !self.fail.replace(false)
            {
                return Ok(());
            }
            match self.fault {
                TransientFrameFault::Read => {
                    return Err(std::io::Error::other("frame read failed once"))
                }
                TransientFrameFault::Seal => {
                    assert!(self.sealed.get());
                    return Err(std::io::Error::other("journal changed after seal"));
                }
                TransientFrameFault::Checksum => {
                    raw[40] ^= 1;
                    return Ok(());
                }
                TransientFrameFault::Kind => {
                    frame.record = journal::Record::CommandEnd { sectors: 1 }
                }
                TransientFrameFault::Lba => {
                    if let journal::Record::Sector { lba, .. } = &mut frame.record {
                        *lba = 3;
                    }
                }
                TransientFrameFault::Sequence => frame.sequence += 1,
            }
            *raw = frame.encode().unwrap();
            Ok(())
        }

        fn seal(&self) {
            self.sealed.set(true);
        }
    }

    fn assert_transient_frame_failure(finished: bool) {
        use TransientFrameFault::*;
        for fault in [Read, Checksum, Kind, Lba, Sequence, Seal] {
            if !finished && matches!(fault, Seal) {
                continue;
            }
            let base = VerifiedBase::from_bytes(&[0x11; 5 * 512]).unwrap();
            let storage = MemoryStorage::new();
            let mut media = journal::JournalMedia::open_record(
                storage.open("transient.upfj").unwrap(),
                &base,
                base.byte_len(),
                SinkStatus::default(),
            )
            .unwrap();
            media.write_batch(&[(1, [0x22; 512]), (2, [0x33; 512]), (3, [0x44; 512])]);
            media.finish().unwrap();
            let frames = Rc::new(FailOnceFrames {
                bytes: storage.contents("transient.upfj").unwrap(),
                fault,
                fail: std::cell::Cell::new(true),
                sealed: std::cell::Cell::new(false),
            });
            let status = SinkStatus::default();
            let mut media = journal::JournalMedia::mount_with_frames(
                storage.open("transient.upfj").unwrap(),
                &base,
                base.byte_len(),
                status.clone(),
                false,
                Some(frames.clone()),
            )
            .unwrap();
            media.write_batch(&[(4, [0x55; 512])]);
            let report = media.mount_report().clone();
            let session = if finished {
                let (image, result) = media.finish_readable();
                result.unwrap();
                Session::Finished(image, status.clone())
            } else {
                Session::Active(Box::new(media))
            };
            let session = Rc::new(RefCell::new(session));
            let adapter = JournalAdapter(session.clone());
            let mut handle = PersistenceHandle {
                drive_index: 0,
                keep_generations: 0,
                ata_index: None,
                session: session.clone(),
                status: status.clone(),
                maintenance: None,
                report,
                nvram: None,
                remount: None,
                ejected: false,
                floppy: None,
            };
            let mut sectors = [[0xff; 512]; 5];
            adapter.read_batch(0, &mut sectors);
            assert_eq!(
                sectors,
                [[0x11; 512], [0x22; 512], [0; 512], [0x44; 512], [0x55; 512]],
                "{fault:?}"
            );
            let failure = status.failure().unwrap();
            assert_eq!(failure.operation, "journal read", "{fault:?}");
            assert!(!frames.fail.get());
            // A successful later read must not undo the observed failure.
            assert_eq!(adapter.read_sector(2), [0x33; 512]);
            assert_eq!(status.failure().unwrap(), failure);
            let before = storage.contents("transient.upfj").unwrap();
            assert_eq!(handle.check().unwrap_err().source, failure);
            let mut rig = crate::assemble(&crate::at_vga_text(vec![0xeb, 0xfe])).unwrap();
            assert_eq!(
                handle.checkpoint(&mut rig.machine).unwrap_err().source,
                failure
            );
            assert_eq!(handle.finish(&mut rig.machine).unwrap_err().source, failure);
            let old = std::mem::replace(&mut *session.borrow_mut(), Session::Empty);
            if let Session::Active(mut media) = old {
                media.write_batch(&[(0, [0x66; 512])]);
                assert_eq!(media.checkpoint().unwrap_err(), failure);
                assert_eq!(media.finish_readable().1.unwrap_err(), failure);
            }
            assert_eq!(storage.contents("transient.upfj").unwrap(), before);
        }
    }

    #[test]
    fn active_batch_retains_a_transient_frame_failure_and_refuses_persistence() {
        assert_transient_frame_failure(false);
    }

    #[test]
    fn finished_batch_retains_a_transient_frame_failure_and_refuses_persistence() {
        assert_transient_frame_failure(true);
    }

    /// A journal whose file can no longer be read back, as after another
    /// holder changed it once the session released it.
    struct Unreadable;
    impl journal::FrameSource for Unreadable {
        fn read_frame(&self, _: u64, _: &mut [u8; journal::FRAME_LEN]) -> std::io::Result<()> {
            Err(std::io::Error::other(
                "the journal file changed after its session ended",
            ))
        }
    }

    #[test]
    fn a_finished_drive_latches_a_failed_frame_read_as_a_journal_read() {
        let base = journal::VerifiedBase::zero(4 * 512).unwrap();
        let storage = MemoryStorage::new();
        let mut media = journal::JournalMedia::open_record(
            storage.open("disk.upfj").unwrap(),
            &base,
            base.byte_len(),
            SinkStatus::default(),
        )
        .unwrap();
        media.write_batch(&[(1, [0x5A; 512])]);
        media.finish().unwrap();
        // The next session keeps LBA 1 as a frame of the journal, then ends.
        let status = SinkStatus::default();
        let media = journal::JournalMedia::mount_with_frames(
            storage.open("disk.upfj").unwrap(),
            &base,
            base.byte_len(),
            status.clone(),
            false,
            Some(Rc::new(Unreadable)),
        )
        .unwrap();
        let (overlay, result) = media.finish_readable();
        result.unwrap();
        let adapter = JournalAdapter(Rc::new(RefCell::new(Session::Finished(
            overlay,
            status.clone(),
        ))));
        assert_eq!(adapter.read_sector(0), [0; 512]);
        assert!(status.failure().is_none());
        let mut sectors = [[0xff; 512]; 4];
        adapter.read_batch(0, &mut sectors);
        assert_eq!(sectors, [[0; 512]; 4]);
        assert_eq!(adapter.read_sector(1), [0; 512]);
        let failure = status.failure().unwrap();
        assert_eq!(failure.operation, "journal read");
        assert!(failure.message.contains("changed"), "{}", failure.message);
    }
}
