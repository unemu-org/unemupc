// SPDX-License-Identifier: AGPL-3.0-or-later
//! Game demos under DirectX on the Windows 95 VBE desktop;
//! user-media.md §Windows 95 stage 6: DirectX game demos.
//! Bochs VBE DISPI interface (`vbe.h`), registers XRES, YRES, BPP and
//! ENABLE; IBM VGA/XGA Technical Reference, General Registers (Miscellaneous
//! Output), Sequencer Registers (Clocking Mode, Map Mask, Memory Mode),
//! Graphics Controller Registers (Graphics Mode, Miscellaneous), CRT
//! Controller Registers (Horizontal Display End, Vertical Display End,
//! Maximum Scan Line, Offset, Underline Location, Mode Control), Attribute
//! Controller Registers (Mode Control) and Alphanumeric Modes (character
//! generator in map 2).

use super::*;
use std::path::Path;

/// The variable naming the demos directory.
const DEMOS_DIR: &str = "UNEMUPC_USER_WIN95_DEMOS_DIR";

fn bench_stop_after_step(value: Option<&str>, steps: usize) -> Result<Option<usize>, &'static str> {
    value
        .map(|value| {
            value
                .parse::<usize>()
                .ok()
                .filter(|step| (1..=steps).contains(step))
                .ok_or("UNEMUPC_BENCH_STOP_AFTER_STEP must name an existing step (1-based)")
        })
        .transpose()
}

/// Size of the demos disk in MiB: the demos, their DirectX runtime and the
/// extracted archive fit with room to spare.
const DEMOS_DISK_MIB: &str = "64";

/// The batch file typed at the command prompt: the desktop mode back to
/// 640x480 in 16-bit colour, then the self-extracting archive and the one it
/// holds unpacked into D:\EWJ. It prints its marker only when the inner
/// archive came out.
const DOS_BATCH: &str = "d:\\umdemo\n";
const DOS_MARKER: &str = "UMDEMOOK";
const DOS_FAIL: &str = "UMDEMOFAIL";

/// The desktop mode the stage runs the demos on: width, height and bits per
/// pixel.
const DESKTOP_MODE: (u16, u16, u16) = (640, 480, 16);

/// Virtual time the batch file may take: the registry import, then two
/// self-extracting archives (about 550 million units).
const BATCH_DEADLINE: u64 = 5_000_000_000;

/// Virtual time a started program must hold its frame, with the disk idle,
/// before the runner answers it: a program loads from the disk in bursts.
const PROGRAM_HOLD: u64 = 40_000_000;

/// Virtual time the game runs measured after its start key.
const GAME_BUDGET: u64 = 1_000_000_000;

/// Virtual time a title screen runs measured before the start key.
const TITLE_BUDGET: u64 = 300_000_000;

/// Retired instructions between two progress reports of a measured step.
const REPORT_EVERY: u64 = 250_000_000;

/// The batch files and registry file the runner puts in D:\. The
/// Earthworm Jim and Doom95 batch files start each game from its own
/// directory, where it looks for its data files.
fn generated_files() -> Vec<(&'static str, String)> {
    let (width, height, bits) = DESKTOP_MODE;
    let mut registry = vec!["REGEDIT4".to_string(), String::new()];
    registry.extend(display_settings(bits, width, height));
    registry.push(String::new());
    vec![
        (
            "UMDEMO.BAT",
            dos_text(&[
                "@echo off".into(),
                "c:\\windows\\regedit /L:c:\\windows\\system.dat /R:c:\\windows\\user.dat d:\\um640.reg"
                    .into(),
                "md d:\\ewj".into(),
                "d:".into(),
                "cd \\ewj".into(),
                "d:\\demos\\ewjdemo.exe".into(),
                "if exist ewjfiles.exe ewjfiles.exe".into(),
                "c:".into(),
                "if not exist d:\\ewj\\worm.exe goto fail".into(),
                format!("echo {DOS_MARKER}"),
                "goto end".into(),
                ":fail".into(),
                format!("echo {DOS_FAIL}"),
                ":end".into(),
            ]),
        ),
        ("UM640.REG", dos_text(&registry)),
        (
            "UMEWJ.BAT",
            dos_text(&[
                "@echo off".into(),
                "d:".into(),
                "cd \\ewj".into(),
                "worm".into(),
            ]),
        ),
        (
            "UMDOOM.BAT",
            dos_text(&[
                "@echo off".into(),
                "d:".into(),
                "cd \\demos\\doom95".into(),
                "doom95 -nosound -nomusic -timedemo demo1".into(),
            ]),
        ),
    ]
}

/// A file or directory the runner made, removed when this is dropped, also
/// when a stage fails.
struct Removal(PathBuf);

impl Drop for Removal {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0).or_else(|_| std::fs::remove_dir_all(&self.0));
    }
}

/// Where a step's later half begins: half its budget after `now` for a
/// measured step, never for the others.
fn late_from(wait: Wait, now: u64) -> u64 {
    match wait {
        Wait::Measured(budget) => now.saturating_add(budget / 2),
        _ => u64::MAX,
    }
}

/// The demos disk: the directory under D:\DEMOS on a FAT16 disk of 16 heads
/// and 63 sectors per track, with the runner's files in its root, built by
/// the private disk builder (which runs mtools on a fixed clock) and moved
/// into `directory` as `demos.img`.
fn demo_disk(source: &Path, directory: &Path) -> PathBuf {
    let files = directory.join("demo-files");
    std::fs::create_dir_all(&files).expect("private demo file directory");
    let _files_removal = Removal(files.clone());
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut command = Command::new("bash");
    command
        .arg(root.join("scripts/user-media-disk.sh"))
        .arg("--source")
        .arg(source)
        .args(["--target", "DEMOS", "--size-mib", DEMOS_DISK_MIB])
        .args(["--heads", "16", "--sectors", "63"])
        .env_remove("UNEMUPC_USER_WIN95_KEY");
    for (name, text) in generated_files() {
        let path = files.join(name);
        std::fs::write(&path, text).expect("private demo file");
        command.arg("--extra").arg(&path).arg(name);
    }
    let built = command.output().expect("start private disk builder");
    assert!(built.status.success(), "private demos disk builder failed");
    let built = PathBuf::from(String::from_utf8(built.stdout).unwrap().trim());
    let image = directory.join("demos.img");
    // The builder's directory may be on another file system.
    if std::fs::rename(&built, &image).is_err() {
        std::fs::copy(&built, &image).expect("copy the demos disk");
        std::fs::remove_file(&built).expect("remove the built demos disk");
    }
    std::fs::remove_dir(built.parent().unwrap()).expect("remove the builder's directory");
    image
}

