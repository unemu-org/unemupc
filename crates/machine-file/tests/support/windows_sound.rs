// SPDX-License-Identifier: AGPL-3.0-or-later
//! Windows 95 with a Sound Blaster 16 at 220h, IRQ 5, DMA 1 and 5, the
//! resources of `machines/generic-486-games.toml`; user-media.md §Windows 95.
//! Creative Sound Blaster Series Hardware Programming Guide, §2 DSP I/O
//! Ports, §3 DMA output, §4 CT1745 Mixer and §6 DSP Commands; Intel 8237A,
//! register set; Microsoft RIFF WAVE format, the `fmt ` chunk.

use super::*;
use std::{cell::RefCell, rc::Rc};

/// The card of the shipped games machine file, so the stage tests the
/// resources users get.
pub(super) fn sound_card() -> assembly::DeviceConfig {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let games = machine_file::load_for_assembly(
        root.join("machines/generic-486-games.toml"),
        Default::default(),
    )
    .unwrap()
    .config;
    let card = games
        .devices
        .into_iter()
        .find(|device| device.id == DeviceId::Sb16)
        .expect("the games machine file names a Sound Blaster 16");
    let DeviceKind::Sb16(cfg) = card.kind else {
        panic!("the SB16 role holds an SB16");
    };
    assert_eq!(
        (
            cfg.base,
            card.irq,
            card.dma.map(|dma| dma.channel),
            cfg.dma16
        ),
        (0x220, Some(5), Some(1), 5),
        "the games machine file's SB16 resources"
    );
    card
}

/// One scripted step on the desktop, as in the CD-ROM stage: its keys, the
/// virtual time its frame must then hold with the hard disk idle, the
/// virtual time it may take in all, and whether a board restart ends it.
struct Step {
    what: String,
    keys: Vec<u8>,
    settle: u64,
    deadline: u64,
    restart: bool,
}

fn step(what: impl Into<String>, keys: &[u8], settle: u64) -> Step {
    Step {
        what: what.into(),
        keys: keys.to_vec(),
        settle,
        deadline: STEP_DEADLINE,
        restart: false,
    }
}

/// Virtual time a step's frame must hold, with the hard disk idle.
const STEP_SETTLE: u64 = 40_000_000;

/// Virtual time the frame must hold before the hardware wizard's detection
/// or its driver installation counts as finished.
const DETECTION_SETTLE: u64 = 400_000_000;

/// Virtual time the wizard's detection may take.
const DETECTION_DEADLINE: u64 = 20_000_000_000;

/// Virtual time after starting Sound Recorder: it loads, plays the sound to
/// its end and closes.
const PLAY_SETTLE: u64 = 200_000_000;

const ENTER: [u8; 2] = [0x1c, 0x9c];
const ESC: [u8; 2] = [0x01, 0x81];
const CTRL_ESC: [u8; 4] = [0x1d, 0x01, 0x81, 0x9d];

/// The system sound Sound Recorder plays: Windows' startup sound, the one
/// sound file setup installs on a machine without a sound card (MEASURED).
const SOUND: &str = "WINDOWS/MEDIA/The Microsoft Sound.wav";

fn run_steps(command: &str, settle: u64) -> Vec<Step> {
    vec![
        step("Start menu: Ctrl+Esc", &CTRL_ESC, STEP_SETTLE),
        step("Run: R", &[0x13, 0x93], STEP_SETTLE),
        step(
            format!("Run: {}", command.trim_end()),
            &command_keys(command),
            settle,
        ),
    ]
}

