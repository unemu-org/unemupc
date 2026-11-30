// SPDX-License-Identifier: AGPL-3.0-or-later
//! Raw RSP contract on project-owned real-mode firmware; Intel 80386 PRM
//! §5.1. See `backlog/docs/design/debugger.md` §§3–4 and 11.

use cpu::Cpu;
use gdb::{arch::WireRegisters, Listener, SessionEnd};
use std::io::{Read, Write};
use std::net::TcpStream;

mod support;
use support::rig;

#[test]
fn segmented_pc_is_linear_and_offset_is_preserved() {
    let rig = rig();
    let core = rig.machine.cpu().debug_registers().unwrap();
    assert_eq!(core.segments[0].base, 0xf0000);
    assert_eq!(core.eip, 0x100);
    let wire = WireRegisters::from(&core);
    assert_eq!(wire.0[8], 0xf0100);
    assert_eq!(wire.0[41], 0x100);
    assert_eq!(wire.0[32], 0xf0000);
}

#[test]
fn non_loopback_bind_is_refused_before_opening_socket() {
    for address in [
        "0.0.0.0:0",
        "192.0.2.1:1234",
        "[::]:0",
        "[2001:db8::1]:1234",
    ] {
        assert!(matches!(
            Listener::bind(address.parse().unwrap()),
            Err(gdb::Error::NonLoopback)
        ));
    }
}

fn send(stream: &mut TcpStream, payload: &str) {
    let checksum = payload.bytes().fold(0u8, u8::wrapping_add);
    write!(stream, "${payload}#{checksum:02x}").unwrap();
}

fn packet(stream: &mut (impl Read + Write)) -> String {
    let mut byte = [0];
    loop {
        stream.read_exact(&mut byte).unwrap();
        if byte[0] == b'$' {
            break;
        }
        assert!(matches!(byte[0], b'+' | b'-'));
    }
    let mut encoded = Vec::new();
    loop {
        stream.read_exact(&mut byte).unwrap();
        if byte[0] == b'#' {
            break;
        }
        encoded.push(byte[0]);
    }
    let mut checksum = [0; 2];
    stream.read_exact(&mut checksum).unwrap();
    assert_eq!(
        u8::from_str_radix(std::str::from_utf8(&checksum).unwrap(), 16).unwrap(),
        encoded.iter().fold(0u8, |sum, b| sum.wrapping_add(*b))
    );
    stream.write_all(b"+").unwrap();
    let mut decoded = Vec::new();
    let mut bytes = encoded.into_iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'}' => decoded.push(bytes.next().unwrap() ^ 0x20),
            b'*' => {
                let count = bytes.next().unwrap() - 29;
                let last = *decoded.last().unwrap();
                decoded.extend(std::iter::repeat_n(last, usize::from(count)));
            }
            _ => decoded.push(byte),
        }
    }
    String::from_utf8(decoded).unwrap()
}

fn request(stream: &mut TcpStream, payload: &str) -> String {
    send(stream, payload);
    packet(stream)
}

#[test]
fn scripted_client_reads_steps_breaks_interrupts_and_kills_without_guest_writes() {
    let listener = match Listener::bind("127.0.0.1:0".parse().unwrap()) {
        Ok(listener) => listener,
        Err(gdb::Error::Io(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("socket protocol check unavailable: {error}; see socket-free scripted tests");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let mut rig = rig();
        let end = listener.accept(&mut rig, 1_000_000_000).unwrap();
        let mut code = [0; 8];
        rig.machine.cpu().read_mem(0xf0100, &mut code).unwrap();
        (end, code, rig.machine.cpu().debug_registers().unwrap())
    });
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let supported = request(&mut stream, "qSupported:swbreak+;hwbreak+");
    assert!(supported.contains("qXfer:features:read+"), "{supported}");
    let xml = request(&mut stream, "qXfer:features:read:target.xml:0,4000");
    assert!(xml.contains("<architecture>i386</architecture>"), "{xml}");
    assert!(xml.contains("name=\"ip_off\""));
    let regs = request(&mut stream, "g");
    assert_eq!(regs.len(), gdb::arch::WIRE_BYTES * 2);
    assert_eq!(&regs[8 * 8..9 * 8], "00010f00");
    assert_eq!(request(&mut stream, "p8"), "00010f00");
    assert_eq!(request(&mut stream, "p29"), "00010000");
    assert_eq!(request(&mut stream, "mf0100,8"), "fab834129090ebfd");
    assert!(request(&mut stream, "mb0000,4").starts_with('E'));
    assert!(request(&mut stream, "M f0100,1:cc".replace(' ', "").as_str()).starts_with('E'));
    assert!(request(&mut stream, "P0=ffffffff").starts_with('E'));
    assert!(request(
        &mut stream,
        &format!("G{}", "00".repeat(gdb::arch::WIRE_BYTES))
    )
    .starts_with('E'));
    assert_eq!(request(&mut stream, "Z2,f0100,1"), "");
    assert_eq!(request(&mut stream, "Z0,f0104,1"), "OK");
    assert!(request(&mut stream, "c").contains("swbreak"));
    assert_eq!(request(&mut stream, "p8"), "04010f00");
    assert_eq!(request(&mut stream, "p0"), "34120000");
    assert!(request(&mut stream, "?").starts_with("T05"));
    send(&mut stream, "qRcmd,72656773");
    let mut monitor = String::new();
    loop {
        let reply = packet(&mut stream);
        if reply == "OK" {
            break;
        }
        let hex = reply.strip_prefix('O').unwrap();
        monitor.extend(hex.as_bytes().as_chunks::<2>().0.iter().map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap() as char
        }));
    }
    assert!(monitor.contains("eax=00001234"), "{monitor}");
    assert!(request(&mut stream, "s").starts_with("S05"));
    assert_eq!(request(&mut stream, "p8"), "05010f00");
    assert_eq!(request(&mut stream, "z0,f0104,1"), "OK");
    assert_eq!(request(&mut stream, "Z1,f0106,1"), "OK");
    assert!(request(&mut stream, "c").contains("hwbreak"));
    assert_eq!(request(&mut stream, "p8"), "06010f00");
    assert_eq!(request(&mut stream, "z1,f0106,1"), "OK");
    send(&mut stream, "c");
    stream.write_all(&[3]).unwrap();
    assert_eq!(packet(&mut stream), "S02");
    let pc = request(&mut stream, "p8");
    assert!(["05010f00", "06010f00"].contains(&pc.as_str()), "{pc}");
    send(&mut stream, "k");
    let (end, code, registers) = server.join().unwrap();
    drop(stream);
    assert_eq!(end, SessionEnd::Killed);
    assert_eq!(code, [0xfa, 0xb8, 0x34, 0x12, 0x90, 0x90, 0xeb, 0xfd]);
    assert_eq!(registers.gpr[0], 0x1234);
}
