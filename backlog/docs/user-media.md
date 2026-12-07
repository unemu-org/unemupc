# Local user-media qualification

DOOM is commercial software. Supply your own legal copy; this repository ships
no game files. No game file or disk-image digest, frame digest, screenshot,
console transcript or private path belongs in the repository. The temporary
base is identified in memory by SHA-256 for the existing sector-overlay
interface; that value is never logged or stored here.

## Prepare the directory

Copy an installed registered DOOM 1.2 directory, or extract the installer's LHA
archive using `lhasa` from nixpkgs (`nix shell nixpkgs#lhasa`, then `lha x` on
the archive). Extraction of multi-disk installers may require joining their
archive segments first. Keep the result outside the checkout. The directory
must directly contain `DOOM.EXE`, `DOOM.WAD` and any other installed files.
Names are case insensitive; use ordinary DOS 8.3 filenames and no symbolic
links. Subdirectories are supported. Set `UNEMUPC_USER_DOOM_DIR` to that directory.

Inside the project devShell:

```sh
cargo test --offline -p machine-file user_media_doom_386 -- --ignored --nocapture
# Optional: both 486 CPU profiles use the same helper.
cargo test --offline -p machine-file user_media_doom_486 -- --ignored --nocapture
```

The tests are ignored by default. With the variable absent they explicitly
skip, including when the golden lane includes ignored tests. `user_media_doom_`
is the opt-in name filter; the existing `user_rom_` firmware filter does not
select commercial game media. CI must not supply this variable.

The existing open SeaBIOS, SeaVGABIOS and FreeDOS fixtures are required. The
helper uses the shipped generic IDE profile, boots FreeDOS from A:, types `C:`
and `DOOM` through the emulated keyboard, and gives C: a volatile sector overlay.
No configuration writes reach the immutable base or the supplied directory.

## Sound variant

`user_media_doom_sound_386` uses `machines/generic-386-games.toml` with SB16
at 220h, IRQ5 and DMA1/DMA5. It is separately ignored and requires the same
`UNEMUPC_USER_DOOM_DIR` opt-in:

```sh
cargo test --offline -p machine-file --test generic386 user_media_doom_sound_386 -- --ignored --nocapture
```

Before hashing or mounting the generated data disk, the test replaces its
`DEFAULT.CFG` with these test-owned DOOM 1.2 settings:

```text
snd_sfxdevice 3
snd_musicdevice 3
snd_sbport 544
snd_sbirq 5
snd_sbdma 1
snd_mport -1
snd_channels 3
```

These select Sound Blaster effects and OPL music; 544 is decimal 220h.
The source directory is only read. The disk base receives its full SHA-256
after the generated configuration is copied; subsequent guest writes stay
in the volatile sector overlay. The probe requires the same non-trivial
mode 13h picture plus DSP command writes, OPL register-data writes and
channel-1 address/count advancement during a poll with no DMA-controller
register writes. It observes the existing bounded port traces and restores
device snapshots into a separate 8237 for side-effect-free inspection.
Trace overflow is a failure. No audio or game-derived hash is recorded.

**MEASURED**, DOOM 1.2, x86jit `6a38ae49`: all selected startup identifiers
and the DOS/4G banner appear. The qualifying mode 13h picture has 243 palette
indices at 160,240,957 retired instructions (43.7 s in this probe). At that
point the SB16 has seen 15 DSP command writes and 528 OPL register-data writes,
and the DMA advancement check has passed. This qualifies sound initialization
and DMA activity at startup; it does not claim attract-mode endurance or pin
the game's audio content. The sound trace rings hold 65,536 events per device
and are drained every 100,000 scheduling units; other diagnostics keep their
small rings. A synthetic-media test checks generated configuration replacement,
deterministic disk bytes and preservation of the supplied directory's defaults.

## Temporary disk

`scripts/user-media-disk.sh` with no arguments reads `UNEMUPC_USER_DOOM_DIR` and prints the
path to a newly built image under the system temporary directory. It requires
Python 3 and mtools from the devShell. The caller owns that temporary directory;
the Rust probe removes it on success and unwind.

The disk starts at 34 MiB and grows with the input, with four heads, 32 sectors
per track and 512-byte sectors. One active type-06h FAT16 partition begins at LBA 32;
the builder verifies its data-cluster count. The minimum size allows 8 KiB
clusters, limiting DOS FAT-chain traversal during WAD seeks. Filenames are sorted and uppercased,
FAT timestamps use the FAT epoch in UTC, and the volume serial is fixed. The
builder never computes a digest. Synthetic tests check byte-for-byte
reproducibility despite changed host mtimes, MBR/BPB layout and copied contents.

The general form is `bash scripts/user-media-disk.sh --source SOURCE --target
'\\WIN95'`, with optional `--cylinders`, `--heads`, `--sectors`, `--size-mib`, and
repeatable `--extra FILE DOSPATH`. The default geometry is 1015/16/63 with
512-byte sectors (523,837,440 bytes, about 500 MiB). The partition starts at the
second track, LBA 63. `--size-mib` rounds up to a cylinder within the requested
CHS capacity; geometry without a size fills that capacity. General images stay
within 1024 cylinders, 16 heads and 63 sectors per track. The DOOM preset keeps
its existing smaller geometry and growth policy.

