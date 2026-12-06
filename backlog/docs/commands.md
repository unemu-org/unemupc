# Commands

Commands for the PC core and standalone `unemupc`. The front end
and `setup-unemu` live in [unemu](https://github.com/unemu-org/unemu).

The optional offline contract APIs are exercised by
`cargo test --offline -p unemu-pc-core -p unemupc --test export`. The PC core
advertises `raw`, `vhd-fixed` and `machine`; frontends supply current-byte
readers and an export sink. These APIs do not add a standalone export command.
Machine exports require the existing loader's firmware search roots because
ROM references contain only SHA-256 identities, never copied firmware.

## Standalone PC core command line

```sh
cargo run --offline -p unemupc -- --boot
cargo run --offline -p unemupc -- --bios vendor/kiselev-bios/bios-xi8088.bin
cargo run --offline -p unemupc -- machine check machines/at-freedos.toml
cargo run --offline -p unemupc -- run --machine machines/at-freedos.toml --max-steps 12000000 --idle-limit 1000000 --print mda
cargo run --offline -p unemupc -- run --machine machines/generic-486-freedos.toml --cpu-engine jit
cargo run --offline -p unemupc -- media generations --base disk.img --journal disk.upfj
cargo run --offline -p unemupc -- media verify --base disk.img --journal disk.upfj
cargo run --offline -p unemupc -- media rollback --base disk.img --journal disk.upfj --to 0 --backup before.upfj
cargo run --offline -p unemupc -- media commit --base disk.img --journal disk.upfj --to 0 --output restored.img
cargo run --offline -p unemupc -- --version
cargo run --offline -p unemupc -- --about
```

Both entry points use the host-side `PcCommandLine` parser and executor under
contract 0.7. A front end that registers the PC provider exposes the same family:

```sh
unemupc machine check machines/at-freedos.toml
unemu core unemupc machine check machines/at-freedos.toml
unemupc run --machine machines/at-freedos.toml --max-steps 100
unemu core unemupc run --machine machines/at-freedos.toml --max-steps 100
unemu core unemupc run --machine machine.toml --store images --rom-dir roms
```

The embedded provider binds the front end's typed `MachineLoader`; it retains
store selection (`Default`, `Disabled`, or an explicit root), ordered ROM
search directories, assembly options and preparation warnings. `machine check`
also uses that loader, with default store selection, before inspecting the
unassembled machine. A loader refusal is final. `PcCommandLine::new` accepts
run store flags; `PcCommandLine::standalone` preserves standalone refusals and
uses `StandaloneLoader` over `run::load_machine`. These commands add no store
service dependency to the PC crate. Direct `--bios PATH` and offline journal
commands keep their explicit file paths rather than resolving a machine file.

Empty arguments, `--help` and `-h` print usage to stdout and return 0. Parse
errors print usage and a diagnostic to stderr and return 2; execution or host
I/O failures return 1. Both borrowed streams are flushed on every return.
Usage renders the supplied invocation prefix directly, and notices identify
the PC core under either entry point.

`unemupc` runs without the frontend's store, registry or recipes.
The journal commands use exit codes: 0 success, 1 host/storage failure,
2 usage/configuration refusal, 3 recovery needed. `compact` aliases `commit`;
`verify --repair-tail --backup PATH` preserves the original journal before
repair. Commit writes a new base file and never rewrites the old base.
Journal failure behavior changed with the shared file adapter: a failed append
rolls back to the length before that append. It returns `Storage` if rollback
succeeds and `StorageUncertain` if it cannot undo the write. The journal still
latches either failure and stops output; guest writes remain readable in memory.
Earlier complete frame appends remain, even if their command was not acknowledged.
`media verify` can therefore report a shorter discarded tail, or none, after a
failed append. Actual process-death tails and unsuccessful rollbacks still pass
through normal recovery; the wire format, recovered-command rules and retention
are unchanged.

Journal paths now also refuse the shared engine's reserved sidecar namespace
with the Usage message `reserved sidecar path`: `.lock`, `_lock`, `.create-`
and `.retain-` markers, case variants, and legacy `_N.tmp` temporary suffixes.
Both mounting and offline tools apply this rule before opening journal bytes
or creating lock metadata, including names reached through a symlink. This is
an explicit behavior change. Generated `<sha256>.upfj` and `<set>-<id>.upfj`
names are unaffected. Existing journal-specific `.export-` restrictions remain.

The shared implementation is `unemupc::journal`, using `journal-files`;
The standalone journal regression tests live in this workspace.
`--boot`, `--bios PATH`, `machine check FILE` and `run --machine` select the
standalone runner. Firmware comes from the machine file and repeated `--rom-dir DIR` roots;
`--allow-unlisted-firmware`,
`--diag-at` and `--trace-exceptions` retain the machine runner's semantics.
`run --cpu-engine interpreter|jit` replaces the machine file's `cpu.engine`
for that run (default `interpreter`; the JIT needs an 80386 or newer and is
refused for an 80286); both engines give identical guest results. Before it
runs, `run` writes the CPU line `cpu 80486dx, engine jit` (model and engine
as the assembled CPU reports them) to stderr. See
[machine files § CPU engine](design/machine-files.md#cpu-engine).
`--store` and `--no-store` are refused here. Usage names `unemupc`, and
version/about list only the PC core and its notices. Core release archives
ship `unemupc` and `unemupc-view`.

## Guest debugger

Build the optional adapter with `cargo build --offline -p unemupc --features gdb`.
The feature is off by default; without `--gdb` the ordinary runner is used.
Start an open machine, then attach LLDB in another terminal:

```sh
cargo run --offline -p unemupc --features gdb -- run --machine machines/generic-486-seabios.toml --gdb 127.0.0.1:9000 --gdb-at 1000
lldb
(lldb) gdb-remote 127.0.0.1:9000
(lldb) register read eip ip_off
(lldb) process plugin packet monitor regs
(lldb) process plugin packet monitor u
(lldb) thread step-inst
(lldb) continue
```

Where GDB is available:

```text
gdb
(gdb) target remote 127.0.0.1:9000
(gdb) p/x $eip
(gdb) p/x $ip_off
(gdb) monitor regs
(gdb) monitor u
(gdb) break *0x100000
(gdb) stepi
(gdb) continue
```

Only literal loopback IP addresses are accepted (`127.0.0.1:PORT` or
`[::1]:PORT`); one client is served. `--gdb-at N` defaults to zero and must
not exceed `--max-steps`. The machine runs normally to N, then waits stopped.
`--gdb` selects the interpreter even if the machine file or `--cpu-engine`
requests JIT, with one stderr line explaining the fallback. The selection
happens before assembly; no CPU runtime engine switch is needed.

Interactive sessions enable guest content: registers, bytes and disassembly
are visible to the local client. The adapter refuses register and memory
writes. Wire addresses and `eip` are **linear**, including in segmented code:
`eip = CS base + offset` (modulo 2^32); `$ip_off` is the raw architectural
offset. Loaded segment bases (`cs_base` through `gs_base`) and CR0/CR2/CR3
are also exposed. The mandatory i386 x87 register slots report unavailable
values (`xx`); the read-only CPU snapshot exposes no x87 state. SSE is not
exposed. Client disassembly assumes i386; use `monitor u` for the correct
16-bit decoding and selector context.

`monitor` passes `pos`, `regs`, `gdt`, `idt`, `ldt`, `tss`, `pt`, `xlat`,
`x`, `xp`, `u`, `dev` and `help` to the debug core. `step [N]` uses the same
session runner as continue. Addresses are hex; counts are decimal. `monitor help` gives syntax. Memory reads walk page tables
without setting accessed/dirty bits or raising guest faults; holes and MMIO
return an RSP error. Z0/Z1 breakpoints compare linear PCs before executing,
without patching guest memory. While any breakpoint is armed, continue uses
one-step caps; otherwise it uses 4096-step slices and polls the socket between
slices. Ctrl-C stops at the next polled instruction boundary, at most one
slice after arrival. REP iterations and halted time keep the usual step
coordinate. Z2–Z4 watchpoints and reverse execution are unsupported.
Use `detach` to resume the ordinary run to its cap. Kill ends the run at the
current position and closes the connection immediately: legacy `k` has no reply,
so LLDB may print "failed to send k packet". Guest resets preserve the media
session and continue through the ordinary reset lifecycle. `monitor step N`
refuses a count above the remaining `--max-steps` budget. A natural stop or the
maximum step cap exits the remote target.

## Viewing a machine

```sh
cargo run --offline -p unemupc-view -- --machine machines/at-games-open.toml
cargo run --offline -p unemupc-view -- --machine machines/at-games.toml --rom-dir /path/to/roms
cargo run --offline -p unemupc-view -- --machine machines/at-freedos.toml --speed 2
cargo run --offline -p unemupc-view -- --machine machines/generic-486-games.toml --cpu-engine jit
```

`unemupc-view --machine FILE [--rom-dir DIR]... [--allow-unlisted-firmware]
[--speed N|unlimited] [--cpu-engine interpreter|jit] [--frame-log FILE]` uses the same machine-file loading, firmware discovery,
validation and assembly path as `unemupc run --machine`. `N` is `1` (default),
`2` or `4`, the speeds offered by `machine-view`; other numbers are refused.
`--cpu-engine` replaces the machine file's `cpu.engine` as for `unemupc run`,
and the viewer writes the same `cpu <model>, engine <engine>` line to stderr
before it opens the window; the window itself has no engine control.
Audio plays at speed 1; accelerated modes mute it. Audio-device failures warn
on stderr and leave the picture running. Linux needs ALSA (`libasound.so.2`;
`libasound2` on Ubuntu 22.04), plus an X11 or Wayland desktop. Building on
Linux also needs `pkg-config` and `libasound2-dev`; the Nix devShell supplies
both through `pkg-config` and `alsa-lib`.

Emulation runs on its own thread through `machine-view::ThreadedSession`.
The machine and session are constructed there; that thread owns pacing,
audio and finish. The window forwards input and operations as commands and
presents the newest due picture from the independent frame timeline. Cores
advertising frame stops publish every completed guest frame with a host
presentation instant derived from pacing and speed, plus **40 ms** latency.
The window uses its monitor's refresh rate from winit (60 Hz fallback) and
waits for the earlier of the next refresh tick and the next picture deadline.
It selects through the non-blocking `take_picture_at` API and redraws only
when the picture changes; Keep retains the displayed buffer. The bounded
timeline retains future frames and can skip intermediate frames if the host
falls behind. Cores without frame stops, unlimited speed and held fast-forward
retain immediate latest-picture presentation. Proxy user events still handle
status, errors, warnings, title changes and immediate picture operations.
Paused, occluded and halted windows do not poll at the refresh rate once
pending pictures are drained. Window work never advances the session;
warnings accumulate until read. A load with no completed
picture clears the window. Worker errors and panics use the error path and
a failing exit code, including when close arrives before their user event.
Host scheduling can change the virtual boundary at which live input arrives;
recorded replay must use the applied virtual boundary, not host event time.

`--frame-log FILE` enables buffered CSV timing diagnostics, off by default.
The file is created or truncated. Its first line records
`# virtual_ticks_per_second=NUMERATOR/DENOMINATOR,monitor_refresh_period_ns=NS`
(the initial monitor period, with the same 60 Hz fallback). The second line
names the columns: `kind,host_ns,virtual_ticks,present_at_ns,skipped,serial,changed_pixels,speed_percent`.
Rows contain only `take` or `present` and numbers or empty fields; no guest
text, pixels or paths are written. One `take` row records each Replace/Clear
selection, including selections that need no redraw. One `present` row records
each successful softbuffer presentation, including exposure repaints.
`host_ns` is elapsed session time at the operation; virtual ticks and scheduled
presentation time are empty for immediate operations. A present row retains
the selected picture's timing and skipped count. Clear has an empty serial.
`speed_percent` uses the latest completed snapshot-based speed-meter window,
like the title, and is empty until a full window is available or after reset.
`changed_pixels` compares guest raster coordinates against the last successful
presentation, independent of serial, scaling and letterboxing. Added or removed
coordinates count as changed; the first picture and Clear count the whole
added/removed raster. Taking a picture does not change this baseline.
Pixel comparisons and retention run only with logging enabled. Writes flush
every host second (also while paused) and on exit. Logging does not change
picture deadlines or selection policy; file I/O and pixel comparisons still
add host overhead. Use a short capture to distinguish repeated guest pictures
from skipped timeline frames or late host presentation.

The window title is the resolved machine name (the file stem when unnamed).
While the effective speed differs from 100%, it appends the selected speed,
for example `at-games-open — set 200%` or `at-games-open — unlimited`. Once
the machine has run for a full second at one pace, the title also shows what
it measured from published counters over the last second, refreshed about once a second:

```text
doom-486-local — 100% · 18 fps
doom-486-local — 52% · 9 fps
doom-486-local — set 200% · 199% · 36 fps
doom-486-local — unlimited · 214% · 31 fps
```

- **Speed** (`100%`): virtual time advanced over host time elapsed, in whole
  percent of the configured clock. 100% means the host keeps the machine's
  clock; below it the host falls behind, so the slowness is the host's, not
  the emulated machine's. Time the guest spends halted counts as kept time,
  since the machine's clock runs on while it waits for an interrupt; the
  number therefore says nothing about how busy the guest is.
- **fps**: presented frames whose picture changed since the previous
  presented frame, per host second: the guest's redraw rate, at most the
  monitor's refresh rate. Only successful presentations count, including
  changes between status publications. A still screen reads `0 fps`.

Pausing shows `— paused` and no numbers. Each of these clears the numbers,
and the title then shows only the name and speed label until a full second
has passed since the machine ran again:

- pausing;
- hiding the window (occluded, minimised or suspended);
- the machine stopping: power-off, a halt that waits for reset, or an error;
- a change of the effective speed: the Unlimited toggle, the start or end of
  the Unlimited hold, including a hold that ends because the window lost
  focus.

The window shows the first configured display, cropped to the visible picture,
scaled with nearest sampling to the machine's stated aspect and letterboxed
in black. This is a bare picture window, with no menus, overlays or GUI
chrome beyond the operating system's window frame; the maintainer's GUI
mock-up rule therefore requires no additional interface design here.
Messages, warnings and errors go to stderr.

| Host control | Chord |
| --- | --- |
| Soft reset | Ctrl+Alt+R |
| Pause / resume | Ctrl+Alt+P |
| Hold for Unlimited | Ctrl+Alt+T; ⌘T on macOS |
| Toggle sticky Unlimited | Ctrl+Alt+U; ⌘U on macOS |
| Finish and quit | Ctrl+Alt+Q, or close the window |
| Capture the relative pointer | Click inside the picture; this first click is swallowed |
| Release the pointer | Ctrl+Alt+G; Command+G on macOS also works, as in the front end |

Holding the Unlimited chord overrides the selected `--speed` (100% by default)
until the letter or a chord modifier is released, or the window loses focus
or is suspended. The sticky toggle survives focus loss; toggling it off
returns to `--speed`. A hold keeps Unlimited active even when the sticky toggle
is turned off, until the hold ends. The chord letters never reach the guest.
Audio follows the effective speed, so either Unlimited control mutes it.

Focus loss, pause and suspension release capture. Pausing keeps the last
picture and stops advancement; resuming re-anchors pacing without catching
up the paused interval. Reset works while running, paused or halted and
preserves pause. Closing calls the contract's `finish`, enters `Finished`
and closes journals; a storage failure is reported with a failing exit code.
Keyboard events use physical positions mapped to USB usages by `machine-view`.
The shared session also handles Ctrl+Alt+M (mute), Ctrl+Alt+F/E (next/eject
first removable medium), with Shift selecting the second removable slot.
The minimal viewer does not enable the optional macOS system-key tap:
shortcuts reserved by the OS remain reserved; no accessibility permission
is requested.

Manual validation needs a desktop and audio device: boot the open games
machine, resize across wide/tall/tiny windows, type into DOS, capture and
release its mouse, check sound at speed 1 and mute at 2/4/unlimited, pause
and resume after a wait, reset both running and halted guests, and close a
journal-writing session then reopen it. On macOS also check Command+G and
focus changes; on Linux check both X11 and Wayland. The automated controller
tests use a scripted contract machine and never open a window or audio device.

## Build / run / test

```sh
cargo build                                  # build the workspace
cargo run -p unemupc -- --boot                   # Real16 timer demo; no args print usage
cargo run --offline -p unemupc -- --bios vendor/kiselev-bios/bios-xi8088.bin
cargo run --offline -p unemupc -- --bios /path/to/bios.bin --allow-unlisted-firmware
cargo run --offline -p unemupc -- machine check machines/at-freedos.toml
cargo test --workspace                       # unit + golden + integration
cargo test --release -p devices              # release-only device behaviour (CI runs it too)
cargo test --workspace --features pc-harness/jit-counters,machine-file/jit-counters -- --ignored # slow goldens: BIOS POST, FreeDOS boot, DOS sessions
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --workspace --features pc-harness/jit-counters,machine-file/jit-counters -- --include-ignored # CI goldens lane: every fixture test and the goldens; fail if a fixture is missing
# Corrected per-clock oracle versus production deadlines (no environment gate):
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test scheduler_ab -- --include-ignored --nocapture
# Opt-in host timing only, BIOS POST and FreeDOS prompt, median of three per engine:
UNEMUPC_REQUIRE_FIXTURES=1 UNEMUPC_SCHEDULER_WALL_TIMES=1 cargo test --offline --release -p pc-harness --test scheduler_ab scheduler_engine_wall_times -- --ignored --nocapture
# DOS sessions and their final console screens (requires fetched fixtures):
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test dos_interactive_golden -- --ignored --nocapture
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test dos_write_golden -- --ignored --nocapture
# FreeDOS boots A: with the open AT BIOS and XT+ ROM, then lists readonly C:
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test ide_freedos_golden -- --ignored --nocapture
# Open AT protected-mode test floppy: INT 15h 88h/87h, PM entry, 8042/triple-fault resets, A20 (design/at-pm-test.md)
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test at_pm_test_golden -- --include-ignored --nocapture
# Open AT LOADALL test floppy: real-mode moves above 1 MiB through LOADALL caches (design/at-loadall-test.md)
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test at_loadall_test_golden -- --include-ignored --nocapture
# Open VGA tests: 360x240 plane/latch copies and retrace flips; mode 12h PAS=1 palette colours (design/vga-modex-test.md)
bash vendor/vga-modex-test/build.sh
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test vga_modex_test_golden -- --ignored --nocapture
# Open AT privilege-level test floppy: IRET to ring 3, INT, #GP and a call gate back to ring 0 on SS0:SP0 (design/at-privilege-test.md)
UNEMUPC_REQUIRE_FIXTURES=1 cargo test --offline -p pc-harness --test at_privilege_test_golden -- --include-ignored --nocapture
# Speed-ceiling boot floppies, timed on unemupc or with a stopwatch on another emulator (design/bench-floppies.md)
bash tools/bench-floppies/build.sh            # writes ${TMPDIR:-/tmp}/unemupc-bench-floppies/<case>.img
cargo run --offline --release -p pc-harness --example bench_floppy -- "${TMPDIR:-/tmp}"/unemupc-bench-floppies/*.img
cargo test -p devices                        # one crate's tests
```

The emulation goldens (BIOS POST, FreeDOS boots and sessions, floppy, IDE,
VGA, EMS, the sound cards, the scheduler A/B tests) live in
`crates/pc-harness/tests/`, beside the machine runners they drive, with the
test support other crates include by `#[path]` in
`crates/pc-harness/tests/support/`: run them with `-p pc-harness`.
Ordinary tests and ignored goldens share compiled artifacts because both are
`cargo test` runs in the same profile. The default `test` profile inherits the
workspace's `dev` settings, which lets `cargo build` and `cargo test` also share
library artifacts. Use the same profile for ordinary tests and goldens;
`cargo test --profile test --workspace -- --ignored` makes the choice explicit,
as the CI gate does. Keep the separate release device run to cover behaviour
that intentionally differs when debug assertions are disabled.

Dependencies, including the pinned CPU core, use optimization level 3. The hot
workspace crates (`devices`, `machine`, `bus`, `cpu`, `assembly`, `audio`,
`chipset`) also use level 3. Debug information, debug assertions and
overflow checks remain enabled; frontends and the other workspace crates keep
their unoptimized dev settings.
Optimized code can be harder to step through even with debug information. For a
focused device investigation, temporarily override just that crate:

```sh
cargo --config 'profile.dev.package.devices.opt-level=0' test -p devices
```

### Synthetic journal measurements

The journal mount/finish and retention I/O measurements require
`UNEMUPC_JOURNAL_MEASURE=1` before they parse the fixture size or create any
files. They return immediately without that exact value, including when the
golden tier selects ignored tests with `--run-ignored all` or
`--include-ignored`. Setting `UNEMUPC_JOURNAL_MEASURE_SECTORS` alone does not
enable them.

```sh
UNEMUPC_JOURNAL_MEASURE=1 cargo test --offline --release -p machine-file \
  --test journal_batch_measurement -- --ignored --nocapture
UNEMUPC_JOURNAL_MEASURE=1 cargo test --offline --release -p journal-files \
  --lib journal_many_anchor_io_measurement -- --ignored --nocapture
```

The default fixture has 8,193 anchors. Add
`UNEMUPC_JOURNAL_MEASURE_SECTORS=1600000` alongside the opt-in for approximately
1 GB of journal data and an approximately 8 GB synthetic base. These runs retain
full base-image SHA-256 verification and remove their temporary fixtures on
completion. The retention I/O test closes an unchanged session by default; add
`UNEMUPC_JOURNAL_MEASURE_WRITES=1` to submit one sector write before timing close.
It reports replacement append counts, actual `write` attempts inside those appends,
source-record `write_at` attempts, bytes, barriers and elapsed time. The machine
measurement also accepts `UNEMUPC_JOURNAL_MEASURE_WRITES=1` to submit an ATA PIO
sector write before timing `finish_persistence`; by default it closes an unchanged
session and checks that journal length stays unchanged. Use the shared-machine cargo wrapper when working under a
supervisor brief.

## Profiling the host with samply

The release profile carries line tables (`debug = "line-tables-only"`), so a
sampling profiler shows Rust functions with source lines and inlined frames in
the normal release binaries. The devShell provides
[samply](https://github.com/mstange/samply), which writes Firefox Profiler
files. Record by launching the program under samply, with a fixed step count so
runs compare:

```sh
cargo build --offline --release -p unemupc
samply record --save-only -o "${TMPDIR:-/tmp}"/unemupc.json.gz \
  target/release/unemupc run --machine machines/generic-486-freedos.toml --max-steps 100000000
samply record --save-only -o "${TMPDIR:-/tmp}"/unemupc-jit.json.gz \
  target/release/unemupc run --machine machines/generic-486-freedos.toml --max-steps 100000000 --cpu-engine jit
samply load "${TMPDIR:-/tmp}"/unemupc.json.gz # local server, opens the Firefox Profiler in a browser
```

Without `--save-only`, `samply record` opens the profile itself when the run
ends. `unemupc-view` is profiled the same way, for a session in the viewer.

- **Symbols come from the build tree.** The saved file holds addresses only;
  `samply load` resolves them against the binary at load time. On macOS Cargo
  leaves the line tables in the object files under `target/release/deps/`
  and the binary points at them by absolute path, so load the profile on the
  machine that built the binary, before rebuilding or cleaning; after either,
  frames lose their lines or names. `samply record --unstable-presymbolicate`
  also writes a `.syms.json` file beside the profile, which `samply load` uses
  instead of the binary.
- **Compiled guest code needs `--jitdump`.** With `--cpu-engine jit`, frames
  in code the JIT compiled show as bare hexadecimal addresses outside any
  library unless the run writes a jitdump file (below). Interpreted guest code never gets guest
  names in samply; the guest-aware profiler covers that
  ([design/profiler.md](design/profiler.md)).
- **macOS permissions.** Launching a program under `samply record` needs no
  setup. Attaching to a running process (`samply record -p PID`) fails with
  `task_for_pid ... error code 5` until `samply setup` has signed samply with
  the debugging entitlement.
- **Commercial guests.** A raw profile of commercial guest software stays on
  the machine that recorded it. Beads, docs and other repositories get
  summaries only: numbers, addresses and region names.

### Naming compiled guest code (jitdump)

```sh
cargo build --release -p unemupc
samply record --save-only -o freedos-jit.json.gz -- \
  target/release/unemupc run --machine machines/generic-486-freedos.toml \
  --cpu-engine jit --jitdump --max-steps 200000000
```

`--jitdump [DIR]` on `unemupc run` and `unemupc-view` writes `jit-<pid>.dump`
in `DIR` (default the current directory) and names the file on stderr. Each
unit the JIT publishes gets one `JIT_CODE_LOAD` record from x86jit's
`Jitdump` writer (Linux perf's jitdump format), so samply shows guest names
instead of anonymous addresses. Names carry the CPU mode (`real`, `bigreal`,
`v86`, `pm16` or `pm32`), CPL (`r0` through `r3`), paging (`pg` when enabled)
and the linear entry address, for example `pm32 r3 pg 0x00412f40`.
The record's code bytes are zeros, always: a translation of commercial guest
code never leaves the machine. With `--cpu-engine interpreter` the flag only
warns: the interpreter compiles nothing, and its guest code stays anonymous
in a host profile. At the end of a run, stderr reports any records the writer
lost to a failed sink or a full queue; a loss-free run prints no loss warning.

- samply on macOS finds the file when the profiled process opens it, so the
  program must be started by `samply record` (not attached with `-p`). The
  path is passed in full and must be UTF-8 and at most 244 bytes; the run
  warns otherwise.
- Retired and released units get no record; the format has none. samply
  applies each load from its timestamp on, so a unit that reuses a released
  host range takes over the name from then on. The timestamps are the host's
  monotonic clock (`CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on Linux),
  read by x86jit's `jitdump::monotonic_ns` on the thread that compiles,
  which may be the run thread; they never reach the guest, so guest results
  are the same with the file or without it.
- The file grows by the total size of the host code the JIT compiles, since
  every record carries that many zero bytes, so long sessions can make it
  large. samply numbers the units by their running total of code size in 32
  bits and mis-names samples once that total passes 4 GiB.
- Linux perf, and samply on Linux, find a jitdump file only through the
  process mapping it into memory; the writer does not map it yet, so on Linux
  the names do not appear, and the run warns that no profiler finds the file
  on this host.

## Affected tests and the bead gate

Run only what a change can affect (in the devShell, from any directory):

```sh
bash scripts/affected-tests.sh --plan        # what would run, and why; builds nothing
bash scripts/affected-tests.sh               # changes since the merge base with main, working tree included
bash scripts/affected-tests.sh --base origin/main --tier goldens
bash scripts/affected-tests.sh --all --tier all   # everything, every tier: before a release
bash scripts/affected-tests.sh --self-test   # the planner on its fixtures, the rules against the sources
AFFECTED_RUNNER=cargo bash scripts/affected-tests.sh   # cargo test instead of cargo-nextest
bash scripts/bead-gate.sh                    # fmt, guard, clippy, tests, rustdoc, deny: only what the change affects
AFFECTED_CARGO='nice -n 10 cargo' bash scripts/bead-gate.sh --log-dir "${TMPDIR:-/tmp}/gate-logs"
```

The runner takes the changed files (the merge base of `--base`, default
`main`, against the working tree, plus untracked files) and maps each to the
workspace crate whose directory holds it. Untracked files count: a stray
file in the tree widens the plan, and one that no rule knows selects
everything, so keep logs and scratch files outside the repository. Files
outside the crates map to the crates that read them: shipped machine files,
fixture scripts and pins under `vendor/`, the test support that several
crates include with `#[path]` from `crates/pc-harness/tests/support/`, the shipped machine files and fixture families. Every crate that depends
on a changed crate (normal, build or dev dependency, from `cargo metadata
--no-deps`) is affected too. The root `Cargo.toml`, `Cargo.lock`, the flake
and toolchain files, a `[patch]` section in `.cargo/config.toml` (the local
CPU-core override of [`dev-setup.md`](dev-setup.md), which means the tests do
not run against the pinned core) and any path no rule knows select the whole
workspace with the goldens. Every run starts with the checks that need no
build: the publication guard (unless `--no-guard`), `git diff --check` of the
changed documentation (untracked files included), `bash -n` of every changed
shell script (`scripts/`, `vendor/*/fetch.sh` and `build.sh`) and, when the
runner or its fixtures changed, its self-test. Any `Cargo.toml` (including
package metadata), `Cargo.lock`, boundary script, allow/external list or boundary
fixture change also runs `scripts/crate-boundaries.sh`; full mode always runs
it. Boundary script, list and fixture changes also run its `--self-test`.
The core host guard runs when a Rust source it scans changes: `src/**/*.rs`
in crates tagged `contract` or `emulation`, except separate test sources
(`tests/`, `tests.rs` and `*_tests.rs`). Manifest changes also select it, since
they can change a crate's layer. Changes to `scripts/core-host-guard.*`
(including its allow list) run the check and its `--self-test`; full mode
always runs the check. The plan shows both guards and their self-test
selections. Both checks read Cargo metadata through `AFFECTED_CARGO`, offline,
without building. `--no-guard` skips only publication, so the bead gate retains
the boundary and core host checks. Documentation, script,
repository and tracker configuration (`.github/`, `.beads/`) changes run only
these. A Rust change anywhere under `crates/` also runs pc-config's
`platform_ids`, which reads the core crates' sources, and an affected `devices`
also runs its release-profile tests. The plan lists every file with the rule
that mapped it.

Tiers select among the tests of the affected crates by libtest's ignore flag
and the `user_rom_` name prefix; no test attribute changes for them:

| Tier | Runs | Chosen |
| --- | --- | --- |
| fast | the affected crates' tests that are not ignored, plus some ignored ones by name (below) | by default |
| goldens | plus every ignored test except `user_rom_*` | an emulation crate, `crates/pc-harness/src/`, `crates/unemupc/src/`, a shipped machine file, fixture, shared golden support, workspace manifest, lock file, toolchain, local `[patch]` or unknown path changed; or `--tier goldens` |
| user-roms | auto plus the ignored `user_rom_*` tests | `--tier user-roms`, with `UNEMUPC_USER_ROMS_DIR` set |
| all | goldens and user-ROM tests | `--tier all`; before a release with `--all` |

By default the runner also names ignored tests of a directly changed crate,
and ignored tests in affected files that name that crate. Explicit `--tier fast`
disables those additions. Emulation and runner changes select goldens instead.
The bead gate requires fixtures so missing inputs fail rather than skip.

The tests run under cargo-nextest when the devShell provides it, otherwise
under `cargo test`; the runner says which. Nextest runs each test in its own
process and several test binaries at once, which cargo runs one after
another; it selects the same tests (`--run-ignored` and a filter expression
on `user_rom_` and the names), and doctests, which nextest does not run, go
through `cargo test --doc`. Both runners run at most `AFFECTED_TEST_THREADS`
tests at once, default `RUST_TEST_THREADS`, else 4, never unbounded.
`AFFECTED_RUNNER=cargo` forces `cargo test`. Each failed test is listed by
name in the summary.

`AFFECTED_CARGO` is the command that runs cargo (default `cargo`), so a wrapper
that bounds parallelism on a shared machine goes there; `AFFECTED_LOG_DIR`
keeps the runner's logs. The runner prints each step's time and the slowest
tests (nextest) or test binaries (`cargo test`, from libtest's `finished in`).
`--files FILE` plans from a list of paths instead of git, and `--metadata
FILE` from saved `cargo metadata` output; the self-test uses both with
`scripts/testdata/affected-tests/` (a snapshot of the workspace graph and of
the sources' ignored tests, the scenarios and their expected plans).

`scripts/bead-gate.sh` gates one change: `cargo fmt --check`, the publication
guard and the core host-interface self-test and check, clippy with `-D warnings` on the affected crates (`--all-targets
--all-features`, plus the production `unemupc` binary when `unemupc` is affected),
the affected tests in their tier, rustdoc with `-D warnings` for the
affected crates, and `cargo deny` only when `Cargo.lock`, a manifest or
`deny.toml` changed. Every step runs after a failure; the summary gives each
step's result and seconds. It takes the runner's `--base`, `--tier`,
`--all` and `--files` and `--log-dir DIR`.

CI (`.github/workflows/ci.yml`) still runs every lane on the whole workspace
for pushes to `main` and pull requests, and the release checklist
([Releases](#releases)) runs `--all --tier all`. Measured build and test times, and what keeps a change
from gating within five minutes, are in [`test-timings.md`](test-timings.md).
When the rules miss a path a crate reads, add it to the planner's
`data_rules` in `scripts/affected-tests.sh`; the self-test fails until a
path a crate source names outside its directory is mapped to that crate, and
until every crate whose sources build paths from the repository root reads
both `machines/` and `vendor/`.

## Offline persistent media

```sh
```

The same `media generations`, `verify`, `verify --repair-tail`, `rollback`,
`commit` and `compact` commands accept CMOS NVRAM journals. Pass the original
64-byte `cmos.bin` with `--base` and its separate journal with `--journal`.
Exports remain 64 bytes, preserving the original clock/control prefix and the
selected generation's general RAM (0Eh–3Fh except the base-supplied shutdown
byte 0Fh). See `design/persistent-media.md`
§ CMOS NVRAM journals.

Inspections replay read-only under a shared stable journal lock. An existing
lock is opened read-only, so a 0444 lock file is supported. If the lock is absent
and its directory forbids creation (EACCES, EPERM or EROFS), inspection proceeds
without a lock and prints one line saying so. A writing session must already
have created that lock; an existing lock is never bypassed. Mutating tools still
require an exclusive lock with write access. A live journal session excludes all
tools. Never delete `<journal>.lock`: it is not a stale-PID file; deletion during
a session defeats the single-writer guarantee for both sessions and tools.
`generations` includes the base SHA-256, retained
anchor, closed ids/reasons/end offsets/counts and any unsealed tip. A closed
marker does not certify filesystem consistency or bootability.

`verify` reports binding/frame/grammar failures, recoverable-tail bytes and the
latest reconstructible state. Exit codes: **0** fully valid/closed, **1**
corruption, wrong base or I/O failure (including a missing journal and lock
conflicts, a dangling journal symlink or a
post-lock canonical-path change), **2** usage/config error, **3** recoverable tail
or unsealed commands. Reserved journal temporary names in any input/output,
including the base and resolved symlink targets, are configuration errors (exit 2).
Missing base/journal inputs are checked before locking,
leave no new files and report the input's role and path. Non-regular inputs,
including FIFOs, are refused without blocking. `--repair-tail` takes an exclusive
lock, synchronizes a full backup at an unused path, then performs normal mount
recovery/sealing. Interior damage and incomplete anchors are refused.

Rollback requires a retained closed generation; generation 0 is available only
before retention introduces a positive anchor. An unavailable id is exit 2.
After synchronizing the full backup and its directory, rollback truncates after
the chosen marker (128 bytes for 0) and synchronizes the journal. Later history
and any open tip are removed; their ids can be reused on subsequent mounts.
Keep the immutable base alongside backups. Existing backup paths (including
aliases of inputs) and reserved `.create-` filenames are refused; tools never
delete backups. On Unix a backup inherits the journal's exact permission bits
before any bytes are copied. A copy or backup-sync failure reports the retained
partial, invalid backup's path; do not use it as a valid recovery source. All I/O
errors identify the affected base, journal, lock or backup path. Tail diagnostics name
the safe truncation offset and discarded byte count separately from the failure
offset. Journal and image bytes stay unchanged on inspection.

`media commit` (alias `compact`) exports a retained closed generation, including
available generation 0, to a new raw image. It requires a shared lock and a valid
sealed tip; repair/seal interrupted history first. An occupied output, including
an input alias, is exit 2. The same-directory temporary is read back for size and
SHA-256 verification, synchronized, published by a no-clobber hard link, then its
directory is synchronized. Neither input changes. Select the new base and a fresh
journal path explicitly when continuing from an export; config is never edited.

Journal mode applies `keep_generations` after each successful checkpoint/session
close. The count includes the oldest retained point encoded as an anchor; keep=2
over ids 1–5 retains anchor 4 and id 5. Later ids/reasons survive; sequences restart
at 1. Retention verifies all retained states before file sync, atomic journal
rename under the stable lock, and directory sync. Maintenance failures
produce one warning per affected drive after every drive has been finished; they
do not turn a durable session close into a run failure. Pre-publication failures preserve the old
journal and permit retry at a later close; publication/sync uncertainty requires
reopening and verifying before further persistent work. Retention keeps exact
journal mode bits, but the replacement is owned by its creator. The next exclusive
mount removes this journal's regular decimal-named retention leftovers after safe
identity checks; it never follows a symlink or mounts a leftover. Reserved
`.retain-` and `.export-` names, like `.create-`,
cannot be mounted as journals or used for backups. Temporaries are never imported,
and backups are never pruned.

### Journal session walkthrough

Journal mode is available in Rust `MachineConfig` data and in TOML/YAML
machine-file floppy drive tables with `write = "journal"` and an explicit
`journal` path. The machine file declares the journal path; the standalone runner uses it when
loading that configuration.
This runnable Rust example uses the small WRITE DATA preset: it programs DMA
channel 2, writes one sector, drains the controller result and halts. Run from
the repository root in the devShell. Generated media and the example project's
build output stay in a new temporary directory; `cargo build -p unemupc` uses the
repository's `target/` directory.

```sh
repo_dir="$PWD"
demo="$(mktemp -d)"
mkdir "$demo/src"
cat > "$demo/Cargo.toml" <<EOF
[package]
name = "journal-demo"
version = "0.1.0"
edition = "2021"

[dependencies]
assembly = { path = "$repo_dir/crates/assembly" }
EOF
cat > "$demo/src/main.rs" <<'RS'
use assembly::{assemble, at_fdc_write, ImageSource, RunPolicy, WriteMode};
use std::{error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let directory = PathBuf::from(args.next().expect("media directory"));
    let value: u8 = args.next().expect("byte value").parse()?;
    let mut guest = vec![0xFA, 0xFC];
    for (port, byte) in [
        (0x3F2u16, 0x1C), (0x0A, 6), (0x0C, 0), (0x0B, 0x4A),
        (4, 0), (4, 6), (0x81, 0), (5, 0xFF), (5, 1), (0x0A, 2),
    ].into_iter().chain([5, 0, 0, 0, 1, 2, 1, 0x1B, 0xFF].map(|b| (0x3F5, b))) {
        guest.extend([0xBA, port as u8, (port >> 8) as u8, 0xB0, byte, 0xEE]);
    }
    guest.extend([0xEC; 7]);
    guest.push(0xF4);
    let mut config = at_fdc_write(guest, vec![value; 512], 0x600);
    let base = directory.join("disk.img");
    if !base.exists() {
        std::fs::write(&base, vec![0; config.drives[0].kind.image_bytes() as usize])?;
    }
    config.drives[0].image = ImageSource::File(base);
    config.drives[0].write = WriteMode::Journal {
        path: directory.join("disk.upfj"), keep_generations: 10,
    };
    let mut machine = assemble(&config)?;
    println!("{:?}", machine.run_session(&RunPolicy::natural(Some(10_000), None))?);
    machine.finish_persistence()?;
    Ok(())
}
RS
cargo run --offline --manifest-path "$demo/Cargo.toml" -- "$demo" 17
cargo run --offline --manifest-path "$demo/Cargo.toml" -- "$demo" 34
cargo build --offline -p unemupc
(
  cd "$demo"
  "$repo_dir/target/debug/unemupc" media generations --base disk.img --journal disk.upfj
  "$repo_dir/target/debug/unemupc" media verify --base disk.img --journal disk.upfj
  "$repo_dir/target/debug/unemupc" media rollback --base disk.img --journal disk.upfj --to 1 --backup before-rollback.upfj
  "$repo_dir/target/debug/unemupc" media commit --base disk.img --journal disk.upfj --to 1 --output restored.img
  "$repo_dir/target/debug/unemupc" media compact --base disk.img --journal disk.upfj --to 1 --output restored-alias.img
)
```

**MEASURED:** both guest runs print `Halted`. These excerpts were captured from
that generated-media run (all commands exited 0); `verify` prints the same
closed-generation report as `generations`:

```text
base sha256: 36bd753facc985aad613c884a2040210d208b1aa520e957b31ba2e1e19cd4185
retained anchor: 0
generation 0: immutable base, end 128, commands 0, sectors 0
generation 1: session end, end 2048, commands 1, sectors 1
generation 2: session end, end 3968, commands 1, sectors 1
recoverable-tail bytes: 0
latest reconstructible state: generation 2 (closed), end 3968
status: fully valid/closed
closed markers do not establish filesystem health or bootability
```

Rollback prints the warning and changes the report to generation 1:

```text
rollback to generation 1: later generations and any open tip will be removed
generation 1: session end, end 2048, commands 1, sectors 1
latest reconstructible state: generation 1 (closed), end 2048
status: fully valid/closed
```

The two export commands print:

```text
exported generation 1 to restored.img
exported generation 1 to restored-alias.img
```

The base stays all zeroes. Both exports contain byte 17 throughout sector 0 and
zeroes elsewhere; `before-rollback.upfj` retains the complete two-generation
journal. Keep the immutable base with that backup. To continue from the export,
select `restored.img` as the new base and choose a fresh journal path in Rust.
See [Supported host guarantees](design/persistent-media.md#supported-host-guarantees)
for the measured macOS/APFS behavior and storage assumptions.

## Typecheck / lint / format

```sh
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --locked -p unemupc --bin unemupc -- -D warnings
cargo fmt --check
cargo deny --all-features check advisories licenses bans sources
# With a cached advisory database:
cargo deny --all-features check --disable-fetch advisories licenses bans sources
```

`deny.toml` permits the core graph's AGPL-3.0-or-later, MIT, Apache-2.0,
Unicode-3.0 and BSD-3-Clause licences. CC-BY-SA-4.0 is a crate-scoped
exception for `unemu-pc-core`'s text fonts. No advisory is ignored. Git
sources are limited to the pinned CPU and contract repositories.

## CI

GitHub Actions runs `.github/workflows/ci.yml` on pushes to `main`, pull requests
and manual dispatches, on a GitHub-hosted x86-64 `ubuntu-latest` runner. Read the
runs with the GitHub CLI:

```sh
gh run list --repo unemu-org/unemupc --workflow ci.yml
gh run view <run-id> --repo unemu-org/unemupc --log-failed
gh run download <run-id> --repo unemu-org/unemupc   # ci-logs-attempt-<n>: ci-logs/<step>.log
```

From the repository root, run the same gates locally:

```sh
bash scripts/ci-gate.sh devshell
bash scripts/ci-gate.sh fmt
bash scripts/ci-gate.sh guard                    # publication, crate boundaries and core host interfaces (self-tests and checks)
bash scripts/ci-gate.sh clippy
bash scripts/ci-gate.sh deny                     # advisories, licences, bans, sources; all features
bash scripts/ci-gate.sh tests                    # workspace tests with the goldens' counter features (shared artifacts), plus release device tests
bash scripts/ci-gate.sh fixtures                 # build/hash-check BIOSes, FreeDOS, test386, XTIDE, HDD, VGA BIOS, open AT BIOS, at-pm-test, at-loadall-test, at-privilege-test, vga-modex-test, source archives
bash scripts/ci-gate.sh goldens                  # slow tests in the test profile; requires fixtures
```

Fixture-dependent tests print a skip message when a fetched vendor file is missing.
Set `UNEMUPC_REQUIRE_FIXTURES=1` to make a missing fixture fail with its path and
fetch script instead. The `goldens` gate always sets this variable, so a failed or
incomplete fixture fetch cannot silently pass CI. The µPD765 FAT12 test follows
the same policy when `mformat` is missing and points to `nix develop`.

### Publication guard

`bash scripts/publication-guard.sh` (the `guard` gate and a pre-commit hook)
scans tracked and untracked, non-ignored text with plain bash, grep, sed and
awk. It fails on private filesystem paths (home directories, macOS volumes and
temporary directories, Windows user profiles, the root user's home and mounts
under mnt; the script lists the exact forms), e-mail addresses outside
`example.org`, `example.com`, `.example`
hosts and the maintainer's and agent trailer addresses (an SSH login such as
`git@github.com:org/repo` is not an address), RFC 1918 and carrier-grade NAT
IPv4 addresses outside the registry tests' `10.0.0.1` (CIDR ranges are not
addresses), `Cargo.lock` sources other than crates.io and github.com git
repositories, LGPL headers outside the OPL3 port and the project's former name.
Private hostnames never appear in the repository: list them, comma-separated,
in `PUBLICATION_GUARD_PRIVATE_HOSTS`, for example
`PUBLICATION_GUARD_PRIVATE_HOSTS=nas.example,lab.example bash scripts/publication-guard.sh`.
That check runs only locally, where someone sets the variable, never in CI, and
a hit prints only the file and line.

### Crate boundaries

```sh
bash scripts/crate-boundaries.sh --self-test
bash scripts/crate-boundaries.sh
```

Emulation may reach only the contract and emulation crates, including test
and build dependencies. The check also enforces the exact external-crate
list and one resolved contract copy. Includes may not escape the repository.

### Core host interfaces

```sh
bash scripts/core-host-guard.sh              # exact host-interface exceptions in the core layers
bash scripts/core-host-guard.sh --self-test  # planted host uses and allow-list changes
bash scripts/core-host-guard.sh --allow FILE # check a candidate exception list
```

The script needs cargo and jq in the devShell. It reads the workspace's
`cargo metadata --offline --no-deps` layer tags, as the crate-boundary guard
does, and scans `src/**/*.rs` in `contract` and `emulation` packages. It
skips separate `tests/`, `tests.rs` and `*_tests.rs` files and stops each other
file at its first real `#[cfg(test)]` attribute ([core contract](design/core-contract.md)
§12.2–12.3). Line, doc and block comments (including nested and multiline
blocks) are ignored before detecting that cutoff or matching host access.
This is a spelling check: it catches common grouped and renamed imports,
including standard-stream handles, and short paths, but does not resolve
aliases at their later uses or scan past that cutoff.
It checks host filesystem, environment, network, process, threads, clocks,
OS modules and cfgs, streams and printing, mutable statics, thread-locals,
lazy caches, foreign functions, random sources and host-seeded `HashMap`s;
in emulation crates it also rejects `libc::` and `extern crate libc`.
Unsafe spellings are scanned too; `#![forbid(unsafe_code)]` in each emulation
crate makes the compiler enforce that rule throughout the crate, including tests.

`scripts/core-host-guard.allow` lists `FILE: MATCHED SOURCE LINE: REASON`.
Matches are literal full source lines with indentation and trailing whitespace
removed, keyed by repository-relative file. Every match must be listed and
every entry must still match; malformed and duplicate entries fail too. One
entry covers repeated identical lines in the same file. The initial list has
41 entries for 42 matched lines. Review and remove exceptions as host code
leaves the core. The self-test reports its case and planted-host counts. It
plants Instant in `devices`, both libc spellings and unsafe in `device`,
other host families, grouped and renamed imports, and production uses after
comments containing `#[cfg(test)]`. It checks comment filtering, separate
`tests/`, `tests.rs`, `*_tests.rs`, benches and examples, guest identifiers,
missing and stale entries, and a moved use, while excluding host-layer packages.
`--metadata FILE --root DIR` runs the same scanner on a fixture tree and its
`cargo metadata --no-deps` document. `AFFECTED_CARGO` selects a cargo wrapper,
as for the affected-tests runner. Both the bead gate's `guard` step and the
CI guard lane run the self-test and the check; CI already invokes that lane
through `scripts/ci-gate.sh`.

### Third-party licences

`bash scripts/third-party-licenses.sh [OUTPUT [TARGET]]` (in the devShell or with any cargo, jq and SHA-256 tool),
writes `THIRD-PARTY-LICENSES.md` (gitignored) for the release binaries: the
repository's own third-party components (Nuked-OPL3, the fonts, the logo) and
every crate `unemupc` link for the exact `Cargo.lock`, with the
licence files of each published crate (and, for a git dependency, of its
repository root), identical texts written once. A crate that publishes no
licence file is listed with its `authors` as copyright holders, and the
standard texts of its licences come from `LICENSES/` (MIT, Apache-2.0, Zlib, and the LLVM-exception of the Cranelift crates).
`OUTPUT` is relative to the calling directory. `TARGET` (a target triple)
limits the crates to one platform's build; without it every platform's crates
are listed. It needs only cargo and jq; set `CARGO_NET_OFFLINE=true` to read
the dependency sources from cargo's cache only. The release build sets
`UNEMUPC_SOURCE_REV` to its tag or commit, so `--about` and `--version` name the
exact source (`<repository>/tree/<rev>`); when unset or empty, they name the
repository and the package version. A non-empty `UNEMUPC_SOURCE_COMMIT` adds
`commit: <commit>` immediately after the source line. Both variables are read
at compile time.

### User-supplied ROM tests

These stay local and ignored. CI never has proprietary firmware. Find ROMs
by hash under `vendor/user-roms/` or `UNEMUPC_USER_ROMS_DIR`.

```sh
bash scripts/ci-gate.sh user-roms
```

## Releases

A release is a tag `v<version>` that matches `version` under
`[workspace.package]` in `Cargo.toml`; bump that first. The same commit raises
`NEXT_RELEASE` in `crates/pc-config/src/compat.rs` past the new version
(`next_release_is_above_the_package_version` fails until it does); rows already
written for the release keep their literal version. The maintainer pushes the
tag and creates and publishes the GitHub release for it. Publishing starts
`.github/workflows/release.yml`, which builds `unemupc` and
attaches them to that release; nothing goes to a package registry.
Before tagging, run every test tier on the whole workspace, including the
user-ROM tests CI never has:
`UNEMUPC_REQUIRE_FIXTURES=1 UNEMUPC_USER_ROMS_DIR=/path/to/roms bash scripts/affected-tests.sh --all --tier all`.

```sh
git tag -s v0.1.0 -m 'unemupc 0.1.0' && git push origin v0.1.0
gh release create v0.1.0 --repo unemu-org/unemupc --verify-tag --title 'unemupc 0.1.0' --notes-file NOTES.md
gh run list --repo unemu-org/unemupc --workflow release.yml
gh workflow run release.yml --repo unemu-org/unemupc -f tag=v0.1.0   # build again, replace the assets
```

The release gets four archives and `SHA256SUMS`:

- `unemupc-<version>-x86_64-unknown-linux-gnu.tar.gz`: Linux x86-64, built
  on Ubuntu 22.04; needs glibc 2.35 or newer.
- `unemupc-<version>-aarch64-unknown-linux-gnu.tar.gz`: Linux arm64, built
  on the hosted Ubuntu 22.04 arm64 runner; the same glibc 2.35 floor.
- `unemupc-<version>-aarch64-apple-darwin.tar.gz`: macOS on Apple silicon,
  unsigned, built on `macos-latest`.
- `unemupc-<version>-x86_64-apple-darwin.tar.gz`: macOS on Intel, unsigned,
  built on `macos-15-intel`, GitHub's last Intel macOS image (offered until
  about August 2027).

Each archive unpacks to
`unemupc-<version>-<target>/` with `unemupc`, `LICENSE`, `README.md`,
`THIRD-PARTY-LICENSES.md` from `scripts/third-party-licenses.sh` for that
target, and `notices/`: the repository's own notices that file quotes and
`LICENSES/`, at their repository paths. The workflow appends download notes
to the release text once, including how to clear the macOS quarantine flag
(`xattr -d com.apple.quarantine unemupc`).

The binaries are built outside Nix, with rustup at the devShell's Rust
(`RUSTUP_TOOLCHAIN` in the workflow; a step checks it against
`rust-version`), `--locked --release`, `--remap-path-prefix` for the
workspace, cargo's registry sources and git checkouts and the toolchain, and
`UNEMUPC_SOURCE_REV` set to the tag and `UNEMUPC_SOURCE_COMMIT` to the full
40-hex commit, so `--about` and `--version` name `<repository>/tree/<tag>`
followed by `commit: <commit>`. A check step fails the job when `strings` finds
the runner's home, the workspace, cargo's home or the toolchain in a binary,
or, on macOS, when `otool -L` lists a library outside `/usr/lib` and
`/System/Library`.
Every target builds on its own architecture and runs `unemupc --version`;
should a target ever be cross-compiled, it skips only that execution. A
manual run (`workflow_dispatch`) with `upload` false builds and checks the
archives of an existing tag without attaching them to the release.

Verify a download in the folder that holds it and `SHA256SUMS`:

```sh
sha256sum --ignore-missing -c SHA256SUMS         # Linux
shasum -a 256 --ignore-missing -c SHA256SUMS     # macOS
```

## x86jit (CPU core)

```sh
# develop against a local x86jit checkout: a gitignored override, never a path dep in Cargo.toml
cat > .cargo/config.toml <<'TOML'
[patch."<the git URL x86jit-core is pinned to in Cargo.toml>"]
x86jit-core = { path = "<your x86jit checkout>/x86jit-core" }
x86jit-cranelift = { path = "<your x86jit checkout>/x86jit-cranelift" }
TOML
git -C <your x86jit checkout> rev-parse HEAD    # must match the rev in Cargo.lock for goldens to be valid
```

A change the machine needs from the CPU lands in x86jit under its own beads and gate; this repo
then re-pins and re-runs the slow goldens. See `dev-setup.md` § CPU core.

## Guest test-ROMs

```sh
nasm -f bin boot.asm -o boot.bin             # flat binary for the guest
# (or nasm -f elf + ld + objcopy for larger programs)
```

## Pre-commit

```sh
pre-commit install                                  # one-time, per clone
pre-commit run --all-files                          # run active hooks
pre-commit run --all-files --hook-stage manual      # run staged-as-manual hooks too
```

## beads (`bd`) — open work

```sh
bd memories                                      # the shared working rules — read first
bd ready --exclude-type epic                     # unblocked work, highest priority first
bd list --status in_progress                     # what is claimed
bd show <id>                                     # one bead
bd list --type epic                              # the themes
bd create --title "<t>" --description "<d>" --acceptance "<ac>" --type task --priority P2 \
          --parent <epic-id> --no-inherit-labels --labels <labels>
bd update <id> --claim                           # before writing code
bd update <id> --append-notes "<progress>"       # never --notes on an existing bead
bd close <id> --reason "<commit> — <what landed>"
bd list --external-ref backlog:TASK-41           # the bead an old task id became
```

Details: [`working-on-tasks.md`](working-on-tasks.md).

## Backlog.md — docs and decisions only

```sh
backlog doc create "<title>"                      # → docs/doc-N - Title.md
backlog decision create "<title>"                 # → decisions/decision-N - Title.md
```

Never `backlog task create`: tasks moved to beads.

## Speed A/B on the bench runner

The dispatch-only Forgejo workflow `.forgejo/workflows/bench.yml` compares two
x86jit pins on the `bench` runner. In Forgejo's Actions web UI, select **Speed
A/B**, choose **Run workflow**, and enter `a` and `b` (full SHAs, branches or
tags). `ref` selects the same unemupc source for both variants (default `main`);
`workloads` defaults to `open,win95-boot,win95-game`, `engines` to `jit`, and
`repeats` to `3`. User-media workloads are skipped with a single note when their
local inputs are absent. The workflow becomes dispatchable after it reaches
the main branch through the read-only mirror. It has no push or pull-request
trigger and uses no secrets.

For a local comparison, enter the devShell and run:

```sh
bash scripts/bench.sh --a <x86jit-revision-a> --b <x86jit-revision-b> \
  --ref HEAD --workloads open --engines jit,interpreter --repeats 3 \
  --out ./bench-output
bash scripts/bench.sh --help
bash scripts/bench-selftest.sh
```

The output directory must be new. `--offline` uses cached dependencies; passing
full SHAs also avoids revision lookup. `BENCH_CARGO` can name a Cargo wrapper.
The script archives the selected committed ref into two separate temporary source
trees outside the worktree, so parent Cargo configuration cannot override either
CPU pin. It replaces the CPU pin and its test constants, updates the lockfile only
when the pin changes, and verifies every `x86jit-*` package in both the lockfile
and Cargo's locked metadata against the exact requested git source and full SHA.
Path and patch overrides fail before workloads run. Release builds use the locked
dependencies and separate target directories under the output directory.
Each build captures verbose Cargo output and checks the `x86jit-core` rustc
invocation for `-C codegen-units=1`, as required by the workspace release profile
override. The log prints `x86jit-core codegen-units=1: yes/no` for each variant;
a missing compile invocation or different codegen-unit count aborts the run.
Each measured build (both open examples, the Windows 95 test binary, and the
CLI) also checks Cargo's JSON `compiler-artifact` records for `x86jit-core`.
Every record, including a reused artifact, must omit `test-hooks` from its
`features`; missing records or enabled hooks abort the run. This keeps the
interpreter code generation representative of user builds. Bench builds leave
`jit-counters` disabled; counter assertions run with
`--features pc-harness/jit-counters,machine-file/jit-counters` in the goldens lane.
No extra build is needed for these checks.
Uncommitted changes are excluded. The selected ref must contain the open probes'
`UNEMUPC_PROBE_ENGINE` and startup-count hooks. The 286 reference cases always use
the interpreter because the host JIT requires a 386 or newer CPU. The open table
row covers the whole example process and all its cases, including guest setup
and warmup. An optional `served_vga_stores` example is included when present.

JIT rows use synchronous tier-up by default: the script sets
`UNEMUPC_JIT_SYNC_TIER_UP=1` for the measured A/B and optional profile passes.
The CPU backend reads this hook once when each JIT VM is constructed. Only the
exact value `1` disables background compilation; an unset or other value leaves
the interactive default unchanged. Hot blocks compile on the vCPU at the existing
threshold and publish immediately, so the first compiled entry occurs at the
same guest retired count every run. Compilation counts in the measurement.
A selected ref without this hook is rejected for synchronous JIT rows.
Pass `--jit-background-tier-up` locally, or set the dispatch input
`jit_background_tier_up: true`, to retain background tier-up for wall-time studies.
The script clears inherited hook values for background and interpreter rows.
Each JIT row's summary names its mode for both variants.

Linux requires `perf` and GNU `time`. Its primary metric is host user-space
instructions retired (`perf stat -x, -e instructions:u,cycles:u`) divided by
guest retired instructions. This count is largely insensitive to competing
host load. macOS uses `/usr/bin/time -l`; its retired-instruction count includes
both user and kernel execution and must not be compared directly to Linux.
Cycles, wall seconds and peak RSS are supporting metrics and remain sensitive
to host conditions. The counter covers the whole process, including compilation
(on the vCPU or background thread), boot, harness and cleanup; it is not a
measurement of guest execution alone. Compare pin against pin with the same source, workloads and engine.
Guest retired counts and named milestones must match on every run, including
repeated runs of the same pin; any difference aborts the comparison.

Pairs alternate A/B, B/A, A/B. The table gives instruction mean, minimum and
maximum, host instructions per guest instruction, A-to-B percentage change,
the range of paired percentage changes, mean cycles and wall seconds, and
maximum peak RSS. The verdict compares the absolute change against three times
the A/A instruction range divided by its mean. With only one pair, no noise
verdict is possible. This is a practical spread estimate, not a significance
test; use more repeats for close results.

The optional dispatch input `profile` (default empty, off) accepts a
comma-separated subset of `open,win95-boot,win95-game`, or `all`. Locally pass
`--profile win95-boot` (or `--profile all`). After all A/B counter passes, it
runs each selected command once more per selected engine, for B only.
`profile_a: true` / `--profile-a` also profiles A. `open` selects both open
examples when available. Missing-media workloads remain skipped.

On Linux the extra pass uses `perf record -e instructions:u` with a fixed
sample period derived from that variant's measured instruction count, targeting
10,000 samples per run. It records self time without call graphs; cycles are
not sampled. Each profile adds approximately one workload runtime plus sampling
and symbol-processing overhead. With three A/B pairs, profiling B for all
workloads adds one run to six (about 17% more execution time before overhead);
including A adds two (about 33%). Builds are reused. Select fewer workloads or
pairs when close to the job's unchanged 170-minute limit. These are run-count
estimates; the runner's actual overhead must be measured.

The shared harness backend reads `UNEMUPC_JITDUMP_DIR` before compiling any
units, enabling the same zero-filled jitdump writer as `unemupc --jitdump`.
The profile driver sets it only for JIT profile passes. On Linux the writer
keeps an executable mapping of its dump so `perf inject --jit` can discover it.
Initialization opens and constructs one writer under a lock, including concurrent
first use. The dump still contains zero-filled code bodies only.

Profiles retain DSO build IDs without populating the persistent build-id cache;
local binaries remain available throughout symbol processing. Valid Rust closure
and const-generic names are kept. All compiled guest symbols collapse into one
`compiled guest code` row; its share is also in the header even when below the
top 25. The `memfd:x86jit-code` backing is counted there even when injection fails
or succeeds without producing named samples; the latter prints a fallback note.
Other anonymous executable samples are estimated as compiled guest code for JIT
runs, with a separate estimate note because they can include host mappings.

Profiles print only the workload/engine/variant, total samples, compiled-code
share, and up to 25 host symbols ranked by self sample share. One DSO category
line gives shares for the main binary, libc, loader, vdso, compiled guest code
and other; parentheses give each category's unresolved share of all samples.
Classification uses DSO basenames internally and prints only these fixed category
names, never paths or arbitrary DSO names. This locates unresolved samples in
system libraries or the main binary. Unresolved includes missing symbols and
host symbols with paths or addresses rejected by the publication sanitizer;
these become `unresolved host code`. Profiler diagnostics, raw samples, JIT
names, addresses, media paths and guest output stay private.

Unavailable recording/reporting prints a fixed skip note without failing the
comparison; macOS prints a Linux-only note. Every profile pass deletes its perf
data, injected files, jitdump directory, generated ELF files and private logs,
on success, failure, SIGINT or SIGTERM. On interruption the driver stops the
profiler and workload process group, waits for its child, and only then removes
private files. No profile artifacts are uploaded.

The media root defaults to `/bench-media` and can be changed with `--media`.
The runner mounts it read-only via `vars.BENCH_MEDIA_HOST_DIR`. Retained stage
copies and media temporary files stay inside the output workspace: the driver
sets `TMPDIR` under its scratch directory, which the resume helper and Python
media builder respect. Temporary source archives are removed on exit. Boot rolls a copy of stage 4 back to journal
generation 2 before running stage 4 again. Resumed
stages only need the setup-source variable to be set: the driver passes the ISO
path, since these stages do not rebuild setup media or require ISO extraction. The game workload resumes stage 5 and
ends after demo step 6 by default; locally use `--stop-after-step N` to change
it. The selected unemupc ref must contain the opt-in hook. The test hook
`UNEMUPC_BENCH_STOP_AFTER_STEP=N` is opt-in and finishes the journal cleanly
immediately after that step's FINDINGS output. Without the
variable, the complete demo test retains its existing behavior. Demo FINDINGS
retired counts are per-step deltas: the game row uses the selected step's count
as requested. The summary also checks the desktop and every earlier step for
identity. Its host/guest ratio includes the host cost of boot and earlier steps,
so interpret it only as a comparison of the same workload between pins, not as
the isolated cost of executing that step.

**Privacy:** raw user-media output can contain commercial screen text, frame
data and hot code addresses. Every run redirects all output to private files
(mode 600). Only pass/fail, retired counts and milestones, host instructions,
cycles, wall seconds, peak RSS and the reduced host profile described above may enter the public summary. Never print the
product key, raw output, FINDINGS details or frame hashes. Never upload the
output directory as an artifact. The workflow appends only `summary.md` to the
job summary and removes the entire output directory, including scratch images
and raw logs, even after failure. Local users must keep those files private and
delete them when finished.

## Differential engine campaign

The reusable `pc_harness::differential` runner mounts the same configuration
independently for the interpreter and JIT. Writable disks get separate volatile
overlays; immutable bases retain the normal full SHA-256 verification. Run the
open campaign, including the ignored workloads, with:

```sh
UNEMUPC_REQUIRE_FIXTURES=1 UNEMUPC_DIFF_LONG=1 cargo test --offline --no-fail-fast \
  -p pc-harness -p machine-file \
  --features pc-harness/jit-counters,machine-file/jit-counters \
  diff_engines_ -- --ignored --nocapture
cargo test --offline -p pc-harness --lib differential
```

The full matrix uses `UNEMUPC_DIFF_LONG=1`. Without it, the same 33 test
functions retain 56 workload variants: test386 runs on the 486, and large RAM
uses 128 MiB on the 386 and 256 MiB on the 486, both flat and paged. The slower
386 test386 run and the other eight large-RAM variants require that explicit
opt-in. Other campaign workloads remain in the goldens gate. The local gate-equivalent
CI selection passed in 199 seconds (180.12 seconds inside libtest binaries);
the full selection exceeded five minutes. These are local measurements, not a
guarantee for other CI hosts.

All long cases use the `diff_engines_` name prefix. Append a more specific
substring, such as `diff_engines_smc_` or `diff_engines_generic386_dos32a_raw`,
to select a subset. Run through the shared-machine cargo wrapper when working
under a supervisor brief. No private media test is selected by this prefix.
The CPU revision is the exact `Cargo.lock` pin; rerun the campaign when it moves.

Each checkpoint compares retired instructions, virtual ticks and virtual steps,
all general registers, materialised flags, segment selectors and caches, control
and table registers, debug/test registers, x87 registers/environment, vector
registers, interrupt readiness, pending NMI/readiness, effective and queued A20,
hashes of physical RAM (including off-screen CPU-backed video RAM), every
synchronized device snapshot, mounted disk sectors, and display picture
serials/hashes. Observation serials increase when a captured picture changes.
Checkpoint diagnostics print no guest code, memory bytes, media paths or digest
values. RAM and sector hashes retain all 256 SHA-256 bits; picture fingerprints
retain the first 64. Device snapshots compare byte-for-byte. Hashes are diagnostic
fingerprints, not collision proofs.

Media checks hash every readable 512-byte ATA/floppy sector, a conservative
superset of written/overlay sectors. They cover every controller/unit and floppy
catalogue entry, including ejected media, and include ATA's completed sectors
before an active command submits its batch. Partial ATA words remain device
snapshot state; floppy DMA commits its bytes at completion. Sector mismatches
name only controller index, unit, catalogue entry and LBA. Reads use the existing
sector-media interface; immutable bases remain read-only and retain full SHA-256
verification. Read-only optical media have no written sectors. This deliberately
avoids changing persistence or splitting active write batches. Cost grows with
mounted capacity: one 32-byte digest per sector plus full streaming reads at each
check of writable media, rather than only the size of the written overlay.
Immutable, write-protected fixed disks are fully hashed once per independently
mounted run and reuse that fingerprint at later checks; no command can change
those sectors. Their normal full base-image SHA-256 verification is retained.
Removable floppy catalogues are reread because insertion can change their view.

ATA observation reads at most 2,048 sectors (1 MiB) at a time through the mounted
media's batch interface. The digest stays SHA-256 of each individual sector in
LBA order, including a final short batch. ATA's completed command prefix overrides
backing media without reading the shadowed sectors. Journal and sparse mounts
use the parent's bounded batch view, checking the original parent before and
after each range; replayed frames still receive their checksum/LBA/sequence
checks. Range-only limitations (such as EOF or an unsupported window) fall back
to individual reads without latching an error if those reads succeed. Genuine
frame failures latch `journal read` immediately, keep the failed sector zero
even if a retry would succeed, and recover readable neighbours individually.
Other host range failures also latch their error before recovery. The latch
refuses later journal checkpoint, finish and persistence operations. Providers
without a batch implementation use the default sector loop. Guest reads and
timing keep their existing single-sector path.

The ignored unit test `measure_journaled_media_checkpoint` measures three
checkpoints of a synthetic 500 MiB journaled disk with 20% replayed sectors,
current-session replacements and a completed prefix of an unfinished ATA
command. It verifies every sector digest against generated bytes, reports elapsed
host time plus base-read, metadata-check and replayed-frame-read call counts,
and removes its temporary media on completion:

```sh
cargo test --offline -p pc-harness --lib measure_journaled_media_checkpoint -- --ignored --nocapture
```

Run through the shared-machine cargo wrapper under a supervisor brief. Full
base verification and journal replay happen before timing. The counters measure
read calls, not kernel syscall tracing; page-cache state and shared host load
can affect elapsed time. The comparison still stores one digest per sector and
hashes every writable sector at every checkpoint.


Device coverage is bounded by each device's existing `save()` contract. At this
CPU pin the public x86jit API exposes only a pending-IRQ boolean, not its vector,
and no separate STI/SS shadow or raw NMI blocking/remembered bits. Those values
remain excluded; NMI pending/readiness and interrupt readiness do not fully
replace them. No CPU dependency change is made to obtain them. The public VM API
also has no non-mutating guest-linear translation/permission probe using the
vcpu's current TLB; its memory probes address physical backing. Running extra
guest instructions at arbitrary private checkpoints would change architectural
state, page-table accessed/dirty bits, fault state and the TLB being observed.
Therefore no checkpoint TLB probe or raw cache comparison is claimed. Existing
test-owned CPU ceiling programs exercise paged aliases and CPL3 access, while
the open paging/V86 goldens exercise permission faults; they provide behavioural
coverage, not a fingerprint of all effective translations at each checkpoint.

The open runner checks every clocked frame stop as well as the periodic retired
instruction boundary. Input boundaries use the existing scancode injection path
and the same absolute virtual steps on both machines. When halted-time rounding
passes the requested step, input is delivered once at the first reachable
boundary, with the same applied time on both engines. Explicit virtual-step
milestones support session scripts and external device events. Halted time is
bounded by the workload's absolute virtual-step limit; it does not count as a
retired instruction. The limits intentionally leave room after boot for device
activity and the scripted ECHO-to-file/DIR session.

| Workload | Retired instructions per periodic checkpoint | Virtual-step limit |
| --- | ---: | ---: |
| Generic 386/486 POST | 1,000,000 | 24,000,000 |
| Generic FreeDOS boot/session | 1,000,000 | 25,000,000 |
| DOS/32A raw/VCPI and JemmEx | 1,000,000 | 24,000,000 |
| ATAPI El Torito | 1,000,000 | 20,000,000 |
| SeaVGABIOS VBE functions | 1,000,000 | 20,000,000 |
| i386 protected mode | 4,096 | 500,000 |
| i386/486 paging and V86 | 64 | 50,000 |
| test386 | 100,000 | 100,000,000 |
| Bochs VBE synthetic programs | 100,000 | 2,000,000 |
| CPU speed ceiling probes | 100,000 | 1,000,000 |
| SMC stress, each mode | 100,000 | 20,000,000 |
| Shadow RAM warm/lock | 100,000 | 10,000,000 |
| Large RAM, each size/board/mode | 100,000 | 2,000,000 |
| Synthetic SB16 byte/word, OPL | 251 | 24,000 |

These intervals keep full-RAM hashing out of the instruction loop. Raster stops
can produce substantially more checkpoints than the periodic interval alone.
The 128/255/256 MiB tests deliberately pay the cost of hashing all populated RAM.
The SMC fixture is assembled at test time by NASM from
`tools/differential/smc.asm`, with `MODE=0..3`: real, protected 16-bit, flat
32-bit and paged 32-bit. It warms a callable routine, patches immediates and
absolute displacements, rewrites an opcode, writes through a distinct linear
alias under paging, mutates hot data on the executable page, and copies a new
routine over it with REP MOVSB. Before the first patch a port marker stops an
additional JIT run. Its compiled-retirement counter must exceed 40,000; all
instructions outside the padded target before that marker total fewer than
40,000 (including page-table setup). This proves the patched routine itself
executed compiled code. Sixteen rewrite rounds retain a warm SMC workload in
every mode. That same stopped machine then performs the patches and must reach
the campaign's identical final state.

On divergence the runner reports the component, checkpoint, last matching
checkpoint, both instruction counts, CS:EIP, decoding mode and paging status.
It constructs fresh machines, replays the matching cap/input history, and
reduces the actual differing window by sixteen down to single steps. A mismatch
inside the replayed prefix discards the suffix back to the last actual matching
observation and narrows that earlier window, even if the previous interval was
already one. Halted-time rounding that prevents a smaller reachable boundary is
reported explicitly. A mismatch
that fails to reproduce is reported as such, rather than called a pass. The
first single-step difference is local to the last observed matching window;
sparse checkpoints cannot rule out an earlier transient divergence that had
already reconverged. The log's `DIFF_RESULT` lines record compared instructions,
checkpoint count, compiled blocks published and stopping outcome. With the
`jit-counters` feature, `compiled_retired` additionally counts instructions
that actually executed in compiled code. Publication
alone does not prove that compiled code executed. The goldens gate and affected
golden runner enable these counters. Warm workloads require positive compiled
retirement in the sampled run and both controls. Explicit cold exceptions are
the fixed 112-instruction Bochs window and 867-instruction V86 fixtures (both
chips); those finish without enough hot repetition to guarantee compilation in
an uninterrupted run. Warm V86 coverage comes from JemmEx and the CPU ceiling
probes. SB16 synthetic runs use 24,000 steps to warm their post-setup loop.

Every open workload also runs both engines with no periodic/frame checkpoints
(input boundaries and final state only), and with interval `N * 7 / 5 + 1` and
phase `interval / 3`. All three final states and stopping outcomes must agree.
The final picture hash is compared across schedules; observation serials are
excluded there because they count samples. Each schedule still compares picture
serials between engines. These controls expose changes hidden or introduced by
short execution caps and require additional CPU work.

The IBM 5170/80286 configuration cannot select the JIT. Its existing POST,
FreeDOS and AT-only goldens remain interpreter regression gates. The synthetic
audio programs additionally run on a generic 486 for differential coverage;
this is not evidence that an AT JIT exists.

For local Windows 95 stages, opt in with `UNEMUPC_DIFF_ENGINES=1` on the existing
`user_media_win95_stage*` commands. `UNEMUPC_DIFF_INTERVAL` sets the retired
instruction sampling interval (default 2,000,000). The interpreter drives the
existing stage script and a JIT companion receives the same keyboard, mouse and
explicit reset events at the same virtual steps. Stage milestones force checks.
The companion synchronizes the primary's HLT idle limit, host step cap,
scheduler, served-device-access policy and turbo selection before execution;
replay factories retain the same settings. It records every requested run cap,
policy change, event and milestone, including unobserved short slices. Replay
uses the live runner's absence of raster stops before refining a mismatch.
Assembly, input, persistence and replay failures at this private boundary keep
only a safe error category; underlying host errors and paths are discarded.
Separate copies of the initial journals preserve their replayed generations;
base images are never rewritten. The private hook is not part of the open
campaign and must be run locally by the maintainer. Its diagnostics contain
addresses, counts and component names, with guest code bytes withheld.

## Bulk string I/O A/B

`UNEMUPC_DISABLE_STRING_IO=1` disables bulk string-port callbacks for diagnostics
and tests. It is read once when each CPU is constructed; ordinary in-process
single accesses remain enabled. `X86JitCpu::set_string_io_enabled` permits tests
to select the same policy without changing the process environment. No guest
configuration or timing parameter changes.

The project-owned protected-mode probe reads 4 MiB with REP INSW and writes
four sectors of word-counter data starting at `0xa500` with REP OUTSW on a
volatile overlay. Rebuild its ROM with
`nasm -f bin tools/ide-string/rep-insw.asm -o tools/ide-string/rep-insw.bin`.
The integration test compares both CPU engines, both IDE channels, full mapped
RAM, register diagnostics, disk SHA-256, settled device states and virtual time.
It also checks every disk byte against the expected counter or unchanged base
content independently of the on/off comparison.
A second test compares successive caps inside REP at three CPU clock ratios.

```sh
cargo build --offline --release -p pc-harness --example ide_string_io --features host-profile,jit-counters
UNEMUPC_JIT_SYNC_TIER_UP=1 /usr/bin/time -l target/release/examples/ide_string_io jit
UNEMUPC_JIT_SYNC_TIER_UP=1 UNEMUPC_DISABLE_STRING_IO=1 /usr/bin/time -l target/release/examples/ide_string_io jit
```

Use the build's target directory when a wrapper overrides `CARGO_TARGET_DIR`.
The passive host-profile observer counts actual port handler calls (single
accesses and whole chunks), including accesses returned to the machine loop.
The printed serving counters separately count chunks and their elements;
`ports` retains its existing element-count meaning. `/usr/bin/time -l` on macOS
reports host instructions for the whole process, including setup and hashing.
The probe also prints `proc_pid_rusage` host instructions on macOS, measured
only around execution (including JIT compilation), excluding setup and hashing;
this works when the sandbox blocks the time tool’s sysctl.

The real-mode FreeDOS CD-driver golden also runs chunks on/off on both engines,
comparing each million-step poll through the directory listing and file read.
Enable the passive observer to print secondary-IDE task-file/data handler counts:

```sh
cargo test --offline -p pc-harness --features host-profile,jit-counters --test atapi_cdrom_golden real_mode_cd_driver_chunks_match_single_service_on_both_engines -- --ignored --exact --nocapture
```

This test uses the same open BIOS, FreeDOS, UDVD2, SHSUCDX and project ISO as the
CD golden. It compares all RAM/media hashes, registers, device snapshots, clocks
and output bytes and requires positive bulk use in each enabled run.
