// SPDX-License-Identifier: AGPL-3.0-or-later
//! Standalone window arguments; see backlog/docs/commands.md § Viewing a machine.

use machine_view::pacing::Speed;
use std::{ffi::OsString, path::PathBuf};

pub const USAGE: &str = "usage: unemupc-view --machine FILE [--rom-dir DIR]... [--allow-unlisted-firmware] [--speed 1|2|4|unlimited] [--cpu-engine interpreter|jit] [--jitdump [DIR]] [--frame-log FILE]\n\
--cpu-engine replaces the machine file's cpu.engine (default interpreter)\n\
--jitdump [DIR] writes jit-<pid>.dump in DIR (default the current directory) so a host profiler such as samply names the jit's compiled guest code; code bytes are written as zeros; no effect on the interpreter engine\n\
--frame-log FILE writes buffered numeric frame timing diagnostics (off by default)\n\
controls: ctrl+alt+r reset, ctrl+alt+p pause/resume, ctrl+alt+q quit\n\
pointer: click to capture; ctrl+alt+g releases (command+g on macOS)\n";

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub machine: PathBuf,
    pub rom_dirs: Vec<PathBuf>,
    pub allow_unlisted_firmware: bool,
    pub speed: Speed,
    /// Replaces the machine file's `cpu.engine`; `None` keeps the file's.
    pub cpu_engine: Option<assembly::CpuEngine>,
    /// The jitdump file's directory (`.` when the flag has none); `None`
    /// writes no file.
    pub jitdump: Option<PathBuf>,
    pub frame_log: Option<PathBuf>,
}

