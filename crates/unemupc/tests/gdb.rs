// SPDX-License-Identifier: AGPL-3.0-or-later
//! Guest-debugger CLI contract; see `backlog/docs/design/debugger.md` §11.

use std::ffi::OsString;

fn parse(words: &[&str]) -> Result<unemupc::Command, &'static str> {
    unemupc::parse(&words.iter().map(OsString::from).collect::<Vec<_>>()).unwrap()
}

#[cfg(not(feature = "gdb"))]
#[test]
fn debugger_is_absent_without_the_feature() {
    assert!(!unemupc::usage().contains("--gdb"));
    assert_eq!(
        parse(&["run", "--machine", "a.toml", "--gdb", "127.0.0.1:9000"]),
        Err("unknown or duplicate run option")
    );
}

#[cfg(feature = "gdb")]
#[test]
fn flags_usage_missing_values_and_step_parsing() {
    for (extra, expected) in [
        (vec!["--gdb"], "missing option value"),
        (vec!["--gdb-at"], "missing option value"),
        (vec!["--gdb-at", "1"], "--gdb-at requires --gdb"),
        (
            vec!["--gdb-at", "-1"],
            "expected an unsigned decimal integer",
        ),
        (
            vec!["--gdb-at", "0x10"],
            "expected an unsigned decimal integer",
        ),
        (
            vec!["--gdb-at", "18446744073709551616"],
            "integer is out of range",
        ),
        (
            vec!["--gdb", "0.0.0.0:9000"],
            "--gdb requires a loopback IP:PORT",
        ),
        (
            vec!["--gdb", "localhost:9000"],
            "--gdb requires a loopback IP:PORT",
        ),
        (
            vec!["--gdb", "127.0.0.1:9000", "--gdb", "127.0.0.1:9001"],
            "unknown or duplicate run option",
        ),
        (
            vec!["--gdb", "127.0.0.1:9000", "--gdb-at", "1", "--gdb-at", "2"],
            "unknown or duplicate run option",
        ),
    ] {
        let mut args = vec!["run", "--machine", "a.toml"];
        args.extend(extra);
        assert_eq!(parse(&args), Err(expected), "{args:?}");
    }
    for (extra, at) in [(vec![], 0), (vec!["--gdb-at", "123"], 123)] {
        let mut words = vec!["run", "--machine", "a.toml", "--gdb", "127.0.0.1:9000"];
        words.extend(extra);
        assert!(
            matches!(parse(&words), Ok(unemupc::Command::Run { gdb: Some(options), .. }) if options.at == at && options.address.port() == 9000)
        );
    }
    let usage = unemupc::usage();
    assert!(usage.contains("--gdb ADDR [--gdb-at N]"));
    assert!(usage.contains("guest content"));
    assert!(!unemupc::machine_usage!("unemu").contains("--gdb"));
}

#[cfg(feature = "gdb")]
#[test]
fn jit_choices_fall_back_and_attached_execution_matches_interpreter() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::process::{Command, Stdio};
    let files = machine_file::test_support::TempDir::new("gdb-run");
    let mut rom = vec![0x90; 131072];
    // CLI; load COM1; send an open fixture byte; HLT.
    rom[0x1fff0..0x1fff8].copy_from_slice(&[0xfa, 0xba, 0xf8, 0x03, 0xb0, b'Z', 0xee, 0xf4]);
    std::fs::write(files.path().join("bios.bin"), rom).unwrap();
    let machine = files.path().join("machine.toml");
    let config = "schema=1\n[board]\nmodel='generic-486-isa'\n[cpu]\nmodel='80486dx'\nfpu='integrated'\nengine='interpreter'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nkind='uart-16550'\nid='console'\nirq='none'\n";
    std::fs::write(&machine, config).unwrap();
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_unemupc"));
        command.args(["run", "--machine"]).arg(&machine).args([
            "--allow-unlisted-firmware",
            "--max-steps",
            "100",
            "--print",
            "console",
        ]);
        command
    };
    let ordinary = command().output().unwrap();
    assert_eq!(ordinary.status.code(), Some(0), "{ordinary:?}");
    assert_eq!(ordinary.stdout, b"Z");
    for file_jit in [false, true] {
        if file_jit {
            std::fs::write(
                &machine,
                config.replace("engine='interpreter'", "engine='jit'"),
            )
            .unwrap();
        }
        // Verify engine selection and guest results even on hosts that forbid sockets.
        let requested = (!file_jit).then_some(assembly::CpuEngine::Jit);
        let mut loaded = unemupc::run::load_machine(
            &machine,
            assembly::AssemblyOptions {
                allow_unlisted_firmware: true,
            },
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        let mut fallback = Vec::new();
        unemupc::run::select_gdb_engine(&mut loaded, requested, &mut fallback).unwrap();
        assert_eq!(loaded.config.cpu.engine, assembly::CpuEngine::Interpreter);
        assert_eq!(
            fallback,
            b"gdb: selecting interpreter instead of jit for stepping\n"
        );
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        assert_eq!(
            unemupc::run::run_machine(
                loaded,
                (100, 1000, None, false),
                Some("console"),
                &mut output,
                &mut errors
            )
            .unwrap(),
            0
        );
        assert_eq!(output, ordinary.stdout);
        let sockets = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => {
                drop(listener);
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("CLI socket attach check unavailable: {error}; engine fallback checked without sockets");
                false
            }
            Err(error) => panic!("{error}"),
        };
        if !sockets {
            continue;
        }
        let mut command = command();
        command.args(["--gdb", "127.0.0.1:0", "--gdb-at", "2"]);
        if !file_jit {
            command.args(["--cpu-engine", "jit"]);
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut errors = BufReader::new(child.stderr.take().unwrap());
        let mut prefix = String::new();
        let address = loop {
            let mut line = String::new();
            assert_ne!(errors.read_line(&mut line).unwrap(), 0, "{prefix}");
            prefix.push_str(&line);
            if let Some(rest) = line.strip_prefix("gdb: waiting on ") {
                assert!(rest.contains(" at step 2 "));
                break rest.split_whitespace().next().unwrap().to_owned();
            }
        };
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        // Continue to HLT; W00 means the machine reached its natural stop.
        stream.write_all(b"$c#63").unwrap();
        let mut response = String::new();
        loop {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            response.push(byte[0] as char);
            if response.ends_with("#b7") {
                break;
            }
            assert!(response.len() < 100, "{response}");
        }
        assert!(response.contains("$W00#b7"), "{response}");
        drop(stream);
        let result = child.wait_with_output().unwrap();
        let mut tail = String::new();
        errors.read_to_string(&mut tail).unwrap();
        prefix.push_str(&tail);
        assert_eq!(result.status.code(), Some(0), "{prefix}");
        assert_eq!(result.stdout, ordinary.stdout);
        assert_eq!(
            prefix
                .matches("gdb: selecting interpreter instead of jit for stepping")
                .count(),
            1
        );
        let filtered = prefix
            .lines()
            .filter(|line| !line.starts_with("gdb:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            filtered,
            String::from_utf8(ordinary.stderr.clone())
                .unwrap()
                .trim_end()
        );
    }
}
