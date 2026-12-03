// SPDX-License-Identifier: AGPL-3.0-or-later
//! Contract lifecycle and boundary regressions over synthetic PC programs.

use super::*;
use cpu::Cpu;
use unemu_core_api::{Key, KeyState, PadControl, WriteTarget};

fn pc(program: Vec<u8>) -> PcMachine {
    let config = assembly::at_keyboard(program);
    PcMachine::from_assembled(&config, assembly::assemble(&config).unwrap()).unwrap()
}

fn press() -> InputEvent {
    InputEvent::key(KEYBOARD_PORT, Key::A, KeyState::Pressed)
}

fn medium() -> NewMedium<'static> {
    NewMedium::new(
        "blank",
        unemu_core_api::Content::Bytes(vec![]),
        [0; 32],
        0,
        "raw",
        WriteTarget::ReadOnly,
    )
}

#[test]
fn contract_finish_is_terminal_and_preserves_inspection() {
    let mut machine = pc(vec![0xFA, 0xF4]);
    let before = (machine.now(), machine.steps());
    assert_eq!(machine.finish(), Ok(Finished::new()));
    assert_eq!(machine.status(), Status::Finished);
    assert_eq!(machine.finish().unwrap_err().kind, ErrorKind::Usage);
    assert_eq!(machine.status(), Status::Finished);
    assert_eq!((machine.now(), machine.steps()), before);
    assert!(!machine.description().features.media_additions);
    assert!(machine.state_identity().is_none());
    machine.slot_states();
    machine.drain_messages(&mut Vec::new());
    machine.drain_audio(&mut Vec::new()).unwrap();
}

#[test]
fn contract_status_rejections_precede_unsupported_operations() {
    for status in [Status::Off, Status::Failed, Status::Finished] {
        let mut machine = pc(vec![0xEB, 0xFE]);
        machine.input(press()).unwrap();
        let queued = machine.keyboard.pending_events();
        machine.status = status;
        assert_eq!(machine.input(press()).unwrap_err().kind, ErrorKind::Usage);
        assert_eq!(machine.keyboard.pending_events(), queued);
        assert_eq!(
            machine.add_medium(SlotId(255), medium()).unwrap_err().kind,
            ErrorKind::Usage
        );
        assert_eq!(
            machine
                .change_medium(SlotId(255), MediaAction::Insert(255))
                .unwrap_err()
                .kind,
            ErrorKind::Usage
        );
        assert_eq!(
            machine.reset(ResetKind::Soft).unwrap_err().kind,
            ErrorKind::Usage
        );
        assert_eq!(
            machine.reset(ResetKind::Hard).unwrap_err().kind,
            if status == Status::Off {
                ErrorKind::Unsupported
            } else {
                ErrorKind::Usage
            }
        );
        if status != Status::Off {
            assert_eq!(
                machine
                    .run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true))
                    .unwrap_err()
                    .kind,
                ErrorKind::Usage
            );
            assert_eq!(
                machine.save_state(&mut Vec::new()).unwrap_err().kind,
                ErrorKind::Usage
            );
            assert_eq!(
                machine.load_state(&mut &[][..]).unwrap_err().kind,
                ErrorKind::Usage
            );
            assert_eq!(machine.finish().unwrap_err().kind, ErrorKind::Usage);
            machine.set_outputs(Outputs::NONE.with_audio(true));
            assert!(!machine.audio.enabled.get());
        } else {
            assert_eq!(
                machine.save_state(&mut Vec::new()).unwrap_err().kind,
                ErrorKind::Unsupported
            );
            assert_eq!(
                machine.load_state(&mut &[][..]).unwrap_err().kind,
                ErrorKind::Unsupported
            );
            machine.finish().unwrap();
            assert_eq!(machine.status(), Status::Finished);
        }
        assert_eq!(machine.keyboard.pending_events(), queued);
    }
}

#[test]
fn contract_input_refuses_invalid_ports_kinds_and_buttons_without_queue_changes() {
    let mut machine = pc(vec![0xEB, 0xFE]);
    // Advertise the relative pointer to exercise its controls independently of wiring.
    machine.description.inputs.push(InputPortDescription::new(
        POINTER_PORT,
        InputKind::relative_pointer(3),
        "Mouse",
    ));
    machine.input(press()).unwrap();
    machine
        .input(InputEvent::pointer_motion(POINTER_PORT, 5, 6))
        .unwrap();
    for event in [
        InputEvent::key(PortId(255), Key::A, KeyState::Pressed),
        InputEvent::key(POINTER_PORT, Key::A, KeyState::Pressed),
        InputEvent::pointer_motion(KEYBOARD_PORT, 1, 2),
        InputEvent::pointer_button(POINTER_PORT, 3, true),
        InputEvent::pointer_button(PortId(255), 0, true),
        InputEvent::pointer_position(POINTER_PORT, Some((1, 2))),
        InputEvent::pad(KEYBOARD_PORT, PadControl::A, true),
    ] {
        assert_eq!(
            machine.input(event.clone()).unwrap_err().kind,
            ErrorKind::Usage,
            "{event:?}"
        );
        assert_eq!(machine.keyboard.pending_events(), 1);
    }
    assert_eq!(
        machine.mouse.deliver(|_| true),
        [crate::MouseInput {
            dx: 5,
            dy: 6,
            buttons: 0
        }]
    );
    let mut absent = pc(vec![0xEB, 0xFE]);
    assert_eq!(
        absent
            .input(InputEvent::pointer_motion(POINTER_PORT, 1, 2))
            .unwrap_err()
            .kind,
        ErrorKind::Usage
    );
}

