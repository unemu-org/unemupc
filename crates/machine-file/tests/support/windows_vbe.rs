// SPDX-License-Identifier: AGPL-3.0-or-later
//! Windows 95 on the Bochs VBE card with a VESA display driver;
//! user-media.md §Windows 95 stage 5: the VESA driver on the Bochs VBE card.
//! Bochs VBE DISPI interface (`vbe.h`), registers XRES, YRES, BPP and
//! ENABLE; VESA BIOS Extension (VBE) Core Functions Standard 3.0, function
//! 02h; Microsoft Windows bitmap file format, BITMAPINFOHEADER, 24 bits per
//! pixel.

use super::*;
use std::path::Path;

/// The driver files the package's INF copies to the system directory for its
/// VESA adapter section, by their names in the package.
const DRIVER_FILES: [&str; 5] = [
    "vesamini.drv",
    "vesamini.vxd",
    "vmhal9x.dll",
    "vmdisp9x.dll",
    "vmhal486.dll",
];

/// The package's setup information file, installed as the first OEM INF.
const DRIVER_INF: &str = "vmdisp9x.inf";

/// Size of the generated wallpaper, centred on the desktop: a gradient with
/// far more colours than a palette holds.
const WALLPAPER: (usize, usize) = (256, 192);

/// The colours a desktop must show to count as high-colour: more than any
/// 8-bit palette can hold.
const HIGH_COLOUR: usize = 256;

/// One boot of the stage: the batch file typed at the command prompt, the
/// marker it prints when it is done, the mode the desktop must come up in
/// (width, height, bits per pixel) and the keys the runner types on it. The
/// colours are counted once the first key's frame has settled.
struct Round {
    batch: &'static str,
    marker: &'static str,
    mode: (u16, u16, u16),
    script: [(&'static str, &'static [u8]); 5],
}

/// The Welcome window opens over the middle of the desktop at each start,
/// over the centred wallpaper; ESC closes it.
const WELCOME_KEYS: (&str, &[u8]) = ("close the Welcome window: ESC", &[0x01, 0x81]);
/// The keys that open the Shut Down dialog from the Start menu: Ctrl+Esc
/// opens the menu wherever the focus is, U is its Shut Down access key.
const START_MENU_KEYS: (&str, &[u8]) = ("Start menu: Ctrl+Esc", &[0x1d, 0x01, 0x81, 0x9d]);
const SHUT_DOWN_KEYS: (&str, &[u8]) = ("Shut Down: U", &[0x16, 0x96]);
/// ENTER picks the dialog's Yes button.
const YES_KEYS: (&str, &[u8]) = ("Yes: ENTER", &[0x1c, 0x9c]);

const ROUNDS: [Round; 2] = [
    // The first boot installs the driver at 640x480 in 16-bit colour, then
    // restarts: R is the dialog's "Restart the computer" access key.
    Round {
        batch: "a:\\umvbe16\n",
        marker: "UMVBE16OK",
        mode: (640, 480, 16),
        script: [
            WELCOME_KEYS,
            START_MENU_KEYS,
            SHUT_DOWN_KEYS,
            ("restart the computer: R", &[0x13, 0x93]),
            YES_KEYS,
        ],
    },
    // The second switches to 800x600 in 32-bit colour, then shuts down: S is
    // the "Shut down the computer" access key.
    Round {
        batch: "a:\\umvbe32\n",
        marker: "UMVBE32OK",
        mode: (800, 600, 32),
        script: [
            WELCOME_KEYS,
            START_MENU_KEYS,
            SHUT_DOWN_KEYS,
            ("shut down the computer: S", &[0x1f, 0x9f]),
            YES_KEYS,
        ],
    },
];

/// The keys the first round types between closing the Welcome window and
/// opening the Shut Down dialog: Ctrl+Esc opens the Start menu, R is its
/// Run access key, `command` in the Run dialog starts MS-DOS Prompt in a
/// window, `dir c:\windows` fills the window with text and scrolls it, and
/// `exit` ends that DOS session and closes the window.
fn dos_prompt_keys() -> [(&'static str, Vec<u8>); 5] {
    [
        (START_MENU_KEYS.0, START_MENU_KEYS.1.to_vec()),
        ("Run: R", vec![0x13, 0x93]),
        ("MS-DOS Prompt: command ENTER", command_keys("command\n")),
        (
            "list a directory: dir c:\\windows ENTER",
            command_keys("dir c:\\windows\n"),
        ),
        ("close MS-DOS Prompt: exit ENTER", command_keys("exit\n")),
    ]
}

/// The step of [`dos_prompt_keys`] that starts the DOS session.
const DOS_PROMPT_OPEN: usize = 2;

/// The step of [`dos_prompt_keys`] that lists a directory in the session.
const DOS_PROMPT_LIST: usize = 3;

/// The share of a settled frame's hold, in percent, the CPU must spend
/// halted once MS-DOS Prompt waits for input. Windows halts through the APM
/// CPU Idle call only when every virtual machine is idle; a DOS session
/// stuck in a loop keeps it busy throughout.
const DOS_PROMPT_IDLE_PERCENT: u64 = 50;

/// Virtual time a batch file may take. The real-mode registry editor
/// rewrites the whole registry file at each import; the first import took
/// close to a billion units.
const BATCH_DEADLINE: u64 = 5_000_000_000;

/// Virtual time Windows' exit may sit with the card back in VGA text mode
/// (DISPI disabled, a text frame at every poll) and no disk command, counted
/// from the later of the first such poll and the last disk command, before
/// the runner takes it as stalled. With the
/// VESA driver, Windows sets text mode through INT 10h at Shut Down and
/// Restart and then never leaves protected mode; with the standard VGA
/// driver on the same card and video BIOS both complete (MEASURED).
const EXIT_STALL: u64 = 300_000_000;

/// Ctrl+Alt+Del at the command prompt: the firmware's keyboard handler
/// restarts the board.
const CTRL_ALT_DEL: [u8; 6] = [0x1d, 0x38, 0x53, 0xd3, 0xb8, 0x9d];

/// F8 at "Starting Windows 95" opens the startup menu.
const F8: [u8; 2] = [0x42, 0xc2];

/// What the runner waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The boot message, to press F8.
    Starting,
    /// The startup menu, to choose its command-prompt item.
    Menu,
    /// The C: prompt, to type the round's batch file.
    Prompt,
    /// The batch file's marker, to press Ctrl+Alt+Del.
    Batch,
    /// The firmware's restart after Ctrl+Alt+Del; Windows then starts
    /// normally.
    Reboot,
    /// The settled desktop in the round's mode.
    Windows,
    /// The round's keys on the desktop.
    Script,
    /// The first round's MS-DOS Prompt check, after the Welcome window has
    /// closed; see [`dos_prompt_keys`].
    DosPrompt,
    /// The end of Windows after the last key: the board restart (first
    /// round) or the firmware's power-off (last round), or a stall.
    Exit,
}

/// Lines joined with the carriage return and line feed DOS files use.
fn dos_text(lines: &[String]) -> String {
    lines.iter().map(|line| format!("{line}\r\n")).collect()
}

