// SPDX-License-Identifier: AGPL-3.0-or-later
//! File-backed optical catalogues and host-boundary verification.
use assembly::*;
use cpu::Cpu;
use devices::atapi::{CdChangeError, CdReadError};
use machine_file::FileMount;
use sha2::{Digest, Sha256};
use std::{cell::Cell, path::Path, rc::Rc};
use unemu_core_api::ContentReader;

struct Tree(std::path::PathBuf);
impl Tree {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "optical-list-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn disc(&self, name: &str, size: u64) -> std::path::PathBuf {
        let path = self.0.join(name);
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        path
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn config(paths: &[std::path::PathBuf], empty: bool) -> MachineConfig {
    let mut config = at_boot(vec![0xEB, 0xFE]);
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
        kind: DriveKind::AtapiCdrom,
        controller: DeviceId::IdeSecondary,
        unit: 0,
        image: ImageSource::Blank { size: 0 },
        expected_sha256: None,
        write: WriteMode::ReadOnly,
        media: Some(FloppyMediaList {
            entries: paths
                .iter()
                .map(|p| FloppyMedium {
                    image: ImageSource::File(p.clone()),
                    expected_sha256: None,
                    name: p.file_name().unwrap().to_string_lossy().into(),
                    write: WriteMode::ReadOnly,
                })
                .collect(),
            empty,
            inserted: 0,
        }),
    });
    config
}

#[derive(Default)]
struct Reads {
    bytes: Cell<u64>,
    largest: Cell<usize>,
}
struct Reader {
    inner: Box<dyn ContentReader>,
    reads: Rc<Reads>,
}
impl ContentReader for Reader {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), unemu_core_api::Error> {
        self.reads
            .bytes
            .set(self.reads.bytes.get() + buf.len() as u64);
        self.reads
            .largest
            .set(self.reads.largest.get().max(buf.len()));
        self.inner.read_at(offset, buf)
    }
}
struct CountingMount {
    paths: Vec<std::path::PathBuf>,
    reads: Vec<Rc<Reads>>,
}
impl Mount for CountingMount {
    fn image(&self, path: &Path) -> Result<ImageBytes, MountError> {
        assert!(
            !self.paths.iter().any(|p| p == path),
            "disc must never be loaded whole"
        );
        FileMount::new().image(path)
    }
    fn content_reader(&self, path: &Path) -> Result<Box<dyn ContentReader>, MountError> {
        let index = self.paths.iter().position(|p| p == path).unwrap();
        Ok(Box::new(Reader {
            inner: FileMount::new().content_reader(path)?,
            reads: self.reads[index].clone(),
        }))
    }
    fn disk_base(
        &self,
        _: &Path,
        _: &dyn Fn(u64) -> Result<(), ConfigError>,
    ) -> Result<DiskBase, MountError> {
        panic!("catalogue assembly must not eagerly hash a disc")
    }
    fn journal(&self, _: &Path) -> Result<JournalStore, MountError> {
        panic!("CD is read-only")
    }
    fn check_outputs(&self, config: &MachineConfig) -> Result<(), ConfigError> {
        FileMount::new().check_outputs(config)
    }
}
fn assemble_counted(
    config: &MachineConfig,
    paths: &[std::path::PathBuf],
) -> (AssembledMachine, Vec<Rc<Reads>>) {
    let reads: Vec<_> = paths.iter().map(|_| Rc::new(Reads::default())).collect();
    let mount = CountingMount {
        paths: paths.to_vec(),
        reads: reads.clone(),
    };
    let machine = assemble_mounted(
        config,
        &ObservationPolicy::default(),
        AssemblyOptions::default(),
        Rc::new(mount),
    )
    .unwrap();
    (machine, reads)
}

#[test]
fn sparse_catalogue_reads_only_the_inserted_disc_with_bounded_buffers() {
    let tree = Tree::new();
    let size = 650 * 1024 * 1024;
    let paths: Vec<_> = (0..3)
        .map(|i| tree.disc(&format!("disc{i}.iso"), size))
        .collect();
    let cfg = config(&paths, true);
    let (mut delayed, reads) = assemble_counted(&cfg, &paths);
    assert!(reads.iter().all(|r| r.bytes.get() == 0));
    assert!(delayed
        .cdrom(DeviceId::IdeSecondary)
        .unwrap()
        .catalogue()
        .all(|m| !m.identity_verified()));
    delayed.machine.run_bounded(Some(100)).unwrap();
    let retired = delayed.machine.cpu().retired();
    delayed
        .change_cdrom(DeviceId::IdeSecondary, FloppyAction::Insert(1))
        .unwrap();
    assert_eq!(delayed.machine.cpu().retired(), retired);
    assert_eq!(reads[0].bytes.get(), 0);
    assert_eq!(reads[1].bytes.get(), size);
    assert_eq!(reads[2].bytes.get(), 0);
    assert_eq!(reads[1].largest.get(), 65536);
    let cd = delayed.cdrom(DeviceId::IdeSecondary).unwrap();
    let disc = cd.catalogue().nth(1).unwrap();
    assert!(disc.identity_verified());
    assert_eq!(
        disc.read_cooked((size / 2048 - 1) as u32).unwrap(),
        [0; 2048]
    );
    delayed
        .change_cdrom(DeviceId::IdeSecondary, FloppyAction::Eject)
        .unwrap();
    let after_read = reads[1].bytes.get();
    delayed
        .change_cdrom(DeviceId::IdeSecondary, FloppyAction::Insert(1))
        .unwrap();
    assert_eq!(
        reads[1].bytes.get(),
        after_read + 1,
        "a verified disc is only probed, not hashed twice"
    );
    let mut initial_cfg = cfg;
    let list = initial_cfg.drives[0].media.as_mut().unwrap();
    list.empty = false;
    list.inserted = 1;
    let (mut initial, reads) = assemble_counted(&initial_cfg, &paths);
    assert_eq!(reads[1].bytes.get(), size + 1);
    assert_eq!(reads[0].bytes.get() + reads[2].bytes.get(), 0);
    initial.machine.run_bounded(Some(100)).unwrap();
    assert_eq!(
        initial.machine.cpu().retired(),
        delayed.machine.cpu().retired()
    );
    assert_eq!(initial.machine.clock(), delayed.machine.clock());
}