#[test]
fn contract_unbounded_run_accepts_a_guest_halt() {
    let mut machine = pc(vec![0xFA, 0xF4]);
    assert_eq!(
        machine.run(RunLimit::steps(0).with_steps(None)),
        Ok(Stop::Halted)
    );
    assert_eq!(machine.status(), Status::Halted);
    assert_eq!(machine.steps(), 2);
}

#[test]
fn contract_halted_and_off_runs_skip_validation_and_input() {
    for status in [Status::Halted, Status::Off] {
        let mut machine = pc(vec![0xEB, 0xFE]);
        machine.input(press()).unwrap();
        machine.status = status;
        let before = (machine.now(), machine.steps(), keyboard_state(&machine));
        assert_eq!(
            machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
            Ok(if status == Status::Halted {
                Stop::Halted
            } else {
                Stop::PoweredOff
            })
        );
        assert_eq!(machine.keyboard.pending_events(), 1);
        assert_eq!(
            (machine.now(), machine.steps(), keyboard_state(&machine)),
            before
        );
    }
}

fn keyboard_state(machine: &PcMachine) -> Vec<u8> {
    let index = machine.assembled.device_index[&DeviceId::Keyboard];
    machine
        .assembled
        .machine
        .bus()
        .device(index)
        .unwrap()
        .save()
}

#[test]
fn contract_reached_limits_deliver_input_without_execution() {
    for deadline in [false, true] {
        let mut machine = pc(vec![0xEB, 0xFE]);
        machine.input(press()).unwrap();
        let before = keyboard_state(&machine);
        assert_eq!(
            machine.run(if deadline {
                RunLimit::until(Ticks(0))
            } else {
                RunLimit::steps(0)
            }),
            Ok(if deadline {
                Stop::Deadline
            } else {
                Stop::Steps
            })
        );
        assert_eq!((machine.now(), machine.steps()), (Ticks(0), 0));
        assert_eq!(machine.keyboard.pending_events(), 0);
        assert_ne!(keyboard_state(&machine), before);
    }
}

#[test]
fn contract_ready_reset_clears_queued_and_held_controls_and_keeps_counters() {
    let mut machine = pc(vec![0xEB, 0xFE]);
    machine.run(RunLimit::steps(3)).unwrap();
    machine.input(press()).unwrap();
    machine.mouse.button(0, true);
    machine.mouse.motion(5, 6);
    let before = (machine.now(), machine.steps());
    machine.reset(ResetKind::Soft).unwrap();
    assert_eq!(machine.status(), Status::Ready);
    assert_eq!((machine.now(), machine.steps()), before);
    assert_eq!(machine.keyboard.pending_events(), 0);
    machine.input(InputEvent::ReleaseAll).unwrap();
    assert_eq!(
        machine.keyboard.pending_events(),
        0,
        "reset released held keys"
    );
    assert!(
        machine.mouse.deliver(|_| true).is_empty(),
        "reset cleared mouse state and motion"
    );
}

#[test]
fn contract_halted_reset_clears_mouse_queue_and_held_buttons() {
    let mut machine = pc(vec![0xFA, 0xF4]);
    machine.run(RunLimit::steps(0).with_steps(None)).unwrap();
    machine.input(press()).unwrap();
    machine.mouse.button(0, true);
    machine.mouse.motion(5, 6);
    let before = (machine.now(), machine.steps());
    machine.reset(ResetKind::Soft).unwrap();
    assert_eq!((machine.now(), machine.steps()), before);
    assert_eq!(machine.keyboard.pending_events(), 0);
    machine.mouse.release();
    assert!(machine.mouse.deliver(|_| true).is_empty());
}

#[test]
fn contract_invalid_display_is_usage() {
    let config = assembly::at_vga_text(vec![0xFA, 0xF4]);
    let mut machine =
        PcMachine::from_assembled(&config, super::tests::observed(&config, DeviceId::Vga)).unwrap();
    assert_eq!(
        machine.frame(DisplayId(255)).unwrap_err().kind,
        ErrorKind::Usage
    );
}

#[test]
fn contract_halt_takes_precedence_over_a_simultaneous_step_limit() {
    let mut machine = pc(vec![0xFA, 0xF4]);
    assert_eq!(machine.run(RunLimit::steps(2)), Ok(Stop::Halted));
    assert_eq!(machine.status(), Status::Halted);
}