/// The first round's batch file: the INF's file copies, the INF itself as
/// OEM0.INF, the wallpaper and its WIN.INI section put first, then the
/// registry entries through the real-mode registry editor. It prints its
/// marker only when every copied file is there.
fn install_batch() -> String {
    let mut lines = vec!["@echo off".to_string()];
    for file in DRIVER_FILES {
        lines.push(format!("copy a:\\{file} c:\\windows\\system"));
    }
    lines.extend([
        format!("copy a:\\{DRIVER_INF} c:\\windows\\inf\\oem0.inf"),
        "copy a:\\umgrad.bmp c:\\windows".into(),
        // The profile reader takes the first [Desktop] section it finds.
        "copy /b a:\\umdesk.ini+c:\\windows\\win.ini c:\\windows\\umwin.ini".into(),
        "copy /y c:\\windows\\umwin.ini c:\\windows\\win.ini".into(),
        "del c:\\windows\\umwin.ini".into(),
        "c:\\windows\\regedit /L:c:\\windows\\system.dat /R:c:\\windows\\user.dat a:\\vesa16.reg"
            .into(),
    ]);
    for file in DRIVER_FILES {
        lines.push(format!(
            "if not exist c:\\windows\\system\\{file} goto fail"
        ));
    }
    lines.extend([
        "if not exist c:\\windows\\inf\\oem0.inf goto fail".into(),
        "if not exist c:\\windows\\umgrad.bmp goto fail".into(),
        format!("echo {}", ROUNDS[0].marker),
        "goto end".into(),
        ":fail".into(),
        "echo UMVBEFAIL".into(),
        ":end".into(),
    ]);
    dos_text(&lines)
}

/// The second round's batch file: the new mode through the registry editor.
fn mode_batch() -> String {
    dos_text(&[
        "@echo off".into(),
        "c:\\windows\\regedit /L:c:\\windows\\system.dat /R:c:\\windows\\user.dat a:\\vesa32.reg"
            .into(),
        format!("echo {}", ROUNDS[1].marker),
    ])
}

/// The display mode the hardware profile starts Windows in.
fn display_settings(bits: u16, width: u16, height: u16) -> Vec<String> {
    vec![
        "[HKEY_LOCAL_MACHINE\\Config\\0001\\Display\\Settings]".into(),
        format!("\"BitsPerPixel\"=\"{bits}\""),
        format!("\"Resolution\"=\"{width},{height}\""),
    ]
}

/// The registry entries the driver's class installer would write for the
/// INF's VESA section on the one display adapter (driver key Display\0000):
/// the driver description and source, the DEFAULT key of its VESA and common
/// AddReg sections, the 4-bit mode kept on the standard VGA driver, and the
/// modes the runner uses. The hardware profile then starts at 640x480 in
/// 16-bit colour, and the desktop shows the wallpaper.
fn install_registry() -> String {
    let class = "HKEY_LOCAL_MACHINE\\System\\CurrentControlSet\\Services\\Class\\Display\\0000";
    let mut lines: Vec<String> = vec![
        "REGEDIT4".into(),
        String::new(),
        format!("[{class}]"),
        "\"DriverDesc\"=\"VESA ISA Adapter\"".into(),
        "\"ProviderName\"=\"JHRobotics\"".into(),
        "\"InfPath\"=\"OEM0.INF\"".into(),
        "\"InfSection\"=\"VESA\"".into(),
        "\"Ver\"=\"4.0\"".into(),
        "\"DevLoader\"=\"*vdd\"".into(),
        String::new(),
        format!("[{class}\\DEFAULT]"),
        "\"drv\"=\"vesamini.drv\"".into(),
        "\"minivdd\"=\"vesamini.vxd\"".into(),
        "\"vdd\"=\"*vdd\"".into(),
        "\"Mode\"=\"16,640,480\"".into(),
        "\"RefreshRate\"=\"-1\"".into(),
        "\"DDC\"=\"1\"".into(),
        String::new(),
        format!("[{class}\\MODES\\4\\640,480]"),
        "\"drv\"=\"vga.drv\"".into(),
        "\"vdd\"=\"*vdd\"".into(),
    ];
    for bits in [8, 16, 24, 32] {
        for (width, height) in [(640, 480), (800, 600), (1024, 768)] {
            lines.push(String::new());
            lines.push(format!("[{class}\\MODES\\{bits}\\{width},{height}]"));
        }
    }
    lines.extend([
        String::new(),
        "[HKEY_LOCAL_MACHINE\\Enum\\Root\\*PNP0900\\0000]".into(),
        "\"DeviceDesc\"=\"VESA ISA Adapter\"".into(),
        "\"Mfg\"=\"JHRobotics\"".into(),
        String::new(),
        "[HKEY_LOCAL_MACHINE\\Software\\vmdisp9x\\vesa]".into(),
        "\"VRAMLimit\"=\"128\"".into(),
        String::new(),
    ]);
    lines.extend(display_settings(16, 640, 480));
    lines.extend([
        String::new(),
        "[HKEY_USERS\\.Default\\Control Panel\\desktop]".into(),
        "\"Wallpaper\"=\"C:\\\\WINDOWS\\\\UMGRAD.BMP\"".into(),
        "\"TileWallpaper\"=\"0\"".into(),
        String::new(),
    ]);
    dos_text(&lines)
}

/// The second round's registry entries: 800x600 in 32-bit colour.
fn mode_registry() -> String {
    let mut lines = vec!["REGEDIT4".to_string(), String::new()];
    let (width, height, bits) = ROUNDS[1].mode;
    lines.extend(display_settings(bits, width, height));
    lines.push(String::new());
    dos_text(&lines)
}

/// The WIN.INI section that centres the wallpaper.
fn desktop_section() -> String {
    dos_text(&[
        "[Desktop]".into(),
        "Wallpaper=C:\\WINDOWS\\UMGRAD.BMP".into(),
        "TileWallpaper=0".into(),
        "WallpaperStyle=0".into(),
        String::new(),
    ])
}

/// The wallpaper pixel at (x, y): red across, green down, blue along the
/// diagonal.
fn gradient_pixel(x: usize, y: usize, (width, height): (usize, usize)) -> [u8; 3] {
    let red = x * 255 / (width - 1);
    let green = y * 255 / (height - 1);
    let blue = (x + y) * 255 / (width + height - 2);
    [red as u8, green as u8, blue as u8]
}

/// A 24-bit bottom-up Windows bitmap of [`gradient_pixel`]: a 14-byte file
/// header, a 40-byte BITMAPINFOHEADER without compression and rows padded
/// to four bytes, stored blue, green, red.
fn gradient_bmp((width, height): (usize, usize)) -> Vec<u8> {
    let row = (width * 3).div_ceil(4) * 4;
    let size = 54 + row * height;
    let mut bmp = Vec::with_capacity(size);
    bmp.extend(b"BM");
    bmp.extend((size as u32).to_le_bytes());
    bmp.extend([0u8; 4]);
    bmp.extend(54u32.to_le_bytes());
    bmp.extend(40u32.to_le_bytes());
    bmp.extend((width as i32).to_le_bytes());
    bmp.extend((height as i32).to_le_bytes());
    bmp.extend(1u16.to_le_bytes());
    bmp.extend(24u16.to_le_bytes());
    bmp.extend(0u32.to_le_bytes());
    bmp.extend(((row * height) as u32).to_le_bytes());
    bmp.extend(2835u32.to_le_bytes());
    bmp.extend(2835u32.to_le_bytes());
    bmp.extend([0u8; 8]);
    for y in (0..height).rev() {
        let start = bmp.len();
        for x in 0..width {
            let [r, g, b] = gradient_pixel(x, y, (width, height));
            bmp.extend([b, g, r]);
        }
        bmp.resize(start + row, 0);
    }
    bmp
}

/// The time every file on the driver floppy carries: 1 January 1980,
/// 00:00 UTC, the first time a FAT directory entry can hold.
const FLOPPY_EPOCH: u64 = 315_532_800;

/// The driver floppy's volume serial number.
const FLOPPY_SERIAL: &str = "0x55564245";

