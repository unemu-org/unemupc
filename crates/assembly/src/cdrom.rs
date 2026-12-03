// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only ISO bases and removable CD-ROM assembly. ISO 9660, §6 Logical
//! sectors; SFF-8020i, READ(10)/READ TOC command descriptions.
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.

use crate::{AssemblyError, ConfigError, DeviceId, DriveKind, IdeCfg, MachineConfig};
use devices::atapi::{Atapi, CdChangeError, CdMedia, CdReadError, CdTrack};
use sha2::{Digest, Sha256};

/// Host verification state, separate from sector interpretation. Open readers
/// retain the same immutable bytes across the first-insert hash and guest reads.
type OpticalReceipt = ([u8; 32], Vec<[u8; 32]>);

#[derive(Clone)]
pub(crate) struct OpticalIdentity {
    pub(crate) sources: Vec<std::rc::Rc<dyn unemu_core_api::ContentReader>>,
    descriptor: Option<[u8; 32]>,
    expected: Option<[u8; 32]>,
    receipt: std::rc::Rc<std::cell::OnceCell<OpticalReceipt>>,
    context: String,
    drive_index: usize,
    mismatch_message: Option<&'static str>,
}
impl OpticalIdentity {
    pub(crate) fn new(
        sources: Vec<std::rc::Rc<dyn unemu_core_api::ContentReader>>,
        descriptor: Option<[u8; 32]>,
        expected: Option<[u8; 32]>,
        context: String,
    ) -> Self {
        Self {
            sources,
            descriptor,
            expected,
            receipt: std::rc::Rc::default(),
            context,
            drive_index: 0,
            mismatch_message: None,
        }
    }
    pub(crate) fn with_mismatch_message(mut self, message: &'static str) -> Self {
        self.mismatch_message = Some(message);
        self
    }
    pub(crate) fn verify(&self) -> Result<(), ConfigError> {
        if self.receipt.get().is_some() {
            // A receipt skips hashing, but each retained source must still
            // accept a read so its identity and availability guards run.
            for reader in &self.sources {
                let mut probe = [0; 1];
                let count = reader.size().min(1) as usize;
                reader
                    .read_at(0, &mut probe[..count])
                    .map_err(|e| ConfigError::ImageRead {
                        path: self.context.clone().into(),
                        message: e.to_string(),
                    })?;
            }
            return Ok(());
        }
        let mut parts = self.descriptor.into_iter().collect::<Vec<_>>();
        for reader in &self.sources {
            let mut hash = Sha256::new();
            let mut buffer = [0; 65536];
            let mut offset = 0;
            while offset < reader.size() {
                let count = (reader.size() - offset).min(buffer.len() as u64) as usize;
                reader.read_at(offset, &mut buffer[..count]).map_err(|e| {
                    ConfigError::ImageRead {
                        path: self.context.clone().into(),
                        message: e.to_string(),
                    }
                })?;
                hash.update(&buffer[..count]);
                offset += count as u64;
            }
            parts.push(hash.finalize().into());
        }
        let digest = if self.descriptor.is_some() {
            let mut hash = Sha256::new();
            for part in &parts {
                hash.update(part);
            }
            hash.finalize().into()
        } else {
            parts[0]
        };
        if let Some(expected) = self.expected {
            if expected != digest {
                if let Some(message) = self.mismatch_message {
                    return Err(ConfigError::ImageRead {
                        path: self.context.clone().into(),
                        message: message.into(),
                    });
                }
                return Err(ConfigError::DriveImageSha256 {
                    drive_index: self.drive_index,
                    expected: format!("{:x}", sha2::digest::Output::<Sha256>::from(expected)),
                    actual: format!("{:x}", sha2::digest::Output::<Sha256>::from(digest)),
                });
            }
        }
        let _ = self.receipt.set((digest, parts));
        Ok(())
    }
    pub(crate) fn digest(&self) -> [u8; 32] {
        self.receipt.get().map_or([0; 32], |r| r.0)
    }
    pub(crate) fn verified(&self) -> bool {
        self.receipt.get().is_some()
    }
    pub(crate) fn parts(&self) -> &[[u8; 32]] {
        self.receipt.get().map_or(&[], |r| r.1.as_slice())
    }
}

/// One cooked data track over an immutable sector source. Verification precedes
/// insertion; empty catalogue trays retain only readers and bounded metadata.
#[derive(Clone)]
pub struct IsoMedia {
    identity: OpticalIdentity,
    sectors: std::rc::Rc<std::cell::OnceCell<journal::SparseOverlay>>,
    tracks: [CdTrack; 1],
    name: String,
}

