// SPDX-License-Identifier: AGPL-3.0-or-later
//! SeaBIOS El Torito and FreeDOS CD integration. El Torito Bootable CD-ROM
//! Format Specification §§2.1–2.4; SFF-8020i, READ(10)/READ(12).
//! See `backlog/docs/design/machine-config.md` § ATAPI CD-ROM.

use assembly::{
    DeviceId, DriveConfig, DriveKind, ImageSource, ObservationPolicy, ObservationRequest,
    OutputKind, WriteMode,
};
use cpu::Cpu;
use device::ByteStreamKind;
#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/iso.rs"]
mod iso;

fn configuration(floppy: bool) -> assembly::MachineConfig {
    assert!(fixtures::fixture("seabios/bios-1.17.0-isa.bin").is_some());
    assert!(
        include_str!("../../../Cargo.lock").contains("#260351feb926619032660a41d741433d11db2d0e")
    );
    let path = fixtures::root().join(if floppy {
        "machines/generic-486-freedos.toml"
    } else {
        "machines/generic-486-seabios.toml"
    });
    let mut config = machine_file::load(path).unwrap();
    let ide = assembly::IdeCfg {
        model: assembly::AtaControllerModel::Ata,
        base: 0x170,
        control: 0x376,
    };
    config.devices.push(
        assembly::DeviceConfig::new(
            DeviceId::IdeSecondary,
            assembly::DeviceKind::Ide(ide),
            ide.port_windows(),
        )
        .with_irq(15),
    );
    config.drives.push(DriveConfig {
        media: None,
        kind: DriveKind::AtapiCdrom,
        image: ImageSource::Inline(iso::image()),
        expected_sha256: None,
        controller: DeviceId::IdeSecondary,
        unit: 0,
        write: WriteMode::ReadOnly,
    });
    config
}
fn policy() -> ObservationPolicy {
    ObservationPolicy {
        routes: vec![
            ObservationRequest {
                device: DeviceId::DebugConsole,
                output: OutputKind::Bytes(ByteStreamKind::DebugConsole),
                byte_limit: 65536,
            },
            ObservationRequest {
                device: DeviceId::Uart,
                output: OutputKind::Bytes(ByteStreamKind::SerialTx),
                byte_limit: 65536,
            },
        ],
        ..Default::default()
    }
}

#[test]
#[ignore = "slow: SeaBIOS POST and El Torito no-emulation CD boot"]
fn seabios_boots_project_el_torito_iso() {
    let mut rig = assembly::assemble_with_observation(&configuration(false), &policy()).unwrap();
    let outcome = rig.machine.run_bounded(Some(100_000_000));
    let debug = rig
        .observation
        .drain_bytes(DeviceId::DebugConsole, ByteStreamKind::DebugConsole)
        .unwrap();
    let debug = String::from_utf8_lossy(&debug);
    eprintln!(
        "{outcome:?}; retired={} virtual={}\n{debug}",
        rig.machine.cpu().retired(),
        rig.machine.virtual_time()
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(debug.contains("UNEMU EL TORITO BOOT OK\n"), "{debug}");
    assert_eq!(rig.machine.cpu().retired(), 10_798_316);
    assert_eq!(rig.machine.virtual_time(), 10_885_896);
}

#[test]
fn project_iso_contains_boot_catalogue_and_root_file() {
    let bytes = iso::image();
    assert_eq!(&bytes[16 * 2048..16 * 2048 + 7], b"\x01CD001\x01");
    assert_eq!(
        bytes[22 * 2048..22 * 2048 + 32]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |sum, word| sum
                .wrapping_add(u16::from_le_bytes([word[0], word[1]]))),
        0
    );
    assert_eq!(
        &bytes[24 * 2048..24 * 2048 + iso::CONTENT.len()],
        iso::CONTENT
    );
}

#[test]
#[ignore = "slow: FreeDOS, HIMEMX, UDVD2 and SHSUCDX list and read a CD file"]
fn freedos_lists_and_reads_iso_with_open_cd_driver() {
    let scratch = std::env::temp_dir().join(format!("unemu-cdrom-freedos-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(scratch.clone());
    let floppy = scratch.join("boot.img");
    let result = std::process::Command::new("bash")
        .arg(fixtures::root().join("vendor/freedos/fetch-cdrom.sh"))
        .arg(&floppy)
        .env("FREEDOS_CD_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut config = configuration(true);
    config
        .drives
        .iter_mut()
        .find(|d| d.controller == DeviceId::Fdc)
        .unwrap()
        .image = ImageSource::Inline(std::fs::read(floppy).unwrap());
    let mut rig = assembly::assemble_with_observation(&config, &policy()).unwrap();
    let mut serial = String::new();
    let mut debug = String::new();
    while rig.machine.virtual_time() < 150_000_000 {
        let cap = rig.machine.virtual_time() + 1_000_000;
        let outcome = rig.machine.run_bounded(Some(cap));
        serial.push_str(&String::from_utf8_lossy(
            &rig.observation
                .drain_bytes(DeviceId::Uart, ByteStreamKind::SerialTx)
                .unwrap(),
        ));
        debug.push_str(&String::from_utf8_lossy(
            &rig.observation
                .drain_bytes(DeviceId::DebugConsole, ByteStreamKind::DebugConsole)
                .unwrap(),
        ));
        assert!(outcome.is_ok(), "{outcome:?}\n{serial}\n{debug}");
        if serial.contains("CDTEST DONE") {
            break;
        }
    }
    eprintln!(
        "FreeDOS retired={} virtual={}\n{serial}\n{debug}",
        rig.machine.cpu().retired(),
        rig.machine.virtual_time()
    );
    assert!(
        serial.contains("README"),
        "CD directory was not listed: {serial}"
    );
    assert!(
        serial.contains(std::str::from_utf8(iso::CONTENT).unwrap().trim()),
        "CD file was not read: {serial}"
    );
    assert!(
        serial.contains("CDTEST DONE"),
        "DOS script did not finish: {serial}"
    );
}