/// Run one mtools command on a private image, with the user's mtools
/// configuration and settings left out, the clock fixed through
/// SOURCE_DATE_EPOCH in UTC and the product key out of the child's
/// environment. `home` is an empty directory.
fn mtools(tool: &str, args: &[&std::ffi::OsStr], home: &Path) {
    let mut command = Command::new(tool);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("MTOOLS") {
            command.env_remove(&name);
        }
    }
    let output = command
        .args(args)
        .env_remove("UNEMUPC_USER_WIN95_KEY")
        .env("HOME", home)
        .env("MTOOLSRC", "/dev/null")
        .env("SOURCE_DATE_EPOCH", FLOPPY_EPOCH.to_string())
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .output()
        .unwrap_or_else(|_| panic!("start {tool}"));
    assert!(
        output.status.success(),
        "{tool} failed on the driver floppy"
    );
}

/// A 1.44 MB FAT12 floppy in `directory` with the VESA driver files of the
/// package directory, the package's INF and the runner's own batch files,
/// registry files, WIN.INI section and wallpaper. Its boot signature is
/// cleared: SeaBIOS boots a floppy only with one, so the firmware passes A:
/// over and boots C:. DOS reads the volume from its BIOS parameter block.
/// The image depends only on the files: a fixed serial number, and every
/// file copied with its modification time set to [`FLOPPY_EPOCH`].
fn driver_floppy(package: &Path, directory: &Path) -> PathBuf {
    let files = directory.join("floppy");
    let home = directory.join("mtools-home");
    for made in [&files, &home] {
        std::fs::create_dir_all(made).expect("private floppy directory");
    }
    for name in DRIVER_FILES.iter().chain(std::iter::once(&DRIVER_INF)) {
        std::fs::copy(package.join(name), files.join(name))
            .unwrap_or_else(|_| panic!("the driver package has no {name}"));
    }
    let generated: [(&str, Vec<u8>); 6] = [
        ("umvbe16.bat", install_batch().into_bytes()),
        ("umvbe32.bat", mode_batch().into_bytes()),
        ("vesa16.reg", install_registry().into_bytes()),
        ("vesa32.reg", mode_registry().into_bytes()),
        ("umdesk.ini", desktop_section().into_bytes()),
        ("umgrad.bmp", gradient_bmp(WALLPAPER)),
    ];
    for (name, bytes) in &generated {
        std::fs::write(files.join(name), bytes).expect("private floppy file");
    }
    let mut sources: Vec<PathBuf> = std::fs::read_dir(&files)
        .expect("private floppy directory")
        .map(|entry| entry.expect("private floppy entry").path())
        .collect();
    sources.sort();
    let epoch = std::time::UNIX_EPOCH + std::time::Duration::from_secs(FLOPPY_EPOCH);
    for source in &sources {
        std::fs::File::options()
            .write(true)
            .open(source)
            .and_then(|file| file.set_modified(epoch))
            .expect("private floppy file time");
    }
    let image = directory.join("vmdisp9x.img");
    std::fs::write(&image, vec![0u8; 1_474_560]).expect("private floppy image");
    mtools(
        "mformat",
        &[
            "-i".as_ref(),
            image.as_os_str(),
            "-f".as_ref(),
            "1440".as_ref(),
            "-N".as_ref(),
            FLOPPY_SERIAL.as_ref(),
            "::".as_ref(),
        ],
        &home,
    );
    // -m keeps each file's modification time.
    let mut args: Vec<&std::ffi::OsStr> = vec!["-m".as_ref(), "-i".as_ref(), image.as_os_str()];
    args.extend(sources.iter().map(|path| path.as_os_str()));
    args.push("::/".as_ref());
    mtools("mcopy", &args, &home);
    let mut bytes = std::fs::read(&image).expect("private floppy image");
    bytes[510..512].fill(0);
    std::fs::write(&image, bytes).expect("private floppy image");
    image
}

/// The card's DISPI registers, read through the host's handle on the card
/// without a guest access. `None` on a card without the interface.
fn dispi(assembled: &mut assembly::AssembledMachine) -> Option<devices::DispiRegisters> {
    let index = assembled.device_index[&DeviceId::Vga];
    assembled
        .machine
        .bus_mut()
        .device_mut(index)?
        .as_any_mut()?
        .downcast_mut::<devices::Vga>()?
        .bochs_vbe()
        .map(devices::BochsVbe::registers)
}

/// The number of the startup-menu item whose text contains `wanted` and not
/// `unwanted`, ignoring case; items read "N. text".
fn menu_choice(text: &str, wanted: &str, unwanted: &str) -> Option<u8> {
    text.lines().find_map(|line| {
        let lower = line.to_ascii_lowercase();
        if !lower.contains(&wanted.to_ascii_lowercase())
            || lower.contains(&unwanted.to_ascii_lowercase())
        {
            return None;
        }
        let (number, _) = line.trim().split_once('.')?;
        number.parse().ok()
    })
}

/// Distinct colours in a frame, and in its centred wallpaper rectangle.
fn colour_counts(width: usize, height: usize, pixels: &[u32]) -> (usize, usize) {
    let all: BTreeSet<u32> = pixels.iter().copied().collect();
    let (w, h) = WALLPAPER;
    let (left, top) = (width.saturating_sub(w) / 2, height.saturating_sub(h) / 2);
    let wallpaper: BTreeSet<u32> = (top..(top + h).min(height))
        .flat_map(|y| (left..(left + w).min(width)).map(move |x| y * width + x))
        .filter_map(|index| pixels.get(index).copied())
        .collect();
    (all.len(), wallpaper.len())
}

/// The pixels two frames differ in; a frame of another size differs in all
/// of its pixels.
fn changed_pixels(before: &[u32], after: &[u32]) -> usize {
    if before.len() == after.len() {
        before.iter().zip(after).filter(|(a, b)| a != b).count()
    } else {
        after.len()
    }
}

/// Rows at the bottom of the screen the taskbar takes at every resolution;
/// see [`desktop_layout_rgb`]. Its buttons and clock change on their own.
const TASKBAR_ROWS: usize = 28;

/// The pixels above the taskbar two frames of `width` pixels per row
/// differ in; frames of another size differ in all of those pixels. A frame
/// with no row above the taskbar cannot show a clean desktop, so all of its
/// pixels count as differing.
fn changed_above_taskbar(width: usize, before: &[u32], after: &[u32]) -> usize {
    let rows = (after.len() / width.max(1)).saturating_sub(TASKBAR_ROWS);
    if width == 0 || rows == 0 {
        return after.len();
    }
    let above = &after[..rows * width];
    if before.len() == after.len() {
        changed_pixels(&before[..above.len()], above)
    } else {
        above.len()
    }
}

/// What the MS-DOS Prompt check measured at one settled step: the pixels
/// changed since the step before (since the desktop for the first), the
/// pixels that differ from the desktop before the Start menu opened, in all
/// and above the taskbar, and the share of the frame's hold the CPU spent
/// halted, in percent.
struct DosPromptStep {
    what: &'static str,
    changed: usize,
    from_desktop: usize,
    above_taskbar: usize,
    halted_percent: u64,
}

/// The pixels a frame must differ from the desktop in to show the DOS
/// session's window.
const DOS_WINDOW_PIXELS: usize = 10_000;

/// The pixels the directory listing must change in the window, so a held
/// frame from before the listing ran or before it scrolled does not count.
/// A typed command line alone changes a few hundred pixels; the listing of
/// C:\WINDOWS scrolled the whole window (MEASURED: 12,532 pixels).
const DOS_LISTING_PIXELS: usize = 4_000;

