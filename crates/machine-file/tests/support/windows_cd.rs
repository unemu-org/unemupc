// SPDX-License-Identifier: AGPL-3.0-or-later
//! Windows 95 with an ATAPI CD-ROM as the secondary IDE master (170h/376h,
//! IRQ 15); user-media.md §Windows 95 CD-ROM. ATA/ATAPI-4, PACKET;
//! SFF-8020i, command packets; ISO 9660 §§8.4, 9.1. The discs are
//! project-made ISO images with known files; see `machine-config.md`
//! § ATAPI CD-ROM.

use super::*;

#[path = "../../../pc-harness/tests/support/iso.rs"]
mod iso;

/// The second disc's volume identifier and README.TXT: both differ from the
/// first disc's, so a read after the swap shows which disc Windows read.
const SECOND_VOLUME: &[u8] = b"UNEMUCD2";
const SECOND_CONTENT: &[u8] = b"UNEMU SECOND CD-ROM FILE READ OK\r\n";

/// The drive letter Windows gives the CD-ROM: the first after C:, the only
/// hard-disk volume.
const CD_LETTER: char = 'd';

/// The files the two reads leave on C:.
const FIRST_COPY: &str = "CDREAD1.TXT";
const SECOND_COPY: &str = "CDREAD2.TXT";

/// The secondary IDE channel with the CD-ROM as its master and both discs
/// in its catalogue, the first in the drive at power-on.
pub(super) fn cd_drive() -> (assembly::DeviceConfig, assembly::DriveConfig) {
    let ide = assembly::IdeCfg {
        model: assembly::AtaControllerModel::Ata,
        base: 0x170,
        control: 0x376,
    };
    let card = assembly::DeviceConfig::new(
        DeviceId::IdeSecondary,
        DeviceKind::Ide(ide),
        ide.port_windows(),
    )
    .with_irq(15);
    let disc = |name: &str, image: Vec<u8>| assembly::FloppyMedium {
        name: name.into(),
        image: ImageSource::Inline(image),
        expected_sha256: None,
        write: WriteMode::ReadOnly,
    };
    let drive = assembly::DriveConfig {
        controller: DeviceId::IdeSecondary,
        unit: 0,
        kind: DriveKind::AtapiCdrom,
        image: ImageSource::Blank { size: 0 },
        expected_sha256: None,
        write: WriteMode::ReadOnly,
        media: Some(assembly::FloppyMediaList {
            entries: vec![
                disc("first.iso", iso::image()),
                disc("second.iso", iso::image_with(SECOND_VOLUME, SECOND_CONTENT)),
            ],
            empty: false,
            inserted: 0,
        }),
    };
    (card, drive)
}

/// One scripted step on the desktop: what it does, its action, the
/// virtual time its frame must then hold with the hard disk idle, the
/// virtual time it may take in all, and whether a board restart follows it,
/// after which the script continues on the next settled desktop.
struct Step {
    what: String,
    action: Action,
    settle: u64,
    deadline: u64,
    restart: bool,
}

fn step(what: impl Into<String>, action: Action, settle: u64) -> Step {
    Step {
        what: what.into(),
        action,
        settle,
        deadline: STEP_DEADLINE,
        restart: false,
    }
}

/// One scripted input.
#[derive(Clone)]
enum Action {
    /// Scancodes, make and break.
    Keys(Vec<u8>),
    /// A tray operation through the core's media API, as a host would make it.
    Media(assembly::FloppyAction),
}

/// Virtual time a step's frame must hold, with the hard disk idle, before
/// the next step: a DOS session opens, runs and closes in that time.
const STEP_SETTLE: u64 = 40_000_000;

/// Virtual time after a tray change before the next step, so Windows' media
/// polling meets the empty tray and then the new disc.
const MEDIA_SETTLE: u64 = 200_000_000;

/// Virtual time the frame must hold, with the hard disk idle, before the
/// hardware wizard's detection counts as finished: its progress bar stands
/// still while a detection module probes.
const DETECTION_SETTLE: u64 = 400_000_000;

/// Virtual time the wizard's detection may take: every detection module
/// probes its device's ports, minutes on a period machine.
const DETECTION_DEADLINE: u64 = 20_000_000_000;