/// The stage's script. The installed system has never seen a sound card;
/// the Add New Hardware wizard (`control sysdm.cpl @1`, as in the CD-ROM
/// stage) detects the SB16 and installs its driver. N then declines a
/// restart prompt if the wizard shows one (on the desktop it only selects an
/// icon), and Windows restarts from Shut Down so the driver loads at boot.
/// After the restart Sound Recorder plays the system sound from the Run
/// dialog and closes, and Windows shuts down.
fn script() -> Vec<Step> {
    let mut steps = vec![step("close the Welcome window: ESC", &ESC, STEP_SETTLE)];
    steps.extend(run_steps("control sysdm.cpl @1\n", STEP_SETTLE));
    steps.push(step("wizard: Next", &ENTER, STEP_SETTLE));
    steps.push(step("wizard: search for new hardware", &ENTER, STEP_SETTLE));
    steps.push(Step {
        deadline: DETECTION_DEADLINE,
        ..step("wizard: start detection", &ENTER, DETECTION_SETTLE)
    });
    steps.push(Step {
        deadline: DETECTION_DEADLINE,
        ..step("wizard: Finish", &ENTER, DETECTION_SETTLE)
    });
    steps.push(step(
        "decline a restart prompt: N",
        &[0x31, 0xb1],
        STEP_SETTLE,
    ));
    steps.push(step("Start menu: Ctrl+Esc", &CTRL_ESC, STEP_SETTLE));
    steps.push(step("Shut Down: U", &[0x16, 0x96], STEP_SETTLE));
    steps.push(step("restart the computer: R", &[0x13, 0x93], STEP_SETTLE));
    steps.push(Step {
        restart: true,
        ..step("restart: ENTER", &ENTER, 0)
    });
    steps.push(step("close the Welcome window: ESC", &ESC, STEP_SETTLE));
    steps.extend(run_steps(
        "sndrec32 /play /close \"c:\\windows\\media\\the microsoft sound.wav\"\n",
        PLAY_SETTLE,
    ));
    steps.push(step("Start menu: Ctrl+Esc", &CTRL_ESC, STEP_SETTLE));
    steps.push(step("Shut Down: U", &[0x16, 0x96], STEP_SETTLE));
    steps.push(step("shut down the computer: ENTER", &ENTER, 0));
    steps
}

/// A frame level at or above this, in either channel, is sound rather than
/// the low bits an 8-bit DAC's rounding leaves around silence: -36 dBFS.
const LOUD: i32 = 512;

/// A frame level at or above this is audible at all: -54 dBFS, above the
/// one-step rounding of an 8-bit sample at the host mix level.
const AUDIBLE: i32 = 64;

/// Sound in the mixed output while one script step ran: frames at or above
/// [`AUDIBLE`] and [`LOUD`], the peak level, and the virtual clock of the
/// first and last audible frame.
#[derive(Default, Debug)]
struct StepSound {
    audible: u64,
    loud: u64,
    peak: i32,
    first: Option<u64>,
    last: Option<u64>,
}

impl StepSound {
    /// Seconds from the first audible frame to the last.
    fn span(&self) -> f64 {
        self.first
            .zip(self.last)
            .map_or(0.0, |(first, last)| (last - first) as f64 / CLOCK_HZ)
    }

    /// Whether this is a sound of at least half of `expected` seconds:
    /// sound reached [`LOUD`], audible frames lasting half the file in all,
    /// and as long from the first to the last. Two clicks far apart have the
    /// span but not the frames.
    fn played_through(&self, expected: f64) -> bool {
        let audible = self.audible as f64 / f64::from(audio::FRAMES_PER_SECOND);
        self.loud > 0 && audible >= expected * 0.5 && self.span() >= expected * 0.5
    }
}

/// The DSP commands and the DMA register writes of one script step, as
/// counts. Creative Sound Blaster Series Hardware Programming Guide, §6;
/// Intel 8237A, register set.
#[derive(Clone, Default, Debug)]
struct StepPorts {
    dsp: BTreeMap<(u8, Vec<u8>), u64>,
    dma: BTreeMap<(u16, u32), u64>,
}

impl StepPorts {
    fn of(ports: &Ports) -> Self {
        Self {
            dsp: ports.sound.dsp_commands.clone(),
            dma: ports
                .writes
                .iter()
                .filter(|((kind, ..), _)| *kind == "DMA")
                .map(|((_, port, value), count)| ((*port, *value), *count))
                .collect(),
        }
    }

    /// What happened from `before` to `self`.
    fn since(&self, before: &Self) -> Self {
        fn minus<K: Ord + Clone>(
            after: &BTreeMap<K, u64>,
            before: &BTreeMap<K, u64>,
        ) -> BTreeMap<K, u64> {
            after
                .iter()
                .filter_map(|(key, count)| {
                    let count = count - before.get(key).copied().unwrap_or(0);
                    (count > 0).then(|| (key.clone(), count))
                })
                .collect()
        }
        Self {
            dsp: minus(&self.dsp, &before.dsp),
            dma: minus(&self.dma, &before.dma),
        }
    }