/// The pixels above the taskbar that may still differ from the desktop once
/// the DOS session's window has closed. Windows repaints what the window
/// covered, so only a drawing outside the window can stay: when the video
/// BIOS drew the session's text output into the desktop's framebuffer, its
/// characters stayed across the desktop (MEASURED: over 100,000 pixels after
/// a few `dir` commands, none with the output kept in the session's own
/// text buffer).
const DOS_LEFTOVER_PIXELS: usize = 64;

impl DosPromptStep {
    /// Whether the frame shows the DOS session's window while Windows idles.
    fn window_up(&self) -> bool {
        self.from_desktop >= DOS_WINDOW_PIXELS && self.halted_percent >= DOS_PROMPT_IDLE_PERCENT
    }

    /// Whether the desktop is back after the window `open` showed: fewer
    /// than a tenth of the window's pixels still differ from it.
    fn window_closed(&self, open: &DosPromptStep) -> bool {
        self.from_desktop * 10 < open.from_desktop
    }

    /// Whether the directory listing visibly filled and scrolled the window:
    /// at least [`DOS_LISTING_PIXELS`] changed since the step before.
    fn listing_shown(&self) -> bool {
        self.changed >= DOS_LISTING_PIXELS
    }

    /// Whether nothing the DOS session drew stayed on the desktop: at most
    /// [`DOS_LEFTOVER_PIXELS`] above the taskbar differ from it.
    fn desktop_clean(&self) -> bool {
        self.above_taskbar <= DOS_LEFTOVER_PIXELS
    }
}

/// Whether the MS-DOS Prompt check passed: the DOS session's window came up
/// while Windows idled waiting for input, the directory listing scrolled it,
/// and after `exit` the desktop came back with nothing of the session left
/// on it; see [`DosPromptStep::window_up`], [`DosPromptStep::listing_shown`],
/// [`DosPromptStep::window_closed`] and [`DosPromptStep::desktop_clean`].
fn dos_prompt_passed(steps: &[DosPromptStep]) -> bool {
    if steps.len() != dos_prompt_keys().len() {
        return false;
    }
    let (open, close) = (&steps[DOS_PROMPT_OPEN], &steps[steps.len() - 1]);
    open.window_up()
        && steps[DOS_PROMPT_LIST].listing_shown()
        && close.window_closed(open)
        && close.desktop_clean()
}

/// One settled desktop: the round, the DISPI registers, the frame's kind and
/// size, and the distinct colours, in all and inside the wallpaper, of the
/// frame after the Welcome window has closed.
struct Reading {
    round: usize,
    registers: Option<devices::DispiRegisters>,
    direct: bool,
    size: (usize, usize),
    colours: (usize, usize),
}

impl Reading {
    /// Whether the card shows the round's mode through DISPI and the
    /// desktop has more colours than a palette.
    fn in_mode(&self) -> bool {
        self.mode_shown() && self.colours.0 > HIGH_COLOUR && self.colours.1 > HIGH_COLOUR
    }

    /// Whether the card shows the round's mode through DISPI in a
    /// direct-colour frame of that size.
    fn mode_shown(&self) -> bool {
        let (width, height, bits) = ROUNDS[self.round].mode;
        self.direct
            && self.size == (width.into(), height.into())
            && self.registers.is_some_and(|regs| {
                regs.enable & devices::bochs_vbe::ENABLED != 0
                    && (regs.xres, regs.yres, regs.bpp) == (width, height, bits)
            })
    }
}