#[test]
fn contract_frame_stop_accepts_reached_steps_and_delivers_pending_input() {
    let mut machine = pc(vec![0xEB, 0xFE]);
    machine.input(press()).unwrap();
    assert_eq!(
        machine.run(RunLimit::steps(0).with_stop_on_frame(true)),
        Ok(Stop::Steps)
    );
    assert_eq!(machine.keyboard.pending_events(), 0);
    assert_eq!((machine.now(), machine.steps()), (Ticks(0), 0));
}

#[test]
fn contract_reset_releases_buttons_already_delivered_to_real_mice() {
    for serial in [false, true] {
        for halted in [false, true] {
            let mut config = assembly::bios(vec![0xF4; 0x8000], Some(vec![0; 1_474_560]));
            for entry in &mut config.devices {
                match &mut entry.kind {
                    DeviceKind::Keyboard(cfg) => cfg.mouse = !serial,
                    DeviceKind::Uart(cfg) => cfg.mouse = serial,
                    _ => {}
                }
            }
            let assembled = assembly::assemble_with_options(
                &config,
                assembly::AssemblyOptions {
                    allow_unlisted_firmware: true,
                },
            )
            .unwrap();
            let mut machine = PcMachine::from_assembled(&config, assembled).unwrap();
            machine
                .input(InputEvent::pointer_button(POINTER_PORT, 0, true))
                .unwrap();
            assert_eq!(
                machine.mouse.inject_at_boundary(&mut machine.assembled)[0].buttons,
                1
            );
            let buttons = |machine: &mut PcMachine| {
                let index = machine.assembled.mouse_device_index().unwrap();
                let dev = machine
                    .assembled
                    .machine
                    .bus_mut()
                    .device_mut(index)
                    .unwrap()
                    .as_any_mut()
                    .unwrap();
                if serial {
                    dev.downcast_mut::<devices::Uart16550>()
                        .unwrap()
                        .serial_device_mut()
                        .unwrap()
                        .save()[3]
                } else {
                    dev.downcast_mut::<devices::I8042>()
                        .unwrap()
                        .aux_device_mut()
                        .unwrap()
                        .save()[6]
                }
            };
            assert_eq!(buttons(&mut machine), 1, "press reached the emulated mouse");
            if halted {
                machine.status = Status::Halted;
            }
            machine.reset(ResetKind::Soft).unwrap();
            assert_eq!(buttons(&mut machine), 0, "reset released device buttons");
            machine.input(InputEvent::ReleaseAll).unwrap();
            assert!(machine
                .mouse
                .inject_at_boundary(&mut machine.assembled)
                .is_empty());
            assert_eq!(buttons(&mut machine), 0);
        }
    }
}

fn raster_pc(program: Vec<u8>, mode_480: bool, graphics: bool, rate: (u64, u64)) -> PcMachine {
    raster_pc_with_vbe(program, mode_480, graphics, rate, false)
}

fn raster_pc_with_vbe(
    program: Vec<u8>,
    mode_480: bool,
    graphics: bool,
    rate: (u64, u64),
    linear: bool,
) -> PcMachine {
    let mut config = assembly::at_vga_text(program);
    config.clock.retired_per_pit_clock = rate.0;
    config.clock.retired_per_pit_clock_denominator = rate.1;
    config.memory.address_space_bytes = 0xc0000;
    config.memory.ram = vec![assembly::RamRegion::new(0, 0xa0000)];
    config.memory.mmio = vec![assembly::MmioWindow::new(0xa0000, 0x20000, DeviceId::Vga)];
    let card = config
        .devices
        .iter_mut()
        .find(|card| card.id == DeviceId::Vga)
        .unwrap();
    card.kind = DeviceKind::VgaRegisters(assembly::VgaCfg {});
    card.ports = assembly::VgaCfg::port_windows();
    if linear {
        card.kind = DeviceKind::BochsVbe(assembly::BochsVbeCfg { memory_mib: 4 });
        card.ports = assembly::BochsVbeCfg::port_windows();
        config.cpu.chip = assembly::CpuChip::I80386;
    }
    let mut machine =
        PcMachine::from_assembled(&config, super::tests::observed(&config, DeviceId::Vga)).unwrap();
    let bus = machine.assembled.machine.bus_mut();
    bus.port_write(0x3c2, 1, 0x63).unwrap();
    let (total, overflow, start, end, display) = if mode_480 {
        (0x0b, 0x3e, 0xea, 0x0c, 0xdf)
    } else {
        (0xbf, 0x1f, 0x9c, 0x0e, 0x8f)
    };
    for (port, index, value) in [
        (0x3c4, 1, 1),
        (0x3c4, 2, 15),
        (0x3c4, 4, if mode_480 { 6 } else { 14 }),
        (0x3ce, 5, if graphics && !mode_480 { 0x40 } else { 0 }),
        (0x3ce, 6, if graphics { 5 } else { 4 }),
        (0x3ce, 8, 255),
        (0x3d4, 0, 95),
        (0x3d4, 1, 79),
        (0x3d4, 6, total),
        (0x3d4, 7, overflow),
        (0x3d4, 9, if mode_480 { 0 } else { 0x41 }),
        (0x3d4, 0x10, start),
        (0x3d4, 0x11, end),
        (0x3d4, 0x12, display),
        (0x3d4, 0x13, 0x28),
        (0x3d4, 0x14, if mode_480 { 0 } else { 0x40 }),
        (0x3d4, 0x17, 0xa3),
    ] {
        bus.port_write(port, 2, index | value << 8).unwrap();
    }
    for index in 0..16 {
        bus.port_read(0x3da, 1).unwrap();
        bus.port_write(0x3c0, 1, index).unwrap();
        bus.port_write(0x3c0, 1, index).unwrap();
    }
    for (index, value) in [
        (
            0x10,
            if graphics {
                if mode_480 {
                    1
                } else {
                    0x41
                }
            } else {
                0
            },
        ),
        (0x12, 15),
    ] {
        bus.port_read(0x3da, 1).unwrap();
        bus.port_write(0x3c0, 1, index).unwrap();
        bus.port_write(0x3c0, 1, value).unwrap();
    }
    bus.port_read(0x3da, 1).unwrap();
    bus.port_write(0x3c0, 1, 0x20).unwrap();
    bus.port_write(0x3c6, 1, 255).unwrap();
    for (index, rgb) in [(1, [63, 0, 0]), (2, [0, 63, 0])] {
        bus.port_write(0x3c8, 1, index).unwrap();
        for component in rgb {
            bus.port_write(0x3c9, 1, component).unwrap();
        }
    }
    machine
}