    /// The rates set with 41h (high byte first).
    fn rates(&self) -> BTreeSet<u32> {
        self.dsp
            .keys()
            .filter(|(command, arguments)| *command == 0x41 && arguments.len() == 2)
            .map(|(_, arguments)| u32::from(arguments[0]) << 8 | u32::from(arguments[1]))
            .collect()
    }

    /// Bxh/Cxh output commands.
    fn blocks(&self) -> u64 {
        self.dsp
            .iter()
            .filter(|((command, _), _)| (0xb0..=0xcf).contains(command))
            .map(|(_, count)| *count)
            .sum()
    }

    /// Whether channel 1 was set up to read memory for a device (mode
    /// register 0Bh, channel bits 01b, transfer bits 10b) and unmasked
    /// (single mask register 0Ah, 01h).
    fn channel_one_read(&self) -> bool {
        self.dma
            .keys()
            .any(|(port, value)| *port == 0x0b && value & 0x0f == 0x09)
            && self.dma.contains_key(&(0x0a, 0x01))
    }
}

/// The mixed output, measured as it is presented: all frames, and the sound
/// heard by script step.
#[derive(Default)]
struct AudioMeter {
    step: usize,
    frames: u64,
    by_step: BTreeMap<usize, StepSound>,
}

struct Meter(Rc<RefCell<AudioMeter>>);

impl audio::AudioSink for Meter {
    fn present(&mut self, block: audio::AudioBlock<'_>) {
        let mut meter = self.0.borrow_mut();
        let first_frame = audio::completed_frames(block.start());
        let step = meter.step;
        meter.frames += block.frames().len() as u64;
        for (index, frame) in block.frames().iter().enumerate() {
            let level = frame
                .iter()
                .map(|&sample| i32::from(sample).abs())
                .max()
                .unwrap_or(0);
            if level < AUDIBLE {
                continue;
            }
            // The frame's end on the virtual clock.
            let end = (u128::from(first_frame + index as u64 + 1)
                * u128::from(audio::CLOCKS_PER_FRAME_NUMERATOR)
                / u128::from(audio::CLOCKS_PER_FRAME_DENOMINATOR)) as u64;
            let sound = meter.by_step.entry(step).or_default();
            sound.audible += 1;
            sound.loud += u64::from(level >= LOUD);
            sound.peak = sound.peak.max(level);
            sound.first.get_or_insert(end);
            sound.last = Some(end);
        }
    }
}

/// Virtual-clock ticks per second: the PIT input clock, OSC / 12.
const CLOCK_HZ: f64 = 315_000_000.0 / 22.0 / 12.0;

/// The `fmt ` and `data` chunks of a RIFF WAVE file: sample rate, channels,
/// bits per sample and data bytes. `None` when the file is not one.
fn wave_format(file: &[u8]) -> Option<(u32, u16, u16, u32)> {
    if file.get(..4)? != b"RIFF" || file.get(8..12)? != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut format = None;
    while at + 8 <= file.len() {
        let id = &file[at..at + 4];
        let size = u32::from_le_bytes(file[at + 4..at + 8].try_into().ok()?);
        let body = at + 8;
        if id == b"fmt " {
            let channels = u16::from_le_bytes(file.get(body + 2..body + 4)?.try_into().ok()?);
            let rate = u32::from_le_bytes(file.get(body + 4..body + 8)?.try_into().ok()?);
            let bits = u16::from_le_bytes(file.get(body + 14..body + 16)?.try_into().ok()?);
            format = Some((rate, channels, bits));
        } else if id == b"data" {
            let (rate, channels, bits) = format?;
            return Some((rate, channels, bits, size));
        }
        at = body + size as usize + (size as usize & 1);
    }
    None
}

/// The 8.3 names in one directory of a snapshot.
fn directory_names(snapshot: &std::path::Path, path: &str) -> BTreeSet<String> {
    let listing = Command::new("mdir")
        .arg("-b")
        .arg("-i")
        .arg(format!("{}@@32256", snapshot.display()))
        .arg(format!("::/{path}"))
        .env("MTOOLSRC", "/dev/null")
        .env("MTOOLS_SKIP_CHECK", "1")
        .output()
        .expect("start private directory listing");
    String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(|line| line.rsplit('/').next())
        .map(|name| {
            name.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~'))
                .take(12)
                .collect::<String>()
                .to_ascii_uppercase()
        })
        .filter(|name| !name.is_empty())
        .collect()
}

