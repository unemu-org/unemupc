// SPDX-License-Identifier: AGPL-3.0-or-later
//! SeaBIOS console opt-out through schema-1 machine files.
//!
//! QEMU Firmware Configuration Device specification, File Directory;
//! SeaBIOS rel-1.17.0, sercon_setup; IBM VGA/XGA Technical Reference,
//! Video BIOS INT 10h. See machine-files.md §Firmware serial console.

use assembly::{DeviceId, ObservationPolicy, ObservationRequest, OutputKind};
use cpu::Cpu;
use device::ByteStreamKind;

#[path = "support/fixtures.rs"]
mod fixtures;

#[test]
#[ignore = "slow: SeaBIOS and FreeDOS boot with the serial console disabled"]
fn seabios_serial_console_off_reaches_freedos_prompt_without_int10_hook() {
    for fixture in [
        "seabios/bios-1.17.0-isa.bin",
        "seabios/build/vgabios-1.17.0-stdvga.bin",
        "freedos/freedos.img",
    ] {
        if fixtures::fixture(fixture).is_none() {
            return;
        }
    }
    assert!(
        include_str!("../../../Cargo.lock").contains("#a0a8aae44f9aafed6231a7a5f9c552a08c54025a")
    );
    let directory = machine_file::test_support::TempDir::new("seabios-serial-console");
    let vendor = format!("{}/", fixtures::root().join("vendor").display());
    // Parents stay relative; only the copied profiles' fixture paths change.
    for name in ["generic-486-seabios.toml", "generic-486-freedos.toml"] {
        let text = std::fs::read_to_string(fixtures::root().join("machines").join(name)).unwrap();
        let text = text.replace("\"../vendor/", &format!("\"{vendor}"));
        std::fs::write(directory.path().join(name), text).unwrap();
    }
    let path = directory.path().join("generic-486-freedos.toml");
    let mut document: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    document.insert(
        "firmware".into(),
        toml::Table::from_iter([("serial_console".into(), false.into())]).into(),
    );
    std::fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
    let config = machine_file::load(&path).unwrap();
    let policy = ObservationPolicy {
        routes: vec![
            ObservationRequest {
                device: DeviceId::Vga,
                output: OutputKind::TextScanout,
                byte_limit: 0,
            },
            ObservationRequest {
                device: DeviceId::Uart,
                output: OutputKind::Bytes(ByteStreamKind::SerialTx),
                byte_limit: 65536,
            },
            ObservationRequest {
                device: DeviceId::DebugConsole,
                output: OutputKind::Bytes(ByteStreamKind::DebugConsole),
                byte_limit: 65536,
            },
        ],
        ..Default::default()
    };
    let mut rig = machine_file::assemble_with_observation(&config, &policy).unwrap();
    let mut entered = false;
    let mut screen = String::new();
    for cap in (100_000..=25_000_000).step_by(100_000) {
        rig.machine.run_bounded(Some(cap)).unwrap();
        if let video::Frame::Text(grid) = rig.capture_text(DeviceId::Vga).unwrap().frame {
            screen = grid.rows_as_strings().join("\n");
        }
        if screen.contains("A:\\>") {
            break;
        }
        if !entered && screen.contains("Enter new date") {
            let keyboard = rig.device_index[&DeviceId::Keyboard];
            assembly::inject_scancodes(&mut rig.machine, keyboard, &[0x1C, 0x9C, 0x1C, 0x9C]);
            entered = true;
        }
    }
    assert!(screen.contains("FreeDOS kernel 2044"), "{screen}");
    assert!(screen.contains("FreeCom version 0.86"), "{screen}");
    assert!(
        screen.contains("A:\\>"),
        "FreeDOS prompt budget exhausted: {screen}"
    );

    let mut vector = [0; 4];
    rig.machine.cpu().read_mem(0x10 * 4, &mut vector).unwrap();
    let offset = u16::from_le_bytes([vector[0], vector[1]]);
    let segment = u16::from_le_bytes([vector[2], vector[3]]);
    // The video ROM owns INT 10h directly when SeaBIOS leaves sercon off.
    assert_eq!(segment, 0xC000, "INT 10h = {segment:04X}:{offset:04X}");
    assert_ne!(offset, 0);
    let serial = rig
        .observation
        .drain_bytes(DeviceId::Uart, ByteStreamKind::SerialTx)
        .unwrap();
    let serial_text = String::from_utf8_lossy(&serial);
    // Independent SeaVGABIOS POST debug proves COM1 delivery still works.
    assert!(
        serial_text.contains("Start SeaVGABIOS"),
        "COM1 observer must see SeaVGABIOS POST: {serial_text}"
    );
    for console_text in [
        "SeaBIOS (version",
        "Booting from",
        "FreeDOS kernel",
        "FreeCom version",
        "A:\\>",
    ] {
        assert!(
            !serial_text.contains(console_text),
            "unexpected serial console output: {serial_text}"
        );
    }
    let debug = rig
        .observation
        .drain_bytes(DeviceId::DebugConsole, ByteStreamKind::DebugConsole)
        .unwrap();
    let debug = String::from_utf8_lossy(&debug);
    assert!(
        debug.contains("SeaBIOS (version"),
        "debug observer must see POST: {debug}"
    );
    assert!(!debug.contains("sercon: using ioport"), "{debug}");
    eprintln!(
        "serial_console=false: retired={}, INT 10h={segment:04X}:{offset:04X}, COM1 bytes={}",
        rig.machine.cpu().retired(),
        serial.len()
    );
}