const ENTER: [u8; 2] = [0x1c, 0x9c];
const ESC: [u8; 2] = [0x01, 0x81];
const CTRL_ESC: [u8; 4] = [0x1d, 0x01, 0x81, 0x9d];

/// The steps that start `command` from the Run dialog: Ctrl+Esc opens the
/// Start menu, R is its Run access key.
fn run_steps(command: &str) -> Vec<Step> {
    vec![
        step(
            "Start menu: Ctrl+Esc",
            Action::Keys(CTRL_ESC.to_vec()),
            STEP_SETTLE,
        ),
        step("Run: R", Action::Keys(vec![0x13, 0x93]), STEP_SETTLE),
        step(
            format!("Run: {}", command.trim_end()),
            Action::Keys(command_keys(command)),
            STEP_SETTLE,
        ),
    ]
}

/// The stage's script. The installed system knows only the IDE channel
/// setup detected, the primary; the Add New Hardware wizard's detection
/// (the System applet's second page, `control sysdm.cpl @1`) finds the
/// secondary channel and its CD-ROM, as on a machine a drive was added to.
/// Each wizard page takes ENTER: its Next button, the default "Yes"
/// search, Next again to start detection, then Finish. Windows is then
/// restarted from Shut Down. After the restart: close the Welcome window, copy README.TXT from the
/// first disc to C:, eject it and insert the second disc through the core's
/// media API, copy its README.TXT, then Shut Down from the Start menu (U,
/// then ENTER for Yes).
fn script() -> Vec<Step> {
    let copy = |target: &str| format!("command /c copy {CD_LETTER}:\\readme.txt c:\\{target}\n");
    let mut steps = vec![step(
        "close the Welcome window: ESC",
        Action::Keys(ESC.to_vec()),
        STEP_SETTLE,
    )];
    steps.extend(run_steps("control sysdm.cpl @1\n"));
    steps.push(step(
        "wizard: Next",
        Action::Keys(ENTER.to_vec()),
        STEP_SETTLE,
    ));
    steps.push(step(
        "wizard: search for new hardware",
        Action::Keys(ENTER.to_vec()),
        STEP_SETTLE,
    ));
    steps.push(Step {
        deadline: DETECTION_DEADLINE,
        ..step(
            "wizard: start detection",
            Action::Keys(ENTER.to_vec()),
            DETECTION_SETTLE,
        )
    });
    steps.push(step(
        "wizard: Finish",
        Action::Keys(ENTER.to_vec()),
        DETECTION_SETTLE,
    ));
    // The wizard installs both without asking for a restart (MEASURED); the
    // restart from Shut Down boots Windows with the CD-ROM known, so the boot
    // log and IOS.LOG cover it. R is the dialog's "Restart the computer"
    // access key.
    steps.push(step(
        "Start menu: Ctrl+Esc",
        Action::Keys(CTRL_ESC.to_vec()),
        STEP_SETTLE,
    ));
    steps.push(step(
        "Shut Down: U",
        Action::Keys(vec![0x16, 0x96]),
        STEP_SETTLE,
    ));
    steps.push(step(
        "restart the computer: R",
        Action::Keys(vec![0x13, 0x93]),
        STEP_SETTLE,
    ));
    steps.push(Step {
        restart: true,
        ..step("restart: ENTER", Action::Keys(ENTER.to_vec()), 0)
    });
    steps.push(step(
        "close the Welcome window: ESC",
        Action::Keys(ESC.to_vec()),
        STEP_SETTLE,
    ));
    steps.extend(run_steps(&copy(&FIRST_COPY.to_ascii_lowercase())));
    steps.push(step(
        "eject the first disc",
        Action::Media(assembly::FloppyAction::Eject),
        MEDIA_SETTLE,
    ));
    steps.push(step(
        "insert the second disc",
        Action::Media(assembly::FloppyAction::Insert(1)),
        MEDIA_SETTLE,
    ));
    steps.extend(run_steps(&copy(&SECOND_COPY.to_ascii_lowercase())));
    steps.push(step(
        "Start menu: Ctrl+Esc",
        Action::Keys(CTRL_ESC.to_vec()),
        STEP_SETTLE,
    ));
    steps.push(step(
        "Shut Down: U",
        Action::Keys(vec![0x16, 0x96]),
        STEP_SETTLE,
    ));
    steps.push(step(
        "shut down the computer: ENTER",
        Action::Keys(ENTER.to_vec()),
        0,
    ));
    steps
}