fn raster_edge(mode_480: bool, frame: u64) -> u64 {
    let (total, start) = if mode_480 { (525, 490) } else { (449, 412) };
    device::clock::VGA_25
        .edge_at((frame * total + start) * 800)
        .0
}

#[test]
fn contract_frame_stops_report_each_programmed_retrace_once_in_text_and_graphics() {
    for (mode_480, graphics) in [(true, true), (false, true), (false, false)] {
        let mut machine = raster_pc(vec![0xeb, 0xfe], mode_480, graphics, (2, 5));
        assert!(machine.description().features.frame_stops);
        for frame in 0..4 {
            assert_eq!(
                machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
                Ok(Stop::Frame(DisplayId(0)))
            );
            let edge = raster_edge(mode_480, frame);
            assert!(machine.now().0 >= edge);
            assert!(machine.now().0 - edge < (5 * TICKS_PER_PIT_CLOCK).div_ceil(2));
            assert_eq!(
                machine
                    .assembled
                    .machine
                    .bus_mut()
                    .port_read(0x3da, 1)
                    .unwrap()
                    & 8,
                8
            );
            machine.frame(DisplayId(0)).unwrap();
        }
    }
}

#[test]
fn contract_frame_stops_respect_earlier_limits_and_win_simultaneous_limits() {
    let edge = raster_edge(false, 0);
    let mut machine = raster_pc(vec![0xeb, 0xfe], false, true, (1, 1));
    let before = edge - 10 * TICKS_PER_PIT_CLOCK;
    assert_eq!(
        machine.run(RunLimit::until(Ticks(before)).with_stop_on_frame(true)),
        Ok(Stop::Deadline)
    );
    assert!(machine.now().0 < edge);
    let steps = machine.steps() + 1;
    assert_eq!(
        machine.run(RunLimit::steps(steps).with_stop_on_frame(true)),
        Ok(Stop::Steps)
    );
    assert!(machine.now().0 < edge);
    let boundary_step = edge.div_ceil(TICKS_PER_PIT_CLOCK);
    assert_eq!(
        machine.run(
            RunLimit::until(Ticks(edge))
                .with_steps(Some(boundary_step))
                .with_stop_on_frame(true)
        ),
        Ok(Stop::Frame(DisplayId(0)))
    );
    assert_eq!(machine.steps(), boundary_step);
    assert_eq!(
        machine.run(RunLimit::until(Ticks(edge)).with_stop_on_frame(true)),
        Ok(Stop::Deadline)
    );
    assert_eq!(
        machine.run(RunLimit::until(Ticks(raster_edge(false, 1))).with_stop_on_frame(true)),
        Ok(Stop::Frame(DisplayId(0)))
    );
}

#[test]
fn contract_frame_picture_is_owned_at_retrace_and_ordinary_runs_capture_now() {
    let mut machine = raster_pc(vec![0xeb, 0xfe], false, true, (1, 1));
    machine
        .assembled
        .machine
        .bus_mut()
        .mmio_write(0xa0000, 1, 1)
        .unwrap();
    let expected = machine.frame(DisplayId(0)).unwrap().pixels.to_vec();
    assert_eq!(
        machine.run(RunLimit::until(Ticks(raster_edge(false, 1))).with_stop_on_frame(true)),
        Ok(Stop::Frame(DisplayId(0)))
    );
    machine
        .assembled
        .machine
        .bus_mut()
        .mmio_write(0xa0000, 1, 2)
        .unwrap();
    assert!(
        machine.frame(DisplayId(0)).unwrap().pixels == expected,
        "the boundary picture changed"
    );
    assert!(
        machine.frame(DisplayId(0)).unwrap().pixels == expected,
        "the boundary picture changed"
    );
    machine.run(RunLimit::steps(machine.steps() + 1)).unwrap();
    assert!(
        machine.frame(DisplayId(0)).unwrap().pixels != expected,
        "ordinary runs must capture current pixels"
    );
}

