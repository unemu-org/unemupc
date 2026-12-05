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
        include_str!("../../../Cargo.lock").contains("#f4e53863b8c693749fd359eb290748ec47e74023")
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
    assert_eq!(rig.machine.cpu().retired(), 10_799_471);
    assert_eq!(rig.machine.virtual_time(), 10_887_051);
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
    freedos_lists_and_reads_iso_with_open_cd_driver_with(false);
}

fn freedos_cd_configuration() -> assembly::MachineConfig {
    let directory = machine_file::test_support::TempDir::new("unemu-cdrom-freedos");
    let scratch = directory.path();
    let floppy = scratch.join("boot.img");
    let result = std::process::Command::new("bash")
        .arg(fixtures::root().join("vendor/freedos/fetch-cdrom.sh"))
        .arg(&floppy)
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
    config
}

fn freedos_lists_and_reads_iso_with_open_cd_driver_with(differential: bool) {
    let config = freedos_cd_configuration();
    if differential {
        pc_harness::differential::report("atapi-freedos", &config, 1_000_000, 30000000).unwrap();
        return;
    }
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

#[test]
#[ignore = "slow: SeaBIOS boots the data track of a generated mixed-mode BIN/CUE"]
fn seabios_boots_project_mixed_mode_bin_cue() {
    seabios_boots_project_mixed_mode_bin_cue_with(false);
}

fn seabios_boots_project_mixed_mode_bin_cue_with(differential: bool) {
    let directory = machine_file::test_support::TempDir::new("unemu-mixed-cd");
    let scratch = directory.path();
    let mut bin = Vec::new();
    for (lba, cooked) in iso::image().as_chunks::<2048>().0.iter().enumerate() {
        let mut raw = [0; 2352];
        raw[1..11].fill(0xFF);
        let frames = lba + 150;
        let bcd = |v: usize| ((v / 10) << 4 | (v % 10)) as u8;
        raw[12..16].copy_from_slice(&[
            bcd(frames / 4500),
            bcd(frames / 75 % 60),
            bcd(frames % 75),
            1,
        ]);
        raw[16..2064].copy_from_slice(cooked);
        bin.extend_from_slice(&raw);
    }
    for frame in 0..75 * 588 {
        let sample = if frame % 100 < 50 {
            12000i16
        } else {
            -12000i16
        };
        bin.extend_from_slice(&sample.to_le_bytes());
        bin.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(scratch.join("mixed.bin"), bin).unwrap();
    let cue = scratch.join("mixed.cue");
    std::fs::write(&cue, "FILE mixed.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:32\n").unwrap();
    let mut config = configuration(false);
    config.drives.last_mut().unwrap().image = ImageSource::File(cue);
    if differential {
        pc_harness::differential::report("atapi-mixed-mode", &config, 1_000_000, 20000000).unwrap();
        return;
    }
    let mut rig = machine_file::assemble_with_observation(&config, &policy()).unwrap();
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
    let disc = rig
        .cdrom(DeviceId::IdeSecondary)
        .unwrap()
        .catalogue()
        .next()
        .unwrap();
    assert_eq!(disc.tracks().len(), 2);
    assert_eq!(disc.tracks()[1].control_adr, 0x10);
    assert_eq!(
        disc.read_cooked(32),
        Err(devices::atapi::CdReadError::IllegalMode)
    );
}

#[test]
#[ignore = "slow: FreeDOS reads generated CloneCD good and deliberately bad files"]
fn freedos_clonecd_machine_file_reads_good_file_and_reports_bad_sector() {
    use devices::atapi::sector;
    let scratch = std::env::temp_dir().join(format!("unemu-clonecd-dos-{}", std::process::id()));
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
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let batch = scratch.join("AUTOEXEC.BAT");
    // Avoid an interactive critical-error prompt: the DOS program installs its
    // own INT 24h handler returning FAIL, then opens and reads the damaged file.
    let mut program = Vec::new();
    let mov_dx = |code: &mut Vec<u8>| {
        code.push(0xBA);
        let operand = code.len();
        code.extend_from_slice(&[0, 0]);
        operand
    };
    let handler_operand = mov_dx(&mut program);
    program.extend_from_slice(&[0xB8, 0x24, 0x25, 0xCD, 0x21]);
    let filename_operand = mov_dx(&mut program);
    program.extend_from_slice(&[0xB8, 0x00, 0x3D, 0xCD, 0x21, 0x72, 0]);
    let open_failed = program.len() - 1;
    program.extend_from_slice(&[
        0x89, 0xC3, 0xB9, 0x00, 0x08, 0xBA, 0x00, 0x02, 0xB4, 0x3F, 0xCD, 0x21, 0x73, 0,
    ]);
    let read_succeeded = program.len() - 1;
    let error_operand = mov_dx(&mut program);
    program.extend_from_slice(&[0xB4, 0x09, 0xCD, 0x21, 0xB8, 0, 0x4C, 0xCD, 0x21]);
    let unexpected = program.len();
    let unexpected_operand = mov_dx(&mut program);
    program.extend_from_slice(&[0xB4, 0x09, 0xCD, 0x21, 0xB8, 1, 0x4C, 0xCD, 0x21]);
    let handler = program.len();
    program.extend_from_slice(&[0xB0, 3, 0xCF]);
    let filename = program.len();
    program.extend_from_slice(b"D:\\BAD.TXT\0");
    let failed = program.len();
    program.extend_from_slice(b"CCD BAD READ ERROR OK\r\n$");
    let unexpected_text = program.len();
    program.extend_from_slice(b"CCD BAD READ UNEXPECTED\r\n$");
    for (offset, label) in [
        (handler_operand, handler),
        (filename_operand, filename),
        (error_operand, failed),
        (unexpected_operand, unexpected_text),
    ] {
        program[offset..offset + 2].copy_from_slice(&(0x100u16 + label as u16).to_le_bytes());
    }
    for jump in [open_failed, read_succeeded] {
        program[jump] = (unexpected - (jump + 1)) as u8;
    }
    std::fs::write(scratch.join("CCDTEST.COM"), program).unwrap();
    std::fs::write(&batch,b"@ECHO OFF\r\nSHSUCDX /D:UNEMUCD /L:D\r\nTYPE D:\\README.TXT\r\nCCDTEST\r\nECHO CCDTEST DONE\r\n").unwrap();
    for name in ["AUTOEXEC.BAT", "CCDTEST.COM"] {
        let result = std::process::Command::new("mcopy")
            .args(["-o", "-i"])
            .arg(&floppy)
            .arg(scratch.join(name))
            .arg(format!("::{name}"))
            .env("MTOOLS_SKIP_CHECK", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let mut cooked = iso::image();
    // A second directory record points to sector 25; the root's padding is zero.
    let root = &mut cooked[21 * 2048..22 * 2048];
    let mut offset = 0;
    while root[offset] != 0 {
        offset += usize::from(root[offset]);
    }
    let mut bad_record = root[68..114].to_vec();
    assert_eq!(bad_record[0], 46);
    bad_record[0] = 42;
    bad_record.truncate(42);
    bad_record[2..6].copy_from_slice(&25u32.to_le_bytes());
    bad_record[6..10].copy_from_slice(&25u32.to_be_bytes());
    bad_record[10..14].copy_from_slice(&2048u32.to_le_bytes());
    bad_record[14..18].copy_from_slice(&2048u32.to_be_bytes());
    bad_record[32] = 9;
    bad_record[33..42].copy_from_slice(b"BAD.TXT;1");
    root[offset..offset + 42].copy_from_slice(&bad_record);
    let mut image = Vec::new();
    for (lba, data) in cooked.as_chunks::<2048>().0.iter().enumerate() {
        let mut raw = [0; 2352];
        raw[1..11].fill(255);
        let frames = lba + 150;
        let bcd = |v: usize| (((v / 10) << 4) | (v % 10)) as u8;
        raw[12..16].copy_from_slice(&[
            bcd(frames / 4500),
            bcd(frames / 75 % 60),
            bcd(frames % 75),
            1,
        ]);
        raw[16..2064].copy_from_slice(data);
        let edc = sector::edc(&raw[..2064]);
        raw[2064..2068].copy_from_slice(&edc.to_le_bytes());
        let parity = sector::mode1_ecc(&raw);
        raw[2076..].copy_from_slice(&parity);
        if lba == 25 {
            raw[100] ^= 1;
        }
        image.extend(raw);
    }
    std::fs::write(scratch.join("disc.img"), image).unwrap();
    // Recorded Q deliberately differs from synthesized position; no CRC repair.
    let mut sub = vec![0; 32 * 96];
    for frame in sub.as_chunks_mut::<96>().0 {
        frame[12..24].copy_from_slice(&[0x41, 1, 1, 0, 0, 0, 0, 0, 2, 0, 0x12, 0x34]);
    }
    std::fs::write(scratch.join("disc.sub"), sub).unwrap();
    let mut sheet="[CloneCD]\nVersion=3\n[Disc]\nTocEntries=4\nSessions=1\nDataTracksScrambled=0\n[Session 1]\nPreGapMode=1\nPreGapSubC=0\n".to_owned();
    for (n, point, m, s, f, lba) in [
        (0, 0xA0, 1, 0, 0, -150),
        (1, 0xA1, 1, 0, 0, -150),
        (2, 0xA2, 0, 2, 32, 32),
        (3, 1, 0, 2, 0, 0),
    ] {
        sheet.push_str(&format!("[Entry {n}]\nSession=1\nPoint={point}\nADR=1\nControl=4\nPMin={m}\nPSec={s}\nPFrame={f}\nPLBA={lba}\n"));
    }
    sheet.push_str("[TRACK 1]\nMODE=1\nINDEX 1=0\n");
    std::fs::write(scratch.join("disc.ccd"), sheet).unwrap();
    let document = scratch.join("machine.toml");
    let base = fixtures::root()
        .join("machines/generic-486-freedos.toml")
        .canonicalize()
        .unwrap();
    let scratch_path = scratch.canonicalize().unwrap();
    let from: Vec<_> = scratch_path.components().collect();
    let to: Vec<_> = base.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut relative = std::path::PathBuf::new();
    for _ in common..from.len() {
        relative.push("..");
    }
    for part in &to[common..] {
        relative.push(part.as_os_str());
    }
    std::fs::write(&document,format!("schema=1\nextends='{}'\n[[card]]\nid='ide-secondary'\nkind='ide'\nport=368\nirq=15\n[[card.drives]]\nchannel='master'\ntype='atapi-cdrom'\nimage='disc.ccd'\n",relative.display())).unwrap();
    let mut config = machine_file::load(&document).unwrap();
    config
        .drives
        .iter_mut()
        .find(|d| d.controller == DeviceId::Fdc)
        .unwrap()
        .image = ImageSource::Inline(std::fs::read(floppy).unwrap());
    let mut rig = machine_file::assemble_with_observation(&config, &policy()).unwrap();
    let mut serial = String::new();
    while rig.machine.virtual_time() < 150_000_000 {
        let cap = rig.machine.virtual_time() + 1_000_000;
        assert!(rig.machine.run_bounded(Some(cap)).is_ok());
        serial.push_str(&String::from_utf8_lossy(
            &rig.observation
                .drain_bytes(DeviceId::Uart, ByteStreamKind::SerialTx)
                .unwrap(),
        ));
        if serial.contains("CCDTEST DONE") {
            break;
        }
    }
    eprintln!(
        "CloneCD FreeDOS retired={} virtual={}\n{serial}",
        rig.machine.cpu().retired(),
        rig.machine.virtual_time()
    );
    assert!(
        serial.contains(std::str::from_utf8(iso::CONTENT).unwrap().trim()),
        "good file: {serial}"
    );
    assert!(
        serial.contains("CCD BAD READ ERROR OK"),
        "bad sector: {serial}"
    );
    assert!(!serial.contains("CCD BAD READ UNEXPECTED"), "{serial}");
    assert!(serial.contains("CCDTEST DONE"), "{serial}");
}

#[test]
#[ignore = "differential engine campaign: open workload"]
fn diff_engines_atapi_cdrom() {
    pc_harness::differential::report(
        "atapi-el-torito",
        &configuration(false),
        1_000_000,
        20_000_000,
    )
    .unwrap();
}

#[test]
#[ignore = "differential engine campaign: ATAPI open workload"]
fn diff_engines_freedos_lists_and_reads_iso_with_open_cd_driver() {
    freedos_lists_and_reads_iso_with_open_cd_driver_with(true);
}

#[test]
#[ignore = "differential engine campaign: ATAPI open workload"]
fn diff_engines_seabios_boots_project_mixed_mode_bin_cue() {
    seabios_boots_project_mixed_mode_bin_cue_with(true);
}

#[cfg(feature = "host-profile")]
#[derive(Default)]
struct CdCalls {
    ports: std::cell::Cell<u64>,
    data: std::cell::Cell<u64>,
}

#[cfg(feature = "host-profile")]
impl device::profile::HostProfiler for CdCalls {
    fn enter(&self, _: device::profile::ProfilePhase) {}
    fn leave(&self, _: device::profile::ProfilePhase) {}
    fn cpu_run(&self, _: u64, _: u64, _: u64, _: device::profile::ProfileExit) {}
    fn event(&self, _: device::profile::ProfileEvent) {}
    fn access(&self, space: device::profile::ProfileSpace, address: u64, _: bool) {
        if space == device::profile::ProfileSpace::Port && (0x170..=0x177).contains(&address) {
            self.ports.set(self.ports.get() + 1);
            if address == 0x170 {
                self.data.set(self.data.get() + 1);
            }
        }
    }
}

#[test]
#[ignore = "slow: real-mode FreeDOS CD driver with chunks on/off on both engines"]
fn real_mode_cd_driver_chunks_match_single_service_on_both_engines() {
    use pc_harness::differential::Prepared;

    let mut config = freedos_cd_configuration();
    for engine in [assembly::CpuEngine::Interpreter, assembly::CpuEngine::Jit] {
        config.cpu.engine = engine;
        let mut sides = [false, true].map(|enabled| {
            let rig = assembly::assemble_mounted_with_jit(
                &config,
                &policy(),
                assembly::AssemblyOptions {
                    allow_unlisted_firmware: false,
                },
                std::rc::Rc::new(machine_file::FileMount::new()),
                Some(assembly::JitBackendFactory(|| {
                    Box::new(pc_harness::jit_backend())
                })),
            )
            .unwrap();
            assert_eq!(rig.machine.cpu().engine(), engine);
            rig.machine.cpu().set_string_io_enabled(enabled);
            Prepared::new(config.clone(), rig)
        });
        #[cfg(feature = "host-profile")]
        let calls = sides.each_mut().map(|side| {
            let calls = std::rc::Rc::new(CdCalls::default());
            side.assembled
                .machine
                .bus_mut()
                .set_profile(device::profile::ProfileHook::new(calls.clone()));
            calls
        });
        let mut serial = String::new();
        for cap in (1_000_000..=150_000_000).step_by(1_000_000) {
            let outcomes = sides
                .each_mut()
                .map(|side| side.assembled.machine.run_bounded(Some(cap)).unwrap());
            assert_eq!(outcomes[0], outcomes[1], "{engine:?} cap={cap}");
            assert_eq!(
                sides[0].assembled.machine.cpu().completed_steps(),
                sides[1].assembled.machine.cpu().completed_steps(),
            );
            for (device, kind) in [
                (DeviceId::Uart, ByteStreamKind::SerialTx),
                (DeviceId::DebugConsole, ByteStreamKind::DebugConsole),
            ] {
                let output = sides.each_mut().map(|side| {
                    side.assembled
                        .observation
                        .drain_bytes(device, kind)
                        .unwrap()
                });
                assert_eq!(output[0], output[1], "{engine:?} {device:?} cap={cap}");
                if device == DeviceId::Uart {
                    serial.push_str(&String::from_utf8_lossy(&output[0]));
                }
            }
            let states = sides.each_mut().map(|side| side.checkpoint().unwrap());
            assert!(
                states[0].difference(&states[1]).is_none(),
                "{engine:?} cap={cap}: {:?}",
                states[0].difference(&states[1]),
            );
            assert_eq!(
                sides[0].assembled.machine.cpu().diagnostic_state(),
                sides[1].assembled.machine.cpu().diagnostic_state(),
            );
            if serial.contains("CDTEST DONE") {
                break;
            }
        }
        assert!(serial.contains("CDTEST DONE"), "DOS script did not finish");
        assert!(serial.contains("README"), "CD directory was not listed");
        assert!(serial.contains(std::str::from_utf8(iso::CONTENT).unwrap().trim()));
        for (index, side) in sides.iter().enumerate() {
            let machine = &side.assembled.machine;
            assert_eq!(
                machine.cpu().debug_registers().unwrap().mode,
                cpu::DebugMode::Real
            );
            let bulk = machine.string_accesses();
            if index == 0 {
                assert_eq!(bulk.calls, 0);
            } else {
                assert!(bulk.calls > 0 && bulk.elements > bulk.calls, "{bulk:?}");
            }
            eprintln!(
                "REAL_MODE_AB engine={engine:?} chunks={} retired={} completed={} virtual={} clock={:?} bulk={bulk:?}",
                index == 1, machine.cpu().retired(), machine.cpu().completed_steps(),
                machine.virtual_time(), machine.clock(),
            );
            #[cfg(feature = "host-profile")]
            eprintln!(
                "REAL_MODE_CALLS engine={engine:?} chunks={} ide_handlers={} data_handlers={}",
                index == 1,
                calls[index].ports.get(),
                calls[index].data.get(),
            );
        }
        #[cfg(feature = "host-profile")]
        assert!(calls[1].data.get() < calls[0].data.get());
    }
}