/// Install the VESA display driver on a copy of the installed system with
/// the Bochs VBE card, then bring the desktop up at 640x480 in 16-bit colour
/// and, after a restart, at 800x600 in 32-bit colour.
///
/// Each round presses F8 at "Starting Windows 95", takes the startup menu's
/// command-prompt item and types a batch file from the driver floppy: the
/// first copies the driver and imports its registry entries with the
/// real-mode registry editor, the second imports the new mode. Ctrl+Alt+Del
/// then restarts the board and Windows starts normally. (Windows started
/// with WIN from that prompt stalled the same way at its exit.) A settled
/// desktop must show the round's mode in the DISPI registers and, once ESC
/// has closed the Welcome window, more than 256 colours in the direct-colour
/// frame. In the first round the keyboard then opens MS-DOS Prompt from the
/// Run dialog, lists a directory in it and closes it with `exit` (see
/// [`dos_prompt_passed`]): the firmware's timer interrupt handler runs inside
/// each DOS session, so a handler that never returns there hangs the whole
/// of Windows, and the video BIOS serves the session's text output, which
/// must stay inside the session's window. The
/// keyboard then opens Shut Down from the Start menu and picks
/// Restart in the first round and Shut Down in the last. Windows' exit must
/// end in the board restart or the firmware's APM power-off, or stall in
/// VGA text mode (see [`EXIT_STALL`]); a stall in the first round is
/// followed by a board reset from the runner. Returns `None` when
/// UNEMUPC_USER_VMDISP9X_DIR is unset.
pub fn run_vbe(previous: Staged) -> Option<Staged> {
    let Some(package) = std::env::var_os("UNEMUPC_USER_VMDISP9X_DIR") else {
        say!("skipping: set UNEMUPC_USER_VMDISP9X_DIR");
        return None;
    };
    let stage = Stage::Win95Vbe;
    let image = previous.image;
    let directory = image.parent().unwrap().to_path_buf();
    let floppy = driver_floppy(Path::new(&package), &directory);
    let mut assembled = assemble_stage(stage, &image, floppy.as_os_str(), &directory, None);
    // Windows idles through the APM CPU Idle call; see boot_win95.
    assembled.machine.set_idle_limit(Some(u64::MAX));
    let keyboard = assembled.device_index[&DeviceId::Keyboard];
    let mut ports = Ports::default();
    let mut frames = FrameDump::new(&directory);
    let started = Instant::now();
    let mut milestones: Vec<(String, u64, u64)> = Vec::new();
    let mut milestone = |what: String, retired: u64, at: u64| {
        request_differential_milestone();
        say!(
            "{stage:?} {what}: retired={retired}; virtual={at}; wall={:?}",
            started.elapsed()
        );
        milestones.push((what, retired, at));
    };
    let mut round = 0usize;
    let mut phase = Phase::Starting;
    let mut phase_began = 0u64;
    let mut held: Option<(u64, Vec<u32>)> = None;
    let mut last_disk_command = 0;
    let mut disk_commands = 0;
    let mut step = 0usize;
    let mut step_start: Vec<u32> = Vec::new();
    let mut evidence: Vec<(usize, &str, usize)> = Vec::new();
    let dos_keys = dos_prompt_keys();
    let mut dos_steps: Vec<DosPromptStep> = Vec::new();
    let mut dos_desktop: Vec<u32> = Vec::new();
    // Retired instructions when the current frame began to hold. Virtual
    // time runs one unit per instruction while the CPU runs, so the rest of
    // a hold's virtual time passed halted.
    let mut hold_retired = 0u64;
    let mut readings: Vec<Reading> = Vec::new();
    let mut last_mode: Option<(bool, u16, u16, u16)> = None;
    let mut reset_signals_seen: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut restarts: Vec<&'static str> = Vec::new();
    let mut stalls: Vec<usize> = Vec::new();
    // When Windows' exit first showed a text frame with DISPI disabled.
    let mut text_since: Option<u64> = None;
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
                // Only the restarts the runner expects are followed, each through
                // one of the board's reset signals: Ctrl+Alt+Del after each
                // batch file, the first round's Restart, and any before the
                // boot message.
                let signal = ports
                    .reset_signals
                    .iter()
                    .find(|(kind, count)| reset_signals_seen.get(*kind) < Some(*count))
                    .map(|(kind, _)| *kind);
                reset_signals_seen = ports.reset_signals.clone();
                // The firmware also restarts the board itself early in a boot
                // that follows a reset with memory kept.
                let expected = matches!(phase, Phase::Reboot | Phase::Starting)
                    || (phase == Phase::Exit && round + 1 < ROUNDS.len());
                if !expected || signal.is_none() {
                    reason = format!(
                        "guest reset requested (board reset signal={}; round={}; phase={phase:?})",
                        signal.is_some(),
                        round + 1
                    );
                    ending = Some("reset");
                    break;
                }
                restarts.extend(signal);
                milestone(
                    format!("round {} board-signalled restart", round + 1),
                    retired,
                    now,
                );
                match phase {
                    Phase::Reboot => phase = Phase::Windows,
                    Phase::Exit => {
                        round += 1;
                        phase = Phase::Starting;
                    }
                    _ => {}
                }
                phase_began = now;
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
                        format!("DISPI enabled={} {}x{}x{}", mode.0, mode.1, mode.2, mode.3),
                        retired,
                        now,
                    );
                }
                last_mode = Some(mode);
            }
        }
        let accesses = ata_commands(&ports);
        if accesses != disk_commands {
            disk_commands = accesses;
            last_disk_command = now;
        }
        let frame = assembled.capture_text(DeviceId::Vga).unwrap().frame;
        frames.write(&frame, retired, false);
        let text = decoded_text(&frame);
        let rgb = frame_rgb(&frame);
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
        if held.as_ref().is_some_and(|(since, _)| *since == now) {
            hold_retired = retired;
        }
        let held_for = held
            .as_ref()
            .map_or(0, |(since, _)| now.saturating_sub(*since));
        let idle_for = held.as_ref().map_or(0, |(since, _)| {
            now.saturating_sub((*since).max(last_disk_command))
        });
        let in_text = phase == Phase::Exit
            && rgb.is_none()
            && registers.is_some_and(|regs| regs.enable & devices::bochs_vbe::ENABLED == 0);
        text_since = in_text.then(|| text_since.unwrap_or(now));
        // The MS-DOS Prompt step whose frame has settled, measured. The Run
        // dialog closes at once, but the session's window comes up only
        // after Windows has built the virtual machine, and goes away only
        // after the session has ended: those two steps wait for the frame
        // they expect, up to the phase's deadline. So does the listing,
        // which must have changed the window.
        let mut dos_ready = match &rgb {
            Some((width, _, pixels)) if phase == Phase::DosPrompt && held_for >= INPUT_SETTLE => {
                let index = dos_steps.len();
                let measured = DosPromptStep {
                    what: dos_keys[index].0,
                    changed: changed_pixels(&step_start, pixels),
                    from_desktop: changed_pixels(&dos_desktop, pixels),
                    above_taskbar: changed_above_taskbar(*width, &dos_desktop, pixels),
                    halted_percent: held_for.saturating_sub(retired.saturating_sub(hold_retired))
                        * 100
                        / held_for,
                };
                let ready = match index {
                    DOS_PROMPT_OPEN => measured.window_up(),
                    DOS_PROMPT_LIST => measured.listing_shown(),
                    _ if index + 1 == dos_keys.len() => {
                        measured.window_closed(&dos_steps[DOS_PROMPT_OPEN])
                    }
                    _ => true,
                };
                ready.then_some(measured)
            }
            _ => None,
        };
        let current = &ROUNDS[round];
        let mut next = None;
        match phase {
            Phase::Starting if text.contains("Starting Windows 95") => {
                inject_diff_scancodes(&mut assembled.machine, keyboard, &F8);
                milestone(
                    format!("round {} boot message: F8", round + 1),
                    retired,
                    now,
                );
                next = Some(Phase::Menu);
            }
            Phase::Menu if text.contains("Startup Menu") => {
                let Some(choice) = menu_choice(&text, "command prompt only", "safe mode") else {
                    reason = "the startup menu has no command-prompt item".into();
                    break;
                };
                let mut keys = command_keys(&choice.to_string());
                keys.extend([0x1c, 0x9c]);
                inject_diff_scancodes(&mut assembled.machine, keyboard, &keys);
                milestone(
                    format!("round {} startup menu: item {choice}", round + 1),
                    retired,
                    now,
                );
                next = Some(Phase::Prompt);
            }
            Phase::Prompt if text.lines().any(|line| line.trim_end().ends_with("C:\\>")) => {
                inject_diff_scancodes(
                    &mut assembled.machine,
                    keyboard,
                    &command_keys(current.batch),
                );
                milestone(
                    format!("round {} command prompt: batch file", round + 1),
                    retired,
                    now,
                );
                next = Some(Phase::Batch);
            }
            // The registry editor ends its progress line with a carriage
            // return alone, so the marker overprints the line's start.
            Phase::Batch
                if text
                    .lines()
                    .any(|line| line.trim().starts_with("UMVBEFAIL")) =>
            {
                reason = "the install batch file found a file missing".into();
                break;
            }
            Phase::Batch
                if text
                    .lines()
                    .any(|line| line.trim().starts_with(current.marker))
                    && text.lines().any(|line| line.trim_end().ends_with("C:\\>")) =>
            {
                inject_diff_scancodes(&mut assembled.machine, keyboard, &CTRL_ALT_DEL);
                milestone(
                    format!("round {} batch done: Ctrl+Alt+Del", round + 1),
                    retired,
                    now,
                );
                next = Some(Phase::Reboot);
            }
            Phase::Windows => {
                let layout = rgb.as_ref().is_some_and(|(width, height, pixels)| {
                    desktop_layout_rgb(*width, *height, pixels)
                });
                if idle_for >= DESKTOP_HOLD && layout && system.paging() {
                    let (width, height, pixels) = rgb.as_ref().unwrap();
                    let reading = Reading {
                        round,
                        registers,
                        direct: matches!(frame, video::Frame::Direct(_)),
                        size: (*width, *height),
                        colours: (0, 0),
                    };
                    milestone(format!("round {} settled desktop", round + 1), retired, now);
                    frames.write(&frame, retired, true);
                    say!(
                        "FINDINGS round {} desktop: frame {}x{} direct={}; DISPI={:?}",
                        round + 1,
                        width,
                        height,
                        reading.direct,
                        registers
                    );
                    let shown = reading.mode_shown();
                    readings.push(reading);
                    if !shown {
                        reason = format!(
                            "round {} desktop settled outside {:?}",
                            round + 1,
                            current.mode
                        );
                        break;
                    }
                    step = 0;
                    step_start = pixels.clone();
                    let (_, keys) = current.script[0];
                    inject_diff_scancodes(&mut assembled.machine, keyboard, keys);
                    held = None;
                    next = Some(Phase::Script);
                } else if idle_for >= UNANSWERED_HOLD {
                    frames.write(&frame, retired, true);
                    reason = format!(
                        "round {}: a frame held with the disk idle without the desktop's shape (layout={layout}; paging={})",
                        round + 1,
                        system.paging()
                    );
                    break;
                }
            }
            Phase::Script if step + 1 < current.script.len() && held_for >= INPUT_SETTLE => {
                let (what, _) = current.script[step];
                let Some((_, _, after)) = rgb.as_ref() else {
                    reason = format!("round {}: {what} left text mode", round + 1);
                    break;
                };
                let changed = if step_start.len() == after.len() {
                    step_start.iter().zip(after).filter(|(a, b)| a != b).count()
                } else {
                    after.len()
                };
                say!(
                    "{stage:?} round {} step {} ({what}): retired={retired}; virtual={now}; changed pixels={changed}; wall={:?}",
                    round + 1,
                    step + 1,
                    started.elapsed()
                );
                frames.write(&frame, retired, true);
                evidence.push((round, what, changed));
                if step == 0 {
                    let (width, height, _) = rgb.as_ref().unwrap();
                    let reading = readings.last_mut().expect("the settled desktop's reading");
                    reading.colours = colour_counts(*width, *height, after);
                    say!(
                        "FINDINGS round {} desktop without the Welcome window: distinct colours={}, inside the wallpaper={}",
                        round + 1,
                        reading.colours.0,
                        reading.colours.1
                    );
                    if !reading.in_mode() {
                        reason = format!(
                            "round {} desktop shows no more than {HIGH_COLOUR} colours",
                            round + 1
                        );
                        break;
                    }
                }
                step_start = after.clone();
                if step == 0 && round == 0 && dos_steps.is_empty() {
                    // MS-DOS Prompt opens and closes before the Start menu
                    // opens for Shut Down.
                    dos_desktop = after.clone();
                    let (what, keys) = &dos_keys[0];
                    inject_diff_scancodes(&mut assembled.machine, keyboard, keys);
                    milestone(format!("round {} {what}", round + 1), retired, now);
                    held = None;
                    next = Some(Phase::DosPrompt);
                } else {
                    step += 1;
                    let (what, keys) = current.script[step];
                    inject_diff_scancodes(&mut assembled.machine, keyboard, keys);
                    held = None;
                    if step + 1 == current.script.len() {
                        // The last key leaves the desktop: nothing settles after it.
                        milestone(format!("round {} {what}", round + 1), retired, now);
                        next = Some(Phase::Exit);
                    } else {
                        phase_began = now;
                    }
                }
            }
            Phase::DosPrompt if dos_ready.is_some() => {
                let measured = dos_ready.take().unwrap();
                let index = dos_steps.len();
                let what = measured.what;
                let (_, _, after) = rgb.as_ref().unwrap();
                say!(
                    "{stage:?} round {} MS-DOS Prompt step {} ({what}): retired={retired}; virtual={now}; changed pixels={}; differing from the desktop={}, above the taskbar={}; halted during the hold={}%; wall={:?}",
                    round + 1,
                    index + 1,
                    measured.changed,
                    measured.from_desktop,
                    measured.above_taskbar,
                    measured.halted_percent,
                    started.elapsed()
                );
                frames.write(&frame, retired, true);
                dos_steps.push(measured);
                step_start = after.clone();
                held = None;
                if let Some((what, keys)) = dos_keys.get(index + 1) {
                    inject_diff_scancodes(&mut assembled.machine, keyboard, keys);
                    milestone(format!("round {} {what}", round + 1), retired, now);
                    phase_began = now;
                } else {
                    // The window has closed; the round's own keys go on
                    // with the Start menu.
                    step = 1;
                    let (_, keys) = current.script[step];
                    inject_diff_scancodes(&mut assembled.machine, keyboard, keys);
                    next = Some(Phase::Script);
                }
            }
            Phase::Exit
                if text_since.is_some_and(|since| {
                    now.saturating_sub(since.max(last_disk_command)) >= EXIT_STALL
                }) =>
            {
                milestone(
                    format!("round {} exit stalled in text mode", round + 1),
                    retired,
                    now,
                );
                stalls.push(round);
                if round + 1 == ROUNDS.len() {
                    reason = format!("round {} exit stalled in text mode", round + 1);
                    ending = Some("stall");
                    break;
                }
                // The runner restarts the board as its reset button would.
                // The volume is left marked as in use.
                assembled
                    .before_cpu_reset()
                    .expect("private journal output failed");
                assembled.machine.reset_cpu().unwrap();
                differential_event(pc_harness::differential::ScriptedEvent::Reset);
                held = None;
                round += 1;
                next = Some(Phase::Starting);
            }
            _ => {}
        }
        if let Some(next) = next {
            phase = next;
            phase_began = now;
        }
        // Every phase but the boot into Windows has its own deadline, so a
        // stall stops the stage long before the budget.
        let deadline = match phase {
            Phase::Windows => u64::MAX,
            Phase::Batch => BATCH_DEADLINE,
            _ => STEP_DEADLINE,
        };
        if now.saturating_sub(phase_began) >= deadline {
            frames.write(&frame, retired, true);
            reason = format!(
                "round {}: {phase:?} did not finish within {deadline} virtual-time units",
                round + 1
            );
            break;
        }
        if retired >= next_progress {
            say!(
                "{stage:?} progress: retired={retired}; virtual={now}; wall={:?}; round={}; phase={phase:?}; paging={}; DISPI={:?}",
                started.elapsed(),
                round + 1,
                system.paging(),
                last_mode
            );
            next_progress += 250_000_000;
        }
        if retired >= 25_000_000_000 || now >= 50_000_000_000 {
            reason = "instruction/virtual-time budget exhausted".into();
            break;
        }
    }
    let state = assembled.machine.cpu().diagnostic_state();
    let system = state.system.unwrap();
    let eip = assembled.machine.cpu().reg(cpu::CpuReg::Rip);
    let linear = state.cs().base.wrapping_add(eip as u32);
    // The APM power-off, as boot_win95 checks it.
    let firmware = (0xf0000..=0xfffff).contains(&linear);
    let last_delivery = assembled.machine.recent_deliveries().and_then(|log| {
        log.entries.iter().rev().find_map(|entry| match entry {
            machine::DeliveryEntry::Deliveries { last, .. } => {
                Some((last.kind.word(), last.vector))
            }
            machine::DeliveryEntry::Dropped(_) => None,
        })
    });
    let powered_off = phase == Phase::Exit
        && round + 1 == ROUNDS.len()
        && ending == Some("halt")
        && firmware
        && !system.protected()
        && last_delivery == Some(("software", 0x15));
    let modes_reached = readings.len() == ROUNDS.len() && readings.iter().all(Reading::in_mode);
    // Closing the Welcome window, opening the Start menu and opening the
    // Shut Down dialog each change a large area.
    let dialogs_opened = (0..ROUNDS.len()).all(|round| {
        evidence
            .iter()
            .filter(|(at, ..)| *at == round)
            .take(3)
            .filter(|(.., changed)| *changed >= 10_000)
            .count()
            == 3
    });
    let dos_prompt = dos_prompt_passed(&dos_steps);
    say!(
        "FINDINGS stage={stage:?}; rounds reached={}; phase={phase:?}; board-signalled restarts={restarts:?}; exits stalled in text mode (round index)={stalls:?}; end={ending:?}; halt in the firmware segment={firmware}; protected at the end={}; last delivery before the end={last_delivery:x?}; APM power-off={powered_off}; modes reached={modes_reached}; menus and dialogs opened={dialogs_opened}; MS-DOS Prompt opened, idled and closed={dos_prompt}",
        round + 1,
        system.protected()
    );
    for step in &dos_steps {
        say!(
            "FINDINGS MS-DOS Prompt {}: changed pixels={}; differing from the desktop={}, above the taskbar={}; halted during the hold={}%",
            step.what,
            step.changed,
            step.from_desktop,
            step.above_taskbar,
            step.halted_percent
        );
    }
    say!("FINDINGS milestones (what, retired, virtual): {milestones:?}");
    say!(
        "FINDINGS DISPI data writes (index, port, size, value) (hex)={:x?}",
        ports.dispi_writes
    );
    // A byte at the 1D0h alias is the high byte of a word the 1CFh byte
    // began; the depth is in the low byte. A word at 1D0h is a whole value.
    let refused: BTreeSet<u32> = ports
        .dispi_writes
        .keys()
        .filter(|(index, port, size, _)| *index == 3 && !(*port == 0x1d0 && *size == 1))
        .map(|(.., value)| *value)
        .filter(|bits| ![8, 15, 16, 24, 32].contains(bits))
        .collect();
    let unknown: BTreeSet<u16> = ports
        .dispi_writes
        .keys()
        .map(|(index, ..)| *index)
        .filter(|index| *index > 9)
        .collect();
    say!("FINDINGS DISPI depths the card refuses, written={refused:x?}; indices past Y_OFFSET written={unknown:x?}");
    say!(
        "FINDINGS ports outside the named devices (port, accesses) (hex)={:x?}",
        ports.other_ports
    );
    let card = assembled
        .machine
        .bus_mut()
        .device_mut(assembled.device_index[&DeviceId::Vga])
        .and_then(|device| device.as_any_mut())
        .and_then(|device| device.downcast_mut::<devices::Vga>())
        .and_then(|vga| vga.bochs_vbe().cloned());
    say!(
        "FINDINGS video memory clears requested by enabling={:?}",
        card.as_ref().map(devices::BochsVbe::clears)
    );
    report_stage_end(&mut assembled, &ports, &reason, started);
    let installed = report_win95_boot(&mut assembled);
    let (_inspection, snapshot) = disk_snapshot(&mut assembled);
    let present: BTreeMap<String, bool> = DRIVER_FILES
        .iter()
        .map(|file| format!("WINDOWS/SYSTEM/{}", file.to_ascii_uppercase()))
        .chain(["WINDOWS/INF/OEM0.INF".into(), "WINDOWS/UMGRAD.BMP".into()])
        .map(|path| {
            let found = snapshot_file(&snapshot, &path).is_some();
            (path, found)
        })
        .collect();
    say!("FINDINGS driver files present: {present:?}");
    close_stage(&mut assembled, execution_error);
    say!("{stage:?} private stage directory: {}", directory.display());
    assert!(
        !execution_error
            && modes_reached
            && dialogs_opened
            && dos_prompt
            && round + 1 == ROUNDS.len()
            && (powered_off || stalls.contains(&round))
            && installed
            && present.values().all(|found| *found),
        "{stage:?} recorded its first stop before the required boundary"
    );
    Some(Staged { image, dos7: true })
}