#[test]
fn contract_frame_stops_only_partition_execution() {
    use sha2::{Digest, Sha256};
    // CLI; DS=0; INC [0500h]; IN AL,DX; JMP to INC.
    let program = vec![
        0xfa, 0x31, 0xc0, 0x8e, 0xd8, 0xba, 0xda, 3, 0xff, 6, 0, 5, 0xec, 0xeb, 0xf9,
    ];
    for program in [program, vec![0xfb, 0xf4, 0xeb, 0xfd]] {
        for rate in [(1, 1), (5, 2), (2, 5)] {
            let mut plain = raster_pc(program.clone(), false, true, rate);
            let mut stopped = raster_pc(program.clone(), false, true, rate);
            let until = Ticks(raster_edge(false, 3) + 101 * TICKS_PER_PIT_CLOCK);
            assert_eq!(plain.run(RunLimit::until(until)), Ok(Stop::Deadline));
            let mut frames = 0;
            loop {
                match stopped
                    .run(RunLimit::until(until).with_stop_on_frame(true))
                    .unwrap()
                {
                    Stop::Frame(DisplayId(0)) => {
                        frames += 1;
                        stopped.frame(DisplayId(0)).unwrap();
                    }
                    Stop::Deadline => break,
                    other => panic!("unexpected stop: {other:?}"),
                }
            }
            assert_eq!(frames, 4);
            plain.assembled.machine.bus_mut().settle();
            stopped.assembled.machine.bus_mut().settle();
            assert_eq!(
                (
                    plain.now(),
                    plain.steps(),
                    plain.assembled.machine.cpu().retired()
                ),
                (
                    stopped.now(),
                    stopped.steps(),
                    stopped.assembled.machine.cpu().retired()
                )
            );
            assert_eq!(
                plain.assembled.machine.cpu().diagnostic_state(),
                stopped.assembled.machine.cpu().diagnostic_state()
            );
            let hash = |machine: &PcMachine| {
                let mut hash = Sha256::new();
                for region in machine.memory_image().unwrap().regions {
                    hash.update(region.bytes);
                }
                hash.finalize()
            };
            assert_eq!(hash(&plain), hash(&stopped));
            let states = |machine: &PcMachine| {
                (0..)
                    .map_while(|i| machine.assembled.machine.bus().device(i).map(|d| d.save()))
                    .collect::<Vec<_>>()
            };
            assert!(
                states(&plain) == states(&stopped),
                "synchronized device states differ at rate {rate:?}"
            );
        }
    }
}

#[test]
fn contract_frame_stops_recheck_timing_written_by_the_guest() {
    // Switch horizontal total from 100 to 110 characters, then spin.
    let program = vec![0xba, 0xd4, 3, 0xb8, 0, 105, 0xef, 0xeb, 0xfe];
    let mut machine = raster_pc(program, false, true, (1, 1));
    assert_eq!(
        machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
        Ok(Stop::Frame(DisplayId(0)))
    );
    let edge = device::clock::VGA_25.edge_at(412 * 110 * 8).0;
    assert!(machine.now().0 >= edge && machine.now().0 - edge < TICKS_PER_PIT_CLOCK);
    assert_eq!(
        machine
            .assembled
            .machine
            .bus_mut()
            .port_read(0x3da, 1)
            .unwrap()
            & 8,
        8
    );
}

fn assert_same_execution(plain: &mut PcMachine, stopped: &mut PcMachine) {
    plain.assembled.machine.bus_mut().settle();
    stopped.assembled.machine.bus_mut().settle();
    assert_eq!(
        (
            plain.now(),
            plain.steps(),
            plain.assembled.machine.cpu().retired()
        ),
        (
            stopped.now(),
            stopped.steps(),
            stopped.assembled.machine.cpu().retired()
        )
    );
    assert_eq!(
        plain.assembled.machine.cpu().diagnostic_state(),
        stopped.assembled.machine.cpu().diagnostic_state()
    );
    let memory = |machine: &PcMachine| {
        machine
            .memory_image()
            .unwrap()
            .regions
            .into_iter()
            .map(|region| (region.base, region.bytes))
            .collect::<Vec<_>>()
    };
    assert_eq!(memory(plain), memory(stopped));
    let devices = |machine: &PcMachine| {
        (0..)
            .map_while(|index| {
                machine
                    .assembled
                    .machine
                    .bus()
                    .device(index)
                    .map(|device| device.save())
            })
            .collect::<Vec<_>>()
    };
    assert!(
        devices(plain) == devices(stopped),
        "synchronized device states differ"
    );
}