impl Args {
    pub fn parse(words: &[OsString]) -> Result<Self, &'static str> {
        let mut machine = None;
        let mut rom_dirs = Vec::new();
        let mut allow_unlisted_firmware = false;
        let mut speed = Speed::Normal;
        let mut speed_seen = false;
        let mut cpu_engine = None;
        let mut jitdump = None;
        let mut frame_log = None;
        let mut words = words.iter().peekable();
        while let Some(word) = words.next() {
            match word.to_str() {
                Some("--machine") if machine.is_none() => {
                    machine = Some(PathBuf::from(words.next().ok_or("--machine needs a file")?));
                }
                Some("--rom-dir") => {
                    rom_dirs.push(PathBuf::from(
                        words.next().ok_or("--rom-dir needs a directory")?,
                    ));
                }
                Some("--allow-unlisted-firmware") if !allow_unlisted_firmware => {
                    allow_unlisted_firmware = true;
                }
                Some("--speed") if !speed_seen => {
                    speed_seen = true;
                    speed = match words.next().and_then(|word| word.to_str()) {
                        Some("1") => Speed::Normal,
                        Some("2") => Speed::Double,
                        Some("4") => Speed::Quadruple,
                        Some("unlimited") => Speed::Unlimited,
                        _ => return Err("speed must be 1, 2, 4 or unlimited"),
                    };
                }
                Some("--cpu-engine") if cpu_engine.is_none() => {
                    cpu_engine = Some(
                        words
                            .next()
                            .and_then(|word| word.to_str())
                            .and_then(assembly::CpuEngine::from_name)
                            .ok_or("cpu engine must be interpreter or jit")?,
                    );
                }
                Some("--frame-log") if frame_log.is_none() => {
                    let path = words
                        .next()
                        .filter(|word| {
                            !word.is_empty() && !word.as_encoded_bytes().starts_with(b"--")
                        })
                        .ok_or("--frame-log needs a file")?;
                    frame_log = Some(PathBuf::from(path));
                }
                Some("--jitdump") if jitdump.is_none() => {
                    let dir = words.next_if(|word| {
                        !word.is_empty() && !word.as_encoded_bytes().starts_with(b"--")
                    });
                    jitdump = Some(dir.map_or_else(|| PathBuf::from("."), PathBuf::from));
                }
                _ => return Err("unknown or repeated argument"),
            }
        }
        Ok(Self {
            machine: machine.ok_or("--machine is required")?,
            rom_dirs,
            allow_unlisted_firmware,
            speed,
            cpu_engine,
            jitdump,
            frame_log,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(words: &[&str]) -> Result<Args, &'static str> {
        Args::parse(&words.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn defaults_and_repeatable_firmware_roots() {
        let args = parse(&["--machine", "pc.toml"]).unwrap();
        assert_eq!(args.speed, Speed::Normal);
        assert!(!args.allow_unlisted_firmware);
        let args = parse(&[
            "--rom-dir",
            "one",
            "--machine",
            "pc.yaml",
            "--rom-dir",
            "two",
            "--allow-unlisted-firmware",
            "--speed",
            "unlimited",
        ])
        .unwrap();
        assert_eq!(args.machine, PathBuf::from("pc.yaml"));
        assert_eq!(args.rom_dirs, [PathBuf::from("one"), PathBuf::from("two")]);
        assert!(args.allow_unlisted_firmware);
        assert_eq!(args.speed, Speed::Unlimited);
    }

    #[test]
    fn speed_matches_the_shared_session_choices() {
        for (word, speed) in [
            ("1", Speed::Normal),
            ("2", Speed::Double),
            ("4", Speed::Quadruple),
        ] {
            assert_eq!(
                parse(&["--machine", "pc.toml", "--speed", word])
                    .unwrap()
                    .speed,
                speed
            );
        }
        for word in ["0", "3", "-1", "NaN", "1.5", ""] {
            assert!(parse(&["--machine", "pc.toml", "--speed", word]).is_err());
        }
    }

    #[test]
    fn cpu_engine_overrides_only_when_given() {
        assert_eq!(parse(&["--machine", "pc.toml"]).unwrap().cpu_engine, None);
        for (word, engine) in [
            ("interpreter", assembly::CpuEngine::Interpreter),
            ("jit", assembly::CpuEngine::Jit),
        ] {
            assert_eq!(
                parse(&["--machine", "pc.toml", "--cpu-engine", word])
                    .unwrap()
                    .cpu_engine,
                Some(engine)
            );
        }
        for words in [
            vec!["--machine", "pc.toml", "--cpu-engine"],
            vec!["--machine", "pc.toml", "--cpu-engine", "cranelift"],
            vec!["--machine", "pc.toml", "--cpu-engine", "Jit"],
            vec![
                "--machine",
                "pc.toml",
                "--cpu-engine",
                "jit",
                "--cpu-engine",
                "interpreter",
            ],
        ] {
            assert!(parse(&words).is_err(), "{words:?}");
        }
        assert!(USAGE.contains("[--cpu-engine interpreter|jit]"));
    }

    #[test]
    fn jitdump_takes_an_optional_directory_once() {
        assert_eq!(parse(&["--machine", "pc.toml"]).unwrap().jitdump, None);
        for (words, dir) in [
            (vec!["--machine", "pc.toml", "--jitdump"], "."),
            (vec!["--jitdump", "--machine", "pc.toml"], "."),
            (vec!["--machine", "pc.toml", "--jitdump", "out"], "out"),
            (vec!["--jitdump", "out", "--machine", "pc.toml"], "out"),
        ] {
            assert_eq!(
                parse(&words).unwrap().jitdump,
                Some(PathBuf::from(dir)),
                "{words:?}"
            );
        }
        assert!(parse(&["--machine", "pc.toml", "--jitdump", "--jitdump"]).is_err());
        assert!(USAGE.contains("[--jitdump [DIR]]"));
        assert!(USAGE.contains("no effect on the interpreter engine"));
    }

    #[test]
    fn frame_log_requires_one_path_and_defaults_off() {
        assert_eq!(parse(&["--machine", "pc.toml"]).unwrap().frame_log, None);
        assert_eq!(
            parse(&["--machine", "pc.toml", "--frame-log", "frames.csv"])
                .unwrap()
                .frame_log,
            Some(PathBuf::from("frames.csv"))
        );
        for words in [
            vec!["--machine", "pc.toml", "--frame-log"],
            vec!["--frame-log", "--machine", "pc.toml"],
            vec!["--machine", "pc.toml", "--frame-log", ""],
            vec![
                "--machine",
                "pc.toml",
                "--frame-log",
                "one",
                "--frame-log",
                "two",
            ],
        ] {
            assert!(parse(&words).is_err(), "{words:?}");
        }
        assert!(USAGE.contains("[--frame-log FILE]"));
    }

    #[test]
    fn refuses_missing_unknown_and_repeated_arguments() {
        for words in [
            vec![],
            vec!["--machine"],
            vec!["--rom-dir"],
            vec!["--machine", "pc.toml", "--speed"],
            vec!["--machine", "pc.toml", "extra"],
            vec!["--machine", "one", "--machine", "two"],
            vec!["--machine", "pc.toml", "--speed", "1", "--speed", "2"],
            vec![
                "--machine",
                "pc.toml",
                "--allow-unlisted-firmware",
                "--allow-unlisted-firmware",
            ],
        ] {
            assert!(parse(&words).is_err(), "{words:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn paths_need_not_be_unicode() {
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(vec![b'p', 0xff]);
        let args = Args::parse(&[
            "--machine".into(),
            path.clone(),
            "--rom-dir".into(),
            path.clone(),
            "--frame-log".into(),
            path.clone(),
        ])
        .unwrap();
        assert_eq!(args.machine.as_os_str(), path);
        assert_eq!(args.rom_dirs[0].as_os_str(), path);
        assert_eq!(args.frame_log.unwrap().as_os_str(), path);
    }
}