impl std::fmt::Debug for IsoMedia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IsoMedia")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

struct SharedReader(std::rc::Rc<dyn unemu_core_api::ContentReader>);
impl unemu_core_api::ContentReader for SharedReader {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
        self.0.read_at(offset, buf)
    }
}

/// Owned inline content transfers into the reader without copying its bytes.
struct Bytes(Vec<u8>);
impl unemu_core_api::ContentReader for Bytes {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
        let bytes = usize::try_from(offset)
            .ok()
            .and_then(|start| {
                start
                    .checked_add(buf.len())
                    .and_then(|end| self.0.get(start..end))
            })
            .ok_or_else(|| {
                unemu_core_api::Error::new(
                    unemu_core_api::ErrorKind::Content,
                    "read past ISO content",
                )
            })?;
        buf.copy_from_slice(bytes);
        Ok(())
    }
}

impl IsoMedia {
    pub fn new(
        bytes: Vec<u8>,
        expected: Option<[u8; 32]>,
        name: String,
    ) -> Result<Self, ConfigError> {
        Self::from_reader(Box::new(Bytes(bytes)), expected, name)
    }

    /// Verify every byte with bounded memory, then retain only the read-only
    /// reader. ISO 9660 §6: cooked logical sectors are 2048 bytes.
    pub fn from_reader(
        reader: Box<dyn unemu_core_api::ContentReader>,
        expected: Option<[u8; 32]>,
        name: String,
    ) -> Result<Self, ConfigError> {
        let media = Self::unverified(reader, expected, name)?;
        media.verify_identity()?;
        Ok(media)
    }