/// The VGA registers that select a graphics layout, in this order:
/// miscellaneous output, sequencer clocking mode, map mask and memory mode,
/// graphics mode and miscellaneous, CRTC horizontal display end, vertical
/// display end, maximum scan line, offset, underline location and mode
/// control, and attribute mode control.
fn vga_layout(assembled: &mut assembly::AssembledMachine) -> Option<[u8; 13]> {
    let index = assembled.device_index[&DeviceId::Vga];
    let vga = assembled
        .machine
        .bus_mut()
        .device_mut(index)?
        .as_any_mut()?
        .downcast_mut::<devices::Vga>()?;
    let (s, g, c, a) = (vga.sequencer(), vga.graphics(), vga.crtc(), vga.attribute());
    Some([
        vga.misc_output(),
        s[1],
        s[2],
        s[4],
        g[5],
        g[6],
        c[1],
        c[0x12],
        c[9],
        c[0x13],
        c[0x14],
        c[0x17],
        a[0x10],
    ])
}

/// Non-zero bytes in each VGA plane, and in the DISPI mode's visible
/// framebuffer when DISPI is enabled: whether the guest drew anything at
/// all, without keeping a byte of it.
fn memory_fill(assembled: &mut assembly::AssembledMachine) -> ([usize; 4], Option<usize>) {
    let index = assembled.device_index[&DeviceId::Vga];
    let planes = assembled
        .machine
        .bus_mut()
        .device_mut(index)
        .and_then(|device| device.as_any_mut())
        .and_then(|device| device.downcast_mut::<devices::Vga>())
        .map(|vga| std::array::from_fn(|p| vga.planes()[p].iter().filter(|b| **b != 0).count()))
        .unwrap_or_default();
    let linear = dispi(assembled)
        .filter(|regs| regs.enable & devices::bochs_vbe::ENABLED != 0)
        .map(|regs| {
            let bytes =
                usize::from(regs.xres) * usize::from(regs.yres) * usize::from(regs.bpp).div_ceil(8);
            let mut buffer = vec![0u8; bytes];
            assembled
                .machine
                .cpu()
                .read_mem(devices::bochs_vbe::LFB_BASE, &mut buffer)
                .map_or(0, |()| buffer.iter().filter(|b| **b != 0).count())
        });
    (planes, linear)
}

/// A text frame's shape: its cells, the distinct glyph and attribute pairs
/// in them, and the dots the font sets in the glyph most cells show. A blank
/// screen of spaces sets none; a damaged font shows dots on a blank screen.
fn text_shape(frame: &video::Frame) -> Option<(usize, usize, u32)> {
    let video::Frame::Text(grid) = frame else {
        return None;
    };
    let mut pairs: BTreeMap<(u8, u8), usize> = BTreeMap::new();
    for row in 0..grid.rows() {
        for col in 0..grid.cols() {
            let cell = grid.cell(col, row)?;
            *pairs.entry((cell.glyph, cell.attr)).or_default() += 1;
        }
    }
    let (common, _) = pairs.iter().max_by_key(|(_, count)| **count)?;
    let cell = (0..grid.rows())
        .flat_map(|row| (0..grid.cols()).map(move |col| (col, row)))
        .filter_map(|(col, row)| grid.cell(col, row))
        .find(|cell| (cell.glyph, cell.attr) == *common)?;
    let height = grid
        .appearance()
        .map_or(0, |appearance| appearance.cell_height);
    let dots = (0..height)
        .filter_map(|row| grid.glyph_row(cell, row))
        .map(u16::count_ones)
        .sum();
    Some((
        usize::from(grid.cols()) * usize::from(grid.rows()),
        pairs.len(),
        dots,
    ))
}

/// The firmware's mode-set log lines on COM1 (SeaVGABIOS writes
/// `VBE mode set: <mode>` and `set VGA mode <mode>`): the mode of each, in
/// order. Text that ends without a line end stays in `pending` for the next
/// call. Nothing else of the serial stream is kept.
fn firmware_mode_sets(pending: &mut String, bytes: &[u8]) -> Vec<String> {
    pending.push_str(&String::from_utf8_lossy(bytes));
    let Some(end) = pending.rfind('\n') else {
        return Vec::new();
    };
    let complete: String = pending.drain(..=end).collect();
    complete
        .lines()
        .filter_map(|line| {
            ["VBE mode set: ", "set VGA mode "]
                .iter()
                .find_map(|prefix| {
                    let at = line.find(prefix)?;
                    let mode: String = line[at + prefix.len()..]
                        .chars()
                        .take_while(char::is_ascii_hexdigit)
                        .collect();
                    (!mode.is_empty()).then(|| format!("{prefix}{mode}"))
                })
        })
        .collect()
}

/// What a step waits for after its keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// The frame holds, apart from a caret, with the disk idle for
    /// [`INPUT_SETTLE`].
    Settled,
    /// The same for [`PROGRAM_HOLD`]: a program has loaded and waits.
    Loaded,
    /// A game runs: measured for the given virtual time.
    Measured(u64),
}

/// One step on the desktop: what it does, its keys and its wait.
struct Step {
    what: &'static str,
    keys: Vec<u8>,
    wait: Wait,
}

/// ENTER, Alt+F4 and the keys that open the Run dialog.
const ENTER: [u8; 2] = [0x1c, 0x9c];
const ALT_F4: [u8; 4] = [0x38, 0x3e, 0xbe, 0xb8];
const RUN_KEYS: [u8; 2] = [0x13, 0x93];

