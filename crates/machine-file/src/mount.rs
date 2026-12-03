// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host file mounts for PC assembly; core-contract.md §12.5 and persistent-media.md § Integration.
use assembly::{ConfigError, DiskBase, ImageBytes, JournalStore, MachineConfig, Mount, MountError};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
};
/// The mount over host files: each path is the file it names. This is what
/// every `machine_file::assemble*` function uses, and what
/// a medium appended by path uses.
///
/// Bases the caller verified already are taken from its table by path and
/// never hashed again; other bases reuse the persistent index when eligible.
#[derive(Clone, Debug)]
pub struct FileMount {
    verified: BTreeMap<PathBuf, journal_files::VerifiedBase>,
    base_hash_cache: Option<PathBuf>,
}

impl Default for FileMount {
    fn default() -> Self {
        Self {
            verified: BTreeMap::new(),
            base_hash_cache: base_hash_cache_path(),
        }
    }
}

pub(crate) fn base_hash_cache_path() -> Option<PathBuf> {
    if cfg!(any(test, feature = "test-support"))
        || std::env::var_os("CI").is_some()
        || std::env::var_os("UNEMUPC_BASE_HASH_CACHE").is_some_and(|value| value == "0")
    {
        return None;
    }
    crate::firmware_discovery::firmware_cache_path()
        .map(|path| path.with_file_name("base-index.v1"))
}

pub(crate) fn open_base(path: &Path) -> std::io::Result<journal_files::VerifiedBase> {
    journal_files::base_cache::verify(
        std::fs::File::open(path)?,
        base_hash_cache_path().as_deref(),
    )
}

impl FileMount {
    /// Open every path on the host.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the persistent hash index for this mount. `None` forces full
    /// hashing; tests opt in only with an isolated temporary index.
    pub fn with_base_hash_cache(mut self, path: Option<PathBuf>) -> Self {
        self.base_hash_cache = path;
        self
    }

    /// Take the bases in `verified` by their exact path instead of opening
    /// and hashing those files; their metadata is checked again.
    pub fn with_verified_bases(verified: BTreeMap<PathBuf, journal_files::VerifiedBase>) -> Self {
        Self {
            verified,
            ..Self::default()
        }
    }
}

impl Mount for FileMount {
    fn is_file_mount(&self) -> bool {
        true
    }
    fn image(&self, path: &Path) -> Result<ImageBytes, MountError> {
        let mut file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(ImageBytes::with_origin(bytes, Rc::new(metadata)))
    }

    fn content_reader(
        &self,
        path: &Path,
    ) -> Result<Box<dyn unemu_core_api::ContentReader>, MountError> {
        let file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        Ok(Box::new(OpticalReader {
            file: std::cell::RefCell::new(file),
            metadata,
        }))
    }

    fn optional_content_reader(
        &self,
        path: &Path,
    ) -> Result<Option<Box<dyn unemu_core_api::ContentReader>>, MountError> {
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
            Ok(_) => self.content_reader(path).map(Some),
        }
    }

    fn disk_base(
        &self,
        path: &Path,
        check_length: &dyn Fn(u64) -> Result<(), ConfigError>,
    ) -> Result<DiskBase, MountError> {
        use journal_files::SectorSource;
        if let Some(base) = self.verified.get(path) {
            base.check_unchanged()?;
            return Ok(DiskBase::from((**base).clone()).with_origin(
                base.metadata()
                    .cloned()
                    .map(|m| Rc::new(m) as Rc<dyn std::any::Any>),
            ));
        }
        let file = std::fs::File::open(path)?;
        check_length(file.metadata()?.len())?;
        let base = journal_files::base_cache::verify(file, self.base_hash_cache.as_deref())?;
        let origin = base
            .metadata()
            .cloned()
            .map(|m| Rc::new(m) as Rc<dyn std::any::Any>);
        Ok(DiskBase::from((*base).clone()).with_origin(origin))
    }

    fn optical_base(
        &self,
        path: &Path,
        check_length: &dyn Fn(u64) -> Result<(), ConfigError>,
    ) -> Result<DiskBase, MountError> {
        self.disk_base(path, check_length)
    }

    fn journal(&self, path: &Path) -> Result<JournalStore, MountError> {
        let path = path.to_path_buf();
        Ok(JournalStore::new(move |base, length, status| {
            let verified = journal_files::VerifiedBase::from_verified_source(
                Rc::new(base.verified().clone()),
                base.verified().identity().clone(),
            )
            .map_err(|error| {
                journal::OpenError::Host(journal::SinkFailure {
                    operation: "verify base",
                    message: error.to_string(),
                    last_confirmed_sequence: 0,
                })
            })?;
            journal_files::JournalMedia::open_verified_with_metadata(
                &path,
                &verified,
                length,
                status,
                base.origin().and_then(|origin| origin.downcast_ref()),
            )
            .map(|journal| Box::new(journal) as Box<dyn journal::JournalSession>)
        }))
    }

    fn check_outputs(&self, media: &MachineConfig) -> Result<(), ConfigError> {
        crate::mount_paths::validate_paths(media)
    }
}