/// ATA commands on the primary channel, the hard disk's.
fn hard_disk_commands(ports: &Ports) -> u64 {
    ports
        .writes
        .iter()
        .filter(|((kind, port, _), _)| *kind == "ATA command" && *port == 0x1f7)
        .map(|(_, count)| *count)
        .sum()
}

/// What the boot log says about the CD-ROM path: for each component of the
/// protected-mode CD-ROM stack and the IDE port driver, the outcome words
/// of the lines naming it. No other text of the log is kept.
fn boot_log_cd_summary(log: &str) -> BTreeMap<&'static str, BTreeSet<String>> {
    let mut summary = BTreeMap::new();
    for line in log.lines().map(str::to_ascii_lowercase) {
        for component in [
            "esdi_506", "cdfs", "cdvsd", "cdtsd", "voltrack", "mscdex", "atapi",
        ] {
            if !line.contains(component) {
                continue;
            }
            // "[address] Outcome = path" or "Outcome path": the words before
            // the equals sign, else all words but the last.
            let head = match line.split_once('=') {
                Some((head, _)) => head.to_string(),
                None => {
                    let mut words: Vec<&str> = line.split_whitespace().collect();
                    words.pop();
                    words.join(" ")
                }
            };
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
                .entry(component)
                .or_insert_with(BTreeSet::new)
                .insert(outcome);
        }
    }
    summary
}

