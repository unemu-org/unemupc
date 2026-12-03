// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host-bound PC commands shared by standalone and embedded entry points;
//! `backlog/docs/architecture.md` § Crate map and dependencies.

use crate::{Command, FirmwareStore};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use unemu_core_files::command::{CommandIo, CommandLine};

/// Caller-owned preparation policy for machine commands. A refusal is final:
/// the command never retries through standalone firmware discovery.
pub trait MachineLoader {
    /// Preserve search order and store intent, forwarding preparation warnings
    /// to `errors`. The returned configuration remains unassembled for checks.
    fn load(
        &mut self,
        path: &Path,
        options: assembly::AssemblyOptions,
        search_dirs: &[PathBuf],
        selection: &FirmwareStore,
        errors: &mut dyn Write,
    ) -> anyhow::Result<machine_file::LoadedMachine>;
}

impl<F> MachineLoader for F
where
    F: FnMut(
        &Path,
        assembly::AssemblyOptions,
        &[PathBuf],
        &FirmwareStore,
        &mut dyn Write,
    ) -> anyhow::Result<machine_file::LoadedMachine>,
{
    fn load(
        &mut self,
        path: &Path,
        options: assembly::AssemblyOptions,
        search_dirs: &[PathBuf],
        selection: &FirmwareStore,
        errors: &mut dyn Write,
    ) -> anyhow::Result<machine_file::LoadedMachine> {
        self(path, options, search_dirs, selection, errors)
    }
}

/// Standalone firmware preparation, without a frontend store.
pub struct StandaloneLoader;

impl MachineLoader for StandaloneLoader {
    fn load(
        &mut self,
        path: &Path,
        options: assembly::AssemblyOptions,
        search_dirs: &[PathBuf],
        selection: &FirmwareStore,
        errors: &mut dyn Write,
    ) -> anyhow::Result<machine_file::LoadedMachine> {
        anyhow::ensure!(
            !matches!(selection, FirmwareStore::Root(_)),
            "standalone loader has no firmware store"
        );
        crate::run::load_machine(path, options, search_dirs, errors)
    }
}

/// PC parser and executor bound to the embedding host's typed loader.
pub struct PcCommandLine<'a> {
    loader: &'a mut dyn MachineLoader,
    with_store: bool,
}

impl<'a> PcCommandLine<'a> {
    /// Bind host preparation without discovering directories or opening files.
    /// Run commands accept `--store` and `--no-store` for this host to interpret.
    pub fn new(loader: &'a mut dyn MachineLoader) -> Self {
        Self {
            loader,
            with_store: true,
        }
    }

    /// Use the standalone option profile, which refuses store selection flags.
    /// The parser, executor and stream handling are shared with [`Self::new`].
    pub fn standalone(loader: &'a mut dyn MachineLoader) -> Self {
        Self {
            loader,
            with_store: false,
        }
    }

    fn execute(
        &mut self,
        args: &[OsString],
        invocation: &str,
        output: &mut impl Write,
        errors: &mut impl Write,
    ) -> anyhow::Result<u8> {
        if args.is_empty() || matches!(args, [arg] if arg == "--help" || arg == "-h") {
            self.usage(invocation, output)?;
            return Ok(0);
        }
        if matches!(args, [arg] if arg == "--version" || arg == "--about") {
            output.write_all(crate::notice().as_bytes())?;
            return Ok(0);
        }
        let parsed =
            crate::parse_words(args, self.with_store).unwrap_or(Err("unknown or extra arguments"));
        let command: Command = match parsed {
            Ok(command) => command,
            Err(error) => {
                self.usage(invocation, errors)?;
                writeln!(errors, "{error}")?;
                return Ok(2);
            }
        };
        crate::execute_with_host_loader(
            command,
            output,
            errors,
            |path, options, dirs, store, errors| {
                self.loader.load(path, options, dirs, store, errors)
            },
        )
    }
}

impl CommandLine for PcCommandLine<'_> {
    fn core_id(&self) -> &str {
        "unemupc"
    }

    fn usage(&self, invocation: &str, output: &mut dyn Write) -> io::Result<()> {
        output.write_all(crate::usage_for(invocation, self.with_store).as_bytes())
    }

    fn run(&mut self, args: &[OsString], invocation: &str, io: &mut CommandIo<'_>) -> u8 {
        let mut output = TrackedWriter::new(io.output);
        let mut errors = TrackedWriter::new(io.errors);
        let result = self.execute(args, invocation, &mut output, &mut errors);
        let (mut code, output_write_failure_reported) = match result {
            Ok(code) => (code, code == 1 && output.failed),
            Err(error) => {
                let _ = writeln!(errors, "{error:#}");
                (1, output.failed)
            }
        };
        if let Err(error) = crate::jitdump::report_lost(&mut errors) {
            let _ = writeln!(errors, "{error}");
            code = 1;
        }
        // Some legacy runners report diagnostics best-effort. Track their
        // stream failures too, so no successful status hides a lost write.
        if output.failed {
            if !output_write_failure_reported {
                let _ = writeln!(errors, "command output stream failed");
            }
            code = 1;
        }
        if let Err(error) = output.flush() {
            let _ = writeln!(errors, "command output stream flush failed: {error}");
            code = 1;
        }
        if let Err(error) = errors.flush() {
            let _ = writeln!(errors, "command error stream flush failed: {error}");
            let _ = errors.flush();
        }
        if errors.failed {
            code = 1;
        }
        code
    }
}