/// The steps on the desktop, in order: Earthworm Jim (a message box at its
/// start, its title screen, then the game measured and closed), the DirectX
/// runtime's setup (ENTER takes its first button, which installs the
/// runtime again, ENTER closes the result box, Alt+F4 the setup window),
/// then Doom95 (its launcher, then the launcher's default button measured).
/// Each program starts from the Run dialog.
fn desktop_script() -> Vec<Step> {
    let step = |what, keys: &[u8], wait| Step {
        what,
        keys: keys.to_vec(),
        wait,
    };
    let run = |what, command: &str, wait| Step {
        what,
        keys: command_keys(command),
        wait,
    };
    vec![
        step(WELCOME_KEYS.0, WELCOME_KEYS.1, Wait::Settled),
        step(START_MENU_KEYS.0, START_MENU_KEYS.1, Wait::Settled),
        step("Run: R", &RUN_KEYS, Wait::Settled),
        run("Earthworm Jim", "d:\\umewj\n", Wait::Loaded),
        // Its title screen animates until a key starts the game.
        step(
            "Earthworm Jim: message box: ENTER",
            &ENTER,
            Wait::Measured(TITLE_BUDGET),
        ),
        step(
            "Earthworm Jim: start: ENTER",
            &ENTER,
            Wait::Measured(GAME_BUDGET),
        ),
        step("Earthworm Jim: close: Alt+F4", &ALT_F4, Wait::Loaded),
        step(START_MENU_KEYS.0, START_MENU_KEYS.1, Wait::Settled),
        step("Run: R", &RUN_KEYS, Wait::Settled),
        run(
            "DirectX setup",
            "d:\\demos\\doom95\\directx\\dxsetup\n",
            Wait::Loaded,
        ),
        step("DirectX setup: first button: ENTER", &ENTER, Wait::Loaded),
        step("DirectX setup: result: ENTER", &ENTER, Wait::Settled),
        step("DirectX setup: close: Alt+F4", &ALT_F4, Wait::Settled),
        step(START_MENU_KEYS.0, START_MENU_KEYS.1, Wait::Settled),
        step("Run: R", &RUN_KEYS, Wait::Settled),
        run("Doom95", "d:\\umdoom\n", Wait::Loaded),
        step(
            "Doom95: launcher's default button: ENTER",
            &ENTER,
            Wait::Measured(GAME_BUDGET),
        ),
    ]
}

/// The CPU's regime for the split of a measurement window.
fn regime(system: &cpu::diagnostic::SystemRegisters) -> &'static str {
    if system.virtual_8086 {
        "V86"
    } else if !system.protected() {
        "real"
    } else if system.cpl == 0 {
        "ring 0"
    } else if system.cpl == 3 {
        "ring 3"
    } else {
        "ring 1-2"
    }
}

/// Interrupts and exceptions the CPU has delivered since the log began.
fn delivered(assembled: &assembly::AssembledMachine) -> u64 {
    assembled
        .machine
        .recent_deliveries()
        .map_or(0, |log| log.total)
}

/// Measurements over part of a run: retired instructions, virtual time,
/// deliveries and host time from its start, retired instructions by CPU
/// regime (sampled per run slice: each slice's instructions count for the
/// regime the CPU is in when the slice ends), the screen polls and those
/// whose graphics frame changed, the device accesses and primary-channel ATA
/// commands at its start and, for a measured step, the run slices that
/// ended at each code address. A measured step's later half (from
/// `late_from` in virtual time) also counts its changed polls and where it
/// began, so a game is judged on how it runs after its start key has had its
/// effect.
struct Window {
    retired: u64,
    virtual_time: u64,
    deliveries: u64,
    wall: Instant,
    regimes: BTreeMap<&'static str, u64>,
    polls: u64,
    changed: u64,
    accesses: BTreeMap<&'static str, u64>,
    ata: BTreeMap<(u8, u32), u64>,
    places: BTreeMap<(u16, u32), u64>,
    late_from: u64,
    late_start: Option<(u64, u64)>,
    late_changed: u64,
}

impl Window {
    fn new(retired: u64, virtual_time: u64, ports: &Ports, deliveries: u64) -> Self {
        Self {
            retired,
            virtual_time,
            deliveries,
            wall: Instant::now(),
            regimes: BTreeMap::new(),
            polls: 0,
            changed: 0,
            accesses: ports.accesses.clone(),
            ata: ports.ata_drive_commands.clone(),
            places: BTreeMap::new(),
            late_from: u64::MAX,
            late_start: None,
            late_changed: 0,
        }
    }

    /// One line: retired instructions and virtual time, host time, the
    /// retired rate, the guest's speed against its own clock (virtual time
    /// over host time, as a share of `per_second` units a second), the
    /// halted share of virtual time, the regime split, the polls with a
    /// changed frame, the device accesses and the deliveries since the start.
    fn summary(
        &self,
        retired: u64,
        virtual_time: u64,
        ports: &Ports,
        deliveries: u64,
        per_second: f64,
    ) -> String {
        let ran = retired.saturating_sub(self.retired);
        let elapsed = virtual_time.saturating_sub(self.virtual_time).max(1);
        let wall = self.wall.elapsed().as_secs_f64().max(1e-9);
        let split: BTreeMap<&str, u64> = self
            .regimes
            .iter()
            .map(|(regime, count)| (*regime, count * 100 / ran.max(1)))
            .collect();
        let accesses: BTreeMap<&str, u64> = ports
            .accesses
            .iter()
            .map(|(device, count)| {
                (
                    *device,
                    count.saturating_sub(self.accesses.get(device).copied().unwrap_or(0)),
                )
            })
            .filter(|(_, count)| *count != 0)
            .collect();
        format!(
            "retired={ran}; virtual={elapsed} ({:.1} guest s); wall={wall:.1}s; host rate={:.2} M instr/s; guest speed={:.0}% of real time; halted={}%; regimes (%)={split:?}; polls={}; frames changed={} ({:.1} per guest s); device accesses={accesses:?}; deliveries={}",
            elapsed as f64 / per_second,
            ran as f64 / wall / 1e6,
            elapsed as f64 / per_second / wall * 100.0,
            elapsed.saturating_sub(ran) * 100 / elapsed,
            self.polls,
            self.changed,
            self.changed as f64 / (elapsed as f64 / per_second),
            deliveries.saturating_sub(self.deliveries)
        )
    }

    /// The code addresses the most run slices ended at, as (selector,
    /// linear address, slices).
    fn hot_places(&self) -> Vec<(u16, u32, u64)> {
        let mut places: Vec<(u16, u32, u64)> = self
            .places
            .iter()
            .map(|((selector, linear), count)| (*selector, *linear, *count))
            .collect();
        places.sort_by_key(|(.., count)| std::cmp::Reverse(*count));
        places.truncate(8);
        places
    }
}

/// ATA-2 read commands (READ SECTORS, READ VERIFY SECTORS, READ MULTIPLE,
/// READ DMA, with and without retries) and write commands (WRITE SECTORS,
/// WRITE MULTIPLE, WRITE DMA, WRITE VERIFY), by command byte.
const ATA_READS: [u32; 6] = [0x20, 0x21, 0x40, 0x41, 0xc4, 0xc8];
const ATA_WRITES: [u32; 5] = [0x30, 0x31, 0xc5, 0xca, 0x3c];