The Python helper validates the entire directory tree before creating output:
only regular files/directories with 8.3 names, no symlinks, no case-insensitive
collisions within a directory or with extra files. Apostrophes and DOS device
basenames (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, including
extensions) are rejected for source entries, target components and extra-file
destinations. This avoids mtools' renaming/LFN fallback (GNU mtools manual,
[VFAT-style long file names](https://www.gnu.org/software/mtools/manual/mtools.html#VFAT_002dstyle-long-file-names)).
Both mtools name-clash actions are set to skip, and unused stdin is closed, so
an unexpected backend clash cannot wait for an invisible interactive answer.
Target directories and extra
file parents are created on the image. Generated configuration enters mcopy on
stdin. No temporary host copy of MSBATCH.INF is made. The builder selects the
cluster size using the Microsoft FAT Specification's data-cluster rule and
checks the actual BPB afterwards: 4085 <= CountOfClusters < 65525. Both FATs,
the reserved sector and the fixed root directory are excluded from that count.
The partition is active but has no installed operating system or MBR bootstrap;
DOS still boots from A:. Later setup may install those boot records through the
journal. Synthetic CI tests independently parse the MBR/BPB, both FAT copies,
directory chains and a multi-cluster file, using only generated open data.
Every live directory entry is inspected for unwanted attribute-0Fh LFN records.
Subdirectories must have correct `.` and `..` links, including cluster zero for
a parent in the root. Nested trees with generated MSBATCH.INF and extra files
must reproduce identical images after host mtimes change.

The bounded probe reports retired instructions and host elapsed time for the
FreeDOS prompt, command injection, short startup identifiers, any DOS/4G banner,
graphics transition and a 320×200 picture with at least 32 distinct palette
indices. It checks BIOS mode 13h and requires all selected startup identifiers.
It does not save pictures or hash screens. The instruction allowance is fixed;
wall time is diagnostic only. A stop reports CPU state, deliveries and the last
observed port I/O. A budget failure reports throughput rather than starting an
unbounded run.

## Findings

Qualification results are recorded after running the local probe. A CPU stop
must be handed to the x86jit maintainers with CS:IP, linear address, the faulting
instruction's own bytes only, mode, CPL, retired count, delivery state and last
port I/O. Board/device failures require isolation tests before a fix. Neither
case permits publishing game bytes, media hashes or frame hashes.

MEASURED on the pinned CPU revision `fc07c81f`, registered DOOM 1.2 on
`generic-386-isa` boots from the open FreeDOS floppy and reaches the game picture.
No board fix or CPU boundary was needed. The 34 MiB temporary FAT16 disk uses
8 KiB clusters; an earlier 2 KiB-cluster probe spent its 250-million-instruction
launch allowance in DOS/BIOS disk service before graphics. Increasing cluster
size avoids unnecessary FAT-chain traversal without changing the supplied files.

| 386 milestone | Retired instructions | Host elapsed |
| --- | ---: | ---: |
| FreeDOS prompt | 10,716,384 | 3.44 s |
| DOOM command injected | 10,815,206 | 3.46 s |
| DOS/4G banner | 14,080,125 | 4.51 s |
| DOOM / V_Init | 23,045,406 | 7.53 s |
| M_LoadDefaults | 23,145,189 | 7.55 s |
| Z_Init / W_Init | 23,244,159 | 7.58 s |
| R_Init | 24,806,794 | 7.94 s |
| 320×200 graphics capture | 153,366,005 | 36.07 s |
| Mode 13h, 243 distinct indices | 159,571,631 | 37.67 s |

The first 320×200 capture precedes the BIOS data-area mode update; qualification
waits for the non-trivial picture and checks mode 13h there. Sampling is every
100,000 machine scheduling units, so these counts are observed checkpoints,
not instruction-exact transition locations. Host elapsed times are diagnostic
and vary by host load. The limit is 250 million retired instructions after
command injection, plus a bounded boot allowance. No attract-mode endurance
claim is made by this startup probe.

Both 486 profiles also pass the same probe (run together):

| CPU profile | DOS/4G banner | R_Init | 320×200 graphics | Qualifying picture | Host elapsed at picture |
| --- | ---: | ---: | ---: | ---: | ---: |
| 80486DX | 19,180,424 | 35,107,182 | 219,462,780 | 226,874,445 | 98.78 s |
| 80486DX with CPUID | 19,180,424 | 35,107,210 | 219,462,808 | 226,874,473 | 98.67 s |

Counts are retired instructions. Both pictures have 243 distinct indices and
BIOS mode 13h. Different virtual clock rates change timer/disk-wait work; host
contention makes these concurrent wall times unsuitable for comparing CPU speed.

## Windows 95

`user_media_win95_stage1` is an ignored, local test. It requires both
`UNEMUPC_USER_WIN95_DIR` (the extracted WIN95 setup directory) and
`UNEMUPC_USER_DOS_FLOPPY` (a private 1.44 MB DOS boot floppy). Missing variables
cause an explicit skip. The optional `UNEMUPC_USER_WIN95_KEY` is never required
to launch setup. Run inside the devShell:

```sh
cargo test --offline -p machine-file --test user_media_win95 user_media_win95_stage1 -- --ignored --nocapture
```

Keep all inputs outside the checkout. The setup directory is read-only. The
floppy mounts read-only. `--win95` builds a 1015/16/63 disk, copies the source to
C:\WIN95, and generates C:\MSBATCH.INF. Both bases are fully SHA-256 identified
at runtime; their hashes are never printed. IDE writes use the existing sector
overlay interface with a journal beside the generated base. Neither the base
nor source media is rewritten. The random temporary directory is retained on
success and on a guest stop; its path is printed only locally. It holds private
media and journal data and must never be added to the repository. Delete it when
finished. Future publication of a new base must use a new file, never overwrite
the old one.

Stage 1 uses `generic-486-isa`, 80486DX with integrated FPU, 16 MiB RAM,
SeaBIOS plus SeaVGABIOS, primary IDE master, floppy A:, PS/2 mouse, and no sound.
It selects the no-CD-ROM option on the supplied OSR2 startup menu, then
waits for a decoded A: prompt and types
`C:\WIN95\SETUP /IS /IQ C:\MSBATCH.INF` through the existing emulated keyboard
injection seam. It ends at the first setup screen: a populated full-screen
text dialog with short setup identifiers, or BIOS mode 12h, 640x480 scanout,
at least three palette indices and 4096 pixels outside the dominant index.
No image, screen hash or commercial text is kept in the repository.
The fixed budgets are 200 million retired instructions before the command,
300 million after it, and a 600-million virtual-time ceiling for HLT waits.
Host elapsed time is diagnostic only. The machine runs in slices of 10,000
virtual units; traces are drained after every slice, and the screen is captured
and the budgets checked after every 100 slices (about one million instructions).

A clean stage or budget boundary finishes a journal generation. An execution
error checkpoints only completed sectors, preserving a diagnostic generation
without marking the session successfully finished. This is a disk checkpoint,
not a whole-machine snapshot: a later stage boots anew from the same immutable
base plus journal. `user_media_win95_stage2` continues the same setup run to
the restart setup requests after its file copy (§Windows 95 stage 2);
`user_media_win95_stage3` and `user_media_win95_stage4` boot the installed
system to the desktop, use the mouse and shut it down (§Windows 95 stages 3
and 4); `user_media_win95_stage5_vbe` moves the installed system onto the
Bochs VBE card with a VESA display driver (§Windows 95 stage 5);
`user_media_win95_stage6_demos` runs two game demos and the DirectX runtime's
setup on that desktop (§Windows 95 stage 6).

The stop report prints mode, CPL, CR0, CS:EIP, linear address, retired count,
a payload-free error category, per-device access counts, the last port access
(port, direction, size), command/register-write histograms (ATA, 8042
auxiliary, PIC ICW/OCW, PIT, DMA, FDC), PIC special-mask and poll requests, PIT
channel/mode counts, VGA indexed-register sets, and the delivery totals with
the kind, vector, saved address, error code and privilege/VM transition of the
latest deliveries. Trace rings are drained at every slice and overflow is an
error. Guest bytes stay out of the report: no instruction bytes, registers,
screen text or data-port payloads. Values written to command and control
registers are printed: ATA command, 8042 command and auxiliary-device bytes,
PIC and PIT control words, DMA registers, and for the floppy controller the
digital-output and data-rate registers plus the first byte of each command
(its parameter bytes are counted, not kept). ATA data-port values (1F0h and
170h) are also omitted from the retained port history. Synthetic tests compare all
port and delivery diagnostics for different payload bytes and registers. The
reports in this document contain only our observations, no media hashes,
product keys, commercial frame hashes or transcripts. CI must not set the
private-media variables.

### MSBATCH.INF evidence

**READ:** Microsoft Windows 95 Resource Kit, Appendix D,
[[Setup]](https://techshelps.github.io/MSDN/DNWIN95/HTML/S735E.HTM),
[[Network]](https://techshelps.github.io/MSDN/DNWIN95/HTML/S6869.HTM) and the
[sample script](https://techshelps.github.io/MSDN/DNWIN95/HTML/S7376.HTM).
The generator requests express installation to C:\WINDOWS, suppresses boot-disk
creation and the Pen Windows warning, selects full installation and GMT, sets
a generic name/organization, and specifies VGA, a VGA monitor and PS/2 mouse.
The sample spells the organization key `Org`. **MEASURED** (OSR2, stage 2):
setup skips its directory, setup-options, user-information, network and
startup-disk pages with this file, and its own log lists the batch settings it
applied (express, no startup disk, no verify, C:\WINDOWS). It writes the master
boot record and restarts by itself (its logged `MBR` and `Reboot` defaults).
The file has **no [Network] section**: an earlier version with `Display=0` and
empty `Clients=`/`Protocols=` made setup open its network-adapter selection
list after hardware detection, although detection found no adapter.
**ASSUMED:** the English display/monitor/mouse descriptions match its INF
database (what the first boot installs is the next stage's to check).

**READ:** the Resource Kit documents `ProductID`, and setup's own wizard program
reads `ProductID` from the batch file's [Setup] section (the name appears among
its strings; `ProductKey` does not). The generator therefore writes the key as
`ProductID`. **MEASURED** on the OSR2 OEM source: neither spelling, and neither
the full `xxxxx-OEM-xxxxxxx-xxxxx` form nor its 17 digits alone, gets past the
certificate-of-authenticity page. Setup presses Next by itself and shows its
refusal; with the full form under either spelling the refusal reports empty
boxes. The stage-2 runner therefore types the number (below).
Retail product IDs through the batch file remain **ASSUMED**. Invalid key
characters, including newlines, are refused without logging their value.
Synthetic tests check the key is present only in the on-disk generated file,
absent from builder stdout/stderr, omitted when unset, and never staged as
another host file.

**READ:** Resource Kit chapter 3,
[setup switches](https://bitsavers.trailing-edge.com/pdf/microsoft/resource_kits/Windows_95_Resource_Kit_1995.pdf),
distinguishes `/iq` for a DOS launch and `/is` for a Windows launch, both bypassing
a quick disk check. Microsoft KB Q129260,
[setup initialization](https://techshelps.github.io/MSDN/KB/Source/win95x/q129260.htm),
also describes `/is` as suppressing ScanDisk. The runner supplies both switches;
the narrower claim that `/iq` specifically skips cross-links is **ASSUMED**.

### Windows 95 recheck at the current pin

**MEASURED**, x86jit `f0785d5a`, shared runner with screen polling once per
100 slices: the unchanged stage-1 command and first-screen criterion pass.
With OSR2 source and the DOS 7.1 floppy, the no-CD option is chosen at
43,791,849 retired (12.6 s), the setup command is typed at 130,677,747
(42.5 s), and a populated 640x480 frame with three palette indices and BDA mode
12h is seen at 273,257,205 retired, 58–99 s after assembly across three runs
on the shared host (48–59 s in the stage-2 change's runs, also at x86jit
`75ef58a2`). The coarser polling
moves each boundary by up to one million instructions. At `8f23fdcd`, with
per-slice polling, the same screen was seen at 271,888,056 retired after
120.96 s. The earlier refusal below is historical at `4bf91c8d`. The product-key
prompt and the file copy are qualified by stage 2 below.

### Windows 95 stage 2: file copy to setup's restart

`user_media_win95_stage2` (ignored, local) needs `UNEMUPC_USER_WIN95_KEY` as
well and skips without it. It builds a fresh disk, boots the same floppy,
selects the same boot option and types the same setup command as stage 1, then
keeps the machine running through hardware detection and file copy:

```sh
cargo test --offline -p machine-file --test user_media_win95 user_media_win95_stage2 -- --ignored --nocapture
```

Setup still stops at three dialogs on the OSR2 OEM source. The runner answers
each once its frame has held, apart from at most 64 pixels (a blinking text
caret), for 30 million retired instructions with no ATA command at all. Setup's
own long phases behind a still frame keep reading the disk; a caret in a
focused text box would defeat an exact-frame test. The keys, in order:

1. Licence agreement: **Alt+Y** (its Yes button). No batch key accepts the
   OEM licence agreement.
2. Certificate-of-authenticity refusal: **ENTER** (the default Re-enter
   button). Setup presses Next on the certificate page by itself and refuses
   the empty number, because it takes no batch key for it (§MSBATCH.INF
   evidence).
3. Certificate page: the key's **digit groups typed back to back**, then
   **ENTER** (the default Next button). The page has one box per group and
   moves the focus to the next box when one is full, so a TAB would skip a
   box (**MEASURED** on a TAB-separated attempt). The runner reads the key
   from the variable and never logs it.

Every progress and findings line passes a guard that fails the run, without
printing the line, if it would carry the key in any case, with or without its
dashes, or its digit groups joined as they are typed
(`diagnostic_lines_carrying_the_product_key_are_withheld`). Single groups are
not checked, since five digits occur in ordinary retired counts. The retained
port history omits the values of the 8042 data port (60h), which carries the
typed digits as scancodes, as it already omits ATA data words
(`recent_port_history_hides_keyboard_data_values`).

Boundary: a guest reset request after the setup command whose last port
access is a write to the reset control register (CF9h), followed by a private
snapshot of the merged disk (base plus journal, read through the drive's
overlay) that holds `IO.SYS`, `MSDOS.SYS`, `COMMAND.COM`,
`WINDOWS\WIN.COM`, `WINDOWS\SYSTEM.DAT`, `WINDOWS\USER.DAT`,
`WINDOWS\SYSTEM\VMM32.VXD` and `WINDOWS\SYSTEM.INI`, a master boot record
with code (the builder writes none) and a volume boot record without the
builder's OEM name. Only booleans are printed. Any other restart path fails
the stage; none was observed. The stage then finishes the journal
generation, which a first-boot stage can mount. The budgets are 30 billion
retired instructions after the command, a 60-billion virtual-time ceiling and
150 million retired instructions without any ATA command.

The retained stage directory holds the product key: the generated
MSBATCH.INF is on its base image, and setup copies it into its working
directory on the disk, so the journal holds it too. Delete the directory
after use; never copy it into the repository or share it.

**MEASURED**, x86jit `f0785d5a`, Windows 95 OSR2 source, MS-DOS 7.1 boot
floppy, generic-486-isa / 80486DX / 16 MiB RAM / PS/2 mouse, test profile on
a shared host; retired counts and port counts were identical in the two full
test-profile runs (host time 2,657 s and 3,009 s), in a release-profile run at
x86jit `75ef58a2` (`cargo test --release`, 1,071 s, about 17 M instructions/s)
and in every partial run that reached a point:

| Point in setup | Retired instructions | Host elapsed |
| --- | ---: | ---: |
| No-CD boot option chosen | 43,791,849 | 9 s |
| Setup command typed | 130,677,747 | 28 s |
| Licence agreement held from 1,082,742,147; Alt+Y | 1,121,690,606 | 177 s |
| Certificate refusal held from 1,640,000,341; ENTER | 1,670,000,341 | 300 s |
| Certificate digits and ENTER | 1,703,927,562 | 307 s |
| Hardware detection, then "preparing to copy" (frames) | about 1.75–2.32 billion | — |
| File copy at 3% / 49% / 99% (frames) | about 2.70 / 8.50 / 17.83 billion | — |
| Reset request: boundary | 18,166,410,386 | 2,657 s (44 min) |

The reset request is made at CPL 0 by flat protected code at a firmware
address (F5E93h), and the last port access is a write to CF9h: setup hands
the restart to the BIOS, whose reset routine ends there. Setup's own path to
the BIOS is not recorded. At the boundary the snapshot holds all eight files,
the master boot record has code (the builder writes none) and the volume boot
record no longer carries the builder's OEM name: setup wrote both, as its
logged `MBR=1` default says. SETUPLOG.TXT and DETLOG.TXT exist; BOOTLOG.TXT
does not yet. Setup ran in real mode and in protected mode at CPL 3, never with paging or
V86: its front end is a Windows 3.1-style kernel, not the Windows 95 VMM.

Hardware detection (DETLOG.TXT, Plug and Play identifiers of its "Detected"
lines only): `*PNP0000` (PIC), `*PNP0100` (PIT), `*PNP0200` (DMA), `*PNP0301`
(keyboard controller), `*PNP0500` (serial port), `*PNP0600` (IDE controller),
`*PNP0700` (floppy controller), `*PNP0800` (speaker), `*PNP0900` (VGA),
`*PNP0B00` (RTC), `*PNP0C00` (Plug and Play BIOS), `*PNP0C01` (system board),
`*PNP0C04` (numeric coprocessor), `*PNP0C05` (APM BIOS), `*PNP0F0E` (PS/2-style
mouse). No parallel port, network adapter or sound card was detected; the
board has none of them in this machine file.

Per-device port summary for the whole stage (our counts):

| Device | Accesses | Command/register writes |
| --- | ---: | --- |
| ATA | 102,748,611 | READ SECTORS 20h: 4,616; WRITE SECTORS 30h: 17,607; IDENTIFY ECh: 1; IDENTIFY PACKET A1h: 2. No multiple-block or DMA commands |
| PIT | 58,838,451 | read-back D2h (latch counter 0): 19,612,816; counter 0 mode 2 (34h): 1. Counter 1 is never programmed |
| PIC | 136,927 | ICW1 11h once per controller (BIOS bases); non-specific EOI 20h: 21,624; specific EOI 61h: 42; OCW3 0Bh (read ISR) 57,496 master, 1 slave; 0Ah (read IRR) 3 + 2. No special mask mode, no poll, no re-initialisation |
| 8042 | 112,120 | command 60h: 54; AEh: 84; A7h/AAh/ABh/ADh: once each; D4h: 18. Auxiliary bytes: reset FFh ×5, ID F2h ×2, sample rate F3h ×3 (values 0Ah ×2, 28h), resolution E8h (03h), scaling E6h, enable F4h, disable F5h |
| FDC | 31,603 | READ DATA E6h: 827; SENSE INTERRUPT 08h: 232; SEEK 0Fh: 227; SPECIFY, RECALIBRATE and READ ID once each |
| DMA | 8,358 | channel 2 floppy transfers: 827 mode writes |
| VGA | 818,390 | indexed sets include CRTC 40h and graphics 0Fh/sequencer 06h, probes of extended registers the standard VGA lacks |

The 8042 auxiliary sequence is the mouse driver of setup's front end
initialising the PS/2 mouse. No device fault, CPU stop or wrong device answer
appeared: the stage needed no device or CPU change.

Where the time goes (**MEASURED** with `/usr/bin/sample`, 10 s during file
copy, about 7,000 active samples): the x86jit core about 79% (block-cache
hashing with the standard library's SipHash about 21%, debug IR verification
`verify_temp_defs` about 13%, lifting and interpretation the rest), screen
rendering 11%, allocation 8%, devices under 1%. Before the runner shared one
frame capture per poll between all screen checks, rendering was 37%. The
test profile keeps debug assertions; the release profile drops them and runs
the whole stage 2.5 times faster (1,071 s against 2,657 s, **MEASURED**), the
verification share presumably among the savings (not sampled). File copy alone takes about 15.8 billion retired
instructions, most of the stage.

### Windows 95 stages 3 and 4: first boots to the desktop

`user_media_win95_stage3` boots the disk setup leaves at its restart:
setup's first-boot phase, the desktop, the pointer, the Start menu and Shut
Down, ending in the firmware's APM power-off. `user_media_win95_stage4` boots
the generation stage 3 closed and runs the same desktop script again. Both
need the stage-2 variables, the product key included: the installed disk
holds the key, so the log guard stays armed. By default stage 3 runs stage 2
first and stage 4 runs stages 2 and 3 in the same directory. To start from a
retained directory instead, name it in `UNEMUPC_USER_WIN95_STAGE2_DIR` (for
stage 3) or `UNEMUPC_USER_WIN95_STAGE3_DIR` (for stage 4): the runner copies
its `data.img` and `ide.journal` into a new private directory beside the
builder's and boots the copy's last generation, leaving the original as it
was. If a stage run on the copy fails, the test deletes the copy; if it
passes, the copy is the stage's retained result. Like stage 2's, these
directories hold the product key on their disks: delete them after use.

```sh
cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_stage3 -- --ignored --nocapture
cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_stage4 -- --ignored --nocapture
```

The machine is stage 2's without its floppy drive, so the firmware boots C:.
Windows idles through the APM CPU Idle call, whose SeaBIOS routine halts with
interrupts enabled; the boot stages give the machine an unbounded idle limit,
so a halt waits for the next interrupt and only a halt with interrupts off
ends the run (**MEASURED**: without it, the first run ended at that HLT during
"Setting up hardware", 1,164,242,567 retired, at F8F84h in the protected
32-bit APM entry). The budgets are 25 billion retired instructions and a
50-billion virtual-time ceiling; virtual time counts the halted stretches.

Desktop, payload-free: a 640x480 frame that holds (apart from 64 pixels) for
40 million virtual-time units with no ATA command at all, after the run has
seen paging, a delivery that leaves V86 for ring 0 (the VMM running a V86
task) and a delivery that interrupts ring-3 protected code under paging (a
Windows application in the system VM), and whose shape is a desktop with a
taskbar: a row at least 90% white just above a bottom band at least 70%
light grey (the bar's raised edge and face), over an area at least 30% one
other colour. Setup's first-boot screens and dialogs leave the bottom rows to
their background bitmap. No text, frame hash or picture is kept. In stage 3 a
desktop counts only after the first-boot answer below has been given. The
test does not look inside the desktop: a message box open over it would
still pass detection.

Setup's first boot asks one thing the batch file cannot answer. Its last
item opens the Add Printer Wizard (the board has no printer port); once the
frame has held for 40 million units with the disk idle and without the
desktop's shape, the runner presses **ESC** (the wizard's Cancel). The time
zone, set to GMT by the batch file, is not asked. A frame that holds 400
million units with the disk idle and no answer left stops the stage. No
restart happens between file copy and the desktop: setup's first boot goes
straight on from hardware setup to its items and the desktop (with the
Welcome window open). A restart before the desktop would be followed only
when the board was asked for it (8042 command FEh, port 92h bit 0 or CF9h
bit 2) and is then listed as board-signalled; a reset request without one
of them, which is also how a processor shutdown (triple fault) ends, stops
the stage, as does any reset request after the desktop.

The desktop script, each step once the frame has held for 10 million units
after its last input. Each step must settle within a billion units of its
start, and the power-off must follow the last key within a billion units;
otherwise the stage stops with that step named. Pointer packets go through the PS/2 mouse
(`board.mouse = true`), each once the previous one has drained:

1. Twelve moves of (-60, -60) pin the pointer to the bottom-left corner.
2. Two moves of (+4, +4) back it onto the Start button.
3. Left button down, then up: the Start menu opens.
4. **U**, the Start menu's Shut Down access key: the Shut Down dialog.
5. **ENTER**: its default choice, shut down the computer.

Proof, from changed-pixel counts between the frames before and after each
step: the pointer leaves the centre box (316..352, 236..276) and appears in
the bottom-left box (0..48, 432..480) at step 1; the Start-menu region
(0..200, 160..450) changes by at least 10,000 pixels at step 3; at step 4 at
least 10,000 pixels change outside that region (the dialog opens over the
middle of the screen). The stage then passes when, after the last key, the
machine halts with interrupts off, in real mode, at a firmware address,
with software INT 15h as the last delivery (the APM power-off below), and
a private snapshot of the disk yields the registry's device tree. A reset
request never passes.

**MEASURED**, x86jit `75ef58a2`, same machine and media as stage 2,
`cargo test --release`, shared host (load average about 20 in the slower
runs); the counts were identical in every run that reached them (seven
stage-3 runs, three stage-4 runs). The stage 4 column was measured again
at x86jit `ca9120b1` with the disk's sector rate derived from its geometry
(1015/16/63, one sector time at 3600 rpm between read blocks): one
interpreter and one JIT run, identical counts. Those runs started from a
retained stage-3 disk that was produced at the earlier fixed 17-sector rate;
a fresh chain at the new rate writes a different disk, so its counts may
differ. The stage 3 column predates that change and still reflects the
earlier fixed 17-sector rate:

| Point | Stage 3 retired | Stage 4 retired |
| --- | ---: | ---: |
| Paging on (the VMM) | 390,994,536 | 91,752,172 |
| First V86 exit delivery | 394,766,773 | 95,542,837 |
| First ring-3 protected delivery | 482,056,827 | 154,792,536 |
| First 640x480 frame | 530,331,118 | 174,207,093 |
| "Setting up hardware" (frames) | about 0.6–1.2 billion | — |
| Setup's first-boot items (frames) | about 1.8–2.0 billion | — |
| Add Printer Wizard held; ESC | 2,090,490,562 | — |
| Settled desktop | 2,204,930,207 | 266,696,226 |
| Shut Down's ENTER | 2,210,809,695 | 270,893,979 |
| APM power-off halt: boundary | 2,227,119,752 | 278,659,108 |
| Host time to the boundary | 568–922 s | 29 s (JIT), 40 s (interpreter) |

Stage 3's step changes: pointer 105 pixels in the centre box and 1 in the
corner (the hot spot alone at 0,479), then 541 in the corner box as the arrow
backs off it; the click changes 38,442 pixels in the Start-menu region
(51,162 in all); U changes 185,240 (the dialog over a shaded screen).

Shutdown: Windows leaves protected mode, sets mode 13h for its shutdown
picture and calls the APM BIOS through the real-mode INT 15h interface (the
last delivery is software INT 15h); SeaBIOS's power-off routine halts with
interrupts off at F000:C7C0. The PIC is back at the BIOS vector bases with
special mask mode reset (OCW3 4Ah on both controllers). The halt in the
firmware with interrupts off is the APM path; no reset is used.

IDE path: protected mode. The boot log records ESDI_506.PDR initialising and
its init success, no ESDI_506 failure; IOS.LOG lists only DOS units 00 and 01
(the floppy units A: and B:, the drive being absent) as going through
real-mode drivers, not C:; and the registry enumerates the disk under the
ESDI_506 enumerator (`ESDI\GENERIC_IDE__DISK_TYPE47_`). The driver issues
IDENTIFY (ECh) three times, IDENTIFY PACKET (A1h) twice, INITIALIZE DEVICE
PARAMETERS (91h) and READ VERIFY (40h) once each, then only READ SECTORS
(20h) and WRITE SECTORS (30h), PIO with an interrupt per sector; no SET
MULTIPLE, READ/WRITE MULTIPLE or DMA command. The boot log's other failures are of components that have
nothing to drive here: the floppy driver HSFLOP.PDR (no floppy drive), the
printer-port VxD VPD, VSHARE and SDVXD; the first boot also logs a font
failure for MARLETT.TTF that the second does not. SYSTEM.DA0 (the registry
backup made at a successful start) exists after either stage; SYSTEM.1ST
does not.

What Device Manager lists (the registry's `Enum` keys, enumerator and device
identifier only; both stages agree): `Root\*PNP0000` (PIC),
`Root\*PNP0100` (PIT), `Root\*PNP0200` (DMA), `Root\*PNP0301` (keyboard
controller), `Root\*PNP0500` (serial port), `Root\*PNP0600` (IDE
controller), `Root\*PNP0700` (floppy controller), `Root\*PNP0800`
(speaker), `Root\*PNP0900` (VGA), `Root\*PNP0B00` (RTC), `Root\*PNP0C00`
(Plug and Play BIOS), `Root\*PNP0C01` (system board), `Root\*PNP0C04`
(coprocessor), `Root\*PNP0C05` (APM), `Root\*PNP0F0E` (PS/2 mouse),
`ESDI\GENERIC_IDE__DISK_TYPE47_` (the disk), `Monitor\Default_Monitor`
and `HTREE\RESERVED`. These are the stage-2 detection's identifiers,
installed; nothing new was enumerated.

Port summary for stage 3 (our counts, whole stage):

| Device | Accesses | Command/register writes |
| --- | ---: | --- |
| ATA | 30,280,611 | READ SECTORS 20h: 6,978; WRITE SECTORS 30h: 5,328; IDENTIFY ECh: 3; IDENTIFY PACKET A1h: 2; INITIALIZE DEVICE PARAMETERS 91h: 1; READ VERIFY 40h: 1 |
| PIT | 7,549,727 | read-back D2h: 2,481,506; latch counter 0 (00h): 35,578; counter 0 mode 2 (34h): 2; mode 3 (36h): 1 at shutdown. Counter 1 is never programmed |
| PIC | 514,508 | ICW1 11h three times per controller (BIOS, VPICD at 50h/58h, back to 08h/70h at shutdown); OCW3 6Bh (set special mask) once per controller, then specific EOIs 60h–62h (master) and 64h/66h (slave), IRR reads 0Ah; OCW3 4Ah resets the mode at shutdown. Non-specific EOI 20h: 447, five of them after the first special-mask write. No poll |
| 8042 | 18,643 | command 60h: 39; ADh/AEh: 6 each; D4h: 12; A7h/AAh/ABh, 20h once each. Auxiliary bytes: reset FFh ×3, ID F2h, sample rate F3h ×2 (0Ah, 28h), resolution E8h (03h), scaling E6h, enable F4h |
| VGA | 7,742,346 | the standard register set; no extended-register probes after setup |
| DMA | 48 | the firmware's initialisation only; no transfers |

VPICD, the Windows 95 interrupt controller driver, programs the 8259 as
Windows 3.1's did: re-initialisation at 50h/58h, special mask mode set once
per controller, then only specific EOIs and IRR reads, with the masks
toggled around each interrupt: the slave's IRQ14 line (IMR 8Eh/CEh, the
disk) about 80,000 times, the master's IRQ0 (B8h/B9h) about 10,800. Port 61h's refresh bit was never waited on; no device fault, CPU
stop or wrong device answer appeared, and no device or CPU change was needed.

Where the time goes: stage 3 runs at about 3–5 million instructions per
second in its paged phases (17 M/s in stage 2's unpaged ones). **MEASURED**
with `/usr/bin/sample`, 10 s during "Setting up hardware" (6,703 active
samples, self time): the x86jit core takes all but about 5%: its paging
translation 16%, the interpreter 14%, instruction decoding (iced) 11%,
lifting 9%, its proof map 3%, other core code 14%, and the allocation (16%)
and memory copies (12%) its paged path makes; screen capture and devices
under 1%. Paged guest code is decoded and lifted again at each execution
instead of running from a cached block: a CPU-side cost, for x86jit.

`UNEMUPC_PRIVATE_FRAMES=1` makes each boot stage write its graphics frames
(indexed or direct-colour) as BMP files into `frames/` inside its private stage directory (created with
mode 0700), every 200 million retired instructions and at each runner event
(a held dialog, the desktop, each script step). A failed write is logged
and the stage goes on. The pictures show the commercial screens: they are a
local diagnostic only, deleted with the directory, never to be committed or
shared.

The snapshot reader passes `MTOOLS_SKIP_CHECK=1` to mtools. Windows 95 keeps
two volume flags in the second entry of the FAT16 volume's first FAT (bit
15: shut down cleanly, bit 14: no disk error), clears the first while the
volume is mounted, and mtools refuses a FAT whose second entry is not all
ones. The boot stages print both flags as booleans from the snapshot:
**MEASURED**, after the power-off of stages 3 and 4 both are set; the earlier
snapshots that mtools refused were taken with Windows still running.

### Windows 95 stage 5: the VESA driver on the Bochs VBE card

`user_media_win95_stage5_vbe` starts from the installed system of stage 4,
swaps the display card for the Bochs VBE card of
`machines/generic-486-seabios-vbe.toml` (16 MiB, with its SeaVGABIOS Bochs
build, `seavgabios-1.17.0-unemu4-bochs`), installs the VMDisp9x VESA display
driver and brings the desktop up at 640x480 in 16-bit colour, then, after a
restart, at 800x600 in 32-bit colour. It needs the stage-4 variables plus
`UNEMUPC_USER_VMDISP9X_DIR`, the directory of the driver's unpacked 2D
package (MIT). The package used is upstream's VMDisp9x `v1.2025.0.119` 2D
package (release `1.2025.0.119b`) with one file replaced: `vesamini.vxd`
(upstream SHA-256
`3a8fec2ad24e2c9b6c0a44e3d616a227d6b974d407d4ee16d33d88c3ca9d803a`) by the
build from the unemu fork, <https://github.com/unemu-org/vmdisp9x> tag
`v1.2025.0.119-unemu1` (commit `93ffa04`): 26,403 bytes, SHA-256
`76d7bef32d526c2e1ff47aea3be44d6fad457672a4c35b6bd3d477aab8b418b4`. That
release ships the whole package ready to unpack,
`vmdisp9x-1.2025.0.119-unemu1-driver-2d.zip` (SHA-256
`474def1a5b06f4d2b5e3efffdbfe0879b5eb08723dfa21f05806f48a11ceb9df`). The
fork's `unemu/BUILD.md` pins the toolchain (Open Watcom v2 from nixpkgs)
and `unemu/build.sh` rebuilds that file byte for byte and checks its hash;
see the DOS-window finding below for what the fork changes. Every other file
of the package is upstream's. Without that variable the
test skips. The fork's later release `v1.2025.0.119-unemu5` keeps that
`vesamini.vxd` and adds the licence notices of the parts the package
carries. It is published as an open installation diskette:
`unemu/media/ibm-pc/vmdisp9x:1.2025.0.119-unemu5-r1` (alias
`:1.2025.0.119-unemu5`, manifest SHA-256
`fa9d5fb61f4b8c39f3ec14637ed56442c9a1dc43bd7b8a0664e6df31a5cefec9`) holds
the 1.44M floppy image `vmdisp9x.img` (volume label `VMDISP9X`, SHA-256
`29f9cc29aabb2d79e9819059954a53cf3f25de3de30e5126b088227641c1778c`), licence
expression `MIT AND MIT-0 AND LicenseRef-SGI-B-2.0 AND Unlicense`. The
maintainer installed the driver from that diskette in drive A: (Display
properties, Settings, Advanced, Adapter, Change, Have Disk) on the Windows 95
OSR2 system with the Bochs VBE card, and Quake then ran from an MS-DOS
Prompt window (2026-12-07, JIT). This test still reads the unpacked package
directory. It starts from a copy of the first retained directory it is
given: `UNEMUPC_USER_WIN95_STAGE4_DIR` (stage 4's result); else
`UNEMUPC_USER_WIN95_STAGE3_DIR`, after which it runs stage 4; else
`UNEMUPC_USER_WIN95_STAGE2_DIR`, after which it runs stages 3 and 4; else
it builds the disk and runs stages 2 to 4 from scratch.

```sh
cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_stage5_vbe -- --ignored --nocapture
UNEMUPC_PROBE_ENGINE=jit cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_stage5_vbe -- --ignored --nocapture
```

`UNEMUPC_PROBE_ENGINE=jit` runs the stages assembled by
`tests/support/windows.rs` (the Windows 95 and Windows 3.1 stages) on the
x86jit Cranelift JIT instead of the interpreter; the other user-media tests
ignore it.

The machine is stage 4's with the VBE card and its video BIOS in place of
the standard VGA, and with a floppy drive. The runner builds a 1.44 MB FAT12
floppy in the stage directory with mtools: the driver files the package's
INF copies for its VESA section (`vesamini.drv`, `vesamini.vxd`,
`vmhal9x.dll`, `vmdisp9x.dll`, `vmhal486.dll`), the INF itself, and the
runner's own batch files, registry files, a WIN.INI `[Desktop]` section and
a 256x192 24-bit gradient bitmap as a centred wallpaper. The floppy's boot
signature is cleared, so SeaBIOS (which boots a floppy only with one) goes
on to C:; DOS reads the volume regardless. The image depends only on the
files: mtools runs with a fixed volume serial number (`mformat -N`), every
file is copied with its modification time set to 1 January 1980 00:00 UTC
(`mcopy -m`), and the child's environment drops the product key and every
`MTOOLS*` variable and sets `SOURCE_DATE_EPOCH`, `TZ=UTC` and `LC_ALL`; a
unit test builds it twice from a synthetic package and compares the
bytes. The release's own floppy image is not used.

Install method: no Windows dialog is involved. Each round presses **F8** at
"Starting Windows 95", takes the startup menu's "Command prompt only" item
and types a batch file at `C:\>`:

1. `A:\UMVBE16`: copies the driver files to `C:\WINDOWS\SYSTEM` and the INF
   to `C:\WINDOWS\INF\OEM0.INF`, puts the wallpaper section in front of
   WIN.INI, and imports with the real-mode `REGEDIT /L: /R:` what the
   display class installer would write for the INF's VESA section on the
   one display adapter (driver key `Display\0000`): the driver description
   and source, `DEFAULT\drv=vesamini.drv`, `DEFAULT\minivdd=vesamini.vxd`,
   the 4-bit mode kept on `vga.drv`, mode keys for 8/16/24/32 bits at
   640x480, 800x600 and 1024x768, and the hardware profile's
   `Display\Settings` at 16 bits, 640,480. `SYSTEM.INI` already names
   `pnpdrvr.drv`, so it is left alone. The batch file prints a marker only
   when every copied file is there.
2. `A:\UMVBE32`: imports `Display\Settings` at 32 bits, 800,600.

The driver's mode list is the INF's wired one; `vesamode.exe` was not
needed. **Ctrl+Alt+Del** then restarts the board (SeaBIOS's keyboard
handler, through CF9h) and Windows starts normally.

A desktop counts as in Windows 95 stage 4 (a held frame of the taskbar's
shape at any resolution, 40 million units without a disk command, under
paging), and must then be a direct-colour frame of the round's size with
the DISPI registers, read through the card's host handle without a guest
access, showing ENABLE bit 0 and the round's XRES, YRES and BPP. **ESC**
closes the Welcome window over the wallpaper; the settled frame after it
must show more than 256 distinct colours, in all and inside the wallpaper.
No frame hash or screen text is kept. In the first round MS-DOS Prompt
opens and closes next: **Ctrl+Esc** (Start menu), **R** (Run), `command`
**ENTER**, once the DOS session's window is up `dir c:\windows` **ENTER**,
which fills the window and scrolls it, then `exit` **ENTER**. The
window counts as up when a held frame differs from the desktop before the
Start menu in at least 10,000 pixels and the CPU spent at least half of
that frame's hold halted (Windows halts through the APM CPU Idle call only
when every virtual machine waits; virtual time beyond the retired
instructions is halted time). It counts as closed when a held frame
differs from that desktop in fewer than a tenth of the pixels the window
changed. Each of the two waits ends at the step deadline. The closed
desktop must then differ from the desktop before the Start menu in at most
64 pixels above the taskbar (its bottom 28 rows, whose clock may move on):
Windows repaints what the window covered, so only output drawn outside the
window can stay (see the smear finding below). Then **Ctrl+Esc**
(Start menu), **U** (Shut Down), **R** (Restart) or, in the last round,
**S** (Shut down), and **ENTER**. Each step must change at least 10,000
pixels for the Welcome window, the Start menu and the Shut Down dialog.

**MEASURED**, x86jit `165a2340`, release profile, shared host, SeaBIOS
fork release `v1.17.0-unemu4` (`seabios-1.17.0-unemu3-isa`,
`seavgabios-1.17.0-unemu4-bochs`), ATA read-block wait derived from the
disk's geometry: identical milestones, retired and virtual counts and
findings on the interpreter and on the JIT (one run each, 231 s and 180 s
of host time). The runs started from a retained stage-4 directory that was
produced at the earlier fixed 17-sector rate; a fresh chain at the new rate
writes a different disk, so its counts may differ.

| Point | Retired instructions |
| --- | ---: |
| Round 1: F8 at the boot message | 13,697,808 |
| Startup menu, item 5 | 14,675,610 |
| `C:\>`: batch file typed | 23,195,303 |
| Batch marker: Ctrl+Alt+Del | 32,354,573 |
| Board restart (CF9h) | 32,394,265 |
| DISPI enabled, 640x480x16 | 288,130,037 |
| Settled desktop | 807,453,515 |
| ESC settled | 808,574,857 |
| MS-DOS Prompt: Ctrl+Esc; R settled | 812,391,148; 818,634,872 |
| `command` ENTER: window up (97% halted) | 851,076,327 |
| `dir c:\windows` ENTER settled | 916,111,330 |
| `exit` ENTER: window closed (25 pixels off the desktop, none above the taskbar) | 919,657,899 |
| Ctrl+Esc; U settled | 923,169,225; 929,752,914 |
| R settled, ENTER | 930,976,073 |
| DISPI disabled | 933,854,138 |
| Exit stalled; runner's board reset | 1,266,816,169 |
| Round 2: firmware's own restart (CF9h) | 1,266,818,918 |
| F8 | 1,280,426,726 |
| Batch marker: Ctrl+Alt+Del; board restart | 1,290,826,556; 1,290,866,379 |
| DISPI enabled, 800x600x32 | 2,587,511,432 |
| Settled desktop | 2,682,608,441 |
| ESC settled | 2,683,767,273 |
| S settled, ENTER | 2,696,833,889 |
| DISPI disabled | 2,699,147,647 |
| Exit stalled: boundary | 2,999,113,885 |

The DOS session's window differs from the desktop in 129,755 pixels, and
the 25 pixels left after `exit` are the taskbar clock. The earlier tables,
at x86jit `dd431658` with the `v1.17.0-unemu2` BIOS and without MS-DOS
Prompt, at `ca9120b1` with the fixed 17-sector rate, and at `c560a856`
with the `v1.17.0-unemu3` BIOS (settled desktops at 806,773,799 and
2,618,451,038; the window then differed from the desktop in 132,797 pixels
and left 1,961 behind), agreed between the engines too. The new video BIOS
moves the counts from the board restart on: 139 fewer at the restart and
2,192 fewer at the first DISPI mode set. Before the geometry-derived ATA wait, at
`ca9120b1` (one JIT run each), the `v1.17.0-unemu2` and `v1.17.0-unemu3`
BIOSes agreed up to the first batch file's marker and differed from the
board restart on: by 1 at the restart, by 51 at the DISPI mode set, and by
509,760 at the settled desktop, which the runner then saw one screen poll
(a million units) earlier.

DISPI at the first desktop: XRES 640, YRES 480, BPP 16, ENABLE C1h
(enabled, linear framebuffer, keep memory), VIRT_WIDTH 640, VIRT_HEIGHT
13107, offsets 0; the frame without the Welcome window shows 3,372 distinct
colours, 3,360 of them inside the wallpaper. At the second: 800, 600, 32,
ENABLE C1h, VIRT_WIDTH 800, VIRT_HEIGHT 5242, offsets 0; 49,061 colours,
49,047 inside the wallpaper. The driver sets its modes through the video
BIOS's VBE function 4F02h (SeaVGABIOS logs `VBE mode set: c111` on COM1 for
the first: mode 111h with the linear framebuffer and memory kept). Every
DISPI data write was a byte cycle at 1CFh with its high byte at the 1D0h
alias, to indices 0–5, 8 and 9 only; the depths written were 8, 15, 16, 24
and 32, plus 4 at each POST (SeaVGABIOS's probe of the planar depth, which
the card refuses by design). No index past Y_OFFSET was written, and no
access reached a port of a display adapter outside 3B0h–3DFh and
1CEh–1D0h. No CPU fault or stop occurred.

**Exit stall (driver).** With the VESA driver, Shut Down and Restart both
stop after Windows has switched the card back to VGA text mode through INT
10h AH=00h (SeaVGABIOS logs `set VGA mode 3`, DISPI is disabled): the VMM
then spins in protected mode, no disk command follows and the volume stays
marked as in use. The framebuffer still holds the dimmed desktop with the
hourglass. One keypress during the stall moves Windows on to its normal
APM idle, still in protected mode and without restarting. With the
standard VGA driver on the same card and video BIOS, Restart (board
restart through CF9h) and Shut Down (APM power-off) both complete; nor did
it matter whether Windows had been started with WIN from the command
prompt or by a normal boot, or whether `HKLM\Software\vmdisp9x\vesa
DosWindowSetMode` was 1. The upstream tracker has no report of it. So the
runner treats Windows' exit as stalled once, after the last key, every
poll has shown a text frame with DISPI disabled for 300 million units,
counted from the first such poll or the last disk command, whichever is
later: after the first round it resets the board itself
(SeaBIOS then restarts it once more through CF9h), after the last the stage
ends there. The second round's normal boot therefore runs ScanDisk on the
volume left in use before Windows starts: paging comes on between 1.07
and 1.32 billion retired instructions after the board restart
(**MEASURED**: its log on C: reports the check with no problems found).

**MS-DOS Prompt hang (firmware serial console), fixed.** **MEASURED**,
x86jit `ca9120b1`, with a local probe that is not kept, on the
`v1.17.0-unemu2` BIOS: on the first round's desktop, Ctrl+Esc, R and
`command` ENTER started MS-DOS Prompt, and the desktop stopped reacting.
The new DOS VM's timer interrupt reaches SeaBIOS's INT 08h handler in V86
mode, and that handler polls the serial console for input
(`sercon_check_event`, `src/sercon.c`). The poll's first line-status read
was not FFh, so the port counted as present. Every read after it returned
FFh, the value Windows' COM port virtualization gives a VM that does not
own the port, and the read loop `while (inb(LSR) & 1)` never ended. Each
`IN` faulted to the VMM: about 3,100 #GP per million instructions, with no
physical COM1 access, no disk command and no idle. The interpreter and the
JIT agreed. Controls: with fw_cfg's `etc/sercon-port` left out, so SeaBIOS
has no serial console, the DOS VM started, Windows went idle and `exit`
closed the window; on the stage-4 machine (standard VGA card and driver,
serial console on), MS-DOS Prompt worked too, and the DOS VM read COM1
from the device (line status 60h). **INFERRED**: with the VESA driver
loaded, Windows has given COM1 to another VM; the driver's own video BIOS
calls pass through the serial console's INT 10h hook, which writes to
COM1. The fork's `v1.17.0-unemu3` stops the read loop when line status
reads FFh and reads at most one receive buffer (16 bytes) per call, so the
handler always returns. With it, the stage's MS-DOS Prompt step passes on
both engines (table above). The same step on the `v1.17.0-unemu2` BIOS
fails (**MEASURED**, one JIT run at `ca9120b1`, before the
geometry-derived ATA wait): after `command` ENTER no held frame shows the
window with the CPU idle, and the step stops at its deadline of a billion
units, with the whole stage failing.

**MS-DOS Prompt output smeared the desktop (video BIOS), fixed in
`v1.17.0-unemu4`.** **MEASURED** on the `v1.17.0-unemu3` BIOS,
x86jit `165a2340`, release profile, with a local probe that is not kept
(`dir` typed three times before `exit`), in round 1 (640x480, 16-bit) and
round 2 (800x600, 32-bit): from `command` on, and more with each `dir`, the
session's text also appears outside its window, in 8x16 character cells on
black on a grid of 80 columns from the screen's top-left corner; scrolling
copies the mouse pointer up the screen in a column, and the text stays
after `exit` (106,461 pixels above the taskbar differ from the desktop in
round 1). The interpreter and the JIT showed the same frame at every
screen poll (1,123 polls) with the same counts and interrupt deliveries,
so the CPU engine is not the cause.

Cause (**MEASURED**): inside the DOS session the standard BIOS data area
mode byte (0449h) reads 03h, but the bytes at 04B9h–04BDh, where
SeaVGABIOS keeps the mode it last set and from which it finds the current
mode (`get_current_mode`), hold the desktop's VBE mode 111h with the linear
framebuffer flag, the same in the session as on the desktop: Windows keeps
the standard video fields per virtual machine, not these. Upstream's VESA
driver, the one measured here, drops the session's INT 10h mode sets
(VMDisp9x readme, "DOS in window"; registry value `DosWindowSetMode` 0 by
default), so the BIOS never switches; the fork's driver now lets them
through on this card (see the DOS-window finding below). Each INT 10h AH=0Eh teletype call from the session is then
followed by many INT 15h AH=87h block moves, SeaVGABIOS's way of writing a
direct-colour framebuffer from real mode, which Windows performs on
physical memory: the characters land in the card's framebuffer at
E0000000h, on the desktop. Every character costs several block moves
through the VMM, which matches the slow frame rate in the viewer. The
card's A0000h window and linear framebuffer are not involved beyond
receiving those writes. **INFERRED**: the 1,961 pixels left after `exit`
in the `c560a856` measurement were the first lines of the session's output
drawn left of its window.

Control (**MEASURED**, a local build not kept): SeaVGABIOS's Bochs build
from the `v1.17.0-unemu3` source tree, which rebuilt the published ROM byte
for byte, then changed so that `get_current_mode` returns the mode in
0449h whenever that byte holds a standard mode that differs from the
recorded one. With it the output stays inside the window, no INT 15h block
move occurs, after `exit` only the taskbar clock differs from the desktop
(25 pixels in round 1, none in round 2), and the whole stage passes, with
identical counts on both engines. The fork took that change unchanged as
its fifth fix: release `v1.17.0-unemu4` builds exactly that Bochs ROM
(`080a46fa…`), and the standard-VGA ROM changes with it. On the pinned
`v1.17.0-unemu4` ROMs the stage passes on both engines (table above). On
the `v1.17.0-unemu3` ROMs the stage now fails, as it should: after
`dir c:\windows` 255,310 pixels above the taskbar differ from the desktop,
the window never counts as closed, and the step stops at its deadline
(**MEASURED**, interpreter).

**Graphics programs started in a DOS window (driver), fixed in the
fork.** Upstream's VESA build drops INT 10h AH=00h and AX=4F02h from DOS
virtual machines while the desktop is in a VESA mode (`DosWindowSetMode` 0
by default), so a DOS graphics program started in a window kept running
unseen on the desktop. Setting `DosWindowSetMode` to 1 let the mode set
through and Windows' VDD switched the window to full screen, but the
VESA build did not trap ports 1CEh/1CFh: SeaVGABIOS's mode set for a
standard mode writes DISPI ENABLE=0, which then reached the card from the
window's virtual machine and left the desktop garbled while the window was
open (**MEASURED** with an earlier local probe, not kept). The fork's `vesamini.vxd` reads the DISPI ID register at init. When it
answers B0C0h–B0C5h, it installs the same 1CEh/1CFh handlers as upstream's
QEMU build (while Windows owns the screen, a DISPI access from any other
virtual machine is dropped; a full-screen one keeps physical access),
registers the mini-VDD callbacks that switch those traps on and off, and,
once both handlers are installed, makes `DosWindowSetMode` default to 1. A
registry value still overrides that default, and other cards keep the
upstream behaviour.

**MEASURED** with a local probe that is not kept, x86jit `a0a8aae4`, on a
copy of an installed Windows 95 OSR2 system on a 486DX2-66 class machine
with the Bochs VBE card (desktop 800x600 at 8 bits per pixel) and the fork's
`vesamini.vxd` (`76d7bef3…`), JIT: with MS-DOS Prompt open in a window and
idle, DISPI stays enabled in the desktop mode and the desktop is intact. A
project-made program that sets mode 13h through INT 10h, draws 16 colour
bands and waits for a key, started in the window, makes Windows switch to
full screen by itself and shows all 16 bands with DISPI disabled; after the
key it sets mode 3 and Windows returns to the window by itself, with DISPI
enabled and the desktop intact. Alt+Enter to full screen and back leaves
the desktop intact with DISPI enabled, and Alt+Enter before starting the
program works too. The interpreter gave the same results, and Quake 1.06
shareware (`-nosound -nocdaudio`) started in the window played full screen
and returned to the window when it quit (both on the fork's first build of
the fix, `4605d280…`, which lacked the trap callbacks and the
install-failure check). With upstream's `vesamini.vxd` on the same disk, the
program's mode set is dropped and the frame stays on the desktop.

With the fork's `vesamini.vxd` (`76d7bef3…`) in the package, this stage
passes on both engines with identical milestones (**MEASURED**, x86jit
`a0a8aae4`, release profile, resumed from a retained stage-4 directory):
settled desktops at 807,326,070 and 1,410,347,069 retired, and after `exit`
the desktop differs in 25 pixels, none above the taskbar. The MS-DOS Prompt
text output costs more than with upstream's file in the same setup: the
`dir c:\windows` step retired 172,014,316 instructions (853,209,656 to
1,025,223,972) against 57,231,640 (849,674,362 to 906,906,002). The cause
is not measured.

**The exit stall has another cause.** **MEASURED**: with the serial console
off, both exits still stall. During the stall, the only interrupt
delivered is IRQ 0, at the timer's rate. The VMM runs ring-0 code without
halting. Every fourth tick reaches the BIOS INT 08h handler in V86 mode
(INT 1Ch, then the EOI), and the System VM runs briefly in ring 3. No port
is accessed apart from the PIC, the PIT and that EOI. The VGA registers
are left set up for plane-2 (font) access: sequencer map mask 04h,
graphics read map 2, and memory map A0000h with odd/even (GR6 06h). The
switch to text mode never finished it, and the text planes show a blank
screen. The cause is not known yet.

VGA sanity on the VBE board (**MEASURED**, a local probe not kept): the
project-owned `seabios-int10` program leaves identical frames on
`generic-486-seabios.toml` and `generic-486-seabios-vbe.toml` with DISPI
disabled: the mode 3 text screen and the mode 13h pattern hash to the
generic 486 golden values (`31c39840…` and `825d409a…`); only the retired
count differs with the video BIOS build (11,102,858 against 11,154,276).

The stage's result (`data.img` and `ide.journal`, journal generation 4
added to stage 4's three) holds the product key like the earlier ones. A local
machine file for the viewer can extend
`machines/generic-486-seabios-vbe.toml` with `board.mouse = true`, an
`fdc-765` card and the IDE master on a copy of that pair (under
`machines/local/`, which is ignored).

### Windows 95 stage 6: DirectX game demos

`user_media_win95_stage6_demos` runs two game demos and the DirectX
runtime's setup on the stage-5 system: Earthworm Jim's Windows 95 demo
(1996, a DOS self-extracting archive) and the Doom95 shareware release with
the DirectX runtime it ships. It needs the stage-5 variables plus
`UNEMUPC_USER_WIN95_DEMOS_DIR`, a directory holding `DOOM95/` (with
`DIRECTX/DXSETUP.EXE`) and `EWJDEMO.EXE`, read only. Without that variable
the test skips. It starts from a copy of `UNEMUPC_USER_WIN95_STAGE5_DIR`
(stage 5's result) when that is set, else it runs stage 5 first, the same
way stage 5 resumes from the earlier stages.

```sh
cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_stage6_demos -- --ignored --nocapture
UNEMUPC_PROBE_ENGINE=jit cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_stage6_demos -- --ignored --nocapture
```

The machine is stage 5's with the floppy drive removed and a demos disk as
the IDE primary slave (D:). The runner builds that disk in the stage
directory with `scripts/user-media-disk.sh --source <dir> --target DEMOS
--size-mib 64 --heads 16 --sectors 63` plus four files of its own in the
root (two batch files that start each game from its directory, the
desktop-mode registry file and the unpacking batch file). The builder runs
mtools on a fixed clock, so the disk is the same from run to run (a unit
test builds it twice, 2.1 s apart, from a synthetic directory and compares
the bytes). The disk's guest writes stay in memory; the image is
deleted when the stage ends, whether it passed or failed. The runner also reads COM1, where SeaVGABIOS logs its
mode sets, and keeps only those lines' modes as milestones (`VBE mode set`,
`set VGA mode`); the rest of the serial stream, which mirrors the text
screen, is dropped.

First boot: **F8** at "Starting Windows 95", the startup menu's
command-prompt item and `D:\UMDEMO`, which imports `Display\Settings` at
16 bits, 640,480 with the real-mode registry editor (stage 5 left the
system at 800x600 in 32-bit colour), then unpacks the archive into `D:\EWJ`
and the archive it holds there, and prints a marker when the game's
executable is there. **Ctrl+Alt+Del** restarts the board and Windows starts
normally. The desktop must settle in 640x480x16 through DISPI, as in stage
5. The steps on it, each started when the one before has ended:

| Step | Keys | Ends when |
| --- | --- | --- |
| Close the Welcome window | ESC | the frame holds 10 million units, the disk idle |
| Earthworm Jim | Ctrl+Esc, R, `d:\umewj` ENTER | the frame holds 40 million units, the disk idle |
| Its message box | ENTER | 300 million units measured (the title screen animates) |
| Start the game | ENTER | 1,000 million units measured |
| Close it | Alt+F4 | held 40 million units |
| DirectX setup | Ctrl+Esc, R, `d:\demos\doom95\directx\dxsetup` ENTER | held 40 million units |
| The setup window's first button | ENTER | held 40 million units |
| Its result box | ENTER | held 10 million units |
| Close the setup window | Alt+F4 | held 10 million units |
| Doom95 | Ctrl+Esc, R, `d:\umdoom` ENTER (`doom95 -nosound -nomusic -timedemo demo1`) | held 40 million units |
| The launcher's default button | ENTER | 1,000 million units measured |

Every step reports the pixels changed since it began, the screen polls (one
per million units) whose graphics frame changed, the halted share of its
virtual time, the retired instructions by regime (real, V86, ring 0, ring
3; sampled per run slice of ten thousand units, each slice counting for the
regime the CPU is in when it ends), the device accesses, the primary
channel's read commands to the demos disk and write commands to C: (by the
drive/head register's drive bit), and the interrupt and exception
deliveries; a measured step
also reports the host rate every 250 million retired, the non-zero bytes of
the four VGA planes and of the visible DISPI framebuffer, and at its end the
eight code addresses most run slices ended at. DISPI mode changes, the VGA
layout registers (miscellaneous output, sequencer 1, 2 and 4, graphics 5 and
6, CRTC 1, 12h, 9, 13h, 14h, 17h, attribute 10h) and the firmware's mode
sets are milestones. A game is judged on the later half of its measured
step, after its start key's own transition and any mode switch: it counts
as running when at least one graphics poll per guest second changed there,
as stalled when fewer did while the CPU never halted (a text frame never
counts as a change), and as idle otherwise. The stage passes when every
step ended without a CPU stop; DirectX setup ran, which takes all of: its
start read the demos disk and ended on a frame that differs from the
desktop before the Start menu in at least 10,000 pixels, its first button
read the demos disk and changed the frame by at least 10,000 pixels, and C:
was written from that step to the setup window's closing; the DISPI
registers still showed the desktop mode once the setup window had closed;
and the registry still names `vesamini.drv`. Each game's outcome is
recorded, not required; a failed run names the criteria it missed.
Guest time is the board's nominal rate: 33 MHz at an assumed two clocks per
instruction, 16.5 million units a second; "guest speed" is guest seconds
per host second.

**MEASURED**, x86jit `165a2340`, release profile, shared host, from a fresh
stage-5 result: identical milestones and retired counts on the interpreter
and the JIT (268 s and 215 s of host time for the whole test).

| Point | Retired instructions |
| --- | ---: |
| F8 at the boot message | 12,696,402 |
| `D:\UMDEMO` typed | 20,210,123 |
| Batch marker (both archives unpacked): Ctrl+Alt+Del | 569,100,365 |
| VBE mode set C111h, DISPI enabled 640x480x16 | 1,852,729,861 |
| Settled desktop | 1,983,735,854 |
| Earthworm Jim started from the Run dialog | 1,994,782,212 |
| Message box held: ENTER | 2,040,383,703 |
| Title screen measured: ENTER | 2,336,939,975 |
| Game measured: Alt+F4 | 3,330,612,110 |
| DirectX setup started | 3,348,956,885 |
| First button: ENTER; result box: ENTER | 3,379,134,441; 3,451,280,758 |
| Doom95 started | 3,470,405,084 |
| Held without the launcher: ENTER | 3,562,409,953 |
| End of the measured step | 4,562,328,631 |

The unpacking batch file ran 548,890,242 instructions in real mode (34.1
guest seconds). Outcomes, the same on both engines: Earthworm Jim running
(406 changed polls in the later 30.3 guest seconds), Doom95 stalled (none,
0% halted). DirectX setup ran: starting it read the demos disk 17 times,
its first button 34 times with 41 writes to C: up to the window's
closing. DISPI stayed at 640x480x16 from the desktop to the end; no
CPU fault or stop occurred.

| Measured step | Interpreter | JIT | Regimes, halted | Frames |
| --- | --- | --- | --- | --- |
| Earthworm Jim title screen, 300 M units | 21.7 M instr/s, 133% of real time | 21.3 M instr/s, 131% | ring 3 82%, ring 0 16%; 1% halted | 11.8 changed polls per guest s |
| Earthworm Jim game, 1,000 M units | 24.2 M instr/s, 148% | 22.5 M instr/s, 137% | ring 3 90%, ring 0 9%; 0% halted | 13.2 changed polls per guest s (16.5 at most) |
| Doom95 after the launcher's default button (stalled), 1,000 M units | 17.0 M instr/s, 103% | 101.1 M instr/s, 613% | ring 0 99%; 0% halted | none |

**Earthworm Jim runs.** It runs in a window on the 16-bit desktop, through
GDI: DISPI keeps the desktop mode, and the visible framebuffer changes at
every poll. At its start the guest writes the VGA sequencer and graphics
controller once (map mask 0Fh, memory mode 0Ah, graphics miscellaneous 05h)
while DISPI is enabled, which changes nothing on the screen. The game is
CPU-bound: no halted time, 90% of the instructions in ring 3, and the run
slices end mostly in one code segment (selector 3D7h, linear
80141EFEh–80141F84h). PIT accesses run at about 3,700 per guest second
(224 thousand in the game's measured step), the guest reading the timer.
On this code the JIT is no faster than the interpreter (22.5 against 24.2
M instr/s), while in the 32-bit ring-0 loop of the Doom95 stall it runs six
times faster (101 against 17 M instr/s). MEASURED with the segment census on
x86jit `7e571aed`, the gameplay step alone (two runs stopped before and after
it, differenced): 97% of its instructions run in paged 32-bit protected mode
at CPL 3 on code and data segments with a non-zero base, 1.3% in 16-bit
protected mode, and none of the ring-3 code runs compiled, so the JIT
interprets the game as the interpreter does. Unthrottled, both engines run the
game faster than its own clock (137–148%). About 85% of real time and 12
frames a second were observed by the maintainer in the viewer on the JIT,
which paces to the host clock and presents every frame; that figure is not
measured here.

Since x86jit `86501c97` the JIT compiles segmented protected-mode code, and
the same differenced census of the gameplay step finds 79.4% of it compiled
(70.5% compiled ring-3 code; 12.6% of the whole run before, 78.3% now). Most
of the remainder, 17.9% of the step, is code still waiting for its first
compilation. An A/B on one tree with the census off, two interleaved runs per
engine and pin, each run retiring exactly 993,672,135 instructions in the
step:

| Engine | x86jit `74858160` | x86jit `86501c97` |
| --- | --- | --- |
| JIT | 23.8 / 26.9 M instr/s | 49.3 / 45.8 M instr/s, 280–301% of real time |
| Interpreter | 22.4 / 25.9 M instr/s | 22.4 / 25.7 M instr/s |

The stage-5 system built on the JIT reaches every milestone at the same
retired count as on the interpreter. MEASURED.

**DirectX setup.** The setup window showed the runtime as already present
on the Windows 95 OSR2 system and offered to install it again; its
display-driver row differed with the standard VGA driver on the same card.
Installing again reads the demos disk, writes C: and completes without a
restart; the desktop stays in its DISPI mode, and the registry still names
`vesamini.drv`: DirectX keeps the VESA driver.

**Doom95 stalls.** Doom95 always opens its own launcher first, whatever
switches it is given, so `-timedemo` never runs; there is no timedemo
number. Three behaviours were seen, each deterministic for a given script.
The runs on both engines (the table above, and the Earthworm Jim stall
below) gave identical counts on the interpreter and the JIT; the runs of
behaviours 2 and 3 were interpreter probes that are not kept.

1. *Stall before the launcher* (the run in the table above, one earlier
   probe run, and the control with the standard VGA driver below): the CPU
   spins in ring 0 without halting, in the VMM at
   C0008BF8h–C0008FA4h and C000316Dh–C000317Bh, for as long as the run
   lasts. The deliveries repeat four timer interrupts (vector 50h, taken at
   C0008FA2h) and one INT 30h from a ring-3 stub at 003Bh:0206h, plus
   keyboard interrupts for keys; the only device accesses are the PIC, the
   PIT, the RTC and the keyboard controller; no frame changes; keys do not
   release it.
2. *The launcher appears* (six runs of earlier scripts, which left the
   DirectX setup window open; five of them pressed its default button):
   it spins in ring 3 (96%) without halting, but answers keys. After the
   default button the firmware logs two VBE mode sets to 101h
   (640x480 at 8 bits, DISPI enabled 640x480x8 for about 7 million
   instructions), then a VGA mode 3 set through INT 10h. After it, ring-0
   code reads back every VGA register and the DAC twice and then sets the
   card up for writes to plane 2 (graphics miscellaneous 06h, read map 2,
   map mask 04h, the font plane) and never sets it back. The screen is 80x25
   text, 2,000 spaces in grey on black, but the space glyph's font rows
   alternate 40h and 00h: one dot on every other scan line in the same
   column of each 9-dot cell, which shows as thin vertical dotted lines
   every 9 pixels on black, the screen an interactive viewer run showed.
   The CPU then spins in ring 0 at C0003180h–C000324Fh and
   C0001300h–C000131Ah with the same signature as above; a key press does
   not release it.
3. *Control: the standard VGA driver* (the stage-4 system on the same
   card): Doom95 stalled before its launcher, in the same
   VMM loop (C0008xxxh and C000316Dh–C000317Bh).

The same stall before a program's window happened once to Earthworm Jim,
in a script that started it after the DirectX setup window had been closed
(identical on both engines); started first, as above, it runs.

Diagnosis so far (**MEASURED** with a local probe that is not kept: a
temporary CR3 accessor, a page walk and a dump of the VMM's code for a
local disassembly): C0008DA6h is a VMM blocking loop on the current thread
(the thread handle at C0010698h). In the stall before the launcher its test
routine at C0008BF8h checks a 16-bit count that never drops, and the routine
at C000316Dh checks two VMM state words; the loop neither switches to
another thread nor idles through the APM CPU Idle call. **INFERRED**: a
thread waits for something another thread or an interrupt was to release,
and the emulated machine never delivers that release. The cause is not the
VESA driver (the control stalls too) and not the CPU engine's translation
alone (the interpreter and the JIT agree); whether it is a device's timing,
an interrupt that never comes, or an instruction's semantics, and which
thread holds the count, is open. Stage 5's exit stall (the VMM spinning
after the driver's INT 10h mode 3 set, with the card left in the same
plane-2 state) has the same shape as behaviour 2.

### Windows 95 CD-ROM: protected-mode ATAPI access

`user_media_win95_cdrom` starts from the installed system of stage 4 (the
same variables and retained-directory fallbacks as stage 5, without the
driver package) and adds an ATAPI CD-ROM as the secondary IDE master
(170h/376h, IRQ 15) with two project-made ISO images in its catalogue, built
in the test by the shared builder in `crates/pc-harness/tests/support/iso.rs`.
Each disc's root holds README.TXT with our own known text; the two differ in
volume identifier and text.

```sh
cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_cdrom -- --ignored --nocapture
```

The installed system knows only the IDE channel setup detected, the primary
one, so at first Windows never touches 170h. The runner opens the Add New
Hardware wizard (`control sysdm.cpl @1` from the Run dialog) and lets its
detection run, as on a machine a drive was added to. It then restarts
Windows from Shut Down, copies `D:\README.TXT` to `C:\CDREAD1.TXT` with
`command /c copy` from the Run dialog, ejects the disc and inserts the
second through the core's media API (`AssembledMachine::change_cdrom`),
copies again to `C:\CDREAD2.TXT` and shuts down. After the run it reads
both files from a snapshot of C: with mtools.

**MEASURED** (2026-12-02, interpreter, x86jit pin `260351fe`, about three
minutes of host time):

- Detection takes about 1.7 billion retired instructions. It probes the
  secondary channel (about 15,000 accesses); Finish installs the second
  IDE controller and the CD-ROM without asking for a restart, and the drive
  is read at once.
- The registry gains `SCSI\UNEMU___ATAPI_CD-ROM____1`: ESDI_506.PDR reports
  the ATAPI drive to the SCSI enumerator, the protected-mode path. No
  startup file names MSCDEX or a real-mode CD-ROM driver, and IOS.LOG lists
  only the absent floppy units (00, 01) as real-mode.
- Windows gives the drive the letter D:. `CDREAD1.TXT` holds the first
  disc's README.TXT and `CDREAD2.TXT` the second's: Windows saw the swap.
  The tray changes were accepted (no PREVENT MEDIUM REMOVAL lock held).
- Secondary-channel commands over the whole run: PACKET A0h 106,
  IDENTIFY PACKET A1h 6, IDENTIFY ECh 4 (aborted with the ATAPI signature),
  DEVICE RESET 08h 2. Packets by operation code: TEST UNIT READY 51,
  REQUEST SENSE 18, INQUIRY 2, READ(10) 18, READ TOC 6, MODE SENSE(10) 8,
  PLAY AUDIO(10) 3 (refused with ILLEGAL REQUEST; the disc has no audio).
- The boot log records CDFS, CDVSD, CDTSD and VOLTRACK loading with
  success; Windows ends in the firmware's APM power-off.

No change to the ATAPI model was needed; the device gained a port-access
trace so the runner can count its commands and packets.

### Windows 95 Sound Blaster 16

`user_media_win95_sb16` starts from the installed system of stage 4 (the
same variables and retained-directory fallbacks as the CD-ROM stage) and
adds the Sound Blaster 16 of `machines/generic-486-games.toml`: 220h, IRQ 5,
DMA 1 and 5, OPL3 at 388h. The runner subscribes a sink to the mixed audio
output and measures it by script step.

```sh
cargo test --offline --release -p machine-file --test user_media_win95 user_media_win95_sb16 -- --ignored --nocapture
```

Windows was installed without a sound card, so the runner opens the Add New
Hardware wizard (`control sysdm.cpl @1`), lets its detection run and presses
Finish. It then restarts Windows from Shut Down, plays the startup sound
(`C:\WINDOWS\MEDIA\The Microsoft Sound.wav`, the one sound file setup
installed; there is no CHORD.WAV) with `sndrec32 /play /close` from the Run
dialog, and shuts down. The stage passes when the registry gains the card's
device node; while Sound Recorder runs, the driver sets the file's rate,
starts a Bxh/Cxh block and programs 8237A channel 1 to read memory, and the
output carries audible frames (above -54 dBFS) for at least half the file's
length and over at least half of it; and Windows ends in the firmware's APM
power-off.

**MEASURED** (2026-12-02, interpreter, x86jit pin `260351fe`, about seven
minutes of host time):

- Detection resets the DSP, reads version 4.05 (E1h) and mixer registers
  80h/81h (02h: IRQ 5; 22h: DMA 1 and 5). Finish copies SB16.VXD,
  SB16SND.DRV and SBFM.DRV from the setup files on C: and loads the driver
  at once; no restart prompt was needed for playback. SYSTEM.INI gains a
  `wave=` line. The registry gains `Root\*PNPB003` (Sound Blaster 16
  compatible) and `Root\*PNPB02F` (game port); nothing names 330h.
- SB16.VXD writes mixer 80h = 02h and 81h = 22h, then sends E3h and waits
  for the DSP copyright string, then probes for the optional Advanced Signal
  Processor (03h, 04h F9h/FAh/FCh, 05h, 0Eh, 0Fh 83h/05h) and waits in ring
  0 for each 0Fh reply. The model answered neither at first: the driver gave
  up after 512 status polls without E3h's string, and without the 0Fh byte
  Windows hung at the next restart (391 million reads of 22Eh). Both now
  reply (`crates/devices/src/sb16.rs`, `audio.md` §SB16 8-bit output).
- Playback: 41h 5622h (22,050 Hz, the file's rate: 22,050 Hz, mono, 8-bit,
  6.12 s), C6h 00h (8-bit auto-init, unsigned mono), 8237A channel 1 mode
  59h with a 2,752-byte buffer (page register 83h = FFh), and D0h/DAh to
  stop. The
  mixed output carries the sound twice: at logon (Windows plays the startup
  sound itself) and under Sound Recorder, each 229,500 frames above -54 dBFS
  over 5.76 s, peak 3,215 at the levels the driver sets (mixer 30h-33h E0h).
- MPU-401: the wizard's detection writes FFh (reset) to 331h twice and polls
  331h, reading FFh from the empty bus, as other detection modules probe the
  same ports; it records no MIDI port, and SB16.VXD never touches 330h-331h.
  An MPU-401 stub is not needed for the driver to bind or play.

Device Manager's problem codes live only in the running configuration
manager and are not read; the game port node's status in particular is
unknown (port 201h reads FFh).

### Windows 95 findings (2026-11-25)

**MEASURED**, Windows 95 OSR2 source and MS-DOS 7.1 boot floppy, CPU pin
`4bf91c8d`, generic-486-isa / 80486DX / integrated FPU / 16 MiB RAM:

| Boundary | Retired instructions | Host elapsed |
| --- | ---: | ---: |
| No-CD-ROM boot-menu selection | 43,751,849 | 12.78 s |
| DOS prompt and setup command injection | 130,127,767 | 40.55 s |
| First CPU refusal during protected setup initialization | 249,085,227 | 82.03 s |

The initial 50-million boot allowance was insufficient: the startup menu and
DOS preparation consume more than that before the shell is ready. The final
boot allowance is 200 million. The first full-screen setup dialog and key
prompt were **not reached**. Setup ran from C: and performed disk reads/writes,
then stopped during its protected initialization. No CPU workaround or device
change was attempted.

CPU hand-over (our observations, no commercial transcript):

- Refusal: `LegacyEntryFacility`.
- Mode: protected, unpaged, CPL 3, CR0=00000011h.
- CS:EIP=0367:00003D87h; linear=000342E7h.
- Refused instruction: `MOV ES,BX` (`mov %bx,%es` in AT&T syntax);
  architectural opcode bytes: `8E C3` (`MOV ES,BX`).
- BX=0317h, A20 enabled, EFLAGS low word=3202h. GDTR=00510800h/011Fh,
  IDTR=00510000h/07FFh, LDTR=0038h (base=00514C50h), TR=0088h
  (base=0002AE70h).
- Retired=249,085,227. No reset or budget exhaustion ended this run.
- Last I/O: read 92h -> 02h. Most recent delivery: software INT 2Ah;
  delivery log total=196,726, dropped=0. IRQ queued=false, ready=true.
- The local log contains the last 64 port accesses, full recent deliveries and
  decoded screen. They remain private. The screen was text mode during setup
  initialization, before a qualifying graphical picture.

| Device | Port accesses | Observed command/register summary |
| --- | ---: | --- |
| ATA | 1,392,607 | READ SECTORS 20h: 114; WRITE SECTORS 30h: 146; IDENTIFY ECh: 1; IDENTIFY PACKET A1h: 2 |
| 8042 | 17,898 | command-byte writes 60h: 12; A7h/AAh/ABh/ADh: once each; AEh: 84; no D4h auxiliary command |
| PIC | 1,444 | ICW1=11h once per controller; vector bases 08h/70h, cascade 04h/02h, ICW4=01h; master OCW3=0Bh: 12 |
| DMA | 7,924 | channel 2 programmed 792 times (mode 46h); no sound DMA requested |
| FDC | 30,360 | READ DATA command byte E6h seen 792 times; source floppy mounted read-only |

All evidence rings had zero dropped events. The IDE journal checkpoint was
written in the retained temporary stage directory, with the original base
unchanged. Later work must address the CPU refusal in x86jit under that
repository's workflow; this harness does not bypass it. A keyed run remains
unqualified: the location and acceptance of the key prompt are not observed.

The instruction bytes above were read by the stage-1 runner of that time. The
shared runner no longer prints guest bytes; a stop is handed over by its
address, mode and error category, and its bytes are read separately for the
CPU tracker.

## Windows 3.1

The local `user_media_win31_stage1`, `user_media_win31_stage2`,
`user_media_win31_standard_mode`, `user_media_win31_stage3` and
`user_media_win31_enhanced_refused_by_dos7` tests require
`UNEMUPC_USER_WIN31_DIR` (merged retail floppy files) and
`UNEMUPC_USER_DOS_FLOPPY`. They explicitly skip when either variable is
missing. Run each by name with `--ignored --nocapture` in the project
devShell. CI must leave the variables unset. Stage 1 records whether the floppy
is DOS 7 (its batch prints a marker in the DOS 7 branch). `stage3` then skips
under DOS 7 and `enhanced_refused_by_dos7` skips under any other DOS, so the
whole ignored set passes with either floppy and each one is qualified by the
test that applies to it.

The `--win31` builder reuses the FAT16 tree builder and 1015/16/63 geometry.
It stages the supplied files under C:\WIN31SRC and generates its own
SETUP.SHH, batch files, CONFIG.SYS and AUTOEXEC.BAT. Its small project-owned
MBR relocates to 0600h, preserves the BIOS boot drive, and loads the boot
sector named by the first partition-table entry, using its CHS start; it does
not search for the active entry. This preset has exactly one partition, and it
is marked active.
The supplied DOS floppy's SYS installs the proprietary boot sector and system
files only through guest writes to the journal. No proprietary boot code is
embedded in the builder.

The Windows 95 and Windows 3.1 tests share one runner, port diagnostics,
keyboard encoder and persistence boundary implementation. Each test creates
its own private disk; a later-stage test executes its prerequisites, closes
their journal generations, drops the machine, and mounts the same immutable
base plus journal in a fresh machine. Every mount hashes the full base and
floppy, including sparse extents, without printing either digest. Successful
boundaries finish a generation; CPU errors checkpoint completed sectors.
Disks and logs remain private and outside the checkout, including on failure.
At an installation stop, the runner reads SYSTEM.INI through the ATA drive's
merged overlay view and mtools on a new, disposable private inspection image.
It reports only derived configuration flags; the inspection image is deleted.

### Stage plan and evidence

1. Boot A: from the DOS floppy and reach its shell. On the MS-DOS 7.1 floppy,
   select the no-CD option. On an MS-DOS 6 setup disk, the startup files run
   DOS Setup: press F3 on its welcome screen and F3 again to confirm, which
   leaves Setup at the A: prompt without installing anything. Then type
   C:\SYS31.BAT. It runs SYS C: (from the
   current directory, or through the RAM-drive PATH on DOS 7.1), copies
   COMMAND.COM itself if SYS did not, and requires IO.SYS and COMMAND.COM on C:.
   It expands Windows 3.1's own HIMEM.SYS to C:\ with Windows' EXPAND, so every
   DOS gets the same XMS driver. Our 8-byte DOSVER.COM (INT 21h function 30h,
   then exit with the major version as ERRORLEVEL) gates the MSDOS.SYS rewrite:
   only on DOS 7 or later are the startup options `BootGUI=0`, `Logo=0` and
   `BootDelay=0` written. MS-DOS 6 keeps part of its kernel in MSDOS.SYS, so
   that file is never touched there. Only then is our marker printed.
2. Boot C: with no floppy mounted, then type C:\INST31.BAT. Run
   SETUP /H:C:\SETUP.SHH from C:\WIN31SRC, installing to C:\WINDOWS. Request
   VGA, PS/2 mouse, an enhanced US keyboard and no network or printers.
   CONFIG.SYS loads the HIMEM expanded in stage 1; setup may rewrite it. Once the
   graphical setup phase has been painted for five million retired
   instructions, press ENTER once. Setup returns to DOS; our completion marker
   additionally requires WIN386.EXE and SYSTEM.INI.
3. Standard mode: boot C: with no floppy and type WIN /S with PROGMAN.EXE as the
   explicit shell. Mode evidence counts only after the command was typed. Once
   the CPU is in protected mode (paging never on) and a populated 640x480 frame
   has stayed identical at every poll for ten million retired instructions
   (keys typed while Windows still shows its hourglass are lost), type Alt+F,
   R and C:\COMMAND.COM: Program Manager's File/Run command. Require a decoded C: prompt with the CPU back in real mode (standard
   mode runs DOS programs in real mode), type EXIT, then require a populated
   frame at every screen poll for five million retired instructions in
   protected mode without paging. Only the shell's own menu can start that
   prompt, so the round trip proves Program Manager is running.
4. Enhanced mode: boot C: with no floppy and type WIN /3 with PROGMAN.EXE. After
   the command, require paging, V86 execution and at least one delivery that
   leaves V86 for the monitor (VM flag set before, clear after); with the CPU
   in paged protected mode and the same settled populated frame, send the same
   File/Run keys. COMMAND.COM opens full screen (ASSUMED: Windows' default
   program settings; MEASURED: its prompt is decoded as text). Require a C: prompt while the CPU is in paged V86 mode, type EXIT, then require a
   populated frame at every poll for five million retired instructions in
   paged protected mode. Graphics alone cannot qualify the stage.
5. Enhanced mode under DOS 7 (`user_media_win31_enhanced_refused_by_dos7`):
   the same WIN /3 command; the stage passes only when the DOS kernel's
   incompatibility message is decoded before paging is ever enabled.

Booting stage 2 from A: does not work: setup updates the startup files of the
drive the system booted from, finds the floppy read-only and waits in a
Retry/Cancel dialog (**MEASURED**, first attempt). Booting C: is therefore part
of the plan, which is why stage 1 provides an XMS driver before Windows exists.

**READ:** [Microsoft Windows 3.1 Resource Kit, chapter 1, pp. 75–81](https://bitsavers.trailing-edge.com/pdf/microsoft/resource_kits/0030-31645_Windows_3.1_Resource_Kit_199202.pdf)
confirms `/H`, profile identifiers, positional user information, printer
omission, and `endopt=exit` with `configfiles=modify`. The generated file uses
these documented sections rather than copying the retail template. The
requested device identifiers, including the no-network identifier, were
checked for presence in the supplied SETUP.INF; its text is not reproduced.
`/H` works: setup ran unattended apart from the one ENTER above, and no
Express keystroke script was needed (**MEASURED**).

Boot allows 200 million retired instructions. SYS and WIN startup allow another
300 million after command injection; installation allows one billion. Virtual
time also has a fixed ceiling (600 million, or two billion for installation),
so HLT cannot make a probe unbounded. A halt with interrupts enabled waits for
the next interrupt (DOS Setup waits for its keys that way); only a halt with
interrupts off ends the run. Installation also stops after 150 million
retired instructions without a new ATA write command. Host elapsed time is
diagnostic only. The shared Findings report adds PIC OCW2/OCW3, special-mask
and poll requests, PIT channel/mode counts and VGA indexed-register sets to the
ATA, 8042 auxiliary, DMA and FDC summaries. ATA payload redaction remains in
force.

### Windows 3.1 findings (2026-11-27)

**MEASURED**, x86jit `f0785d5a`, retail Windows 3.1 floppy set merged into one
directory (`UNEMUPC_USER_WIN31_DIR`), generic-486-isa / 80486DX / 16 MiB RAM /
SeaBIOS + SeaVGABIOS / PS/2 mouse. Two DOS boot floppies were used as
`UNEMUPC_USER_DOS_FLOPPY`: MS-DOS 6.22 setup disk 1 and the MS-DOS 7.1 boot
floppy from Windows 95 OSR2. Retired counts are per stage (each stage is a
fresh machine) and were identical across repeated runs; host time is the
test-profile build on a shared host.

With **MS-DOS 6.22** (all five tests pass; `enhanced_refused_by_dos7` skips
after stage 1 found no DOS 7 marker):

| Stage | Command typed (retired) | File/Run sent / DOS prompt and EXIT (retired) | Boundary (retired) | Host elapsed | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| 1, SYS C: (F5 clean boot at 11,870,969; since removed) | 12,785,258 | — | 35,378,166 | 9–12 s | passes |
| 2, SETUP /H (one ENTER at 233,545,430) | 49,682,682 | — | 675,049,255 | 178–200 s | passes |
| 3, WIN /S (standard mode) | 52,582,590 | 146,034,692 / 162,839,154 | 172,525,865 | 62.7 s | passes |
| 4, WIN /3 (386 Enhanced mode) | 52,582,590 | 141,761,180 / 156,475,486 | 163,644,543 | 73.1 s | passes |

With **MS-DOS 7.1** (all five tests pass; `stage3` skips after stage 1 found
the DOS 7 marker, and `enhanced_refused_by_dos7` asserts the refusal):

| Stage | Command typed (retired) | File/Run sent / DOS prompt and EXIT (retired) | Boundary (retired) | Host elapsed | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| 1, SYS C: (no-CD option at 43,791,849) | 130,677,743 | — | 145,195,015 | 34–53 s | passes |
| 2, SETUP /H (one ENTER at 213,244,393) | 24,411,480 | — | 654,946,401 | 186–215 s | passes |
| 3, WIN /S (standard mode) | 28,318,246 | 118,850,515 / 141,574,544 | 149,271,851 | 47.0 s | passes |
| 5, WIN /3 refused by the DOS 7 kernel | 28,318,246 | — | 34,177,828 | 9.4 s | passes: refusal decoded before paging |

Host times in these runs include contention from other jobs on the shared
host; an earlier, quieter run of the same stages took 8–12 s and 144–151 s for
MS-DOS 6.22 stages 1 and 2.

Setup's graphical phase runs in 16-bit protected mode at CPL 3 without paging
(CR0=00000011h). Derived SYSTEM.INI flags after installation, identical with
both DOS versions, no values quoted: standard VGA display driver, PS/2 mouse
description, Program Manager shell, network driver empty, `[386Enh]` section
present. Setup therefore detected or accepted the requested machine, display,
mouse and no-network choices.

Standard mode runs Program Manager with either DOS: after WIN /S the CPU is in
protected mode at CPL 3 with paging never on; File/Run opens COMMAND.COM, whose
C: prompt is decoded with the CPU back in real mode; after EXIT a populated
640x480 frame holds for five million instructions in protected mode
(CR0=00000011h).

**386 Enhanced mode with MS-DOS 6.22.** After WIN /3 the harness saw, all after
the command: paging on, V86 execution, and a delivery leaving V86 for the
monitor. A populated frame then stayed identical at every poll for ten million
instructions, and File/Run was sent at 141,761,180 retired. COMMAND.COM's C:
prompt was decoded at 156,475,486 retired while the CPU was in paged V86 mode;
EXIT was typed, and a populated frame then held at every poll for five million
instructions in paged protected mode (boundary 163,644,543). The final state is
protected mode, CR0=80000013h (PG, ET, MP, PE), with the CPU in the VMM at
CPL 0. The latest deliveries are V86-to-CPL 0 transitions: #GP faults with
error code 025Ah from V86 code, #UD faults at linear FFB17h, and software
INT 13h reflected from V86. These are the VMM's V86 monitor at work (ASSUMED:
#UD at that fixed BIOS address is WIN386's V86 breakpoint mechanism). No
deliveries were dropped. No CPU stop and no device stop. A first attempt that
sent File/Run at the first populated frame lost the keys to Windows' hourglass
screen, which is why the harness waits for a settled frame (**MEASURED**).

**MS-DOS 7.1 refuses Enhanced mode.** After WIN /3 the CPU never
enables paging; the screen shows the DOS kernel's own message that this DOS
version is incompatible with this Windows version, and the system halts in
real mode (CS:EIP=0B01:00001513h, CPL 0, CR0=00000010h, timer IRQ 0 and
INT 1Ch still delivered). The message text is present in the boot floppy's
IO.SYS and absent from the Windows 3.1 files and COMMAND.COM (**MEASURED**, by
searching the files; the text is not reproduced). It is the MS-DOS 7.x kernel
refusing the Windows 3.1 Enhanced-mode launcher, not an emulator stop.

**MS-DOS 6.22 setup disk boot.** Its startup files load keyboard support and
start DOS Setup. In these runs, without F5, the boot never reached a prompt: a
program spun with interrupts disabled in a loop that waits for port 61h bit 4
(refresh detect) to change before testing the 8042 input-buffer flag. Bit 4
never changed because SeaBIOS programs only PIT counter 0 and leaves counter 1,
which drove refresh detect on these boards, unprogrammed. Retired instructions
kept growing while CS:EIP and every device counter other than port 61h stayed
unchanged (**MEASURED**). The harness therefore used MS-DOS 6's clean boot
(F5), which skips the startup files. The generic boards now toggle bit 4 from
their own refresh timer (windows95-on-486.md, gap row 26), and the clean boot
is gone; see the rerun below.

### Windows 3.1 rerun without the clean boot (2026-12-03)

**MEASURED**, x86jit `a986550d`, the same machine, MS-DOS 6.22 setup disk 1 and
retail Windows 3.1 floppy set, release test profile, all five tests run in one
`--test-threads=1` invocation (each later test repeats its earlier stages, and
every repetition retired the same counts). With no F5 the startup files run to
completion: the refresh-detect wait ends and DOS Setup paints its welcome
screen, then waits for a key in the firmware's keyboard routine, halted with
interrupts enabled. The runner used to treat any halt as the end of the run;
it now keeps waiting for the next interrupt, as the Windows 95 boot stages
already did. Two F3 presses (exit, then confirm) leave Setup at the A: prompt.
All five tests pass; `enhanced_refused_by_dos7` skips after stage 1 found no
DOS 7 marker.

| Stage | Command typed (retired) | File/Run sent / DOS prompt and EXIT (retired) | Boundary (retired) | Host elapsed | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| 1, SYS C: (Setup F3 at 50,061,476, confirm F3 at 50,707,293) | 51,703,759 | — | 70,295,296 | 4.6–7.3 s | passes |
| 2, SETUP /H (one ENTER at 175,507,514) | 45,682,518 | — | 524,051,153 | 34–47 s | passes |
| 3, WIN /S (standard mode) | 47,582,346 | 82,034,448 / 93,838,878 | 100,525,589 | 8.8 s | passes |
| 4, WIN /3 (386 Enhanced mode) | 47,582,346 | 97,341,706 / 110,079,743 | 117,238,010 | 15.2 s | passes |

Stage 1 now runs the setup disk's own startup files before SYS, so its counts
are higher than with the clean boot; the later stages boot C: and differ from
the earlier table through the CPU and device changes since `f0785d5a`. The
Enhanced stage again ends in the VMM at CPL 0 in paged protected mode
(CR0=80000013h); the standard stage at CPL 3 without paging (CR0=00000011h).
The MS-DOS 7.1 floppy was not rerun; its path has no DOS Setup screen.

Per-device port summary, MS-DOS 6.22 runs (the MS-DOS 7.1 runs match the
setup and standard-mode columns apart from counts):

| Device | Setup (stage 2) | Standard mode (stage 3) | 386 Enhanced mode (stage 4) |
| --- | --- | --- | --- |
| ATA | READ SECTORS 20h: 13,420; WRITE SECTORS 30h: 2,232; IDENTIFY ECh: 1; IDENTIFY PACKET A1h: 2 | 20h: 239; 30h: 9; ECh: 1; A1h: 2 | 20h: 660; 30h: 25; ECh: 1; A1h: 2 |
| 8042 | D4h (to mouse): 24; aux bytes reset FFh, sample rate F3h, resolution E8h, scaling E6h, ID F2h, enable F4h, disable F5h, status E9h | D4h: 28; same aux set without F5h/E9h | D4h: 11; same aux set as standard mode; command byte read 20h once; keyboard disable ADh: 4 |
| PIC | ICW1=11h once per controller; EOI 20h: 781; specific EOI 61h: 3; OCW3 read ISR 0Bh: 513 | EOI 20h: 292; specific EOI 61h: 38; OCW3 0Bh: 266 | ICW1 twice per controller (re-initialised at vector bases 50h/58h); EOI 20h: 172; specific EOI 60h: 100, 61h: 50; OCW3 read IRR 0Ah: 17,298 master, 4 slave; **special mask mode set (OCW3 6Bh) once per controller**; no poll |
| PIT | channel 0 mode 2 (34h) once; read-back latch of counter 0 (D2h): 1,914,389 | 34h three times, channel 0 mode 3 (36h) once; D2h: 546,440 | 34h four times; counter 0 latch (00h): 17,296; D2h: 648,050 |
| DMA | master clear and second-controller setup only; no transfer | same | clear byte pointer on both controllers, mask writes; no transfer |
| VGA | attribute 00h–14h and 16h, sequencer 00h–04h, graphics 00h–08h, CRTC 00h–18h and F9h | attribute 00h–14h, sequencer 00h–04h, graphics 00h–08h, CRTC 00h–18h | attribute 00h–14h and 16h, sequencer 00h–04h and 06h, graphics 00h–08h, 0Ah and 0Fh, CRTC 00h–18h |

All trace rings had zero dropped events. PIT read-back (D2h) dominates timer
traffic in every Windows phase, which makes it a throughput factor (Intel 8254
datasheet, Read-Back Command). Setup also selects CRTC index F9h, and the
Enhanced-mode display driver selects sequencer 06h and graphics 0Ah/0Fh, all
outside the IBM VGA register ranges; whether they read back a value was not
examined. VPICD's special mask mode was not implemented by the PIC model at
the time of these runs (Intel 8259A datasheet, OCW3 ESMM/SMM); Windows 3.1 ran
without a visible fault regardless.

**MEASURED** rerun with special mask mode modelled (MS-DOS 6.22 floppy,
`user_media_win31_stage1` to `stage3` pass; the PIC counts of the Enhanced
column are unchanged). The runner now also prints the PIC command writes that
follow each controller's first special-mask write, and the 8259 lines of the
diagnostic report at the stage end. No ICW1 follows the 6Bh on either
controller, so VPICD sets the mode after re-initialising at 50h/58h. After the
6Bh the master sees specific EOIs 60h (100) and 61h (50) and IRR reads 0Ah
(17,297), the slave 0Ah (3); all 172 non-specific 20h EOIs come before it. At
the end of the Enhanced stage both controllers report special mask on, at
bases 50h and 58h.

Screen polling costs: capturing the 640x480 frame after every 10,000-unit run
slice held setup's graphical phase to about 0.3 million instructions per host
second. The shared runner now drains traces every slice but captures the screen
once per 100 slices (about one million instructions), which raised the same
phase to about 6 million per second (**MEASURED**, same stage, same pin).