/// The demos stage, which continues on the system this stage leaves.
#[path = "windows_demos.rs"]
mod demos;
pub use demos::run_demos;

#[test]
fn install_files_use_dos_line_ends_and_name_every_driver_file() {
    for text in [
        install_batch(),
        mode_batch(),
        install_registry(),
        mode_registry(),
        desktop_section(),
    ] {
        assert!(text.ends_with("\r\n"));
        assert_eq!(text.matches('\n').count(), text.matches("\r\n").count());
    }
    let batch = install_batch();
    for file in DRIVER_FILES {
        assert!(batch.contains(&format!("copy a:\\{file} c:\\windows\\system")));
        assert!(batch.contains(&format!(
            "if not exist c:\\windows\\system\\{file} goto fail"
        )));
    }
    // The marker comes after every check, on the success path only.
    let marker = batch.find("echo UMVBE16OK").unwrap();
    assert!(batch.rfind("goto fail").unwrap() < marker);
    assert!(marker < batch.find(":fail").unwrap());
    // The batch file names only what command_keys can type.
    command_keys(ROUNDS[0].batch);
    command_keys(ROUNDS[1].batch);
}

#[test]
fn dos_prompt_check_needs_the_window_idle_and_closed_again() {
    let keys = dos_prompt_keys();
    assert_eq!(keys[DOS_PROMPT_OPEN].1, command_keys("command\n"));
    assert_eq!(keys[DOS_PROMPT_LIST].1, command_keys("dir c:\\windows\n"));
    let step = |from_desktop, halted_percent| DosPromptStep {
        what: "synthetic",
        changed: 0,
        from_desktop,
        above_taskbar: 0,
        halted_percent,
    };
    let listing = |changed| DosPromptStep {
        changed,
        ..step(100_000, 20)
    };
    let run = |open: DosPromptStep, close: DosPromptStep| {
        vec![
            step(30_000, 0),
            step(40_000, 0),
            open,
            listing(12_532),
            close,
        ]
    };
    assert!(dos_prompt_passed(&run(step(100_000, 95), step(500, 90))));
    // A session that keeps the CPU busy is not waiting for input.
    assert!(!dos_prompt_passed(&run(step(100_000, 3), step(500, 90))));
    // No window came up.
    assert!(!dos_prompt_passed(&run(step(9_000, 95), step(500, 90))));
    // The window is still there after exit.
    assert!(!dos_prompt_passed(&run(
        step(100_000, 95),
        step(100_000, 0)
    )));
    // A check that stopped early.
    assert!(!dos_prompt_passed(&[step(100_000, 95), step(500, 90)]));
    // The listing must have changed the window.
    let with_listing = |changed| {
        let mut steps = run(step(100_000, 95), step(500, 90));
        steps[DOS_PROMPT_LIST] = listing(changed);
        dos_prompt_passed(&steps)
    };
    assert!(with_listing(DOS_LISTING_PIXELS));
    assert!(!with_listing(DOS_LISTING_PIXELS - 1));
    assert!(!with_listing(300));
    assert_eq!(changed_pixels(&[1, 2, 3], &[1, 0, 3]), 1);
    assert_eq!(changed_pixels(&[1, 2], &[1, 2, 3]), 3);
}