#[test]
fn contract_frame_stops_do_not_report_retrace_before_a_late_timing_write() {
    // LOOP delays the write until tick 12002, after the newly selected edge.
    let program = vec![
        0xb9, 0xdf, 0x2e, 0xe2, 0xfe, 0xba, 0xd4, 3, 0xb8, 0x10, 0, 0xef, 0xeb, 0xfe,
    ];
    let mut machine = raster_pc(program, false, true, (1, 1));
    assert_eq!(
        machine.run(RunLimit::until(Ticks(30_000)).with_stop_on_frame(true)),
        Ok(Stop::Frame(DisplayId(0)))
    );
    let expected = device::clock::VGA_25.edge_at((449 + 256) * 800).0;
    assert_eq!(machine.now().0, expected);
    assert_eq!(
        machine
            .assembled
            .machine
            .bus_mut()
            .port_read(0x3da, 1)
            .unwrap()
            & 8,
        8
    );
}

#[test]
fn contract_frame_stops_preserve_fractional_deadline_after_one_guest_reset() {
    let make = || {
        // Two NOPs, MOV and OUT request one reset after four steps.
        let template = raster_pc(
            vec![0x90, 0x90, 0xb0, 0xfe, 0xe6, 0x64],
            false,
            true,
            (5, 2),
        );
        let mut config = template.config.clone();
        config.memory.address_space_bytes = 0x100000;
        let mut rom = vec![0; 0x8000];
        rom[0x7ff0..0x7ff6].copy_from_slice(&[0xff, 6, 0, 5, 0xeb, 0xfa]);
        config.images.push(assembly::LoadImage {
            base: 0xf8000,
            source: assembly::ImageSource::Inline(rom),
            kind: assembly::ImageKind::Rom,
            provides: Vec::new(),
        });
        PcMachine::from_assembled(&config, super::tests::observed(&config, DeviceId::Vga)).unwrap()
    };
    let mut plain = make();
    let mut stopped = make();
    assert_eq!(plain.run(RunLimit::until(Ticks(100))), Ok(Stop::Deadline));
    assert_eq!(
        stopped.run(RunLimit::until(Ticks(100)).with_stop_on_frame(true)),
        Ok(Stop::Deadline)
    );
    assert_eq!((plain.cpu_resets(), stopped.cpu_resets()), (1, 1));
    assert_eq!(plain.steps(), 252);
    assert_same_execution(&mut plain, &mut stopped);
}

#[test]
fn contract_frame_stops_keep_vram_and_status_accesses_served() {
    // CLI; DS=A000h; DX=3DAh; store, status read, repeat.
    let program = vec![
        0xfa, 0xb8, 0, 0xa0, 0x8e, 0xd8, 0xba, 0xda, 3, 0xc6, 6, 0, 0, 1, 0xec, 0xeb, 0xf8,
    ];
    let mut plain = raster_pc(program.clone(), false, true, (1, 1));
    let mut stopped = raster_pc(program, false, true, (1, 1));
    assert_eq!(
        plain.run(RunLimit::until(Ticks(12_000))),
        Ok(Stop::Deadline)
    );
    assert_eq!(
        stopped.run(RunLimit::until(Ticks(12_000)).with_stop_on_frame(true)),
        Ok(Stop::Deadline)
    );
    let served = stopped.assembled.machine.served_accesses();
    assert!(served.mmio > 3900 && served.ports > 3900, "{served:?}");
    assert_eq!(served, plain.assembled.machine.served_accesses());
    assert_same_execution(&mut plain, &mut stopped);
}

#[test]
fn contract_halted_cpu_reaches_retrace_without_retiring_more_instructions() {
    let mut machine = raster_pc(vec![0xfb, 0xf4, 0xeb, 0xfd], false, true, (2, 5));
    for frame in 0..3 {
        assert_eq!(
            machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
            Ok(Stop::Frame(DisplayId(0)))
        );
        assert_eq!(machine.now().0, raster_edge(false, frame));
        assert_eq!(machine.assembled.machine.cpu().retired(), 2);
    }
}

#[test]
fn contract_dispi_linear_frames_use_the_vga_status_raster_and_keep_boundary_pixels() {
    use devices::bochs_vbe::{DATA_PORT, ENABLED, INDEX_PORT, LFB_BASE, LFB_ENABLED};
    for mode_480 in [false, true] {
        let program = vec![
            0xfa, 0xb8, 0, 0xa0, 0x8e, 0xd8, 0x66, 0xc7, 0x06, 0, 0, 0x33, 0x55, 0x77, 0, 0xb9,
            0x20, 0x4e, 0xe2, 0xfe, 0x66, 0xc7, 0x06, 0, 0, 0x11, 0x22, 0x44, 0, 0xeb, 0xfe,
        ];
        let mut machine = raster_pc_with_vbe(program, mode_480, true, (1, 1), true);
        let bus = machine.assembled.machine.bus_mut();
        for (index, value) in [(1, 640), (2, 480), (3, 32), (4, ENABLED | LFB_ENABLED)] {
            bus.port_write(INDEX_PORT, 2, index).unwrap();
            bus.port_write(DATA_PORT, 2, u32::from(value)).unwrap();
        }
        assert_eq!(
            machine.run(RunLimit::steps(0).with_steps(None).with_stop_on_frame(true)),
            Ok(Stop::Frame(DisplayId(0)))
        );
        assert_eq!(machine.now().0, raster_edge(mode_480, 0));
        assert_eq!(
            machine
                .assembled
                .machine
                .bus_mut()
                .port_read(0x3da, 1)
                .unwrap()
                & 8,
            8
        );
        assert_eq!(
            machine.run(RunLimit::steps(25_000).with_stop_on_frame(true)),
            Ok(Stop::Steps)
        );
        let mut current = [0; 4];
        machine
            .assembled
            .machine
            .cpu()
            .read_mem(LFB_BASE, &mut current)
            .unwrap();
        assert_eq!(current, [0x11, 0x22, 0x44, 0]);
        let frame = machine.frame(DisplayId(0)).unwrap();
        assert_eq!((frame.width, frame.height), (1280, 960));
        assert_eq!(frame.pixels[0], 0x775533);
    }
}