#[test]
fn later_hash_mismatch_preserves_the_typed_error_and_leaves_a_running_empty_drive() {
    let tree = Tree::new();
    let paths = [tree.disc("first.iso", 2048), tree.disc("later.iso", 2048)];
    let mut cfg = config(&paths, false);
    cfg.drives[0].media.as_mut().unwrap().entries[1].expected_sha256 = Some([0x55; 32]);
    let mut machine = machine_file::assemble(&cfg).unwrap();
    let error = machine
        .change_cdrom(DeviceId::IdeSecondary, FloppyAction::Insert(1))
        .unwrap_err();
    let CdChangeError::Verification(source) = error else {
        panic!("expected verification error")
    };
    let error = source.downcast::<ConfigError>().unwrap();
    assert!(matches!(*error, ConfigError::DriveImageSha256 { .. }));
    assert_eq!(
        machine.cdrom(DeviceId::IdeSecondary).unwrap().inserted(),
        None
    );
    let pending = machine
        .cdrom(DeviceId::IdeSecondary)
        .unwrap()
        .catalogue()
        .nth(1)
        .unwrap();
    assert!(!pending.identity_verified());
    assert_eq!(pending.read_cooked(0), Err(CdReadError::Unreadable));
    machine.machine.run_bounded(Some(100)).unwrap();
    assert!(machine.machine.cpu().retired() >= 100);
    cfg.drives[0].media.as_mut().unwrap().inserted = 1;
    let AssemblyError::Config(start_error) = machine_file::assemble(&cfg).err().unwrap() else {
        panic!("expected configuration error")
    };
    assert_eq!(*error, start_error);
    cfg.drives[0].media.as_mut().unwrap().entries[1].expected_sha256 =
        Some(Sha256::digest([0; 2048]).into());
    cfg.drives[0].media.as_mut().unwrap().empty = true;
    let mut correct = machine_file::assemble(&cfg).unwrap();
    correct
        .change_cdrom(DeviceId::IdeSecondary, FloppyAction::Insert(1))
        .unwrap();
    assert_eq!(
        correct
            .cdrom(DeviceId::IdeSecondary)
            .unwrap()
            .catalogue()
            .nth(1)
            .unwrap()
            .read_cooked(0)
            .unwrap(),
        [0; 2048]
    );
}

#[test]
fn file_lowering_retains_catalogue_paths_and_check_eagerly_rejects_later_bad_pins() {
    let tree = Tree::new();
    tree.disc("first.iso", 2048);
    tree.disc("later.iso", 2048);
    std::fs::write(tree.0.join("bios.bin"), vec![0xF4; 32768]).unwrap();
    let document = tree.0.join("machine.toml");
    std::fs::write(&document, format!("schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nid='ide-secondary'\nkind='ide'\nport=368\nirq=15\n[[card.drives]]\nchannel='master'\ntype='atapi-cdrom'\nempty=true\nmedia=[{{image='first.iso'}},{{image='later.iso',sha256='{}'}}]\n", "55".repeat(32))).unwrap();
    let options = AssemblyOptions {
        allow_unlisted_firmware: true,
    };
    let loaded = machine_file::load_for_assembly(&document, options).unwrap();
    assert!(loaded.config.drives[0]
        .media
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .all(|m| matches!(m.image, ImageSource::File(_))));
    assert!(loaded.assemble(&ObservationPolicy::default()).is_ok());
    assert!(loaded
        .check()
        .unwrap_err()
        .to_string()
        .contains("sha256 mismatch"));
}

#[cfg(unix)]
#[test]
fn verified_optical_reader_rejects_same_length_overwrite_with_restored_mtime() {
    use devices::atapi::CdMedia;
    let tree = Tree::new();
    let path = tree.disc("disc.iso", 2048);
    let media = assembly::cdrom::IsoMedia::from_reader(
        FileMount::new().content_reader(&path).unwrap(),
        Some(Sha256::digest([0; 2048]).into()),
        "disc.iso".into(),
    )
    .unwrap();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::fs::write(&path, [0x5A; 2048]).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(media.read_cooked(0), Err(CdReadError::Unreadable));
}

#[test]
fn changed_optical_file_is_refused_after_eject_and_leaves_drive_empty() {
    let tree = Tree::new();
    let path = tree.disc("disc.iso", 2048);
    let mut machine = assemble_mounted(
        &config(std::slice::from_ref(&path), false),
        &ObservationPolicy::default(),
        AssemblyOptions::default(),
        Rc::new(FileMount::new()),
    )
    .unwrap();
    machine
        .change_cdrom(DeviceId::IdeSecondary, FloppyAction::Eject)
        .unwrap();
    std::fs::write(&path, [0x5A; 4096]).unwrap();
    assert!(matches!(
        machine.change_cdrom(DeviceId::IdeSecondary, FloppyAction::Insert(0)),
        Err(CdChangeError::Verification(_))
    ));
    assert_eq!(
        machine.cdrom(DeviceId::IdeSecondary).unwrap().inserted(),
        None
    );
}