/// Commands of `kinds` to `drive` since `start` (the counts at a window's
/// start).
fn drive_commands(
    start: &BTreeMap<(u8, u32), u64>,
    now: &BTreeMap<(u8, u32), u64>,
    drive: u8,
    kinds: &[u32],
) -> u64 {
    kinds
        .iter()
        .map(|kind| {
            let key = (drive, *kind);
            now.get(&key)
                .copied()
                .unwrap_or(0)
                .saturating_sub(start.get(&key).copied().unwrap_or(0))
        })
        .sum()
}

/// What the runner waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The boot message, to press F8.
    Starting,
    /// The startup menu, to choose its command-prompt item.
    Menu,
    /// The C: prompt, to type the batch file.
    Prompt,
    /// The batch file's marker, to press Ctrl+Alt+Del.
    Batch,
    /// The firmware's restart after Ctrl+Alt+Del.
    Reboot,
    /// The settled desktop in [`DESKTOP_MODE`].
    Desktop,
    /// The steps of [`desktop_script`].
    Script,
}

/// What one desktop step measured when it ended: the pixels changed since
/// it began and since the desktop before the last Start menu, whether the
/// frame was graphics and the desktop's DISPI mode was still set, the screen
/// polls whose frame changed, the halted share of its virtual time, the
/// demos disk's reads and C:'s writes, and for a measured step its later
/// half: the changed polls, the guest seconds and the halted share.
#[derive(Clone, Debug, Default)]
struct StepEnd {
    what: &'static str,
    changed: usize,
    from_desktop: usize,
    graphics: bool,
    in_mode: bool,
    frames_changed: u64,
    halted_percent: u64,
    slave_reads: u64,
    master_writes: u64,
    late_changed: u64,
    late_seconds: f64,
    late_halted_percent: u64,
}

/// The pixels a dialog or window must change to count as shown.
const DIALOG_PIXELS: usize = 10_000;

/// The share of a measured step's later half, in percent, the CPU may spend
/// halted and still count as stalled when the game is not drawing: a game
/// that waits for input with nothing to draw idles through the APM CPU Idle
/// call instead.
const STALL_HALTED_PERCENT: u64 = 1;

/// Changed graphics polls per guest second a game must show over the later
/// half of its measured step to count as running. A start key's own
/// transition and a mode switch change a few polls at the step's start; a
/// drawing game changes most polls (one per million units, 16.5 a second).
const RUNNING_RATE: f64 = 1.0;

impl StepEnd {
    /// A game's state after its start key, judged on the later half of the
    /// measured step: running when its graphics frames keep changing at
    /// [`RUNNING_RATE`], stalled when they do not while the CPU never
    /// halted, idle otherwise. A text frame never counts as a change.
    fn outcome(&self) -> &'static str {
        let rate = if self.late_seconds > 0.0 {
            self.late_changed as f64 / self.late_seconds
        } else {
            0.0
        };
        if rate >= RUNNING_RATE {
            "running"
        } else if self.late_halted_percent < STALL_HALTED_PERCENT {
            "stalled: no drawing in the later half and the CPU never halted"
        } else {
            "idle"
        }
    }
}

/// Whether DirectX setup ran: starting it read the demos disk and left a
/// window that the desktop before the Start menu did not have, and its first
/// button read the demos disk and changed the frame by a dialog, with writes
/// to C: from that step to the setup window's closing (`writes`; Windows
/// may write its cache back after the dialog has settled).
fn setup_ran(launch: &StepEnd, install: &StepEnd, writes: u64) -> bool {
    launch.slave_reads > 0
        && launch.from_desktop >= DIALOG_PIXELS
        && install.slave_reads > 0
        && install.changed >= DIALOG_PIXELS
        && writes > 0
}

