// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host-only sparse journal-base assembly measurement; no guest instructions run.
use assembly::*;
use cpu::Cpu;
use std::{path::PathBuf, rc::Rc};

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("prepare or run");
    let root = PathBuf::from(args.next().expect("temporary directory"));
    let geometry = HardDiskGeometry {
        cylinders: 16383,
        heads: 16,
        sectors_per_track: 63,
        bytes_per_sector: 512,
    };
    if mode == "prepare" {
        std::fs::create_dir(&root).unwrap();
        std::fs::File::create(root.join("base.img"))
            .unwrap()
            .set_len(geometry.image_bytes())
            .unwrap();
        let mut permissions = std::fs::metadata(root.join("base.img"))
            .unwrap()
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(root.join("base.img"), permissions).unwrap();
        println!("base_bytes={}", geometry.image_bytes());
        return;
    }
    assert_eq!(mode, "run");
    let mount =
        machine_file::FileMount::new().with_base_hash_cache(Some(root.join("base-index.v1")));
    let mut config = at_boot(vec![0xF4]);
    let ide = IdeCfg {
        model: AtaControllerModel::Ata,
        base: 0x1f0,
        control: 0x3f6,
    };
    config.devices.push(
        DeviceConfig::new(DeviceId::Ide, DeviceKind::Ide(ide), ide.port_windows()).with_irq(14),
    );
    config.drives.push(DriveConfig {
        controller: DeviceId::Ide,
        unit: 0,
        kind: DriveKind::HardDisk { geometry },
        image: ImageSource::File(root.join("base.img")),
        expected_sha256: None,
        write: WriteMode::journal(root.join("disk.upfj")),
        media: None,
    });
    let before = journal_files::hash_passes();
    let start = std::time::Instant::now();
    let machine = assemble_mounted(
        &config,
        &ObservationPolicy::default(),
        AssemblyOptions::default(),
        Rc::new(mount),
    )
    .unwrap();
    println!(
        "assembly_ms={:.3} hash_passes={} retired={} cache_exists={}",
        start.elapsed().as_secs_f64() * 1000.0,
        journal_files::hash_passes() - before,
        machine.machine.cpu().retired(),
        root.join("base-index.v1").exists()
    );
    drop(machine);
}