    pub(crate) fn unverified(
        reader: Box<dyn unemu_core_api::ContentReader>,
        expected: Option<[u8; 32]>,
        name: String,
    ) -> Result<Self, ConfigError> {
        DriveKind::AtapiCdrom.check_image_len(0, reader.size())?;
        Ok(Self {
            identity: OpticalIdentity::new(
                vec![std::rc::Rc::from(reader)],
                None,
                expected,
                "ISO content".into(),
            ),
            sectors: std::rc::Rc::default(),
            tracks: [CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x14,
            }],
            name,
        })
    }
    fn verify_identity(&self) -> Result<(), ConfigError> {
        self.identity.verify()?;
        if self.sectors.get().is_none() {
            let reader = self.identity.sources[0].clone();
            let size = reader.size();
            let base = crate::DiskBase::from_reader(
                Box::new(SharedReader(reader)),
                self.identity.digest(),
                size,
            )
            .map_err(iso_read_error)?;
            let _ = self
                .sectors
                .set(journal::SparseOverlay::new(std::rc::Rc::new(
                    base.verified().clone(),
                )));
        }
        Ok(())
    }

    /// Reuse a mount's fully verified base, including its open file identity.
    pub(crate) fn from_base(base: crate::DiskBase, name: String) -> Result<Self, ConfigError> {
        DriveKind::AtapiCdrom.check_image_len(0, base.len())?;
        let digest = base.sha256();
        let identity = OpticalIdentity::new(
            vec![std::rc::Rc::new(BaseReader(base.clone()))],
            None,
            Some(digest),
            "ISO content".into(),
        );
        let _ = identity.receipt.set((digest, vec![digest]));
        Ok(Self {
            identity,
            sectors: std::rc::Rc::new(std::cell::OnceCell::from(journal::SparseOverlay::new(
                std::rc::Rc::new(base.verified().clone()),
            ))),
            tracks: [CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x14,
            }],
            name,
        })
    }
}
struct BaseReader(crate::DiskBase);
impl unemu_core_api::ContentReader for BaseReader {
    fn size(&self) -> u64 {
        self.0.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
        use journal::SectorSource;
        self.0
            .verified()
            .read_range(offset / 512, buf)
            .map_err(|e| {
                unemu_core_api::Error::new(unemu_core_api::ErrorKind::Content, e.to_string())
            })
    }
}
fn iso_read_error(error: impl std::fmt::Display) -> ConfigError {
    ConfigError::ImageRead {
        path: "ISO content".into(),
        message: error.to_string(),
    }
}
impl CdMedia for IsoMedia {
    fn verify(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.verify_identity().map_err(|e| Box::new(e) as _)
    }
    fn identity_verified(&self) -> bool {
        self.identity.verified()
    }
    fn sha256(&self) -> [u8; 32] {
        self.identity.digest()
    }
    fn sector_count(&self) -> u32 {
        (self.identity.sources[0].size() / 2048) as u32
    }
    fn tracks(&self) -> &[CdTrack] {
        &self.tracks
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn read_cooked(&self, lba: u32) -> Result<[u8; 2048], CdReadError> {
        use journal::SectorSource;
        if lba >= self.sector_count() {
            return Err(CdReadError::OutOfRange);
        }
        let mut sector = [0; 2048];
        self.sectors
            .get()
            .ok_or(CdReadError::Unreadable)?
            .read_range(u64::from(lba) * 4, &mut sector)
            .map_err(|_| CdReadError::Unreadable)?;
        Ok(sector)
    }
}

pub(crate) fn mount(
    config: &MachineConfig,
    controller: DeviceId,
    cfg: &IdeCfg,
    bases: &[Option<crate::assemble::DriveBase>],
) -> Result<Atapi, AssemblyError> {
    let (index, drive) = config
        .drives
        .iter()
        .enumerate()
        .find(|(_, d)| d.controller == controller && d.kind == DriveKind::AtapiCdrom)
        .ok_or(ConfigError::InvalidIdeResources { device: controller })?;
    let mut media: Vec<Box<dyn CdMedia>> = Vec::new();
    let inserted = if let Some(list) = &drive.media {
        let start = config.drives.len()
            + config.drives[..index]
                .iter()
                .filter_map(|d| d.media.as_ref())
                .map(|m| m.entries.len())
                .sum::<usize>();
        for (i, entry) in list.entries.iter().enumerate() {
            media.push(mount_iso(
                &entry.image,
                entry.expected_sha256,
                entry.name.clone(),
                bases.get(start + i).and_then(Option::as_ref),
                index,
            )?);
        }
        if list.empty {
            None
        } else {
            Some(list.inserted)
        }
    } else {
        let name = match &drive.image {
            crate::ImageSource::File(path) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            _ => "ISO image".into(),
        };
        media.push(mount_iso(
            &drive.image,
            drive.expected_sha256,
            name,
            bases.get(index).and_then(Option::as_ref),
            index,
        )?);
        Some(0)
    };
    if let Some(index) = inserted {
        media[index].verify().map_err(verification_error)?;
    }
    Atapi::new(cfg.base, cfg.control, media, inserted)
        .map_err(|_| ConfigError::InvalidAtaGeometry { drive_index: index }.into())
}

pub(crate) fn verification_error(error: Box<dyn std::error::Error + Send + Sync>) -> ConfigError {
    match error.downcast::<ConfigError>() {
        Ok(error) => *error,
        Err(error) => iso_read_error(error),
    }
}

pub(crate) fn open_iso(
    mount: &dyn crate::Mount,
    path: &std::path::Path,
    expected: Option<[u8; 32]>,
    name: String,
    drive_index: usize,
) -> Result<IsoMedia, ConfigError> {
    let reader = mount
        .content_reader(path)
        .map_err(|e| ConfigError::ImageRead {
            path: path.into(),
            message: e.to_string(),
        })?;
    DriveKind::AtapiCdrom.check_image_len(drive_index, reader.size())?;
    let mut media = IsoMedia::unverified(reader, expected, name)?;
    media.identity.drive_index = drive_index;
    Ok(media)
}

fn mount_iso(
    source: &crate::ImageSource,
    expected: Option<[u8; 32]>,
    name: String,
    metadata: Option<&crate::assemble::DriveBase>,
    drive_index: usize,
) -> Result<Box<dyn CdMedia>, ConfigError> {
    if let Some(iso) = metadata.and_then(|m| m.iso.as_ref()) {
        return Ok(Box::new((**iso).clone()));
    }
    if let Some(ccd) = metadata.and_then(|m| m.ccd.as_ref()) {
        return Ok(Box::new((**ccd).clone()));
    }
    if let Some(cue) = metadata.and_then(|m| m.cue.as_ref()) {
        return Ok(Box::new((**cue).clone()));
    }
    if let Some(base) = metadata.and_then(|m| m.verified.as_ref()) {
        return Ok(Box::new(IsoMedia::from_base(base.clone(), name)?));
    }
    let mut media = IsoMedia::unverified(
        Box::new(Bytes(crate::assemble::load_image_bytes(source)?)),
        expected,
        name,
    )?;
    media.identity.drive_index = drive_index;
    Ok(Box::new(media))
}

impl crate::AssembledMachine {
    /// CD-ROM on a named IDE channel, synchronized at the current run boundary.
    pub fn cdrom(&mut self, controller: DeviceId) -> Option<&mut Atapi> {
        let index = *self.device_index.get(&controller)?;
        self.machine
            .bus_mut()
            .device_mut(index)?
            .as_any_mut()?
            .downcast_mut()
    }
    pub fn change_cdrom(
        &mut self,
        controller: DeviceId,
        action: crate::FloppyAction,
    ) -> Result<(), CdChangeError> {
        let cd = self.cdrom(controller).ok_or(CdChangeError::UnknownMedium)?;
        let count = cd.catalogue().count();
        let next = match action {
            crate::FloppyAction::Eject => None,
            crate::FloppyAction::Insert(index) => Some(index),
            crate::FloppyAction::Next if count == 0 => return Ok(()),
            crate::FloppyAction::Next => Some(cd.inserted().map_or(0, |i| (i + 1) % count)),
        };
        cd.change_medium(next)
    }
}

pub(crate) fn is_cue(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
}

pub(crate) fn is_ccd(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ccd"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiskBase, ImageBytes, JournalStore, Mount, MountError};
    use std::path::Path;

    #[test]
    fn cached_optical_identity_checks_every_retained_reader() {
        struct Reader(std::rc::Rc<std::cell::Cell<bool>>);
        impl unemu_core_api::ContentReader for Reader {
            fn size(&self) -> u64 {
                2048
            }
            fn read_at(&self, _: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
                if self.0.get() {
                    return Err(unemu_core_api::Error::new(
                        unemu_core_api::ErrorKind::Storage,
                        "reader unavailable",
                    ));
                }
                buf.fill(0);
                Ok(())
            }
        }
        let errors: Vec<_> = (0..3)
            .map(|_| std::rc::Rc::new(std::cell::Cell::new(false)))
            .collect();
        let identity = OpticalIdentity::new(
            errors
                .iter()
                .map(|e| std::rc::Rc::new(Reader(e.clone())) as _)
                .collect(),
            Some([0; 32]),
            None,
            "disc".into(),
        );
        identity.verify().unwrap();
        for error in &errors {
            error.set(true);
            assert!(identity.verify().is_err());
            error.set(false);
            identity.verify().unwrap();
        }
        let media =
            IsoMedia::unverified(Box::new(Reader(errors[0].clone())), None, "disc.iso".into())
                .unwrap();
        let mut drive = Atapi::new(0x170, 0x376, vec![Box::new(media)], Some(0)).unwrap();
        drive.change_medium(None).unwrap();
        errors[0].set(true);
        assert!(matches!(
            drive.change_medium(Some(0)),
            Err(CdChangeError::Verification(_))
        ));
        assert_eq!(drive.inserted(), None);
    }

    struct ReaderMount(DiskBase);
    impl Mount for ReaderMount {
        fn image(&self, _: &Path) -> Result<ImageBytes, MountError> {
            panic!("ISO must use a sector reader")
        }
        fn disk_base(
            &self,
            _: &Path,
            check: &dyn Fn(u64) -> Result<(), ConfigError>,
        ) -> Result<DiskBase, MountError> {
            check(self.0.len())?;
            Ok(self.0.clone())
        }
        fn journal(&self, _: &Path) -> Result<JournalStore, MountError> {
            panic!("ISO is readonly")
        }
        fn check_outputs(&self, _: &MachineConfig) -> Result<(), ConfigError> {
            Ok(())
        }
    }

    #[test]
    fn review_optical_mount_verifies_reader_receipt_through_the_last_byte() {
        let mut bytes = vec![0; 131072];
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        for corrupt in [false, true] {
            if corrupt {
                *bytes.last_mut().unwrap() = 0x5A;
            }
            let base =
                DiskBase::from_reader(Box::new(Bytes(bytes.clone())), digest, bytes.len() as u64)
                    .unwrap();
            let mount = ReaderMount(base);
            let answer = mount.optical_base(Path::new("disc.iso"), &|len| {
                DriveKind::AtapiCdrom.check_image_len(0, len)
            });
            assert_eq!(answer.is_err(), corrupt);
            if let Ok(base) = answer {
                let iso = IsoMedia::from_base(base, "disc.iso".into()).unwrap();
                assert_eq!(iso.read_cooked(63).unwrap(), [0; 2048]);
                assert_eq!(iso.read_cooked(64), Err(CdReadError::OutOfRange));
            }
        }
    }
}