/// Run the demos stage on a copy of the VBE stage's system: the demos disk
/// as D:, the desktop mode set back to 640x480 in 16-bit colour and the
/// Earthworm Jim archive unpacked at the command prompt, then on the desktop
/// the DirectX runtime's setup and the two games (see [`desktop_script`]),
/// each step measured: frame changes, DISPI and VGA mode changes, the
/// firmware's mode sets, the halted share, the regime split and the host
/// rate. The stage passes when every step has ended without a CPU stop,
/// DirectX setup ran (see [`setup_ran`]), the desktop was still in its DISPI
/// mode when the setup window had closed, and the registry still names the
/// VESA driver afterwards. Whether each game runs, idles or stalls after its
/// start key is recorded, not required: a step's wait ends at its hold or
/// its budget either way. The demos disk is deleted when the stage ends,
/// passed or failed. Returns `None` when UNEMUPC_USER_WIN95_DEMOS_DIR is
/// unset.
pub fn run_demos(previous: Staged) -> Option<Staged> {
    let stop_value = match std::env::var("UNEMUPC_BENCH_STOP_AFTER_STEP") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => panic!("invalid benchmark step encoding"),
    };
    let stop_after = bench_stop_after_step(stop_value.as_deref(), desktop_script().len())
        .expect("invalid benchmark step");
    let Some(source) = std::env::var_os(DEMOS_DIR) else {
        say!("skipping: set {DEMOS_DIR}");
        return None;
    };
    let stage = Stage::Win95Demos;
    let image = previous.image;
    let directory = image.parent().unwrap().to_path_buf();
    let demos = demo_disk(Path::new(&source), &directory);
    let _demos_removal = Removal(demos.clone());
    let mut assembled = assemble_stage(stage, &image, "".as_ref(), &directory, Some(&demos));
    // Virtual time runs one unit per retired step, at the board's nominal
    // rate of steps per PIT clock.
    let clock = machine_file::load_for_assembly(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../machines/generic-486-seabios-vbe.toml"),
        Default::default(),
    )
    .unwrap()
    .config
    .clock;
    let pit = device::clock::PIT_HZ;
    let per_second = pit.numerator() as f64 / pit.denominator() as f64
        * clock.retired_per_pit_clock as f64
        / clock.retired_per_pit_clock_denominator as f64;
    // Windows idles through the APM CPU Idle call; see boot_win95.
    assembled.machine.set_idle_limit(Some(u64::MAX));
    let keyboard = assembled.device_index[&DeviceId::Keyboard];
    let mut ports = Ports::default();
    let mut frames = FrameDump::new(&directory);
    let started = Instant::now();
    let mut milestones: Vec<(String, u64, u64)> = Vec::new();
    let mut milestone = |what: String, retired: u64, at: u64| {
        say!(
            "{stage:?} {what}: retired={retired}; virtual={at}; wall={:?}",
            started.elapsed()
        );
        milestones.push((what, retired, at));
    };
    let script = desktop_script();
    let mut step = 0usize;
    let mut ends: Vec<StepEnd> = Vec::new();
    let mut phase = Phase::Starting;
    let mut phase_began = 0u64;
    let mut held: Option<(u64, Vec<u32>)> = None;
    let mut previous_frame: Vec<u32> = Vec::new();
    let mut step_start: Vec<u32> = Vec::new();
    let mut desktop_before: Vec<u32> = Vec::new();
    let mut last_disk_command = 0;
    let mut disk_commands = 0;
    let mut last_mode: Option<(bool, u16, u16, u16)> = None;
    let mut last_layout: Option<[u8; 13]> = None;
    let mut serial = String::new();
    let mut reset_signals_seen: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut window = Window::new(0, 0, &ports, 0);
    let mut next_report = REPORT_EVERY;
    let mut execution_error = false;
    let mut slice = 0u64;
    let mut before = 0u64;
    let reason: String;
    loop {
        slice += 1;
        let result = run_slice(&mut assembled, &mut ports);
        let retired = assembled.machine.cpu().retired();
        let now = assembled.machine.virtual_time();
        let state = assembled.machine.cpu().diagnostic_state();
        let system = state.system.unwrap();
        *window.regimes.entry(regime(&system)).or_default() += retired - before;
        before = retired;
        let measured = phase == Phase::Script && matches!(script[step].wait, Wait::Measured(_));
        if measured {
            let eip = assembled.machine.cpu().reg(cpu::CpuReg::Rip);
            let linear = state.cs().base.wrapping_add(eip as u32);
            *window
                .places
                .entry((state.cs().selector, linear))
                .or_default() += 1;
        }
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
                break;
            }
            Ok(machine::RunOutcome::ResetRequested) => {
                // Only the restart after the batch file's Ctrl+Alt+Del is
                // followed, and the firmware's own one early in a boot.
                let signal = ports
                    .reset_signals
                    .iter()
                    .find(|(kind, count)| reset_signals_seen.get(*kind) < Some(*count))
                    .map(|(kind, _)| *kind);
                reset_signals_seen = ports.reset_signals.clone();
                if !matches!(phase, Phase::Reboot | Phase::Starting) || signal.is_none() {
                    reason = format!(
                        "guest reset requested (board reset signal={}; phase={phase:?}; step={})",
                        signal.is_some(),
                        step + 1
                    );
                    break;
                }
                milestone(format!("board-signalled restart ({phase:?})"), retired, now);
                if phase == Phase::Reboot {
                    phase = Phase::Desktop;
                }
                phase_began = now;
                assembled
                    .before_cpu_reset()
                    .expect("private journal output failed");
                assembled.machine.reset_cpu().unwrap();
                held = None;
                continue;
            }
            _ => {}
        }
        if !slice.is_multiple_of(SCREEN_POLL_SLICES) {
            continue;
        }
        let bytes = assembled
            .observation
            .drain_bytes(DeviceId::Uart, device::ByteStreamKind::SerialTx)
            .expect("private serial capture failed");
        for mode_set in firmware_mode_sets(&mut serial, &bytes) {
            milestone(format!("firmware: {mode_set}"), retired, now);
        }
        let registers = dispi(&mut assembled);
        if let Some(regs) = registers {
            let mode = (
                regs.enable & devices::bochs_vbe::ENABLED != 0,
                regs.xres,
                regs.yres,
                regs.bpp,
            );
            if last_mode != Some(mode) {
                // The power-on state is not a guest mode set.
                if last_mode.is_some() || mode.0 {
                    milestone(
                        format!(
                            "DISPI enabled={} {}x{}x{} (virtual width {}, offsets {},{})",
                            mode.0,
                            mode.1,
                            mode.2,
                            mode.3,
                            regs.virt_width,
                            regs.x_offset,
                            regs.y_offset
                        ),
                        retired,
                        now,
                    );
                }
                last_mode = Some(mode);
            }
        }
        let layout = vga_layout(&mut assembled);
        if phase == Phase::Script && layout != last_layout {
            milestone(
                format!(
                    "VGA layout (misc, SR1, SR2, SR4, GR5, GR6, CR1, CR12, CR9, CR13, CR14, CR17, AR10)={layout:02x?}"
                ),
                retired,
                now,
            );
        }
        last_layout = layout;
        let accesses = ata_commands(&ports);
        if accesses != disk_commands {
            disk_commands = accesses;
            last_disk_command = now;
        }
        let frame = assembled.capture_text(DeviceId::Vga).unwrap().frame;
        frames.write(&frame, retired, false);
        let text = decoded_text(&frame);
        let rgb = frame_rgb(&frame);
        window.polls += 1;
        if now >= window.late_from && window.late_start.is_none() {
            window.late_start = Some((retired, now));
        }
        match &rgb {
            Some((_, _, pixels)) => {
                if changed_pixels(&previous_frame, pixels) > WIN95_CARET_PIXELS {
                    window.changed += 1;
                    if window.late_start.is_some() {
                        window.late_changed += 1;
                    }
                }
                previous_frame = pixels.clone();
            }
            // A text frame is no drawing; the next graphics frame counts as
            // a change.
            None => previous_frame.clear(),
        }
        held = match (held, &rgb) {
            (Some((since, start)), Some((_, _, pixels)))
                if start.len() == pixels.len()
                    && start.iter().zip(pixels).filter(|(a, b)| a != b).count()
                        <= WIN95_CARET_PIXELS =>
            {
                Some((since, start))
            }
            (_, Some((_, _, pixels))) => Some((now, pixels.clone())),
            (_, None) => None,
        };
        let held_for = held
            .as_ref()
            .map_or(0, |(since, _)| now.saturating_sub(*since));
        let idle_for = held.as_ref().map_or(0, |(since, _)| {
            now.saturating_sub((*since).max(last_disk_command))
        });
        let desktop_shape = rgb
            .as_ref()
            .is_some_and(|(width, height, pixels)| desktop_layout_rgb(*width, *height, pixels));
        let in_mode = registers.is_some_and(|regs| {
            regs.enable & devices::bochs_vbe::ENABLED != 0
                && (regs.xres, regs.yres, regs.bpp) == DESKTOP_MODE
        });
        let mut next = None;
        match phase {
            Phase::Starting if text.contains("Starting Windows 95") => {
                assembly::inject_scancodes(&mut assembled.machine, keyboard, &F8);
                milestone("boot message: F8".into(), retired, now);
                next = Some(Phase::Menu);
            }
            Phase::Menu if text.contains("Startup Menu") => {
                let Some(choice) = menu_choice(&text, "command prompt only", "safe mode") else {
                    reason = "the startup menu has no command-prompt item".into();
                    break;
                };
                let mut keys = command_keys(&choice.to_string());
                keys.extend(ENTER);
                assembly::inject_scancodes(&mut assembled.machine, keyboard, &keys);
                milestone(format!("startup menu: item {choice}"), retired, now);
                next = Some(Phase::Prompt);
            }
            Phase::Prompt if text.lines().any(|line| line.trim_end().ends_with("C:\\>")) => {
                assembly::inject_scancodes(
                    &mut assembled.machine,
                    keyboard,
                    &command_keys(DOS_BATCH),
                );
                milestone("command prompt: batch file".into(), retired, now);
                window = Window::new(retired, now, &ports, delivered(&assembled));
                next = Some(Phase::Batch);
            }
            Phase::Batch if text.lines().any(|line| line.trim().starts_with(DOS_FAIL)) => {
                reason = "the batch file found the unpacked game missing".into();
                break;
            }
            Phase::Batch
                if text.lines().any(|line| line.trim().starts_with(DOS_MARKER))
                    && text.lines().any(|line| line.trim_end().ends_with("C:\\>")) =>
            {
                say!(
                    "FINDINGS batch file: {}",
                    window.summary(retired, now, &ports, delivered(&assembled), per_second)
                );
                assembly::inject_scancodes(&mut assembled.machine, keyboard, &CTRL_ALT_DEL);
                milestone("batch done: Ctrl+Alt+Del".into(), retired, now);
                next = Some(Phase::Reboot);
            }
            Phase::Desktop => {
                if idle_for >= DESKTOP_HOLD && desktop_shape && system.paging() {
                    milestone("desktop settled".into(), retired, now);
                    frames.write(&frame, retired, true);
                    say!("FINDINGS desktop: DISPI={registers:?}");
                    if !in_mode {
                        reason = format!("the desktop settled outside {DESKTOP_MODE:?}");
                        break;
                    }
                    step_start = rgb.as_ref().unwrap().2.clone();
                    desktop_before = step_start.clone();
                    assembly::inject_scancodes(&mut assembled.machine, keyboard, &script[0].keys);
                    milestone(format!("step 1: {}", script[0].what), retired, now);
                    window = Window::new(retired, now, &ports, delivered(&assembled));
                    window.late_from = late_from(script[0].wait, now);
                    held = None;
                    next = Some(Phase::Script);
                } else if idle_for >= UNANSWERED_HOLD {
                    frames.write(&frame, retired, true);
                    reason = format!(
                        "a frame held with the disk idle without the desktop's shape (layout={desktop_shape}; paging={})",
                        system.paging()
                    );
                    break;
                }
            }
            Phase::Script => {
                let current = &script[step];
                let done = match current.wait {
                    Wait::Settled => held_for >= INPUT_SETTLE && idle_for >= INPUT_SETTLE,
                    Wait::Loaded => held_for >= PROGRAM_HOLD && idle_for >= PROGRAM_HOLD,
                    Wait::Measured(budget) => now.saturating_sub(phase_began) >= budget,
                };
                if measured && retired >= next_report {
                    let (planes, linear) = memory_fill(&mut assembled);
                    say!(
                        "{stage:?} step {} ({}) progress: {}; frame={:?}; VGA plane bytes set={planes:?}; DISPI framebuffer bytes set={linear:?}",
                        step + 1,
                        current.what,
                        window.summary(retired, now, &ports, delivered(&assembled), per_second),
                        rgb.as_ref().map(|(w, h, _)| (*w, *h)),
                    );
                    frames.write(&frame, retired, true);
                    next_report = retired + REPORT_EVERY;
                }
                if done {
                    let changed = rgb
                        .as_ref()
                        .map_or(0, |(_, _, pixels)| changed_pixels(&step_start, pixels));
                    let elapsed = now.saturating_sub(window.virtual_time).max(1);
                    let ran = retired.saturating_sub(window.retired);
                    say!(
                        "FINDINGS step {} ({}): changed pixels={changed}; demos-disk reads={}; C: writes={}; frame={:?}; text frame (cells, distinct cells, dots of the commonest glyph)={:?}; desktop shape={desktop_shape}; desktop mode={in_mode}; {}",
                        step + 1,
                        current.what,
                        drive_commands(&window.ata, &ports.ata_drive_commands, 1, &ATA_READS),
                        drive_commands(&window.ata, &ports.ata_drive_commands, 0, &ATA_WRITES),
                        rgb.as_ref().map(|(w, h, _)| (*w, *h)),
                        text_shape(&frame),
                        window.summary(retired, now, &ports, delivered(&assembled), per_second)
                    );
                    if measured {
                        say!(
                            "FINDINGS step {} hot code addresses (selector, linear, run slices)={:x?}",
                            step + 1,
                            window.hot_places()
                        );
                    }
                    // Finish the journal before returning so an opt-in benchmark
                    // has the same clean disk boundary as a complete script.
                    if stop_after == Some(step + 1) {
                        close_stage(&mut assembled, execution_error);
                        return Some(Staged { image, dos7: true });
                    }
                    frames.write(&frame, retired, true);
                    let (late_seconds, late_halted_percent) =
                        window
                            .late_start
                            .map_or((0.0, 100), |(late_retired, late_at)| {
                                let late = now.saturating_sub(late_at).max(1);
                                let ran = retired.saturating_sub(late_retired);
                                (
                                    late as f64 / per_second,
                                    late.saturating_sub(ran) * 100 / late,
                                )
                            });
                    ends.push(StepEnd {
                        what: current.what,
                        changed,
                        from_desktop: rgb
                            .as_ref()
                            .map_or(0, |(_, _, pixels)| changed_pixels(&desktop_before, pixels)),
                        graphics: rgb.is_some(),
                        in_mode,
                        frames_changed: window.changed,
                        halted_percent: elapsed.saturating_sub(ran) * 100 / elapsed,
                        slave_reads: drive_commands(
                            &window.ata,
                            &ports.ata_drive_commands,
                            1,
                            &ATA_READS,
                        ),
                        master_writes: drive_commands(
                            &window.ata,
                            &ports.ata_drive_commands,
                            0,
                            &ATA_WRITES,
                        ),
                        late_changed: window.late_changed,
                        late_seconds,
                        late_halted_percent,
                    });
                    step += 1;
                    if step >= script.len() {
                        reason = "script done".into();
                        break;
                    }
                    step_start = rgb.as_ref().map(|(_, _, p)| p.clone()).unwrap_or_default();
                    if script[step].what == START_MENU_KEYS.0 {
                        desktop_before = step_start.clone();
                    }
                    assembly::inject_scancodes(
                        &mut assembled.machine,
                        keyboard,
                        &script[step].keys,
                    );
                    milestone(
                        format!("step {}: {}", step + 1, script[step].what),
                        retired,
                        now,
                    );
                    window = Window::new(retired, now, &ports, delivered(&assembled));
                    window.late_from = late_from(script[step].wait, now);
                    next_report = retired + REPORT_EVERY;
                    held = None;
                    phase_began = now;
                }
            }
            _ => {}
        }
        if let Some(next) = next {
            phase = next;
            phase_began = now;
        }
        let deadline = match phase {
            Phase::Desktop => u64::MAX,
            Phase::Batch => BATCH_DEADLINE,
            Phase::Script if matches!(script[step].wait, Wait::Measured(_)) => u64::MAX,
            _ => STEP_DEADLINE,
        };
        if now.saturating_sub(phase_began) >= deadline {
            frames.write(&frame, retired, true);
            reason = format!(
                "{phase:?} (step {}) did not finish within {deadline} virtual-time units",
                step + 1
            );
            break;
        }
        if retired >= 40_000_000_000 || now >= 80_000_000_000 {
            reason = "instruction/virtual-time budget exhausted".into();
            break;
        }
    }
    say!("FINDINGS milestones (what, retired, virtual): {milestones:?}");
    say!(
        "FINDINGS DISPI data writes (index, port, size, value) (hex)={:x?}",
        ports.dispi_writes
    );
    say!(
        "FINDINGS ports outside the named devices (port, accesses) (hex)={:x?}",
        ports.other_ports
    );
    report_stage_end(&mut assembled, &ports, &reason, started);
    // DirectX setup leaves the VESA driver installed when the registry still
    // names it.
    let (_inspection, snapshot) = disk_snapshot(&mut assembled);
    let registry = snapshot_file(&snapshot, "WINDOWS/SYSTEM.DAT").unwrap_or_default();
    let driver_kept = registry
        .windows(b"vesamini.drv".len())
        .any(|window| window.eq_ignore_ascii_case(b"vesamini.drv"));
    say!("FINDINGS the registry still names the VESA driver: {driver_kept}");
    close_stage(&mut assembled, execution_error);
    say!("{stage:?} private stage directory: {}", directory.display());
    for (name, what) in [
        ("Earthworm Jim", "Earthworm Jim: start: ENTER"),
        ("Doom95", "Doom95: launcher's default button: ENTER"),
    ] {
        let end = ends.iter().find(|end| end.what == what);
        say!(
            "FINDINGS {name} after its start key: {:?}; graphics frame={:?}; pixels changed={:?}; polls with a changed frame={:?}, in the later half={:?} over {:?} guest s; halted={:?}%, in the later half={:?}%",
            end.map(StepEnd::outcome),
            end.map(|end| end.graphics),
            end.map(|end| end.changed),
            end.map(|end| end.frames_changed),
            end.map(|end| end.late_changed),
            end.map(|end| end.late_seconds),
            end.map(|end| end.halted_percent),
            end.map(|end| end.late_halted_percent)
        );
    }
    let find = |what: &str| ends.iter().find(|end| end.what == what);
    let setup_steps = [
        "DirectX setup: first button: ENTER",
        "DirectX setup: result: ENTER",
        "DirectX setup: close: Alt+F4",
    ];
    let writes: u64 = setup_steps
        .iter()
        .filter_map(|what| find(what))
        .map(|end| end.master_writes)
        .sum();
    let setup = match (find("DirectX setup"), find(setup_steps[0])) {
        (Some(launch), Some(install)) => setup_ran(launch, install, writes),
        _ => false,
    };
    let mode_kept = find(setup_steps[2]).is_some_and(|end| end.in_mode);
    say!(
        "FINDINGS DirectX setup ran={setup} (C: writes from its first button to its closing={writes}); desktop DISPI mode after it={mode_kept}"
    );
    let failed: Vec<&str> = [
        ("no CPU stop", !execution_error),
        ("every step ended", reason == "script done"),
        ("DirectX setup ran", setup),
        ("desktop mode kept after DirectX setup", mode_kept),
        ("the registry names the VESA driver", driver_kept),
    ]
    .iter()
    .filter(|(_, met)| !met)
    .map(|(what, _)| *what)
    .collect();
    assert!(
        failed.is_empty(),
        "{stage:?} recorded its first stop before the required boundary; failed: {failed:?}"
    );
    Some(Staged { image, dos7: true })
}