#[test]
fn optical_slot_adds_hashed_iso_and_inserts_ejects_between_runs() {
    let mut config = assembly::at_keyboard(vec![0xFA, 0xF4]);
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
    config.drives.push(assembly::DriveConfig {
        media: Some(assembly::FloppyMediaList {
            entries: vec![],
            empty: true,
            inserted: 0,
        }),
        kind: assembly::DriveKind::AtapiCdrom,
        image: assembly::ImageSource::Blank { size: 0 },
        expected_sha256: None,
        controller: DeviceId::IdeSecondary,
        unit: 0,
        write: assembly::WriteMode::ReadOnly,
    });
    let mut machine =
        PcMachine::from_assembled(&config, assembly::assemble(&config).unwrap()).unwrap();
    assert!(machine.description().features.media_additions);
    let slot = SlotId(4);
    assert_eq!(
        machine
            .description()
            .slots
            .iter()
            .find(|s| s.id == slot)
            .unwrap()
            .kind,
        SlotKind::Optical
    );
    let bytes = vec![0xAA; 4096];
    use sha2::{Digest, Sha256};
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    assert!(machine
        .add_medium(
            slot,
            NewMedium::new(
                "wrong.iso",
                unemu_core_api::Content::Bytes(bytes.clone()),
                [0; 32],
                bytes.len() as u64,
                "iso",
                WriteTarget::ReadOnly
            )
        )
        .is_err());
    assert_eq!(
        machine
            .add_medium(
                slot,
                NewMedium::new(
                    "disc.iso",
                    unemu_core_api::Content::Bytes(bytes.clone()),
                    digest,
                    bytes.len() as u64,
                    "iso",
                    WriteTarget::ReadOnly
                )
            )
            .unwrap(),
        0
    );
    machine.change_medium(slot, MediaAction::Insert(0)).unwrap();
    let state = machine
        .slot_states()
        .into_iter()
        .find(|s| s.id == slot)
        .unwrap();
    assert_eq!(state.inserted, Some(0));
    assert_eq!(state.catalogue[0].sha256, digest);
    assert_eq!(state.catalogue[0].size, 4096);
    machine.change_medium(slot, MediaAction::Eject).unwrap();
    assert_eq!(
        machine
            .slot_states()
            .into_iter()
            .find(|s| s.id == slot)
            .unwrap()
            .inserted,
        None
    );
}

#[test]
fn review_optical_reader_addition_hashes_every_byte_in_bounded_reads() {
    use sha2::{Digest, Sha256};
    use std::{cell::RefCell, rc::Rc};
    use unemu_core_api::{Content, ContentReader};
    struct Reader {
        bytes: Vec<u8>,
        reads: Rc<RefCell<Vec<(u64, usize)>>>,
    }
    impl ContentReader for Reader {
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
            assert!(buf.len() <= 65536, "ISO reads must stay bounded");
            self.reads.borrow_mut().push((offset, buf.len()));
            buf.copy_from_slice(&self.bytes[offset as usize..offset as usize + buf.len()]);
            Ok(())
        }
    }
    let mut config = assembly::at_keyboard(vec![0xFA, 0xF4]);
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
    config.drives.push(assembly::DriveConfig {
        media: Some(assembly::FloppyMediaList {
            entries: vec![],
            empty: true,
            inserted: 0,
        }),
        kind: assembly::DriveKind::AtapiCdrom,
        image: assembly::ImageSource::Blank { size: 0 },
        expected_sha256: None,
        controller: DeviceId::IdeSecondary,
        unit: 0,
        write: assembly::WriteMode::ReadOnly,
    });
    let mut machine =
        PcMachine::from_assembled(&config, assembly::assemble(&config).unwrap()).unwrap();
    let mut bytes = vec![0; 196608];
    let last = bytes.len() - 1;
    bytes[last] = 0x5A;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    for corrupt in [true, false] {
        let reads = Rc::new(RefCell::new(Vec::new()));
        let mut content = bytes.clone();
        if corrupt {
            content[last] ^= 1;
        }
        let result = machine.add_medium(
            SlotId(4),
            NewMedium::new(
                "stream.iso",
                Content::Reader(Box::new(Reader {
                    bytes: content,
                    reads: reads.clone(),
                })),
                digest,
                bytes.len() as u64,
                "iso",
                WriteTarget::ReadOnly,
            ),
        );
        assert_eq!(result.is_err(), corrupt);
        assert_eq!(
            *reads.borrow(),
            [(0, 65536), (65536, 65536), (131072, 65536)]
        );
    }
    let cd = machine.assembled.cdrom(DeviceId::IdeSecondary).unwrap();
    assert_eq!(cd.inserted(), None);
    assert_eq!(cd.catalogue().count(), 1);
    assert_eq!(
        cd.catalogue()
            .next()
            .unwrap()
            .read_cooked((last / 2048) as u32)
            .unwrap()[2047],
        0x5A
    );
}

