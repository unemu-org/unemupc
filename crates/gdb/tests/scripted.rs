// SPDX-License-Identifier: AGPL-3.0-or-later
//! Socket-free protocol verification for restricted hosts. Uses the same
//! gdbstub event loop as TCP; see `backlog/docs/design/debugger.md` §11.

use cpu::Cpu;
use gdbstub::conn::{Connection, ConnectionExt};
use std::{cell::RefCell, collections::VecDeque, io, rc::Rc};

mod support;

struct Script {
    input: VecDeque<u8>,
    output: Rc<RefCell<Vec<u8>>>,
}

impl Script {
    fn new(commands: &[&str], output: Rc<RefCell<Vec<u8>>>) -> Self {
        let mut input = VecDeque::new();
        for command in commands {
            if *command == "interrupt" {
                input.push_back(3);
            } else {
                let sum = command.bytes().fold(0u8, u8::wrapping_add);
                input.extend(format!("${command}#{sum:02x}").bytes());
            }
        }
        Self { input, output }
    }
}

impl Connection for Script {
    type Error = io::Error;
    fn write(&mut self, byte: u8) -> io::Result<()> {
        self.output.borrow_mut().push(byte);
        Ok(())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ConnectionExt for Script {
    fn read(&mut self) -> io::Result<u8> {
        self.input
            .pop_front()
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    }
    fn peek(&mut self) -> io::Result<Option<u8>> {
        // Commands are sent only after receiving the prior stop. Ctrl-C is
        // the one asynchronous byte supplied while the machine is running.
        Ok(self.input.front().copied().filter(|byte| *byte == 3))
    }
}

fn replies(output: &[u8]) -> Vec<String> {
    let mut packets = Vec::new();
    let mut i = 0;
    while i < output.len() {
        if output[i] != b'$' {
            i += 1;
            continue;
        }
        i += 1;
        let start = i;
        let mut decoded = Vec::new();
        while output[i] != b'#' {
            match output[i] {
                b'}' => {
                    i += 1;
                    decoded.push(output[i] ^ 0x20);
                }
                b'*' => {
                    i += 1;
                    let byte = *decoded.last().unwrap();
                    decoded.extend(std::iter::repeat_n(byte, usize::from(output[i] - 29)));
                }
                byte => decoded.push(byte),
            }
            i += 1;
        }
        let sum = output[start..i]
            .iter()
            .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        assert_eq!(
            u8::from_str_radix(std::str::from_utf8(&output[i + 1..i + 3]).unwrap(), 16).unwrap(),
            sum
        );
        packets.push(String::from_utf8(decoded).unwrap());
        i += 3;
    }
    packets
}

#[test]
fn rsp_registers_memory_breakpoints_monitor_step_interrupt_and_kill() {
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(
        &[
            "qSupported:swbreak+;hwbreak+",
            "qXfer:features:read:target.xml:0,4000",
            "g",
            "p8",
            "p29",
            "mf0100,8",
            "mb0000,4",
            "Mf0100,1:cc",
            "P0=ffffffff",
            "Z2,f0100,1",
            "Z0,f0104,1",
            "c",
            "p8",
            "p0",
            "?",
            "qRcmd,72656773",
            "s",
            "p8",
            "z0,f0104,1",
            "Z1,f0106,1",
            "c",
            "p8",
            "z1,f0106,1",
            "c",
            "interrupt",
            "k",
        ],
        output.clone(),
    );
    let mut rig = support::rig();
    assert_eq!(
        gdb::serve(&mut rig, script, 1_000_000).unwrap(),
        gdb::SessionEnd::Killed
    );
    let replies = replies(&output.borrow());
    assert!(replies[0].contains("qXfer:features:read+"));
    assert!(replies[1].contains("name=\"ip_off\""));
    assert_eq!(replies[2].len(), gdb::arch::WIRE_BYTES * 2);
    assert_eq!(&replies[2][64..72], "00010f00");
    assert_eq!(&replies[3..6], ["00010f00", "00010000", "fab834129090ebfd"]);
    assert!(replies[6..9].iter().all(|reply| reply.starts_with('E')));
    assert_eq!(replies[9], "");
    assert_eq!(replies[10], "OK");
    assert!(replies[11].contains("swbreak"), "{replies:?}");
    assert_eq!(&replies[12..15], ["04010f00", "34120000", "T05thread:01;"]);
    let monitor_end = replies[15..]
        .iter()
        .position(|reply| reply == "OK")
        .unwrap()
        + 15;
    let bytes: Vec<_> = replies[15..monitor_end]
        .iter()
        .flat_map(|reply| {
            reply
                .strip_prefix('O')
                .unwrap()
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|chunk| u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap())
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(String::from_utf8(bytes).unwrap().contains("eax=00001234"));
    let tail = &replies[monitor_end + 1..];
    assert_eq!(&tail[..4], ["S05", "05010f00", "OK", "OK"]);
    assert!(tail[4].contains("hwbreak"));
    assert_eq!(&tail[5..], ["06010f00", "OK", "S02"]);
    let mut code = [0; 8];
    rig.machine.cpu().read_mem(0xf0100, &mut code).unwrap();
    assert_eq!(code, [0xfa, 0xb8, 0x34, 0x12, 0x90, 0x90, 0xeb, 0xfd]);
    assert_eq!(rig.machine.cpu().debug_registers().unwrap().cr2, 0);
}

#[test]
fn resume_skips_the_hit_once_but_stops_again_on_a_loop() {
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(
        &["Z0,f0105,1", "c", "qRcmd,72656773", "c", "k"],
        output.clone(),
    );
    let mut rig = support::rig();
    gdb::serve(&mut rig, script, 100).unwrap();
    assert_eq!(rig.machine.virtual_time(), 6);
    assert_eq!(rig.machine.cpu().debug_registers().unwrap().eip, 0x105);
    assert_eq!(
        replies(&output.borrow())
            .iter()
            .filter(|reply| reply.contains("swbreak"))
            .count(),
        2
    );
}

#[test]
fn detach_leaves_the_machine_stopped_and_cap_exits_the_target() {
    for (commands, expected, step) in [
        (vec!["D"], gdb::SessionEnd::Detached, 1),
        (
            vec!["c"],
            gdb::SessionEnd::Stopped(machine::RunOutcome::RetiredCapReached),
            10,
        ),
    ] {
        let output = Rc::new(RefCell::new(Vec::new()));
        let script = Script::new(&commands, output.clone());
        let mut rig = support::rig();
        assert_eq!(gdb::serve(&mut rig, script, 10).unwrap(), expected);
        assert_eq!(rig.machine.virtual_time(), step);
    }
}

#[test]
fn paged_rsp_reads_and_unmapped_errors_leave_cpu_and_page_tables_unchanged() {
    let root = std::env::var_os("UNEMUPC_FIXTURE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let rom = match std::fs::read(root.join("vendor/i386-paging-test/i386-paging-test.bin")) {
        Ok(rom) => rom,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            assert_ne!(
                std::env::var_os("UNEMUPC_REQUIRE_FIXTURES").as_deref(),
                Some(std::ffi::OsStr::new("1")),
                "required open paging fixture missing"
            );
            eprintln!("open paging fixture unavailable: {error}");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    assert_eq!(
        assembly::test_support::fixture_sha256(&rom),
        "a3d80f6e361719cb5b82da7fee983652f4a91b9fedee20f704b70f41f66881bf"
    );
    let mut rig = support::assemble_rom(rom, 12_000);
    let before = rig.machine.cpu().debug_registers().unwrap();
    assert!(before.paging);
    let tables = |rig: &assembly::AssembledMachine| {
        (0x12000..0x15000)
            .map(|at| rig.machine.cpu().debug_read_physical(at).unwrap())
            .collect::<Vec<_>>()
    };
    let table_before = tables(&rig);
    let clock_before = rig.machine.clock();
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(&["m400000,8", "m80000000,4", "k"], output.clone());
    gdb::serve(&mut rig, script, 20_000).unwrap();
    let replies = replies(&output.borrow());
    assert_eq!(replies[0], "ddccbbaa00000000");
    assert!(replies[1].starts_with('E'));
    assert_eq!(rig.machine.cpu().debug_registers().unwrap(), before);
    assert_eq!(tables(&rig), table_before);
    assert_eq!(rig.machine.clock(), clock_before);
}

#[test]
fn core_xml_has_mandatory_x87_registers_before_custom_registers() {
    let xml = include_str!("../src/target.xml");
    let features: Vec<_> = xml.split("<feature name=\"").skip(1).collect();
    let core = features
        .iter()
        .find(|feature| feature.starts_with("org.gnu.gdb.i386.core\""))
        .unwrap();
    let registers: Vec<_> = core
        .split("</feature>")
        .next()
        .unwrap()
        .split("<reg name=\"")
        .skip(1)
        .map(|reg| {
            let (name, attributes) = reg.split_once('"').unwrap();
            let size = attributes
                .split("bitsize=\"")
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let number = attributes
                .split("regnum=\"")
                .nth(1)
                .unwrap()
                .split('"')
                .next()
                .unwrap()
                .parse::<usize>()
                .unwrap();
            (name, size, number)
        })
        .collect();
    let names = [
        "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "eip", "eflags", "cs", "ss", "ds",
        "es", "fs", "gs", "st0", "st1", "st2", "st3", "st4", "st5", "st6", "st7", "fctrl", "fstat",
        "ftag", "fiseg", "fioff", "foseg", "fooff", "fop",
    ];
    let expected: Vec<_> = names
        .into_iter()
        .enumerate()
        .map(|(id, name)| (name, if (16..24).contains(&id) { 80 } else { 32 }, id))
        .collect();
    assert_eq!(registers, expected);
    assert_eq!(features.len(), 2);
    assert!(features[1].starts_with("org.unemu.pc.system\""));
}

#[test]
fn large_memory_read_into_a_hole_returns_only_one_error() {
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(&["m9e000,3000", "p8", "k"], output.clone());
    let mut rig = support::rig();
    let before = rig.machine.cpu().debug_registers().unwrap();
    gdb::serve(&mut rig, script, 100).unwrap();
    let packets = replies(&output.borrow());
    assert_eq!(packets, ["E79", "00010f00"]);
    assert_eq!(rig.machine.cpu().debug_registers().unwrap(), before);
    assert_eq!(rig.machine.virtual_time(), 1);
}

fn monitor(command: &str) -> String {
    format!(
        "qRcmd,{}",
        command
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn console(packets: &[String]) -> String {
    packets
        .iter()
        .filter_map(|packet| packet.strip_prefix('O').filter(|text| *text != "K"))
        .flat_map(|text| {
            text.as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>()
        })
        .map(char::from)
        .collect()
}

#[test]
fn monitor_step_refuses_to_cross_the_remaining_budget() {
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(
        &[
            &monitor("step 3"),
            &monitor("step 2"),
            &monitor("step"),
            "k",
        ],
        output.clone(),
    );
    let mut rig = support::rig();
    gdb::serve(&mut rig, script, 3).unwrap();
    assert_eq!(rig.machine.virtual_time(), 3);
    let text = console(&replies(&output.borrow()));
    assert!(
        text.contains("error: step exceeds remaining --max-steps budget (2)"),
        "{text}"
    );
    assert!(
        text.contains("error: step exceeds remaining --max-steps budget (0)"),
        "{text}"
    );
}

/// IBM PC AT Technical Reference, Keyboard Controller, Pulse Output Port:
/// FE requests a CPU reset while retaining RAM.
#[test]
fn guest_keyboard_reset_keeps_the_remote_session_alive() {
    let mut rom = vec![0x90; 131072];
    rom[0x1fff0..0x1fff5].copy_from_slice(&[0xea, 0x00, 0x01, 0x00, 0xf0]);
    let program = [
        0xfa, // CLI
        0x80, 0x3e, 0x00, 0x05, 0x5a, // CMP byte [0500h],5Ah
        0x74, 0x0b, // JE done
        0xc6, 0x06, 0x00, 0x05, 0x5a, // MOV byte [0500h],5Ah
        0xb0, 0xfe, 0xe6, 0x64, // Pulse reset through the keyboard controller
        0x0f, 0x0b, // UD2 must never execute
        0x90, 0xeb, 0xfd, // done: NOP; JMP done
    ];
    rom[0x10100..0x10100 + program.len()].copy_from_slice(&program);
    let mut rig = support::assemble_rom(rom, 1);
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(&["Z0,f0113,1", "c", "p8", "s", "p8", "k"], output.clone());
    assert_eq!(
        gdb::serve(&mut rig, script, 100).unwrap(),
        gdb::SessionEnd::Killed
    );
    let packets = replies(&output.borrow());
    assert_eq!(packets[0], "OK");
    assert!(packets[1].contains("swbreak"), "{packets:?}");
    assert_eq!(&packets[2..], ["13010f00", "S05", "14010f00"]);
    assert_eq!(rig.machine.cpu().debug_read_physical(0x500), Some(0x5a));
}

#[test]
fn x87_unavailable_slots_keep_single_and_bulk_register_offsets_aligned() {
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(
        &["g", "p8", "p10", "p17", "p18", "p1f", "p20", "p29", "k"],
        output.clone(),
    );
    let mut rig = support::rig();
    gdb::serve(&mut rig, script, 100).unwrap();
    let packets = replies(&output.borrow());
    assert_eq!(packets[0].len(), gdb::arch::WIRE_BYTES * 2);
    let mut offset = 0;
    for id in 0..gdb::arch::REGISTER_COUNT {
        use gdbstub::arch::RegId;
        let (_, size) = gdb::arch::RegisterId::from_raw_id(id).unwrap();
        assert_eq!(size.unwrap().get(), gdb::arch::register_bytes(id));
        let end = offset + gdb::arch::register_bytes(id) * 2;
        if (16..32).contains(&id) {
            assert_eq!(
                &packets[0][offset..end],
                "xx".repeat(gdb::arch::register_bytes(id))
            );
        }
        if id == 32 {
            assert_eq!(&packets[0][offset..end], "00000f00");
        }
        if id == 41 {
            assert_eq!(&packets[0][offset..end], "00010000");
        }
        offset = end;
    }
    assert_eq!(
        &packets[1..],
        [
            "00010f00",
            &"xx".repeat(10),
            &"xx".repeat(10),
            "xxxxxxxx",
            "xxxxxxxx",
            "00000f00",
            "00010000"
        ]
    );
}

#[test]
fn preflight_allows_large_valid_reads_and_rejects_address_wrap() {
    let output = Rc::new(RefCell::new(Vec::new()));
    let script = Script::new(
        &[
            "m1000,3000",
            "mffffffff,2",
            "m9e000,3000",
            "m9exxx,3xxx",
            "m1000,1",
            "k",
        ],
        output.clone(),
    );
    let mut rig = support::rig();
    gdb::serve(&mut rig, script, 100).unwrap();
    let packets = replies(&output.borrow());
    assert_eq!(packets[0], "00".repeat(0x3000));
    assert_eq!(&packets[1..], ["E79", "E79", "E79", "00"]);
}