#[test]
fn benchmark_step_is_optional_and_must_exist() {
    let steps = desktop_script().len();
    assert_eq!(bench_stop_after_step(None, steps), Ok(None));
    assert_eq!(bench_stop_after_step(Some("6"), steps), Ok(Some(6)));
    assert_eq!(bench_stop_after_step(Some("1"), steps), Ok(Some(1)));
    assert_eq!(
        bench_stop_after_step(Some(&steps.to_string()), steps),
        Ok(Some(steps))
    );
    for invalid in [
        "",
        "0",
        "-1",
        "1.5",
        "six",
        " 6",
        "999999999999999999999999",
    ] {
        assert!(bench_stop_after_step(Some(invalid), steps).is_err());
    }
    assert!(bench_stop_after_step(Some(&(steps + 1).to_string()), steps).is_err());
}

#[test]
fn demo_files_use_dos_line_ends_and_type_only_known_keys() {
    for (name, text) in generated_files() {
        assert!(text.ends_with("\r\n"), "{name}");
        assert_eq!(
            text.matches('\n').count(),
            text.matches("\r\n").count(),
            "{name}"
        );
    }
    // The marker comes only on the success path.
    let (_, batch) = &generated_files()[0];
    let marker = batch.find(&format!("echo {DOS_MARKER}")).unwrap();
    assert!(batch.find("goto fail").unwrap() < marker);
    assert!(marker < batch.find(":fail").unwrap());
    command_keys(DOS_BATCH);
    // Every step's keys are balanced: each key pressed is released.
    for step in desktop_script() {
        let mut down = [false; 128];
        for key in &step.keys {
            let pressed = &mut down[usize::from(key & 0x7f)];
            assert_eq!(*pressed, key & 0x80 != 0, "{}", step.what);
            *pressed = key & 0x80 == 0;
        }
        assert!(down.iter().all(|pressed| !pressed), "{}", step.what);
    }
}