/// What the boot log says about drivers loaded on demand and the sound
/// drivers: for each file a line names, the outcome words of those lines
/// ("Dynamic load success", say). No other text of the log is kept.
fn boot_log_sound_summary(log: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut summary = BTreeMap::new();
    for line in log.lines().map(str::to_ascii_lowercase) {
        let wanted = ["dynamic", "sb16", "mmdevldr", "mpu401", "sbfm", "vjoyd"]
            .iter()
            .any(|word| line.contains(word));
        if !wanted {
            continue;
        }
        // "[address] Outcome = path" or "Outcome path".
        let (head, file) = match line.split_once('=') {
            Some((head, rest)) => (head.to_string(), rest.trim().to_string()),
            None => {
                let mut words: Vec<&str> = line.split_whitespace().collect();
                let file = words.pop().unwrap_or("").to_string();
                (words.join(" "), file)
            }
        };
        let file: String = file
            .rsplit('\\')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
            .take(16)
            .collect();
        let outcome: String = head
            .split_whitespace()
            .filter(|word| !word.starts_with('['))
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
            .take(40)
            .collect();
        summary
            .entry(file)
            .or_insert_with(BTreeSet::new)
            .insert(outcome);
    }
    summary
}

#[test]
fn boot_log_sound_summary_keeps_file_names_and_outcomes_only() {
    let log = "[0011A2B3] Dynamic load device  C:\\WINDOWS\\SYSTEM\\sb16.vxd\r\n\
               [0011A2B4] Dynamic load success C:\\WINDOWS\\SYSTEM\\sb16.vxd\r\n\
               [0011A2B5] Unrelated private text = elsewhere.vxd\r\n";
    let summary = boot_log_sound_summary(log);
    assert_eq!(
        summary,
        [(
            "sb16.vxd".to_string(),
            ["dynamic load device", "dynamic load success"]
                .map(String::from)
                .into()
        )]
        .into()
    );
}