#[test]
fn dos_prompt_check_needs_nothing_of_the_session_left_above_the_taskbar() {
    let step = |from_desktop, above_taskbar, halted_percent| DosPromptStep {
        what: "synthetic",
        changed: 0,
        from_desktop,
        above_taskbar,
        halted_percent,
    };
    let run = |close: DosPromptStep| {
        vec![
            step(30_000, 30_000, 0),
            step(40_000, 40_000, 0),
            step(100_000, 100_000, 95),
            DosPromptStep {
                changed: DOS_LISTING_PIXELS,
                ..step(100_000, 100_000, 20)
            },
            close,
        ]
    };
    // The clock in the taskbar moved on: the desktop is clean.
    assert!(dos_prompt_passed(&run(step(25, 0, 98))));
    assert!(dos_prompt_passed(&run(step(500, DOS_LEFTOVER_PIXELS, 98))));
    // Text the session's output left outside its window, in fewer pixels
    // than the closed-window check allows.
    assert!(!dos_prompt_passed(&run(step(2_000, 1_961, 98))));
    assert!(!dos_prompt_passed(&run(step(
        500,
        DOS_LEFTOVER_PIXELS + 1,
        98
    ))));
    // Only the rows above the bottom 28 count.
    let (width, height) = (8, 40);
    let desktop = vec![7u32; width * height];
    let mut after = desktop.clone();
    after[(height - TASKBAR_ROWS) * width..].fill(1);
    assert_eq!(changed_above_taskbar(width, &desktop, &after), 0);
    after[(height - TASKBAR_ROWS - 1) * width + 3] = 1;
    after[0] = 1;
    assert_eq!(changed_above_taskbar(width, &desktop, &after), 2);
    // A frame of another size differs everywhere above its taskbar.
    assert_eq!(
        changed_above_taskbar(width, &desktop[..width * 30], &after),
        (height - TASKBAR_ROWS) * width
    );
    // A frame with no row above the taskbar, or no width, differs in all of
    // its pixels rather than in none.
    let short = vec![7u32; width * TASKBAR_ROWS];
    assert_eq!(changed_above_taskbar(width, &short, &short), short.len());
    assert_eq!(changed_above_taskbar(0, &desktop, &desktop), desktop.len());
}

