// SPDX-License-Identifier: AGPL-3.0-or-later
//! Interpreter retrace lifecycle over IBM VGA/XGA Technical Reference Manual,
//! Graphics and Alphanumeric Modes, and Bochs VBE DISPI (`vbe.h`), including
//! interpreted framebuffer stores.

use super::*;
use devices::bochs_vbe::{DATA_PORT, ENABLED, INDEX_PORT, LFB_BASE};

fn dispi(machine: &mut PcMachine, index: u16, value: u16) {
    let bus = machine.assembled.machine.bus_mut();
    bus.port_write(INDEX_PORT, 2, u32::from(index)).unwrap();
    bus.port_write(DATA_PORT, 2, u32::from(value)).unwrap();
}

fn mode(machine: &mut PcMachine, bpp: u16, width: u16, height: u16) {
    for (index, value) in [(4, 0), (3, bpp), (1, width), (2, height), (4, ENABLED)] {
        dispi(machine, index, value);
    }
}

/// A flat protected-mode guest uses the UART scratch register as a command
/// mailbox, so the host need not mutate a running CPU. Low bits select a target,
/// high bits supply the pixel. Intel 80386 Programmer's Reference Manual,
/// Chapter 10, Initialization, defines the GDT and PE transition.
fn store_program() -> Vec<u8> {
    let mut code = vec![
        0xfa, 0x31, 0xc0, 0x8e, 0xd8, 0x0f, 0x01, 0x16, 0, 0, 0x0f, 0x20, 0xc0, 0x0c, 1, 0x0f,
        0x22, 0xc0, 0x66, 0xea,
    ];
    code.extend_from_slice(&(0x7c00u32 + 26).to_le_bytes());
    code.extend_from_slice(&[8, 0]);
    code.extend_from_slice(&[0x66, 0xb8, 0x10, 0, 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xd0]);
    code.extend_from_slice(&[0x66, 0xba, 0xff, 3]);
    let poll = code.len();
    code.extend_from_slice(&[0xec, 0x84, 0xc0, 0x74, 0xfb]);
    code.extend_from_slice(&[0x0f, 0xb6, 0xc0, 0x89, 0xc1, 0x83, 0xe1, 7, 0x49]);
    code.extend_from_slice(&[0x8b, 0x1c, 0x8d]);
    let targets_patch = code.len();
    code.extend_from_slice(&[0; 4]);
    code.extend_from_slice(&[0xc1, 0xe8, 3, 0xb9, 0, 2, 0, 0]);
    code.extend_from_slice(&[0x88, 0x03, 0x49, 0x75, 0xfb]);
    code.extend_from_slice(&[0x31, 0xc0, 0xee, 0xeb]);
    code.push((poll as isize - code.len() as isize - 1) as u8);
    let targets = 0x7c00 + code.len() as u32;
    code[targets_patch..targets_patch + 4].copy_from_slice(&targets.to_le_bytes());
    for target in [
        LFB_BASE,
        LFB_BASE + 64 * 20 + 7,
        LFB_BASE + 64 * 48,
        0xa0000,
        LFB_BASE + 0x300000,
    ] {
        code.extend_from_slice(&(target as u32).to_le_bytes());
    }
    let gdt = 0x7c00 + code.len() as u32;
    for descriptor in [0u64, 0x00cf9a000000ffff, 0x00cf92000000ffff] {
        code.extend_from_slice(&descriptor.to_le_bytes());
    }
    let gdtr = (0x7c00 + code.len() as u32) as u16;
    code[8..10].copy_from_slice(&gdtr.to_le_bytes());
    code.extend_from_slice(&23u16.to_le_bytes());
    code.extend_from_slice(&gdt.to_le_bytes());
    code
}

fn rig() -> PcMachine {
    raster_pc_with_vbe(store_program(), false, true, (1, 1), true)
}

fn command(machine: &mut PcMachine, target: u32, value: u8) {
    let index = [
        LFB_BASE,
        LFB_BASE + 64 * 20 + 7,
        LFB_BASE + 64 * 48,
        0xa0000,
        LFB_BASE + 0x300000,
    ]
    .iter()
    .position(|&addr| addr == u64::from(target))
    .unwrap() as u8
        + 1;
    machine
        .assembled
        .machine
        .bus_mut()
        .port_write(0x3ff, 1, u32::from((value & 31) << 3 | index))
        .unwrap();
}

fn retrace(machine: &mut PcMachine) -> (u32, u32, Vec<u32>, u64) {
    assert_eq!(
        machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
        Ok(Stop::Frame(DisplayId(0)))
    );
    let frame = machine.frame(DisplayId(0)).unwrap();
    let picture = (frame.width, frame.height, frame.pixels.to_vec());
    (picture.0, picture.1, picture.2, machine.serial)
}

#[test]
fn unchanged_and_offscreen_retraces_do_not_present_or_rasterise() {
    let mut machine = rig();
    mode(&mut machine, 8, 640, 480);
    retrace(&mut machine);
    let pixels = machine.displays[0]
        .picture
        .as_ref()
        .unwrap()
        .pixels
        .as_ptr();
    for step in 0..3 {
        if step == 1 {
            command(&mut machine, (LFB_BASE + 0x300000) as u32, 1);
            dispi(&mut machine, 5, 1);
            machine
                .assembled
                .machine
                .bus_mut()
                .port_write(INDEX_PORT, 2, 1)
                .unwrap();
        }
        assert_eq!(
            machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
            Ok(Stop::Frame(DisplayId(0)))
        );
        assert!(
            machine.displays[0].sink.latest.borrow().is_none(),
            "clean retrace must not present"
        );
        machine.frame(DisplayId(0)).unwrap();
        assert_eq!(
            machine.displays[0]
                .picture
                .as_ref()
                .unwrap()
                .pixels
                .as_ptr(),
            pixels
        );
    }
}

#[test]
fn new_observers_and_capture_epochs_receive_the_next_picture() {
    let mut machine = rig();
    mode(&mut machine, 8, 64, 48);
    retrace(&mut machine);
    machine.assembled.observation.start_epoch();
    assert!(machine
        .assembled
        .capture_display_if_changed(DeviceId::Vga)
        .unwrap());
    assert!(!machine
        .assembled
        .capture_display_if_changed(DeviceId::Vga)
        .unwrap());
    machine
        .assembled
        .observation
        .configure_output(assembly::OutputConfig::default());
    assert!(machine
        .assembled
        .capture_display_if_changed(DeviceId::Vga)
        .unwrap());
    machine
        .assembled
        .observation
        .subscribe(DeviceId::Vga, Box::new(video::CaptureFrameSink::new()))
        .unwrap();
    assert!(machine
        .assembled
        .capture_display_if_changed(DeviceId::Vga)
        .unwrap());
    machine.assembled.capture_text(DeviceId::Vga).unwrap();
    assert!(
        machine
            .assembled
            .capture_display_if_changed(DeviceId::Vga)
            .unwrap(),
        "unconditional capture invalidates the retained stamp"
    );
}