/// Boot the installed Windows 95 with the SB16 present, let the hardware
/// wizard detect it and install its driver, restart, play the system sound
/// through Sound Recorder, then shut down. The stage passes when the
/// registry gains the card's device node, the DSP played at the sound file's
/// rate, the mixed output carried sound for at least half the file's length
/// while Sound Recorder ran, and Windows ends in the firmware's APM
/// power-off.
pub fn run_sound(previous: Staged) -> Option<Staged> {
    let stage = Stage::Win95Sound;
    let image = previous.image;
    let directory = image.parent().unwrap().to_path_buf();
    let mut assembled = assemble_stage(stage, &image, std::ffi::OsStr::new(""), &directory, None);
    // The devices the registry knows before the wizard runs.
    let enumerated_before = {
        let (_inspection, snapshot) = disk_snapshot(&mut assembled);
        snapshot_file(&snapshot, "WINDOWS/SYSTEM.DAT")
            .and_then(|file| registry_enum(&file))
            .unwrap_or_default()
    };
    let meter = Rc::new(RefCell::new(AudioMeter::default()));
    assembled
        .observation
        .subscribe_audio(Box::new(Meter(meter.clone())));
    // Windows idles through the APM CPU Idle call; see boot_win95.
    assembled.machine.set_idle_limit(Some(u64::MAX));
    let keyboard = assembled.device_index[&DeviceId::Keyboard];
    let mut ports = Ports::default();
    let started = Instant::now();
    let steps = script();
    let mut reset_signals_seen: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut restarts: Vec<&'static str> = Vec::new();
    let mut held: Option<(u64, Vec<u8>)> = None;
    let mut last_disk_command = 0;
    let mut disk_commands = 0;
    let mut desktop = false;
    let mut step = 0usize;
    let mut sent = false;
    let mut step_began = 0u64;
    let mut ending = None;
    let mut execution_error = false;
    let mut next_progress = 250_000_000;
    let mut slice = 0u64;
    // Port counts at the start of each script step, by step.
    let mut step_ports: BTreeMap<usize, StepPorts> = [(0, StepPorts::default())].into();
    let reason: String;
    loop {
        slice += 1;
        let marked = meter.borrow().step;
        step_ports
            .entry(marked)
            .or_insert_with(|| StepPorts::of(&ports));
        let result = run_slice(&mut assembled, &mut ports);
        let retired = assembled.machine.cpu().retired();
        let now = assembled.machine.virtual_time();
        match result {
            Err(error) => {
                reason = format!(
                    "execution stop: {}",
                    private_diagnostics::error_summary(&error)
                );
                execution_error = true;
                break;
            }
            Ok(machine::RunOutcome::Halted) => {
                reason = "CPU halted with interrupts off".into();
                ending = Some("halt");
                break;
            }
            Ok(machine::RunOutcome::ResetRequested) => {
                let signal = ports
                    .reset_signals
                    .iter()
                    .find(|(kind, count)| reset_signals_seen.get(*kind) < Some(*count))
                    .map(|(kind, _)| *kind);
                reset_signals_seen = ports.reset_signals.clone();
                let asked = desktop && sent && steps.get(step).is_some_and(|s| s.restart);
                if asked && signal.is_some() {
                    say!(
                        "{stage:?} step {} ({}): restart: retired={retired}; virtual={now}",
                        step + 1,
                        steps[step].what
                    );
                    step += 1;
                    meter.borrow_mut().step = step;
                    sent = false;
                    desktop = false;
                } else if desktop || signal.is_none() {
                    reason = format!(
                        "guest reset requested (board reset signal={}; desktop={desktop}; script step={step})",
                        signal.is_some()
                    );
                    ending = Some("reset");
                    break;
                }
                restarts.extend(signal);
                say!("{stage:?} board-signalled restart: retired={retired}; virtual={now}");
                assembled
                    .before_cpu_reset()
                    .expect("private journal output failed");
                assembled.machine.reset_cpu().unwrap();
                differential_event(pc_harness::differential::ScriptedEvent::Reset);
                held = None;
                continue;
            }
            _ => {}
        }
        if !slice.is_multiple_of(SCREEN_POLL_SLICES) {
            continue;
        }
        assembled
            .capture_audio()
            .unwrap_or_else(|error| panic!("audio capture failed: {error:?}"));
        let system = assembled.machine.cpu().diagnostic_state().system.unwrap();
        let commands: u64 = ports
            .writes
            .iter()
            .filter(|((kind, port, _), _)| *kind == "ATA command" && *port == 0x1f7)
            .map(|(_, count)| *count)
            .sum();
        if commands != disk_commands {
            disk_commands = commands;
            last_disk_command = now;
        }
        let frame = assembled.capture_text(DeviceId::Vga).unwrap().frame;
        held = match (held, &frame) {
            (Some((since, start)), video::Frame::Pixels(pixels))
                if start.len() == pixels.indices.len()
                    && start
                        .iter()
                        .zip(&pixels.indices)
                        .filter(|(a, b)| a != b)
                        .count()
                        <= WIN95_CARET_PIXELS =>
            {
                Some((since, start))
            }
            (_, video::Frame::Pixels(pixels)) => Some((now, pixels.indices.clone())),
            (_, video::Frame::Text(_) | video::Frame::Direct(_)) => None,
        };
        let idle_for = held.as_ref().map_or(0, |(since, _)| {
            now.saturating_sub((*since).max(last_disk_command))
        });
        if let video::Frame::Pixels(pixels) = &frame {
            if !desktop {
                if idle_for >= DESKTOP_HOLD && desktop_layout(pixels) && system.paging() {
                    say!(
                        "{stage:?} settled desktop: retired={retired}; virtual={now}; wall={:?}",
                        started.elapsed()
                    );
                    desktop = true;
                    step_began = now;
                } else if now >= 100_000_000_000 {
                    reason = "no settled desktop".into();
                    break;
                }
            } else if step < steps.len() {
                let Step {
                    what,
                    keys,
                    settle,
                    restart,
                    ..
                } = &steps[step];
                if *restart && sent {
                    // Only the restart ends this step; the deadline bounds it.
                } else if !sent {
                    inject_diff_scancodes(&mut assembled.machine, keyboard, keys);
                    sent = true;
                    held = None;
                    step_began = now;
                    if step + 1 == steps.len() && !restart {
                        say!(
                            "{stage:?} step {} ({what}): retired={retired}; virtual={now}; wall={:?}",
                            step + 1,
                            started.elapsed()
                        );
                        step += 1;
                        meter.borrow_mut().step = step;
                    }
                } else if idle_for >= *settle && now.saturating_sub(step_began) >= *settle {
                    say!(
                        "{stage:?} step {} ({what}): retired={retired}; virtual={now}; wall={:?}; SB16 accesses={:?}",
                        step + 1,
                        started.elapsed(),
                        ports.accesses.get("SB16")
                    );
                    step += 1;
                    meter.borrow_mut().step = step;
                    sent = false;
                    step_began = now;
                }
            }
        }
        let deadline = steps.get(step).map_or(STEP_DEADLINE, |s| s.deadline);
        if desktop && now.saturating_sub(step_began) >= deadline {
            reason = match steps.get(step) {
                Some(Step { what, .. }) => format!(
                    "step {} ({what}) did not settle within {deadline} virtual-time units",
                    step + 1
                ),
                None => format!(
                    "no power-off within {STEP_DEADLINE} virtual-time units of the last key"
                ),
            };
            break;
        }
        if retired >= next_progress {
            let meter = meter.borrow();
            say!(
                "{stage:?} progress: retired={retired}; virtual={now}; wall={:?}; paging={}; restarts={restarts:?}; desktop={desktop}; step={step}; frame held for={}; disk idle for={}; SB16/MPU-401/OPL accesses={:?}/{:?}/{:?}; audio frames={}, with sound={}",
                started.elapsed(),
                system.paging(),
                held.as_ref().map_or(0, |(since, _)| now.saturating_sub(*since)),
                now.saturating_sub(last_disk_command),
                ports.accesses.get("SB16"),
                ports.accesses.get("MPU-401"),
                ports.accesses.get("OPL"),
                meter.frames,
                meter.by_step.values().map(|sound| sound.audible).sum::<u64>()
            );
            next_progress += 250_000_000;
        }
        if retired >= 60_000_000_000 || now >= 100_000_000_000 {
            reason = "instruction/virtual-time budget exhausted".into();
            break;
        }
    }
    assembled
        .capture_audio()
        .unwrap_or_else(|error| panic!("audio capture failed: {error:?}"));
    let state = assembled.machine.cpu().diagnostic_state();
    let system = state.system.unwrap();
    let eip = assembled.machine.cpu().reg(cpu::CpuReg::Rip);
    let linear = state.cs().base.wrapping_add(eip as u32);
    let powered_off = ending == Some("halt")
        && step == steps.len()
        && (0xf0000..=0xfffff).contains(&linear)
        && !system.protected();
    report_stage_end(&mut assembled, &ports, &reason, started);
    let sound = &ports.sound;
    say!(
        "FINDINGS sound port accesses (port, direction, count): {:x?}",
        sound.accesses
    );
    say!(
        "FINDINGS DSP reset writes (value, count): {:x?}",
        sound.resets
    );
    say!(
        "FINDINGS SB16 access sequence (port, direction, value, repeats): {:x?}",
        sound.sequence
    );
    let mut other: Vec<(u64, u16)> = ports
        .other_ports
        .iter()
        .map(|(port, count)| (*count, *port))
        .collect();
    other.sort_unstable_by(|a, b| b.cmp(a));
    other.truncate(16);
    say!("FINDINGS busiest other ports (count, port): {other:x?}");
    say!(
        "FINDINGS DSP commands ((command, leading arguments), count): {:x?}",
        sound.dsp_commands
    );
    say!(
        "FINDINGS mixer writes ((index, value), count): {:x?}; indices read: {:x?}",
        sound.mixer_writes,
        sound.mixer_reads
    );
    say!(
        "FINDINGS MPU-401 writes ((port, byte), count): {:x?}",
        sound.mpu_writes
    );
    let dma: BTreeMap<(u16, u32), u64> = ports
        .writes
        .iter()
        .filter(|((kind, port, _), _)| {
            *kind == "DMA"
                && matches!(
                    port,
                    0x02 | 0x03 | 0x0a..=0x0c | 0x83 | 0x8b | 0xc4 | 0xc6 | 0xd4 | 0xd6 | 0xd8
                )
        })
        .map(|((_, port, value), count)| ((*port, *value), *count))
        .collect();
    say!("FINDINGS DMA channel 1 and 5 programming ((port, value), count): {dma:x?}");
    let (_inspection, snapshot) = disk_snapshot(&mut assembled);
    let wave = snapshot_file(&snapshot, SOUND).and_then(|file| wave_format(&file));
    say!("FINDINGS {SOUND} (rate, channels, bits, data bytes): {wave:?}");
    say!(
        "FINDINGS WINDOWS/MEDIA: {:?}",
        directory_names(&snapshot, "WINDOWS/MEDIA")
    );
    // Only the names of sound drivers and sound programs.
    let sound_name = |name: &String| {
        [
            "SB", "MPU", "OPL", "MMDEV", "WAV", "SND", "MPLAY", "MMSYS", "MIDI", "AUD",
        ]
        .iter()
        .any(|part| name.contains(part))
    };
    for path in ["WINDOWS", "WINDOWS/SYSTEM", "WINDOWS/INF"] {
        let names: BTreeSet<String> = directory_names(&snapshot, path)
            .into_iter()
            .filter(sound_name)
            .collect();
        say!("FINDINGS sound names in {path}: {names:?}");
    }
    let ini = snapshot_file(&snapshot, "WINDOWS/SYSTEM.INI")
        .map(|bytes| String::from_utf8_lossy(&bytes).to_ascii_lowercase())
        .unwrap_or_default();
    let ini_names: BTreeMap<&str, bool> = ["sb16", "mmdevldr", "msmpu401", "sbfm", "wave="]
        .iter()
        .map(|word| (*word, ini.contains(word)))
        .collect();
    say!("FINDINGS SYSTEM.INI names: {ini_names:?}");
    if let Some(log) = snapshot_file(&snapshot, "BOOTLOG.TXT") {
        say!(
            "FINDINGS boot log, sound path (component, outcomes): {:?}",
            boot_log_sound_summary(&String::from_utf8_lossy(&log))
        );
    }
    // Root\*PNPB003 is the Sound Blaster 16 compatible device, *PNPB02F a
    // game port: the device nodes Windows' detection makes for the card.
    let gained: BTreeSet<String> = snapshot_file(&snapshot, "WINDOWS/SYSTEM.DAT")
        .and_then(|file| registry_enum(&file))
        .unwrap_or_default()
        .difference(&enumerated_before)
        .cloned()
        .collect();
    say!("FINDINGS device nodes the stage added: {gained:?}");
    let sb16_node = gained.contains("Root\\*PNPB003");
    let meter = meter.borrow();
    let expected = wave.map(|(rate, channels, bits, bytes)| {
        f64::from(bytes) / f64::from(rate) / f64::from(channels) / f64::from(bits / 8)
    });
    let by_step: Vec<String> = meter
        .by_step
        .iter()
        .map(|(step, sound)| {
            format!(
                "step {} ({}): audible frames={}, loud={}, peak={}, span={:.3} s",
                step + 1,
                steps
                    .get(*step)
                    .map_or("after the script", |s| s.what.as_str()),
                sound.audible,
                sound.loud,
                sound.peak,
                sound.span()
            )
        })
        .collect();
    say!(
        "FINDINGS audio: frames={}; the sound file lasts {expected:.3?} s; sound by step: {by_step:?}",
        meter.frames
    );
    // Sound Recorder's step: from the command to its settled frame. Its
    // port counts run to the start of the next step, or to the end.
    let play_step = steps
        .iter()
        .position(|step| step.what.starts_with("Run: sndrec32"))
        .expect("the script plays a sound");
    let end = StepPorts::of(&ports);
    let play_ports = step_ports
        .get(&(play_step + 1))
        .unwrap_or(&end)
        .since(step_ports.get(&play_step).unwrap_or(&end));
    let (rates, blocks) = (play_ports.rates(), play_ports.blocks());
    say!(
        "FINDINGS while Sound Recorder ran: DSP commands ((command, leading arguments), count)={:x?}; DMA writes ((port, value), count)={:x?}",
        play_ports.dsp,
        play_ports.dma
    );
    say!("FINDINGS DSP output rates (41h): {rates:?}; block commands (Bxh/Cxh): {blocks}");
    let played_at_rate = wave.is_some_and(|(rate, ..)| rates.contains(&rate))
        && blocks > 0
        && play_ports.channel_one_read();
    let played_through = meter
        .by_step
        .get(&play_step)
        .zip(expected)
        .is_some_and(|(sound, expected)| sound.played_through(expected));
    let installed = report_win95_boot(&mut assembled);
    close_stage(&mut assembled, execution_error);
    say!(
        "FINDINGS stage={stage:?}; restarts={restarts:?}; desktop={desktop}; steps done={step}/{}; end={ending:?}; APM power-off={powered_off}; DSP and DMA set up at the file's rate for Sound Recorder={played_at_rate}; sound for at least half the file={played_through}",
        steps.len()
    );
    say!("{stage:?} private stage directory: {}", directory.display());
    assert!(
        !execution_error
            && desktop
            && powered_off
            && installed
            && sb16_node
            && played_at_rate
            && played_through,
        "{stage:?} recorded its first stop before the required boundary"
    );
    Some(Staged { image, dos7: true })
}