#[test]
fn firmware_mode_sets_keep_only_the_mode_of_each_log_line() {
    let mut pending = String::new();
    // A line split across two reads, escape sequences before a message, and
    // text that is no mode set.
    assert!(firmware_mode_sets(&mut pending, b"VBE mode se").is_empty());
    assert_eq!(
        firmware_mode_sets(
            &mut pending,
            b"t: c101\r\n\x1bc\x1b[?7l\x1b[2Jset VGA mode 3\r\nC:\\>dir\r\nset VGA"
        ),
        ["VBE mode set: c101", "set VGA mode 3"]
    );
    assert_eq!(pending, "set VGA");
    assert_eq!(
        firmware_mode_sets(&mut pending, b" mode 111\n"),
        ["set VGA mode 111"]
    );
    assert!(pending.is_empty());
}

#[test]
fn demo_disk_is_reproducible() {
    for tool in ["mformat", "python3"] {
        match Command::new(tool).arg("--version").output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::env::var_os("UNEMUPC_REQUIRE_FIXTURES").is_none() =>
            {
                eprintln!("skipping: {tool} is missing");
                return;
            }
            other => {
                other.unwrap_or_else(|_| panic!("start {tool}"));
            }
        }
    }
    let source = machine_file::test_support::TempDir::new("demo-disk-source");
    let game = source.path().join("GAME");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("GAME.EXE"), b"synthetic").unwrap();
    std::fs::write(source.path().join("ARCHIVE.EXE"), b"synthetic").unwrap();
    let build = || {
        let directory = machine_file::test_support::TempDir::new("demo-disk");
        let image = demo_disk(source.path(), directory.path());
        let bytes = std::fs::read(&image).unwrap();
        // Only the image stays in the stage directory.
        let left: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["demos.img"]);
        bytes
    };
    let first = build();
    // The runner writes its own files anew for each build; FAT keeps times
    // in two-second steps, so a later build would show a different time if
    // the builder took the files' own.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let second = build();
    // 64 MiB rounded up to whole cylinders of 16 heads and 63 sectors.
    assert_eq!(first.len(), 131 * 16 * 63 * 512);
    assert!(first == second, "two builds of the demos disk differ");
}