#[test]
fn registry_files_set_the_driver_and_each_rounds_mode() {
    let install = install_registry();
    assert!(install.starts_with("REGEDIT4\r\n\r\n"));
    for line in [
        "\"drv\"=\"vesamini.drv\"",
        "\"minivdd\"=\"vesamini.vxd\"",
        "\"drv\"=\"vga.drv\"",
        "\"BitsPerPixel\"=\"16\"",
        "\"Resolution\"=\"640,480\"",
        "MODES\\16\\640,480]",
        "MODES\\32\\800,600]",
        // A backslash in a value is doubled.
        "\"Wallpaper\"=\"C:\\\\WINDOWS\\\\UMGRAD.BMP\"",
    ] {
        assert!(install.contains(line), "missing {line}");
    }
    let mode = mode_registry();
    assert!(mode.contains("\"BitsPerPixel\"=\"32\"\r\n\"Resolution\"=\"800,600\"\r\n"));
    assert!(!mode.contains("vesamini"));
}

#[test]
fn gradient_bitmap_is_24_bit_bottom_up_with_many_colours() {
    let (width, height) = WALLPAPER;
    let bmp = gradient_bmp(WALLPAPER);
    let u32_at = |at: usize| u32::from_le_bytes(bmp[at..at + 4].try_into().unwrap());
    assert_eq!(&bmp[..2], b"BM");
    assert_eq!(u32_at(2) as usize, bmp.len());
    assert_eq!(u32_at(10), 54);
    assert_eq!((u32_at(18) as usize, u32_at(22) as usize), (width, height));
    assert_eq!(u16::from_le_bytes([bmp[28], bmp[29]]), 24);
    assert_eq!(bmp.len(), 54 + width * 3 * height);
    // The first stored row is the bottom one, blue first.
    let [r, g, b] = gradient_pixel(0, height - 1, WALLPAPER);
    assert_eq!(&bmp[54..57], &[b, g, r]);
    assert_eq!(
        gradient_pixel(width - 1, height - 1, WALLPAPER),
        [255, 255, 255]
    );
    // Even at 16 bits per pixel it keeps more colours than a palette.
    let rgb565: BTreeSet<u16> = (0..height)
        .flat_map(|y| (0..width).map(move |x| gradient_pixel(x, y, WALLPAPER)))
        .map(|[r, g, b]| (u16::from(r) >> 3) << 11 | (u16::from(g) >> 2) << 5 | u16::from(b) >> 3)
        .collect();
    assert!(rgb565.len() > HIGH_COLOUR * 4, "{}", rgb565.len());
}

#[test]
fn menu_choice_takes_the_numbered_item_and_skips_the_unwanted_one() {
    let menu = "  Synthetic Startup Menu\n\n  1. Normal\n  5. Command prompt only\n  6. Safe mode command prompt only\n";
    assert_eq!(
        menu_choice(menu, "command prompt only", "safe mode"),
        Some(5)
    );
    assert_eq!(menu_choice(menu, "safe mode command", "nothing"), Some(6));
    assert_eq!(menu_choice(menu, "logged", "safe mode"), None);
    assert_eq!(
        menu_choice("Command prompt only", "command prompt only", "safe"),
        None
    );
}

#[test]
fn desktop_layout_rgb_finds_the_taskbar_at_any_resolution() {
    let frame = |width: usize, height: usize| {
        let mut pixels = vec![0x0000_8080u32; width * height];
        let bar = height - 28;
        pixels[bar * width..(bar + 1) * width].fill(0x00c0_c0c0);
        pixels[(bar + 1) * width..(bar + 2) * width].fill(0x00ff_ffff);
        pixels[(bar + 2) * width..].fill(0x00c6_c3c6);
        pixels
    };
    for (width, height) in [(640, 480), (800, 600), (1024, 768)] {
        assert!(desktop_layout_rgb(width, height, &frame(width, height)));
    }
    let mut grey = frame(800, 600);
    grey[..560 * 800].fill(0x00c0_c0c0);
    assert!(!desktop_layout_rgb(800, 600, &grey), "a grey screen");
    assert!(
        !desktop_layout_rgb(800, 600, &frame(640, 480)),
        "wrong size"
    );
}

#[test]
fn colour_counts_look_inside_the_centred_wallpaper() {
    let (width, height) = (640, 480);
    let mut pixels = vec![7u32; width * height];
    let (w, h) = WALLPAPER;
    let (left, top) = ((width - w) / 2, (height - h) / 2);
    for y in 0..h {
        for x in 0..w {
            pixels[(top + y) * width + left + x] = (y * w + x) as u32 + 100;
        }
    }
    pixels[0] = 1;
    assert_eq!(colour_counts(width, height, &pixels), (w * h + 2, w * h));
}

#[test]
fn port_summary_records_dispi_writes_by_register() {
    let event = |port, size, value| TraceEvent::Port {
        at: device::VClock(0),
        port,
        size,
        dir: AccessDir::Write,
        value,
    };
    let mut ports = Ports::default();
    ports.observe(vec![
        event(0x1ce, 2, 3),
        event(0x1cf, 2, 16),
        event(0x1ce, 2, 4),
        event(0x1cf, 2, 0x41),
        event(0x1ce, 4, 0x0020_0001),
        event(0x61, 1, 0),
    ]);
    assert_eq!(
        ports.dispi_writes,
        [
            ((1, 0x1ce, 4, 0x20), 1),
            ((3, 0x1cf, 2, 16), 1),
            ((4, 0x1cf, 2, 0x41), 1),
        ]
        .into()
    );
    assert_eq!(ports.accesses["DISPI"], 5);
    assert_eq!(ports.other_ports, [(0x61, 1)].into());
}

#[test]
fn driver_floppy_is_reproducible_and_skips_the_boot_signature() {
    match Command::new("mformat").arg("--version").output() {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::env::var_os("UNEMUPC_REQUIRE_FIXTURES").is_none() =>
        {
            eprintln!("skipping: mtools is missing");
            return;
        }
        other => {
            other.expect("start mformat");
        }
    }
    let package = machine_file::test_support::TempDir::new("synthetic-driver-package");
    for (index, name) in DRIVER_FILES
        .iter()
        .chain(std::iter::once(&DRIVER_INF))
        .enumerate()
    {
        std::fs::write(package.path().join(name), vec![index as u8; 1000 + index]).unwrap();
    }
    let build = || {
        let directory = machine_file::test_support::TempDir::new("synthetic-driver-floppy");
        let image = driver_floppy(package.path(), directory.path());
        let bytes = std::fs::read(&image).unwrap();
        let listing = Command::new("mdir")
            .args(["-b", "-i"])
            .arg(&image)
            .arg("::/")
            .env("MTOOLSRC", "/dev/null")
            .output()
            .unwrap();
        let names: BTreeSet<String> = String::from_utf8_lossy(&listing.stdout)
            .lines()
            .filter_map(|line| line.rsplit('/').next())
            .map(str::to_ascii_lowercase)
            .collect();
        (bytes, names)
    };
    let (first, names) = build();
    assert_eq!(first.len(), 1_474_560);
    assert_eq!(&first[510..512], &[0, 0], "no boot signature");
    for name in DRIVER_FILES.iter().chain(&[
        DRIVER_INF,
        "umvbe16.bat",
        "umvbe32.bat",
        "vesa16.reg",
        "vesa32.reg",
        "umdesk.ini",
        "umgrad.bmp",
    ]) {
        assert!(names.contains(*name), "{name} missing from {names:?}");
    }
    // Past one FAT time step (two seconds), so a clock-dependent field would
    // differ.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let (second, _) = build();
    assert!(first == second, "two builds of the floppy differ");
}