#[test]
fn wave_format_reads_fmt_and_data_chunks() {
    let mut file = b"RIFF\0\0\0\0WAVE".to_vec();
    file.extend(b"LIST\x03\0\0\0abc\0");
    file.extend(b"fmt \x10\0\0\0");
    file.extend(1u16.to_le_bytes());
    file.extend(2u16.to_le_bytes());
    file.extend(22050u32.to_le_bytes());
    file.extend(88200u32.to_le_bytes());
    file.extend(4u16.to_le_bytes());
    file.extend(16u16.to_le_bytes());
    file.extend(b"data\x08\0\0\0");
    file.extend([0; 8]);
    assert_eq!(wave_format(&file), Some((22050, 2, 16, 8)));
    assert_eq!(wave_format(b"RIFF\0\0\0\0AVI "), None);
}

#[test]
fn dsp_commands_keep_arguments_and_drop_block_lengths() {
    let mut sound = SoundPorts::default();
    for byte in [0x41, 0x56, 0x22, 0xc6, 0x00, 0xff, 0x0f, 0xd1] {
        sound.observe(0x22c, AccessDir::Write, byte);
    }
    sound.observe(0x224, AccessDir::Write, 0x80);
    sound.observe(0x225, AccessDir::Read, 0);
    assert_eq!(
        sound.dsp_commands,
        [
            ((0x41, vec![0x56, 0x22]), 1),
            ((0xc6, vec![0]), 1),
            ((0xd1, vec![]), 1)
        ]
        .into()
    );
    assert_eq!(sound.mixer_reads, [0x80].into());
}

