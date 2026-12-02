// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only ISO bases and removable CD-ROM assembly. ISO 9660, §6 Logical
//! sectors; SFF-8020i, READ(10)/READ TOC command descriptions.
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.

use crate::{AssemblyError, ConfigError, DeviceId, DriveKind, IdeCfg, MachineConfig};
use devices::atapi::{Atapi, CdChangeError, CdMedia, CdReadError, CdTrack};
use sha2::{Digest, Sha256};

/// One cooked data track over an immutable sector source. File mounts retain
/// their verified reader; no ISO-sized buffer is allocated when a tray is empty.
pub struct IsoMedia {
    base: crate::DiskBase,
    sectors: journal::SparseOverlay,
    tracks: [CdTrack; 1],
    name: String,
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
        let size = reader.size();
        DriveKind::AtapiCdrom.check_image_len(0, size)?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 65536];
        let mut offset = 0;
        while offset < size {
            let count = (size - offset).min(buffer.len() as u64) as usize;
            reader
                .read_at(offset, &mut buffer[..count])
                .map_err(iso_read_error)?;
            hash.update(&buffer[..count]);
            offset += count as u64;
        }
        let digest: [u8; 32] = hash.finalize().into();
        if let Some(expected) = expected {
            if expected != digest {
                return Err(ConfigError::DriveImageSha256 {
                    drive_index: 0,
                    expected: format!("{:x}", sha2::digest::Output::<Sha256>::from(expected)),
                    actual: format!("{:x}", sha2::digest::Output::<Sha256>::from(digest)),
                });
            }
        }
        let base = crate::DiskBase::from_reader(reader, digest, size).map_err(iso_read_error)?;
        Self::from_base(base, name)
    }

    /// Reuse a mount's fully verified base, including its open file identity.
    pub(crate) fn from_base(base: crate::DiskBase, name: String) -> Result<Self, ConfigError> {
        DriveKind::AtapiCdrom.check_image_len(0, base.len())?;
        let sectors = journal::SparseOverlay::new(std::rc::Rc::new(base.verified().clone()));
        Ok(Self {
            base,
            sectors,
            tracks: [CdTrack {
                number: 1,
                start_lba: 0,
                control_adr: 0x14,
            }],
            name,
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
    fn sha256(&self) -> [u8; 32] {
        self.base.sha256()
    }
    fn sector_count(&self) -> u32 {
        (self.base.len() / 2048) as u32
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
            )?);
        }
        if list.empty {
            None
        } else {
            Some(list.inserted)
        }
    } else {
        media.push(mount_iso(
            &drive.image,
            drive.expected_sha256,
            "ISO image".into(),
            bases.get(index).and_then(Option::as_ref),
        )?);
        Some(0)
    };
    Atapi::new(cfg.base, cfg.control, media, inserted)
        .map_err(|_| ConfigError::InvalidAtaGeometry { drive_index: index }.into())
}

fn mount_iso(
    source: &crate::ImageSource,
    expected: Option<[u8; 32]>,
    name: String,
    metadata: Option<&crate::assemble::DriveBase>,
) -> Result<Box<dyn CdMedia>, ConfigError> {
    if let Some(ccd) = metadata.and_then(|m| m.ccd.as_ref()) {
        return Ok(Box::new((**ccd).clone()));
    }
    if let Some(cue) = metadata.and_then(|m| m.cue.as_ref()) {
        return Ok(Box::new((**cue).clone()));
    }
    if let Some(base) = metadata.and_then(|m| m.verified.as_ref()) {
        return Ok(Box::new(IsoMedia::from_base(base.clone(), name)?));
    }
    Ok(Box::new(IsoMedia::new(
        crate::assemble::load_image_bytes(source)?,
        expected,
        name,
    )?))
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