/// Boot the installed Windows 95 with the CD-ROM present, let the hardware
/// wizard detect it and restart, read a file from each disc into C: through
/// the Run dialog with the discs swapped through the core's media API in
/// between, then shut down. The stage passes when both copies on C: hold
/// their disc's README.TXT, the registry holds the CD-ROM's device node
/// under the SCSI enumerator, the drive saw READ(10) packets, Windows ends
/// in the firmware's APM power-off, and no startup file loads a real-mode
/// CD-ROM driver.
pub fn run_cd(previous: Staged) -> Option<Staged> {
    let stage = Stage::Win95Cd;
    let image = previous.image;
    let directory = image.parent().unwrap().to_path_buf();
    let mut assembled = assemble_stage(stage, &image, std::ffi::OsStr::new(""), &directory, None);
    // Windows idles through the APM CPU Idle call; see boot_win95.
    assembled.machine.set_idle_limit(Some(u64::MAX));
    let keyboard = assembled.device_index[&DeviceId::Keyboard];
    let mut ports = Ports::default();
    let mut frames = FrameDump::new(&directory);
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
    let mut step_start: Vec<u8> = Vec::new();
    let mut media_results: Vec<(String, Result<(), String>)> = Vec::new();
    let mut ending = None;
    let mut execution_error = false;
    let mut next_progress = 250_000_000;
    let mut slice = 0u64;
    let reason: String;
    loop {
        slice += 1;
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
                // As in boot_win95: before the desktop, a board-signalled
                // restart boots C: again on the same machine.
                let signal = ports
                    .reset_signals
                    .iter()
                    .find(|(kind, count)| reset_signals_seen.get(*kind) < Some(*count))
                    .map(|(kind, _)| *kind);
                reset_signals_seen = ports.reset_signals.clone();
                // A restart the script asked for continues on the next desktop.
                let asked = desktop && sent && steps.get(step).is_some_and(|s| s.restart);
                if asked && signal.is_some() {
                    say!(
                        "{stage:?} step {} ({}): restart: retired={retired}; virtual={now}",
                        step + 1,
                        steps[step].what
                    );
                    step += 1;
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
        let system = assembled.machine.cpu().diagnostic_state().system.unwrap();
        let commands = hard_disk_commands(&ports);
        if commands != disk_commands {
            disk_commands = commands;
            last_disk_command = now;
        }
        let frame = assembled.capture_text(DeviceId::Vga).unwrap().frame;
        frames.write(&frame, retired, false);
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
                    frames.write(&frame, retired, true);
                    desktop = true;
                    step_began = now;
                    step_start = pixels.indices.clone();
                } else if now >= 100_000_000_000 {
                    reason = "no settled desktop".into();
                    break;
                }
            } else if step < steps.len() {
                let Step {
                    what,
                    action,
                    settle,
                    restart,
                    ..
                } = &steps[step];
                if *restart && sent {
                    // Only the restart ends this step; the deadline bounds it.
                } else if !sent {
                    match action {
                        Action::Keys(keys) => {
                            inject_diff_scancodes(&mut assembled.machine, keyboard, keys)
                        }
                        Action::Media(change) => {
                            let outcome = assembled
                                .change_cdrom(DeviceId::IdeSecondary, *change)
                                .map_err(|error| error.to_string());
                            if outcome.is_ok() {
                                differential_event(
                                    pc_harness::differential::ScriptedEvent::CdChange {
                                        controller: DeviceId::IdeSecondary,
                                        action: *change,
                                    },
                                );
                            }
                            say!("{stage:?} {what}: {outcome:?}");
                            media_results.push((what.clone(), outcome));
                        }
                    }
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
                    }
                } else if idle_for >= *settle && now.saturating_sub(step_began) >= *settle {
                    let changed = step_start
                        .iter()
                        .zip(&pixels.indices)
                        .filter(|(a, b)| a != b)
                        .count();
                    say!(
                        "{stage:?} step {} ({what}): retired={retired}; virtual={now}; changed pixels={changed}; wall={:?}",
                        step + 1,
                        started.elapsed()
                    );
                    frames.write(&frame, retired, true);
                    step_start = pixels.indices.clone();
                    step += 1;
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
            say!(
                "{stage:?} progress: retired={retired}; virtual={now}; wall={:?}; paging={}; restarts={restarts:?}; desktop={desktop}; step={step}; secondary-channel accesses={:?}; commands={}; ATAPI packets={}",
                started.elapsed(),
                system.paging(),
                ports.accesses.get("ATA secondary"),
                ports
                    .writes
                    .iter()
                    .filter(|((kind, port, _), _)| *kind == "ATA command" && *port == 0x177)
                    .map(|(_, count)| *count)
                    .sum::<u64>(),
                ports.atapi_packets.values().sum::<u64>()
            );
            next_progress += 250_000_000;
        }
        if retired >= 60_000_000_000 || now >= 100_000_000_000 {
            reason = "instruction/virtual-time budget exhausted".into();
            break;
        }
    }
    let state = assembled.machine.cpu().diagnostic_state();
    let system = state.system.unwrap();
    let eip = assembled.machine.cpu().reg(cpu::CpuReg::Rip);
    let linear = state.cs().base.wrapping_add(eip as u32);
    // The APM power-off, as boot_win95 checks it.
    let powered_off = ending == Some("halt")
        && step == steps.len()
        && (0xf0000..=0xfffff).contains(&linear)
        && !system.protected();
    report_stage_end(&mut assembled, &ports, &reason, started);
    let secondary: BTreeMap<u32, u64> = ports
        .writes
        .iter()
        .filter(|((kind, port, _), _)| *kind == "ATA command" && *port == 0x177)
        .map(|((_, _, value), count)| (*value, *count))
        .collect();
    say!("FINDINGS secondary-channel ATA commands (byte, count): {secondary:x?}");
    say!(
        "FINDINGS ATAPI packets (operation code, count): {:x?}",
        ports.atapi_packets
    );
    say!("FINDINGS tray changes: {media_results:?}");
    let cd = assembled.cdrom(DeviceId::IdeSecondary).unwrap();
    say!("FINDINGS disc in the drive at the end: {:?}", cd.inserted());
    let (_inspection, snapshot) = disk_snapshot(&mut assembled);
    let copies =
        [(FIRST_COPY, iso::CONTENT), (SECOND_COPY, SECOND_CONTENT)].map(|(name, expected)| {
            let found = snapshot_file(&snapshot, name);
            (
                name,
                found.is_some(),
                found.as_deref() == Some(expected),
                found.as_deref() == Some(iso::CONTENT),
            )
        });
    say!("FINDINGS copies on C: (file, present, holds its disc's README.TXT, holds the first disc's): {copies:?}");
    let real_mode_cd = ["CONFIG.SYS", "AUTOEXEC.BAT"].map(|name| {
        let text = snapshot_file(&snapshot, name)
            .map(|bytes| String::from_utf8_lossy(&bytes).to_ascii_lowercase())
            .unwrap_or_default();
        (
            name,
            ["mscdex", "cdrom", "atapi", "cd.sys"]
                .iter()
                .any(|word| text.contains(word)),
        )
    });
    say!("FINDINGS startup files naming a real-mode CD-ROM driver: {real_mode_cd:?}");
    if let Some(log) = snapshot_file(&snapshot, "BOOTLOG.TXT") {
        say!(
            "FINDINGS boot log, CD-ROM path (component, outcomes): {:?}",
            boot_log_cd_summary(&String::from_utf8_lossy(&log))
        );
    }
    // ESDI_506.PDR reports an ATAPI device to the SCSI enumerator; MSCDEX
    // would leave no device node at all.
    let cd_enumerated: Vec<String> = snapshot_file(&snapshot, "WINDOWS/SYSTEM.DAT")
        .and_then(|file| registry_enum(&file))
        .unwrap_or_default()
        .into_iter()
        .filter(|device| device.starts_with("SCSI\\") && device.contains("CD-ROM"))
        .collect();
    say!("FINDINGS CD-ROM device nodes: {cd_enumerated:?}");
    let packet_reads = ports.atapi_packets.get(&0x28).copied().unwrap_or(0);
    let installed = report_win95_boot(&mut assembled);
    close_stage(&mut assembled, execution_error);
    say!(
        "FINDINGS stage={stage:?}; restarts={restarts:?}; desktop={desktop}; steps done={step}/{}; end={ending:?}; APM power-off={powered_off}",
        steps.len()
    );
    say!("{stage:?} private stage directory: {}", directory.display());
    assert!(
        !execution_error
            && desktop
            && powered_off
            && installed
            && copies.iter().all(|(_, _, right, _)| *right)
            && !cd_enumerated.is_empty()
            && packet_reads > 0
            && real_mode_cd.iter().all(|(_, named)| !named),
        "{stage:?} recorded its first stop before the required boundary"
    );
    Some(Staged { image, dos7: true })
}