/// Kept open read-only so renaming a path cannot replace a mounted BIN.
struct OpticalReader {
    file: std::cell::RefCell<std::fs::File>,
    metadata: std::fs::Metadata,
}
impl OpticalReader {
    fn check_unchanged(&self, file: &std::fs::File) -> std::io::Result<()> {
        let now = file.metadata()?;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            now.len() == self.metadata.len()
                && now.mtime() == self.metadata.mtime()
                && now.mtime_nsec() == self.metadata.mtime_nsec()
                && now.ctime() == self.metadata.ctime()
                && now.ctime_nsec() == self.metadata.ctime_nsec()
        };
        #[cfg(not(unix))]
        let same =
            now.len() == self.metadata.len() && now.modified()? == self.metadata.modified()?;
        if same {
            Ok(())
        } else {
            Err(std::io::Error::other("mounted optical file changed"))
        }
    }
}
impl unemu_core_api::ContentReader for OpticalReader {
    fn size(&self) -> u64 {
        self.metadata.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
        use std::io::{Seek, SeekFrom};
        let mut read = || -> std::io::Result<()> {
            let mut file = self.file.borrow_mut();
            self.check_unchanged(&file)?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(buf)?;
            self.check_unchanged(&file)
        };
        read().map_err(|e| {
            unemu_core_api::Error::new(unemu_core_api::ErrorKind::Content, e.to_string())
        })
    }
}