#[test]
fn game_outcome_is_judged_on_the_later_half() {
    let end = |frames_changed, late_changed, late_halted_percent| StepEnd {
        frames_changed,
        late_changed,
        late_seconds: 30.0,
        late_halted_percent,
        ..StepEnd::default()
    };
    assert_eq!(end(800, 400, 0).outcome(), "running");
    assert_eq!(end(0, 0, 95).outcome(), "idle");
    assert!(end(0, 0, 0).outcome().starts_with("stalled"));
    // A start key's transition and a mode switch change a few polls before
    // the game stalls: still a stall.
    assert!(end(53, 0, 0).outcome().starts_with("stalled"));
    // A few changes in the later half are not a running game either.
    assert!(end(60, 20, 0).outcome().starts_with("stalled"));
    // A step without a later half never counts as running.
    let short = StepEnd {
        frames_changed: 10,
        late_changed: 10,
        late_halted_percent: 100,
        ..StepEnd::default()
    };
    assert_eq!(short.outcome(), "idle");
}

#[test]
fn setup_counts_as_run_only_with_its_window_and_its_disk_traffic() {
    let launch = StepEnd {
        slave_reads: 40,
        from_desktop: 150_000,
        ..StepEnd::default()
    };
    let install = StepEnd {
        slave_reads: 90,
        changed: 30_000,
        ..StepEnd::default()
    };
    assert!(setup_ran(&launch, &install, 12));
    // The Run dialog closing over an unchanged desktop: no window, no reads.
    let nothing = StepEnd {
        changed: 60_000,
        ..StepEnd::default()
    };
    assert!(!setup_ran(&nothing, &install, 12));
    // ENTER that opened something on the desktop but copied nothing.
    let no_copy = StepEnd {
        changed: 30_000,
        ..StepEnd::default()
    };
    assert!(!setup_ran(&launch, &no_copy, 0));
    // Files read but nothing written to C:.
    assert!(!setup_ran(&launch, &install, 0));
}

#[test]
fn text_shape_counts_the_dots_of_the_commonest_glyph() {
    // Two spaces in grey on black; the font's space has a dot on every other
    // of its first six rows, as a damaged font can.
    let characters = [0x20u8, 0x20];
    let attributes = [0x07u8, 0x07];
    let mut font = vec![0u8; 256 * 32];
    for row in [0, 2, 4] {
        font[0x20 * 32 + row] = 0x40;
    }
    let state = |font: &[u8]| {
        video::render_planar_text(&device::PlanarTextState {
            scroll: device::VgaScroll::default(),
            scan_lines: 16,
            planes: [&characters, &attributes, font],
            dimensions: (2, 1),
            start: 0,
            cursor: 0xffff,
            row_stride: 2,
            address_shift: 0,
            word_wrap_bit: 13,
            font_offsets: [0, 0],
            dual_font: false,
            cell_size: (9, 16),
            horizontal_repeat: 1,
            line_graphics: false,
            blink_enabled: false,
            cursor_shape: (false, 0, 0),
            underline: 31,
            palette: [[0; 3]; 16],
            enabled: true,
        })
    };
    let damaged = video::Frame::Text(state(&font));
    assert_eq!(text_shape(&damaged), Some((2, 1, 3)));
    let clean = video::Frame::Text(state(&vec![0u8; 256 * 32]));
    assert_eq!(text_shape(&clean), Some((2, 1, 0)));
}