struct TrackedWriter<'a> {
    inner: &'a mut dyn Write,
    failed: bool,
}

impl<'a> TrackedWriter<'a> {
    fn new(inner: &'a mut dyn Write) -> Self {
        Self {
            inner,
            failed: false,
        }
    }
}

impl Write for TrackedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(bytes);
        self.failed |= matches!(&result, Err(error) if error.kind() != io::ErrorKind::Interrupted)
            || matches!(result, Ok(0) if !bytes.is_empty());
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        self.failed |= result.is_err();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct LoadCall {
        path: PathBuf,
        options: assembly::AssemblyOptions,
        dirs: Vec<PathBuf>,
        selection: FirmwareStore,
    }

    #[derive(Default)]
    struct RefusingLoader(Vec<LoadCall>);

    impl MachineLoader for RefusingLoader {
        fn load(
            &mut self,
            path: &Path,
            options: assembly::AssemblyOptions,
            dirs: &[PathBuf],
            selection: &FirmwareStore,
            errors: &mut dyn Write,
        ) -> anyhow::Result<machine_file::LoadedMachine> {
            self.0.push(LoadCall {
                path: path.into(),
                options,
                dirs: dirs.into(),
                selection: match selection {
                    FirmwareStore::Default => FirmwareStore::Default,
                    FirmwareStore::Disabled => FirmwareStore::Disabled,
                    FirmwareStore::Root(root) => FirmwareStore::Root(root.clone()),
                },
            });
            writeln!(errors, "warning: host preparation")?;
            anyhow::bail!("host refused machine")
        }
    }

    fn invoke(provider: &mut PcCommandLine<'_>, args: &[&str]) -> (u8, Vec<u8>, Vec<u8>) {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let code = provider.run(
            &args,
            "unemu core unemupc",
            &mut CommandIo::new(&mut output, &mut errors),
        );
        (code, output, errors)
    }

    #[test]
    fn usage_renders_each_prefix_without_changing_prose_or_loading() {
        let mut loader = RefusingLoader::default();
        let provider = PcCommandLine::new(&mut loader);
        for prefix in ["unemupc", "unemu core unemupc"] {
            let mut output = Vec::new();
            provider.usage(prefix, &mut output).unwrap();
            let text = String::from_utf8(output).unwrap();
            for command in [
                "--boot",
                "--version",
                "--bios",
                "machine check",
                "run --machine",
                "media generations",
                "media verify",
                "media rollback",
                "media commit",
            ] {
                assert!(text.contains(&format!("{prefix} {command}")), "{text}");
            }
            assert!(text.contains("crates/pc-harness/tests/*dos*golden.rs"));
            assert!(text.contains("[--store DIR | --no-store]"));
        }
        assert!(loader.0.is_empty());
    }

    #[test]
    fn help_and_invalid_arguments_never_prepare_content() {
        let mut loader = RefusingLoader::default();
        let mut provider = PcCommandLine::new(&mut loader);
        for args in [vec![], vec!["--help"], vec!["-h"]] {
            let (code, output, errors) = invoke(&mut provider, &args);
            assert_eq!(code, 0);
            assert!(output.starts_with(b"usage: unemu core unemupc "));
            assert!(errors.is_empty());
        }
        for args in [
            vec!["unknown"],
            vec!["run", "--machine"],
            vec!["--help", "extra"],
        ] {
            let (code, output, errors) = invoke(&mut provider, &args);
            assert_eq!(code, 2);
            assert!(output.is_empty());
            assert!(errors.starts_with(b"usage: unemu core unemupc "));
        }
        assert!(loader.0.is_empty());
    }

    #[test]
    fn loader_preserves_store_order_options_warnings_and_refusal() {
        let mut loader = RefusingLoader::default();
        for (extra, expected) in [
            (vec![], FirmwareStore::Default),
            (vec!["--no-store"], FirmwareStore::Disabled),
            (
                vec!["--store", "chosen-root"],
                FirmwareStore::Root("chosen-root".into()),
            ),
        ] {
            let mut args = vec![
                "run",
                "--machine",
                "chosen.toml",
                "--rom-dir",
                "second",
                "--rom-dir",
                "first",
                "--allow-unlisted-firmware",
                "--diag-at",
                "1",
                "--trace-exceptions",
            ];
            args.extend(extra);
            let (code, output, errors) = invoke(&mut PcCommandLine::new(&mut loader), &args);
            assert_eq!(code, 1);
            assert!(output.is_empty());
            assert_eq!(errors, b"warning: host preparation\nhost refused machine\n");
            assert_eq!(
                loader.0.last().unwrap(),
                &LoadCall {
                    path: "chosen.toml".into(),
                    options: assembly::AssemblyOptions {
                        allow_unlisted_firmware: true
                    },
                    dirs: vec!["second".into(), "first".into()],
                    selection: expected,
                }
            );
        }
        assert_eq!(loader.0.len(), 3);
    }

    #[test]
    fn check_uses_the_bound_loader_and_never_falls_back() {
        let mut loader = RefusingLoader::default();
        let (code, _, errors) = invoke(
            &mut PcCommandLine::new(&mut loader),
            &[
                "machine",
                "check",
                "chosen.toml",
                "--rom-dir",
                "first",
                "--allow-unlisted-firmware",
            ],
        );
        assert_eq!(code, 1);
        assert_eq!(errors, b"warning: host preparation\nhost refused machine\n");
        assert_eq!(loader.0.len(), 1);
        assert_eq!(loader.0[0].selection, FirmwareStore::Default);
        assert_eq!(loader.0[0].dirs, [PathBuf::from("first")]);
        assert!(loader.0[0].options.allow_unlisted_firmware);
    }

    #[test]
    fn store_option_profiles_share_commands_but_preserve_standalone_refusals() {
        let mut loader = RefusingLoader::default();
        let mut provider = PcCommandLine::standalone(&mut loader);
        for flag in [vec!["--no-store"], vec!["--store", "root"]] {
            let mut args = vec!["run", "--machine", "chosen.toml"];
            args.extend(flag);
            let (code, _, _) = invoke(&mut provider, &args);
            assert_eq!(code, 2);
        }
        assert!(loader.0.is_empty());
    }

    #[derive(Default)]
    struct Stream {
        fail_write: bool,
        fail_flush: bool,
        zero_write: bool,
        flushes: usize,
    }

    impl Write for Stream {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::Error::other("write refused"))
            } else if self.zero_write {
                Ok(0)
            } else {
                Ok(bytes.len())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.fail_flush {
                Err(io::Error::other("flush refused"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn every_return_flushes_both_streams_and_stream_failures_return_one() {
        let mut loader = RefusingLoader::default();
        for words in [
            vec![],
            vec!["--help"],
            vec!["-h"],
            vec!["--version"],
            vec!["invalid"],
            vec!["--boot"],
            vec!["machine", "check", "chosen.toml"],
            vec![
                "media",
                "verify",
                "--base",
                "unused.img",
                "--journal",
                "reserved.lock",
            ],
        ] {
            let args = words.iter().map(OsString::from).collect::<Vec<_>>();
            for broken in 0..7 {
                let mut output = Stream {
                    fail_write: broken == 1,
                    fail_flush: broken == 2,
                    zero_write: broken == 3,
                    ..Stream::default()
                };
                let mut errors = Stream {
                    fail_write: broken == 4,
                    fail_flush: broken == 5,
                    zero_write: broken == 6,
                    ..Stream::default()
                };
                let code = PcCommandLine::new(&mut loader).run(
                    &args,
                    "pc",
                    &mut CommandIo::new(&mut output, &mut errors),
                );
                assert_eq!(output.flushes, 1, "{words:?}, {broken}");
                assert_eq!(
                    errors.flushes,
                    if broken == 5 { 2 } else { 1 },
                    "{words:?}, {broken}"
                );
                let writes_output = words.is_empty()
                    || matches!(words[0], "--help" | "-h" | "--version" | "--boot");
                if broken == 2
                    || broken == 5
                    || ((broken == 1 || broken == 3) && writes_output)
                    || ((broken == 4 || broken == 6) && !writes_output)
                {
                    assert_eq!(code, 1, "{words:?}, {broken}");
                } else if broken == 0 {
                    let expected = if matches!(words.first(), Some(&"invalid" | &"media")) {
                        2
                    } else if words.first() == Some(&"machine") {
                        1
                    } else {
                        0
                    };
                    assert_eq!(code, expected, "{words:?}");
                }
            }
        }
        let provider = PcCommandLine::new(&mut loader);
        assert!(provider
            .usage(
                "pc",
                &mut Stream {
                    fail_write: true,
                    ..Stream::default()
                }
            )
            .is_err());
    }

    #[test]
    fn interrupted_writes_retry_without_failing_the_command() {
        #[derive(Default)]
        struct InterruptOnce {
            interrupted: bool,
            bytes: Vec<u8>,
        }

        impl Write for InterruptOnce {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    Err(io::ErrorKind::Interrupted.into())
                } else {
                    self.bytes.write(bytes)
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut loader = RefusingLoader::default();
        let provider = &mut PcCommandLine::new(&mut loader);
        let mut output = InterruptOnce::default();
        let mut errors = Vec::new();
        let code = provider.run(
            &["--help".into()],
            "pc",
            &mut CommandIo::new(&mut output, &mut errors),
        );
        assert_eq!(output.bytes, crate::usage_for("pc", true).as_bytes());
        assert_eq!(code, 0);
        assert!(errors.is_empty());
    }

    #[test]
    fn loader_refusal_does_not_hide_an_output_flush_failure() {
        let mut loader = RefusingLoader::default();
        let mut output = Stream {
            fail_flush: true,
            ..Stream::default()
        };
        let mut errors = Vec::new();
        let code = PcCommandLine::new(&mut loader).run(
            &["machine".into(), "check".into(), "chosen.toml".into()],
            "pc",
            &mut CommandIo::new(&mut output, &mut errors),
        );
        assert_eq!(code, 1);
        assert_eq!(errors, b"warning: host preparation\nhost refused machine\ncommand output stream flush failed: flush refused\n");
    }

    #[test]
    fn execution_write_and_flush_failures_are_reported_separately() {
        let mut loader = RefusingLoader::default();
        let mut output = Stream {
            fail_write: true,
            fail_flush: true,
            ..Stream::default()
        };
        let mut errors = Vec::new();
        let code = PcCommandLine::new(&mut loader).run(
            &["--boot".into()],
            "pc",
            &mut CommandIo::new(&mut output, &mut errors),
        );
        assert_eq!(code, 1);
        assert_eq!(
            errors,
            b"write refused\ncommand output stream flush failed: flush refused\n"
        );
    }

    #[test]
    fn journal_reports_a_write_failure_once_and_a_flush_failure_separately() {
        let files = machine_file::test_support::TempDir::new("command-journal-output");
        let base = files.path().join("base.img");
        let journal = files.path().join("disk.upfj");
        std::fs::write(&base, [0; 1024]).unwrap();
        std::fs::write(
            &journal,
            journal_files::Header::new(&[0; 1024], 0)
                .unwrap()
                .encode()
                .unwrap(),
        )
        .unwrap();
        let args = [
            "media".into(),
            "verify".into(),
            "--base".into(),
            base.into(),
            "--journal".into(),
            journal.into(),
        ];
        let mut loader = RefusingLoader::default();
        for fail_flush in [false, true] {
            let mut output = Stream {
                fail_write: true,
                fail_flush,
                ..Stream::default()
            };
            let mut errors = Vec::new();
            let code = PcCommandLine::new(&mut loader).run(
                &args,
                "pc",
                &mut CommandIo::new(&mut output, &mut errors),
            );
            assert_eq!(code, 1);
            let expected = if fail_flush {
                &b"write refused\ncommand output stream flush failed: flush refused\n"[..]
            } else {
                &b"write refused\n"[..]
            };
            assert_eq!(errors, expected);
        }
    }

    #[test]
    fn execution_reports_a_write_failure_once() {
        let mut loader = RefusingLoader::default();
        let mut output = Stream {
            fail_write: true,
            ..Stream::default()
        };
        let mut errors = Vec::new();
        let code = PcCommandLine::new(&mut loader).run(
            &["--boot".into()],
            "pc",
            &mut CommandIo::new(&mut output, &mut errors),
        );
        assert_eq!(code, 1);
        assert_eq!(errors, b"write refused\n");
    }

    #[cfg(unix)]
    #[test]
    fn native_paths_reach_the_loader_unchanged() {
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(b"machine-\xff.toml".to_vec());
        let root = OsString::from_vec(b"store-\xfe".to_vec());
        let mut loader = RefusingLoader::default();
        let args = [
            "run".into(),
            "--machine".into(),
            path.clone(),
            "--store".into(),
            root.clone(),
        ];
        assert_eq!(
            PcCommandLine::new(&mut loader).run(
                &args,
                "pc",
                &mut CommandIo::new(&mut Vec::new(), &mut Vec::new())
            ),
            1
        );
        assert_eq!(loader.0[0].path, PathBuf::from(path));
        assert_eq!(loader.0[0].selection, FirmwareStore::Root(root.into()));
    }
}
