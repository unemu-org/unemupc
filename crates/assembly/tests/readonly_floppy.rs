// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only floppy snapshots; persistent-media.md § Tooling and config.
//! NEC µPD765 datasheet, WRITE DATA: write-protected media reject writes.

use assembly::*;
use std::{path::Path, rc::Rc};

struct DiskMount;
impl Mount for DiskMount {
    fn image(&self, path: &Path) -> Result<ImageBytes, MountError> {
        Ok(ImageBytes::new(std::fs::read(path)?))
    }
    fn disk_base(
        &self,
        _: &Path,
        _: &dyn Fn(u64) -> Result<(), ConfigError>,
    ) -> Result<DiskBase, MountError> {
        panic!("a read-only floppy must use an in-memory snapshot")
    }
    fn journal(&self, _: &Path) -> Result<JournalStore, MountError> {
        panic!("a read-only floppy must not open a journal")
    }
    fn check_outputs(&self, _: &MachineConfig) -> Result<(), ConfigError> {
        Ok(())
    }
}

struct Directory(std::path::PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn readonly_floppies_keep_snapshots_after_backing_files_change() {
    let directory =
        Directory(std::env::temp_dir().join(format!("readonly-floppy-{}", std::process::id())));
    std::fs::create_dir_all(&directory.0).unwrap();
    let paths = [directory.0.join("disk.img"), directory.0.join("parked.img")];
    let bytes = vec![0x5a; 1_474_560];
    let digest = DiskBase::from_bytes(&bytes).unwrap().sha256();
    for catalogue in [false, true] {
        for truncate in [false, true] {
            for path in &paths {
                std::fs::write(path, &bytes).unwrap();
            }
            let mut config = floppy_boot(vec![0xf4], Vec::new());
            config.drives[0].write = WriteMode::ReadOnly;
            config.drives[0].image = ImageSource::File(paths[0].clone());
            config.drives[0].expected_sha256 = Some(digest);
            if catalogue {
                config.drives[0].media = Some(FloppyMediaList {
                    entries: paths
                        .iter()
                        .map(|path| FloppyMedium {
                            image: ImageSource::File(path.clone()),
                            expected_sha256: Some(digest),
                            write: WriteMode::ReadOnly,
                            name: path.file_name().unwrap().to_string_lossy().into_owned(),
                        })
                        .collect(),
                    empty: false,
                    inserted: 0,
                });
            }
            let mut machine = assemble_mounted(
                &config,
                &ObservationPolicy::default(),
                AssemblyOptions::default(),
                Rc::new(DiskMount),
            )
            .unwrap();
            for path in &paths {
                if truncate {
                    std::fs::File::create(path).unwrap();
                } else {
                    std::fs::write(path, vec![0xa5; bytes.len()]).unwrap();
                }
                std::fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
                    .unwrap();
            }
            assert!(machine.persistence.is_empty());
            let fdc = machine.floppy(DeviceId::Fdc).unwrap();
            assert_eq!(fdc.catalogue(0).count(), if catalogue { 2 } else { 1 });
            for medium in fdc.catalogue(0) {
                assert_eq!(medium.read_sector(0), [0x5a; 512]);
                assert_eq!(medium.read_sector(2879), [0x5a; 512]);
                assert!(medium.write_protected());
                assert!(!medium.journaled());
            }
        }
    }
}