#[cfg(test)]
mod cue_tests {
    use super::*;
    use crate::{FileImageReader, ImageReader};
    use devices::atapi::CdMedia;
    #[test]
    fn cue_machine_audio_cable_is_split_independent_and_silent_without_card() {
        let temp = crate::test_support::TempDir::new("cue-audio-machine");
        let cue = temp.path().join("tone.cue");
        let mut bytes = vec![0; 2352];
        for _ in 0..75 * 588 {
            bytes.extend_from_slice(&12000i16.to_le_bytes());
            bytes.extend_from_slice(&(-12000i16).to_le_bytes());
        }
        std::fs::write(temp.path().join("tone.bin"), bytes).unwrap();
        std::fs::write(&cue, "FILE tone.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:01\n").unwrap();
        let run = |card: bool, split: bool| {
            use assembly::*;
            let mut config = at_boot(vec![0xEB, 0xFE]);
            config.clock.retired_per_pit_clock = 1;
            let ide = IdeCfg {
                model: AtaControllerModel::Ata,
                base: 0x170,
                control: 0x376,
            };
            config.devices.push(
                DeviceConfig::new(
                    DeviceId::IdeSecondary,
                    DeviceKind::Ide(ide),
                    ide.port_windows(),
                )
                .with_irq(15),
            );
            config.drives.push(DriveConfig {
                controller: DeviceId::IdeSecondary,
                unit: 0,
                kind: DriveKind::AtapiCdrom,
                image: ImageSource::File(cue.clone()),
                expected_sha256: None,
                write: WriteMode::ReadOnly,
                media: None,
            });
            if card {
                config.devices.extend(
                    BoardModel::Ibm5170
                        .motherboard_devices()
                        .into_iter()
                        .filter(|d| matches!(d.id, DeviceId::Dma | DeviceId::DmaWord)),
                );
                let sb = Sb16Cfg {
                    base: 0x220,
                    dma16: 5,
                };
                config.devices.push(
                    DeviceConfig::new(DeviceId::Sb16, DeviceKind::Sb16(sb), sb.port_windows())
                        .with_irq(5)
                        .with_dma(DmaSpec {
                            controller: DeviceId::Dma,
                            channel: 1,
                        }),
                );
            }
            let policy = ObservationPolicy {
                output: OutputConfig {
                    audio_sink: AudioSinkKind::Capture,
                    audio_capture_frame_limit: 10000,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut rig = crate::assemble_with_observation(&config, &policy).unwrap();
            if card {
                for reg in [0x36, 0x37] {
                    rig.machine.bus_mut().port_write(0x224, 1, reg).unwrap();
                    rig.machine.bus_mut().port_write(0x225, 1, 0xF8).unwrap();
                }
            }
            rig.machine.bus_mut().port_write(0x174, 1, 0).unwrap();
            rig.machine.bus_mut().port_write(0x175, 1, 0).unwrap();
            rig.machine.bus_mut().port_write(0x177, 1, 0xA0).unwrap();
            for word in [0x0045, 0, 0x0100, 0, 75, 0] {
                rig.machine.bus_mut().port_write(0x170, 2, word).unwrap();
            }
            if split {
                rig.machine.run_bounded(Some(25000)).unwrap();
                rig.capture_audio().unwrap();
            }
            rig.machine.run_bounded(Some(50000)).unwrap();
            rig.capture_audio().unwrap();
            let frames = rig.observation.captured_audio().unwrap().frames().to_vec();
            if card {
                assert_eq!(
                    frames.len() as u64,
                    audio::completed_frames(rig.machine.clock())
                );
            } else {
                assert!(frames.is_empty());
            }
            let cd = rig.cdrom(DeviceId::IdeSecondary).unwrap();
            assert_eq!(cd.audio().borrow().status(), 0x11);
            assert_eq!(cd.audio().borrow().position(), 4);
            assert!(frames
                .iter()
                .all(|f| *f == if card { [6000, -6000] } else { [0, 0] }));
            frames
        };
        assert_eq!(run(true, false), run(true, true));
        run(false, true);
    }

    #[test]
    fn cue_file_mount_and_loader_validate_layout_identity_and_changed_bin() {
        let temp = crate::test_support::TempDir::new("cue-reader");
        let path = temp.path().join("disc.CUE");
        let bin = temp.path().join("disc.bin");
        let mut bytes = vec![0; 2352 * 2];
        bytes[16..2064].fill(0x5A);
        std::fs::write(&bin, &bytes).unwrap();
        std::fs::write(&path,"FILE disc.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:01\n").unwrap();
        let disc =
            assembly::cue::CueMedia::from_mount(&FileMount::new(), &path, None, "test".into())
                .unwrap();
        assert_eq!(
            FileImageReader.verify_cue(&path).unwrap().sha256,
            disc.sha256()
        );
        let document = temp.path().join("machine.toml");
        std::fs::write(temp.path().join("bios.bin"), vec![0xF4; 32768]).unwrap();
        std::fs::write(&document, "schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nid='ide-secondary'\nkind='ide'\nport=368\nirq=15\n[[card.drives]]\nchannel='master'\ntype='atapi-cdrom'\nimage='disc.CUE'\n").unwrap();
        let options = assembly::AssemblyOptions {
            allow_unlisted_firmware: true,
        };
        let loaded = crate::load_with_options(&document, options).unwrap();
        assert!(matches!(
            loaded.drives[0].media.as_ref().unwrap().entries[0].image,
            assembly::ImageSource::File(_)
        ));
        assert_eq!(
            loaded.drives[0].media.as_ref().unwrap().entries[0].expected_sha256,
            Some(disc.sha256())
        );
        let mut config = assembly::at_boot(vec![0xF4]);
        let ide = assembly::IdeCfg {
            model: assembly::AtaControllerModel::Ata,
            base: 0x170,
            control: 0x376,
        };
        config.devices.push(
            assembly::DeviceConfig::new(
                assembly::DeviceId::IdeSecondary,
                assembly::DeviceKind::Ide(ide),
                ide.port_windows(),
            )
            .with_irq(15),
        );
        config.drives.push(assembly::DriveConfig {
            controller: assembly::DeviceId::IdeSecondary,
            unit: 0,
            kind: assembly::DriveKind::AtapiCdrom,
            image: assembly::ImageSource::File(path.clone()),
            expected_sha256: Some(disc.sha256()),
            write: assembly::WriteMode::ReadOnly,
            media: None,
        });
        let mut rig = crate::assemble(&config).unwrap();
        assert_eq!(
            rig.cdrom(assembly::DeviceId::IdeSecondary)
                .unwrap()
                .catalogue()
                .next()
                .unwrap()
                .read_cooked(0)
                .unwrap(),
            [0x5A; 2048]
        );
        *bytes.last_mut().unwrap() = 1;
        std::fs::write(&bin, &bytes).unwrap();
        assert_eq!(
            disc.read_raw(1),
            Err(devices::atapi::CdReadError::Unreadable)
        );
        assert!(crate::assemble(&config).is_err());
        std::fs::write(
            &path,
            "FILE disc.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:75\n",
        )
        .unwrap();
        let error = FileImageReader.verify_cue(&path).unwrap_err().to_string();
        assert!(error.contains("CUE line 3, column 1"), "{error}");
        let error = crate::load_with_options(&document, options)
            .unwrap_err()
            .to_string();
        assert!(error.contains("CUE line 3, column 1"), "{error}");
    }
}

#[cfg(test)]
mod clonecd_tests {
    use super::*;
    use crate::{FileImageReader, ImageReader};
    use devices::atapi::{sector, CdMedia, CdReadError};

    #[test]
    fn clonecd_machine_loader_pins_companions_and_mounts_readonly_catalogue() {
        let temp = crate::test_support::TempDir::new("clonecd-reader");
        let path = temp.path().join("disc.CCD");
        let mut sheet="[CloneCD]\nVersion=3\n[Disc]\nTocEntries=4\nSessions=1\nDataTracksScrambled=0\n[Session 1]\nPreGapMode=1\nPreGapSubC=0\n".to_owned();
        for (n, point, m, s, f, lba) in [
            (0, 0xA0, 1, 0, 0, -150),
            (1, 0xA1, 1, 0, 0, -150),
            (2, 0xA2, 0, 2, 2, 2),
            (3, 1, 0, 2, 0, 0),
        ] {
            sheet.push_str(&format!("[Entry {n}]\nSession=1\nPoint={point}\nADR=1\nControl=4\nPMin={m}\nPSec={s}\nPFrame={f}\nPLBA={lba}\n"));
        }
        sheet.push_str("[TRACK 1]\nMODE=1\nINDEX 1=0\n");
        std::fs::write(&path, sheet).unwrap();
        let mut raw = [0; 2352];
        raw[1..11].fill(255);
        raw[12..16].copy_from_slice(&[0, 2, 0, 1]);
        raw[16..2064].fill(0x5A);
        let edc = sector::edc(&raw[..2064]);
        raw[2064..2068].copy_from_slice(&edc.to_le_bytes());
        let ecc = sector::mode1_ecc(&raw);
        raw[2076..].copy_from_slice(&ecc);
        let mut bytes = raw.to_vec();
        raw[100] ^= 1;
        bytes.extend(raw);
        std::fs::write(path.with_extension("img"), bytes).unwrap();
        std::fs::write(path.with_extension("sub"), vec![0; 192]).unwrap();
        let disc = assembly::clonecd::CloneCdMedia::from_mount(
            &FileMount::new(),
            &path,
            None,
            "test".into(),
        )
        .unwrap();
        assert_eq!(
            FileImageReader.verify_clonecd(&path).unwrap().sha256,
            disc.sha256()
        );
        let document = temp.path().join("machine.toml");
        std::fs::write(temp.path().join("bios.bin"), vec![0xF4; 32768]).unwrap();
        std::fs::write(&document,"schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nid='ide-secondary'\nkind='ide'\nport=368\nirq=15\n[[card.drives]]\nchannel='master'\ntype='atapi-cdrom'\nimage='disc.CCD'\n").unwrap();
        let loaded = crate::load_with_options(
            &document,
            assembly::AssemblyOptions {
                allow_unlisted_firmware: true,
            },
        )
        .unwrap();
        assert_eq!(
            loaded.drives[0].media.as_ref().unwrap().entries[0].expected_sha256,
            Some(disc.sha256())
        );
        let mut config = assembly::at_boot(vec![0xF4]);
        let ide = assembly::IdeCfg {
            model: assembly::AtaControllerModel::Ata,
            base: 0x170,
            control: 0x376,
        };
        config.devices.push(
            assembly::DeviceConfig::new(
                assembly::DeviceId::IdeSecondary,
                assembly::DeviceKind::Ide(ide),
                ide.port_windows(),
            )
            .with_irq(15),
        );
        config.drives.push(loaded.drives[0].clone());
        let mut rig = crate::assemble(&config).unwrap();
        let mounted = rig
            .cdrom(assembly::DeviceId::IdeSecondary)
            .unwrap()
            .catalogue()
            .next()
            .unwrap();
        assert_eq!(mounted.read_cooked(0).unwrap(), [0x5A; 2048]);
        assert_eq!(mounted.read_cooked(1), Err(CdReadError::Unreadable));
        assert_eq!(mounted.subchannel(0).unwrap(), Some([0; 96]));
        // Both catalogue and direct file paths pass through the raw-media seam.
        config.drives[0].media = None;
        config.drives[0].image = assembly::ImageSource::File(path.clone());
        config.drives[0].expected_sha256 = Some(disc.sha256());
        assert!(crate::assemble(&config).is_ok());
        std::fs::write(path.with_extension("sub"), vec![1; 192]).unwrap();
        assert!(crate::assemble(&config).is_err());
        std::fs::remove_file(path.with_extension("sub")).unwrap();
        let no_sub = assembly::clonecd::CloneCdMedia::from_mount(
            &FileMount::new(),
            &path,
            None,
            "test".into(),
        )
        .unwrap();
        assert_eq!(no_sub.subchannel(0), Ok(None));
        assert_ne!(no_sub.sha256(), disc.sha256());
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use assembly::{DriveKind, HardDiskGeometry};

    #[test]
    fn readonly_hdd_and_single_iso_lower_to_verified_files_but_lists_stay_lazy() {
        let temp = crate::test_support::TempDir::new("file-base-lowering");
        std::fs::write(temp.path().join("bios.bin"), [0xf4; 32768]).unwrap();
        std::fs::write(temp.path().join("disk.img"), [7; 2048]).unwrap();
        let header = "schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\nprovides=['fixed-disk']\n[[card]]\nkind='ide'\nport=368\nirq=15\n[[card.drives]]\nchannel='master'\n";
        let path = temp.path().join("machine.toml");
        let options = assembly::AssemblyOptions {
            allow_unlisted_firmware: true,
        };
        for fields in [
            "image='disk.img'\nwrite='readonly'\ngeometry={cylinders=1,heads=1,sectors=4}\n",
            "type='atapi-cdrom'\nimage='disk.img'\n",
        ] {
            std::fs::write(&path, format!("{header}{fields}")).unwrap();
            let before = journal_files::hash_passes();
            let loaded = crate::load_for_assembly(&path, options).unwrap();
            assert!(matches!(
                loaded.config.drives[0].image,
                assembly::ImageSource::File(_)
            ));
            assert!(loaded.config.drives[0].media.is_none());
            assert!(loaded.config.drives[0].expected_sha256.is_some());
            let mut machine = loaded
                .assemble(&assembly::ObservationPolicy::default())
                .unwrap();
            if loaded.config.drives[0].kind == DriveKind::AtapiCdrom {
                assert_eq!(
                    machine
                        .cdrom(assembly::DeviceId::IdeSecondary)
                        .unwrap()
                        .catalogue()
                        .next()
                        .unwrap()
                        .name(),
                    "disk.img"
                );
            }
            assert_eq!(journal_files::hash_passes(), before + 1);
            drop(machine);
        }
        std::fs::write(
            &path,
            format!("{header}type='atapi-cdrom'\nempty=true\nmedia=[{{image='disk.img'}}]\n"),
        )
        .unwrap();
        let before = journal_files::hash_passes();
        let loaded = crate::load_for_assembly(&path, options).unwrap();
        assert!(loaded.config.drives[0].media.is_some());
        let machine = loaded
            .assemble(&assembly::ObservationPolicy::default())
            .unwrap();
        assert_eq!(journal_files::hash_passes(), before);
        drop(machine);
    }

    #[test]
    fn cached_mount_still_checks_pins_and_single_iso_and_readonly_disk_use_the_seam() {
        let temp = crate::test_support::TempDir::new("cached-base-pins");
        let path = temp.path().join("base");
        std::fs::write(&path, [7; 2048]).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        // Only host timestamp aging is outside the simulated machine. Cache tests
        // use their own index and never depend on the user's existing entries.
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let index = temp.path().join("index");
        let mount = FileMount::new().with_base_hash_cache(Some(index.clone()));
        let kind = DriveKind::HardDisk {
            geometry: HardDiskGeometry {
                cylinders: 1,
                heads: 1,
                sectors_per_track: 4,
                bytes_per_sector: 512,
            },
        };
        let base =
            assembly::test_support::verify_mounted_base(&mount, &path, None, &kind, 0).unwrap();
        if !index.exists() {
            eprintln!("cache bypassed: this filesystem or metadata identity is not eligible");
            return;
        }
        let before = journal_files::hash_passes();
        let mount = FileMount::new().with_base_hash_cache(Some(index));
        assembly::test_support::verify_mounted_base(
            &mount,
            &path,
            Some(base.sha256()),
            &DriveKind::AtapiCdrom,
            0,
        )
        .unwrap();
        let error =
            assembly::test_support::verify_mounted_base(&mount, &path, Some([0; 32]), &kind, 0)
                .err()
                .unwrap();
        assert!(matches!(error, ConfigError::DriveImageSha256 { .. }));
        assert_eq!(journal_files::hash_passes(), before);
        assert!(FileMount::default().base_hash_cache.is_none());
    }
}