#[path = "capture_tests.rs"]
mod capture_tests;

#[test]
fn optical_insert_failure_reports_a_warning_and_keeps_the_machine_running() {
    let mut config = assembly::at_keyboard(vec![0xEB, 0xFE]);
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
    config.drives.push(assembly::DriveConfig {
        kind: assembly::DriveKind::AtapiCdrom,
        controller: DeviceId::IdeSecondary,
        unit: 0,
        image: assembly::ImageSource::Blank { size: 0 },
        expected_sha256: None,
        write: assembly::WriteMode::ReadOnly,
        media: Some(assembly::FloppyMediaList {
            empty: true,
            inserted: 0,
            entries: vec![assembly::FloppyMedium {
                image: assembly::ImageSource::Inline(vec![0; 2048]),
                expected_sha256: Some([0x55; 32]),
                name: "later.iso".into(),
                write: assembly::WriteMode::ReadOnly,
            }],
        }),
    });
    let mut machine =
        PcMachine::from_assembled(&config, assembly::assemble(&config).unwrap()).unwrap();
    let before = machine.steps();
    let error = machine
        .change_medium(SlotId(4), MediaAction::Insert(0))
        .unwrap_err();
    assert!(error.to_string().contains("sha256 mismatch"));
    assert_eq!(machine.steps(), before);
    let mut messages = Vec::new();
    machine.drain_messages(&mut messages);
    assert!(messages
        .iter()
        .any(|message| message.level == MessageLevel::Warning
            && message.text.contains("sha256 mismatch")));
    assert_eq!(
        machine
            .assembled
            .cdrom(DeviceId::IdeSecondary)
            .unwrap()
            .inserted(),
        None
    );
    machine.run(RunLimit::steps(before + 100)).unwrap();
    assert!(machine.steps() >= before + 100);
    machine.drain_messages(&mut Vec::new());
}

#[test]
fn optical_catalogue_reports_no_digest_claim_until_first_verified_insert() {
    use sha2::{Digest, Sha256};
    let digest: [u8; 32] = Sha256::digest([0; 2048]).into();
    for pin in [None, Some(digest), Some([0x55; 32])] {
        let mut config = assembly::at_keyboard(vec![0xEB, 0xFE]);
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
        config.drives.push(assembly::DriveConfig {
            kind: assembly::DriveKind::AtapiCdrom,
            controller: DeviceId::IdeSecondary,
            unit: 0,
            image: assembly::ImageSource::Blank { size: 0 },
            expected_sha256: None,
            write: assembly::WriteMode::ReadOnly,
            media: Some(assembly::FloppyMediaList {
                empty: true,
                inserted: 0,
                entries: vec![assembly::FloppyMedium {
                    image: assembly::ImageSource::Inline(vec![0; 2048]),
                    expected_sha256: pin,
                    name: "later.iso".into(),
                    write: assembly::WriteMode::ReadOnly,
                }],
            }),
        });
        let mut machine =
            PcMachine::from_assembled(&config, assembly::assemble(&config).unwrap()).unwrap();
        let catalogue = |machine: &mut PcMachine| {
            machine
                .slot_states()
                .into_iter()
                .find(|s| s.id == SlotId(4))
                .unwrap()
        };
        let before = catalogue(&mut machine);
        assert_eq!(before.inserted, None);
        assert_eq!(before.catalogue.len(), 1);
        assert_eq!(before.catalogue[0].sha256, [0; 32]);
        let result = machine.change_medium(SlotId(4), MediaAction::Insert(0));
        let after = catalogue(&mut machine);
        if pin == Some([0x55; 32]) {
            assert!(result.is_err());
            assert_eq!(after.inserted, None);
            assert_eq!(after.catalogue[0].sha256, [0; 32]);
        } else {
            result.unwrap();
            assert_eq!(after.inserted, Some(0));
            assert_eq!(after.catalogue[0].sha256, digest);
            machine
                .change_medium(SlotId(4), MediaAction::Eject)
                .unwrap();
            assert_eq!(catalogue(&mut machine).catalogue[0].sha256, digest);
        }
    }
}