#[test]
fn discs_differ_in_volume_and_file() {
    let (_, drive) = cd_drive();
    let media = drive.media.unwrap();
    let [first, second] = media.entries.as_slice() else {
        panic!("two discs");
    };
    let bytes = |medium: &assembly::FloppyMedium| match &medium.image {
        ImageSource::Inline(bytes) => bytes.clone(),
        _ => panic!("inline image"),
    };
    let (first, second) = (bytes(first), bytes(second));
    assert_eq!(&first[16 * 2048 + 40..16 * 2048 + 47], b"UNEMUCD");
    assert_eq!(&second[16 * 2048 + 40..16 * 2048 + 48], SECOND_VOLUME);
    assert_eq!(
        &second[24 * 2048..24 * 2048 + SECOND_CONTENT.len()],
        SECOND_CONTENT
    );
    assert_ne!(first, second);
}

#[test]
fn boot_log_cd_summary_keeps_component_outcomes_only() {
    let log = "[0011A2B3] Loading Vxd = C:\\WINDOWS\\SYSTEM\\IOSUBSYS\\CDFS.VXD\r\n\
               [0011A2B4] LoadSuccess = cdfs.vxd\r\n\
               Dynamic init success CDVSD\r\n\
               [0011A2B5] Unrelated private text = elsewhere.vxd\r\n";
    let summary = boot_log_cd_summary(log);
    assert_eq!(
        summary["cdfs"],
        ["loading vxd", "loadsuccess"].map(String::from).into()
    );
    assert_eq!(
        summary["cdvsd"],
        ["dynamic init success"].map(String::from).into()
    );
    assert!(!format!("{summary:?}").contains("private"));
}