/// Present `frames` mono levels from the start of the clock to the meter.
fn metered(levels: &[i16]) -> StepSound {
    let meter = Rc::new(RefCell::new(AudioMeter::default()));
    let frames: Vec<audio::StereoFrame> = levels.iter().map(|&level| [level; 2]).collect();
    let end = (frames.len() as u64 * audio::CLOCKS_PER_FRAME_NUMERATOR)
        .div_ceil(audio::CLOCKS_PER_FRAME_DENOMINATOR);
    let block = audio::AudioBlock::new(device::VClock(0), device::VClock(end), &frames)
        .expect("whole frames");
    audio::AudioSink::present(&mut Meter(meter.clone()), block);
    let mut meter = meter.borrow_mut();
    meter.by_step.remove(&0).unwrap_or_default()
}

#[test]
fn two_clicks_far_apart_are_not_a_played_sound() {
    let second = audio::FRAMES_PER_SECOND as usize;
    let mut clicks = vec![0i16; second];
    clicks[0] = 8192;
    clicks[second - 1] = 8192;
    let sound = metered(&clicks);
    assert!(sound.span() > 0.99, "the clicks span the second");
    assert!(!sound.played_through(1.0));
    let tone: Vec<i16> = (0..second)
        .map(|i| if i % 2 == 0 { 2048 } else { -2048 })
        .collect();
    assert!(metered(&tone).played_through(1.0));
    assert!(!metered(&tone[..second / 4]).played_through(1.0));
}

#[test]
fn step_ports_count_only_what_the_step_added() {
    let mut ports = Ports::default();
    let before = StepPorts::of(&ports);
    for byte in [0x41, 0x56, 0x22, 0xc6, 0x00, 0xff, 0x0f] {
        ports.sound.observe(0x22c, AccessDir::Write, byte);
    }
    for (port, value) in [(0x0b, 0x59), (0x0a, 0x01)] {
        *ports.writes.entry(("DMA", port, value)).or_default() += 1;
    }
    let after = StepPorts::of(&ports).since(&before);
    assert_eq!(after.rates(), [22050].into());
    assert_eq!(after.blocks(), 1);
    assert!(after.channel_one_read());
    assert!(StepPorts::of(&ports)
        .since(&StepPorts::of(&ports))
        .dsp
        .is_empty());
}
