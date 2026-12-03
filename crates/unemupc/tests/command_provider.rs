// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared command entry-point parity; `backlog/docs/commands.md`
//! § Standalone PC core command line. Firmware bytes are authored here.

use std::ffi::OsString;
use std::process::Command;
use unemu_core_api::{Core, CONTRACT};
use unemu_core_files::command::{check_command_pairs, CommandIo, CommandLine};
use unemupc::{PcCommandLine, StandaloneLoader};

fn assert_parity(args: &[OsString], expected: u8, invocation: &str) -> Vec<u8> {
    let standalone = Command::new(env!("CARGO_BIN_EXE_unemupc"))
        .args(args)
        .output()
        .unwrap();
    let mut loader = StandaloneLoader;
    let mut provider = if invocation == "unemupc" {
        PcCommandLine::standalone(&mut loader)
    } else {
        PcCommandLine::new(&mut loader)
    };
    check_command_pairs(&[(&unemu_pc_core::PcCore, &provider)]).unwrap();
    assert!(CONTRACT.drives(unemu_pc_core::PcCore.description().implements));
    let (mut output, mut errors) = (Vec::new(), Vec::new());
    let code = provider.run(
        args,
        invocation,
        &mut CommandIo::new(&mut output, &mut errors),
    );
    assert_eq!(
        code,
        expected,
        "{args:?}: {}",
        String::from_utf8_lossy(&errors)
    );
    assert_eq!(
        standalone.status.code(),
        Some(i32::from(code)),
        "{args:?}: {standalone:?}"
    );
    assert_eq!(standalone.stdout, output, "{args:?}");
    assert_eq!(standalone.stderr, errors, "{args:?}");
    errors
}

#[cfg(unix)]
#[test]
fn jitdump_initialization_warning_uses_command_errors() {
    use std::os::unix::fs::PermissionsExt;

    // Isolate the profiling environment and process-wide writer from sibling tests.
    const CHILD: &str = "UNEMUPC_TEST_JITDUMP_FAILURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let files = machine_file::test_support::TempDir::new("command-jitdump");
        let dir = files.path().join("read-only");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(std::fs::File::create(dir.join("probe")).is_err());
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "jitdump_initialization_warning_uses_command_errors",
            ])
            .env(CHILD, "1")
            .env("UNEMUPC_JITDUMP_DIR", &dir)
            .output()
            .unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
        return;
    }

    let files = machine_file::test_support::TempDir::new("command-jitdump-guest");
    let mut rom = vec![0; 128 * 1024];
    rom[0x1fff0..0x1fff2].copy_from_slice(&[0xfa, 0xf4]);
    std::fs::write(files.path().join("bios.bin"), rom).unwrap();
    let machine = files.path().join("machine.toml");
    std::fs::write(&machine, "schema=1\n[board]\nmodel='generic-386-isa'\n[cpu]\nengine='jit'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nkind='uart-16550'\n").unwrap();
    let warning = "warning: harness jitdump unavailable";
    let check = [
        "machine".into(),
        "check".into(),
        machine.clone().into(),
        "--allow-unlisted-firmware".into(),
    ];
    let errors = assert_parity(&check, 0, "unemu core unemupc");
    assert_eq!(String::from_utf8_lossy(&errors).matches(warning).count(), 1);
    let args = [
        "run".into(),
        "--machine".into(),
        machine.into(),
        "--cpu-engine".into(),
        "jit".into(),
        "--allow-unlisted-firmware".into(),
        "--max-steps".into(),
        "10".into(),
    ];
    let errors = assert_parity(&args, 0, "unemu core unemupc");
    assert_eq!(String::from_utf8_lossy(&errors).matches(warning).count(), 1);

    struct RefuseWarning;
    impl std::io::Write for RefuseWarning {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if String::from_utf8_lossy(bytes).contains("harness jitdump unavailable") {
                Err(std::io::Error::other("warning refused"))
            } else {
                Ok(bytes.len())
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for args in [&check[..], &args[..]] {
        assert_eq!(
            PcCommandLine::new(&mut StandaloneLoader).run(
                args,
                "pc",
                &mut CommandIo::new(&mut Vec::new(), &mut RefuseWarning),
            ),
            1
        );
    }
}

#[test]
fn standalone_and_provider_share_help_errors_notices_and_execution() {
    for (words, expected) in [
        (vec![], 0),
        (vec!["--help"], 0),
        (vec!["-h"], 0),
        (vec!["invalid"], 2),
        (vec!["--version"], 0),
        (vec!["--about"], 0),
        (vec!["--boot"], 0),
        (vec!["run", "--machine", "missing-provider-test.toml"], 1),
    ] {
        let args = words.into_iter().map(OsString::from).collect::<Vec<_>>();
        assert_parity(&args, expected, "unemupc");
    }
}

#[test]
fn machine_check_and_short_run_match_with_an_open_machine_file() {
    let files = machine_file::test_support::TempDir::new("command-provider");
    let mut rom = vec![0; 32768];
    rom[0x7ff0..0x7ff8].copy_from_slice(&[0xfa, 0xba, 0xf8, 0x03, 0xb0, b'Z', 0xee, 0xf4]);
    std::fs::write(files.path().join("bios.bin"), rom).unwrap();
    let machine = files.path().join("machine.toml");
    std::fs::write(&machine, "schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nkind='uart-16550'\nid='console'\nirq='none'\n").unwrap();
    for prefix in [vec!["machine", "check"], vec!["run", "--machine"]] {
        let is_run = prefix[0] == "run";
        let mut args = prefix.into_iter().map(OsString::from).collect::<Vec<_>>();
        args.push(machine.clone().into());
        args.push("--allow-unlisted-firmware".into());
        if is_run {
            args.extend(
                [
                    "--max-steps",
                    "100",
                    "--idle-limit",
                    "10",
                    "--diag-at",
                    "1",
                    "--trace-exceptions",
                    "--print",
                    "console",
                ]
                .map(OsString::from),
            );
        }
        assert_parity(&args, 0, "unemu core unemupc");
    }
    let args = [
        "--bios".into(),
        files.path().join("bios.bin").into(),
        "--allow-unlisted-firmware".into(),
    ];
    assert_parity(&args, 0, "unemu core unemupc");
}

#[test]
fn journal_recovery_status_is_forwarded_unchanged() {
    let files = machine_file::test_support::TempDir::new("command-recovery");
    let base = files.path().join("base.img");
    let journal = files.path().join("disk.upfj");
    std::fs::write(&base, [0; 1024]).unwrap();
    let mut bytes = journal_files::Header::new(&[0; 1024], 0)
        .unwrap()
        .encode()
        .unwrap()
        .to_vec();
    bytes.extend(b"torn");
    std::fs::write(&journal, bytes).unwrap();
    assert_parity(
        &[
            "media".into(),
            "verify".into(),
            "--base".into(),
            base.into(),
            "--journal".into(),
            journal.into(),
        ],
        3,
        "unemu core unemupc",
    );
}
