# Guest debugger

A guest debugger for unemupc (upc-6q9). Status: **direction accepted** by the maintainer on
2026-11-30 (decisions in § 13); the read-only debug core and command interpreter
and the read-only GDB adapter are implemented (see § 2 and § 11). Grounded in
unemupc `e08f19af` and x86jit `be1157ee`. Items marked *(to verify)*
or *(to measure)* are not confirmed from code. Prior-art notes are from the tools'
documentation as recalled, not re-read for this note.

## 1. Recommendation in short

1. **One debug core, two doors.** A front-end-neutral debug core (stops, views, a text
   command language) in unemupc, opened through the **gdb remote serial protocol** (the
   `gdbstub` crate) for interactive work and through **batch command files** for agents, CI
   and repeatable probes. No UI of our own now.
2. **gdb carries the generic half, `monitor` the PC half.** Registers, memory, breakpoints,
   watchpoints, stepping and reverse execution are standard packets. Segments, descriptors,
   paging, physical memory, devices, the retired clock and write logs are `monitor`
   commands, and the same commands run in a batch.
3. **Determinism is the main feature.** A position is a step count. Every stop reports it,
   any position can be reached again, and reverse execution is a checkpoint plus a re-run.
   That needs an in-memory machine checkpoint, which does not exist yet.
4. **The first slice needs no x86jit change.** The machine's exact step caps and x86jit's
   existing page-write marks answer "who writes this page" today, slowly but exactly.

## 2. What exists today

The `debug` crate (`pc` layer) is host-free: a `Debugger` accepts a line and a
borrowed `Machine<C: Cpu>`, and returns a `Reply` with text, output class,
success flag and `Position { steps, retired }`. The optional `gdb` crate serves
this core through a loopback RSP listener.
`Cpu::debug_registers` exposes full 32-bit registers, EFLAGS, six loaded
segment caches, control registers, descriptor-table registers, LDTR/TR,
CPL, regime, paging, the physical address width and the descriptor format. Unsupported backends
return `None`. The pinned CPU has **no CR4 state**; `regs` reports
`cr4=unavailable`, never a fabricated value.

`step [n]` runs `Machine::run_bounded(Some(now + 1))` repeatedly, keeping the
normal scheduler, IRQ delivery and device completions. As with `--max-steps`,
a REP iteration is a step and halted time counts separately from retirement.
Stepping **requires `cpu.engine = "interpreter"`**: JIT-configured machines
are refused before execution because the pin exposes no production engine
switch. Read-only views work with either engine. Ordinary execution calls
none of the new seam methods.

The command set is `pos`, `regs`, `gdt`, `idt`, `ldt`, `tss`, `pt`, `xlat`,
`xp`, `x`, `u`, `dev`, `step`, `help` (`help` gives syntax and bounds).
Addresses are hexadecimal; lengths and counts are decimal. `u` defaults to
cached CS:EIP, uses Intel syntax and obtains bitness from the mode or the
selected descriptor's D bit. Numeric selectors walk the GDT/LDT; named
segments use the loaded cache, retaining the real-mode reset/unreal base.
Real mode retains the cached CS.D decoding width after PE clears; V86
always decodes 16-bit code and uses paragraphs, but its IDT still contains
protected-mode gates. Segmented disassembly wraps the next IP at the code
width while checking each instruction's bytes against the segment limit.
`dev` reports halt state and the device tick; detailed device registers are
deferred.

Physical inspection bypasses paging/A20 and refuses MMIO and holes. Linear
inspection walks page tables without setting accessed/dirty bits or raising
a guest exception, then applies physical bus width and A20 (also to page-table
fetches). Page permissions are displayed, not enforced for debugger reads.
The walker supports 4 KiB pages and, with an explicitly supplied CR4.PSE,
4 MiB pages; the pinned 486 implements no CR4/PSE, so large-page entries on
that backend yield a textual error. GDT/LDT limits, presence, expand-down
bounds and segment D/B bits are checked. On an 80286, reserved descriptor
bytes 6–7 do not contribute base/limit bits or G/D flags. GDT/LDT entries
distinguish code/data segments, gates (target, parameter count, DPL and
presence), and named LDT/TSS system descriptors. Task views decode 16/32-bit TSSes.

Guest content is disabled by default. Execution failures show typed error
kinds, CS:EIP and linear addresses without guest bytes; full error text is
available only with the guest-content gate enabled. `regs`, `tss`, `xp`, `x`, `u` are
classified as `GuestContent` and refused before reading unless
`Debugger::set_guest_content(true)` was called. Structural commands remain
available; failed dumps never return partial bytes. Tests and text goldens
use only open firmware and project-owned programs.


| Piece | Use for the debugger |
| --- | --- |
| Exact step caps: `Machine::run_bounded(cap)`, `--max-steps`, `--diag-at N` | Run to a position; a cap of now + 1 is a single step. A report at a cap changes nothing the guest sees (`assembly::diagnostic` tests) |
| `MachineDiagnostic` (CPU, code trail, PIC, 8042, PIT, A20, CMOS, VGA, read without guest access) and the delivery log with retired stamps (`--trace-exceptions`) | Device views as they are; catching a vector. The legacy CPU diagnostic keeps 16-bit fields; `Cpu::debug_registers` supplies the full-width debugger view |
| x86jit `Vcpu::cpu` is public: CR0, CR2, CR3, GDTR, IDTR, LDTR, TR, six segment caches, CPL | Registers and descriptor caches with no new API |
| x86jit `Vm::watch_range` / `take_dirty_ranges`: per-page write marks on physical pages, code pages included | Write watch with no new API; page granular, no writer |
| x86jit `run_steps(1)`; `disasm::disassemble` (iced-x86, AT&T, 16/32-bit) | Stepping and our own disassembly |
| x86jit interpreter has a per-instruction site (`IrOp::InsnStart`, used only by its lockstep trace) | Where a breakpoint check belongs. **No embedder hook exists today** |
| `Device::save` / `restore`, validated, with time base | Half of a checkpoint. **The machine never calls `restore`**; `PcMachine::save_state` answers "a PC has no saved state yet"; `deferred.md` defers whole-machine snapshots, to revisit when "a replay/debug or golden-snapshot workflow needs" one |
| x86jit vCPU state outside `CpuState` (pending IRQ, STI and SS shadows, NMI state, retired count, pending completions) is private | Blocks a correct CPU checkpoint from outside |

## 3. Protocol and front ends

`gdbstub` 0.7.10 (docs.rs and README checked): MIT or Apache-2.0, can forbid `unsafe`, TCP
and Unix sockets. It supports continue, step, **reverse step and reverse continue**
(`bs`/`bc`), software and hardware breakpoints, read/write/access watchpoints, custom
`monitor` commands and a target-description override. `gdbstub_arch` 0.3.3 offers only
`X86_SSE` and `X86_64_SSE`: no control registers, no descriptor state, no 16-bit target, so
we write our own `Arch` and description.

| Option | Gives | Costs |
| --- | --- | --- |
| **gdb remote protocol** | gdb, lldb, Ghidra, IDA, Binary Ninja and rizin attach unchanged; Python through gdb; reverse-execution packets; a small crate | Flat address model; awkward 16-bit code; no physical memory, descriptors or devices; a round trip per step makes client-side mass stepping slow |
| Built-in debugger (Bochs, DOSBox-X) | PC-aware commands: linear, virtual and physical breakpoints, `info gdt`, break on mode switch or `INT 21h/AH` | We build and maintain the UI and views; no link to Ghidra or IDA; a GUI needs mock-ups |
| Web or TUI inspector | Device panels at a glance | The largest build; needs an API underneath anyway; the front end is another repository |
| Own scripting API over a socket | Best automation | A second protocol and client library; gdb already has Python, and our automation is Rust tests and agents reading text |

**Recommend the combination in § 1.** A built-in debugger's value is its command set, not its
screen: we take the command set as `monitor` commands and leave the screen to existing tools.
An inspector or viewer pane can sit on the same core later. gdb 18 runs on the ARM64 macOS
host as a remote client and knows `i8086` and `i386`; a devShell gdb is *(to verify)*.

## 4. x86 segmentation

**Prior art.** QEMU's stub reports the raw EIP and selectors, treats addresses as linear
through the guest page tables, has a physical-memory switch (`Qqemu.PhyMemMode`), adds the
control registers to its description, and leaves real mode to user macros (`$cs*16+$eip`).
Bochs' own debugger separates `lb`, `vb` and `pb` (linear, selector:offset, physical) and has
`info gdt|idt|tab`, `page` and `modebp`. We follow QEMU on the wire and Bochs in `monitor`.

| Topic | Rule |
| --- | --- |
| Wire addresses | **Linear.** Reads walk the guest page tables without touching accessed or dirty bits and apply the A20 gate. Unmapped addresses are errors; device windows are never read |
| Program counter | With CS base zero (flat 32-bit code, where the Windows games and ring 0 live) `eip` is exact. Otherwise (real mode, 16-bit protected, V86) the stub reports **CS base + EIP** as `eip`, so breakpoints, `x/i $pc` and stepping agree; the true offset is `$ip_off`. `monitor pc offset` restores the raw value |
| Registers | i386 core and x87, plus CR0, CR2, CR3, base and limit of the six segments, GDTR, IDTR, LDTR, TR, CPL, `$retired`, `$step` (both usable in gdb conditions) |
| Breakpoints | Linear, compared with CS base + EIP at instruction start, kept in the stub. **Guest memory is never patched.** `monitor bp SEL:OFF` and `monitor bp phys ADDR` add the other two kinds |
| Watchpoints | Linear on the wire, resolved to physical pages and re-resolved at each stop; `monitor watch phys ADDR LEN` directly |
| Disassembly | `monitor u [ADDR] [N]` is the guaranteed path: bitness from CS.D, real mode or V86 (`u16`/`u32` override); each line has selector:offset, linear, physical, bytes, text. gdb's `x/i` is right in flat 32-bit code; 16-bit code needs `set architecture i8086` *(with our description: to verify)* |
| Monitor addresses | `0x…` linear, `p:0x…` physical, `cs:0x…` through the cached segment, `0028:0x…` through a GDT or LDT walk (a shift by 4 in real and V86 mode) |
| Monitor views | `regs` (mode, CPL, selectors with base, limit, rights), `gdt`, `idt`, `ldt`, `tss`, `pt ADDR` (the walk), `xlat ADDR` (selector:offset to linear to physical), `xp`, `pos` |

The page walk is ours (two levels, 4 KiB pages, and 4 MiB with explicit CR4.PSE); x86jit has no public non-mutating one.

## 5. Determinism as a feature

- **Position.** The coordinate is the machine's step count, the unit of `--max-steps` (a
  REP iteration is a step; halted time is credited). Every stop prints step and retired.
  `monitor goto step N` is one cap. `goto retired N` runs `N − retired` steps and repeats; it
  cannot overshoot, because a step retires at most one instruction.
- **Checkpoints.** None exist (§ 2). The debugger needs an **in-memory** one, not a file:
  same process and build, so no format. Contents: RAM; `CpuState` and the private vCPU state
  (x86jit work); each device's `save` blob; the machine's clock and remainder, `last_levels`,
  halt and idle counters, pending DMA (`architecture.md` § Snapshot clock and interrupt
  state). Drives run on a discardable overlay while attached, so going back never undoes a
  journal write. Proof: checkpoint, restore, continue, compare with an uninterrupted twin.
- **Reverse.** A checkpoint every K steps, thinned with age. Reverse-step restores the
  nearest one at or before N − 1 and runs to N − 1. Reverse-continue runs forward from a
  checkpoint, notes the last stop condition before N, and goes there; QEMU's record/replay
  works the same way. Until checkpoints exist, going back re-runs from power-on.
- **Input replay.** A headless run takes no host input and is already replayable. Otherwise
  the core logs each host event (key, pointer packet, media change, reset, turbo) with the
  step it was applied at and replays it at the same boundary. The staged Windows tests,
  which choose inputs from the screen at fixed virtual times, can write such a log. The
  front end's recording artefact is ufe-uym.16 (unemu); this is the core half.
- **Watch reports.** A hit carries step, retired, the writer's selector:offset and linear
  address, CPL, the written linear and physical address, size, old and new bytes, and origin
  (instruction, interrupt delivery, DMA, host). `monitor watchlog` records hits without
  stopping, in a bounded ring folded per writer: the Earthworm Jim probe as a command.
- **Lockstep.** `monitor hash` prints a state hash and per-page RAM hashes. Two batch runs
  with different `--cpu-engine` and one `goto` list, compared with `diff`, bisect a JIT
  divergence as the J5a probe did, with no guest bytes in the output.

## 6. JIT interaction; what x86jit must expose

Step budgets are exact on both engines, so `goto`, views and hashes work on the JIT. Stops
that look at every instruction run on the interpreter: `--gdb` selects it even when
`--cpu-engine jit` is given. Results are identical. The interpreter has
no embedder step hook; `run_steps(1)` is the primitive available, and slice 1 uses only that.

Requests for x86jit, small and append-only, outside `CpuState` and `jit_abi`, filed and
landed by its own session:

1. Execute breakpoints on linear addresses in the interpreter, checked at instruction start
   only while armed, stopping before the instruction.
2. Write and read watch stops with exact address, length, previous bytes and origin.
3. vCPU checkpoint and restore of the private execution state; a documented RAM restore
   (translations, TLB, code-page tracking).
4. A public run-time switch between JIT and interpreter for a machine vCPU (today
   `set_machine_jit_for_test`), for attaching to a running window.
5. Stop flags on the profiler's event ring: CR3 load, mode switch, delivery by vector.
6. Later: a non-mutating linear-to-physical query; an Intel-syntax option in `disasm`.

Items 1 and 2 should share one per-turn "observers armed" word with the profiler's activity
cell, so both tools together cost one untaken branch per dispatcher turn.

## 7. Devices and time

Virtual time advances only while the machine runs, and devices tick off it. A stopped guest
sees nothing: no PIT clock passes and no IRQ is raised. Stepping is faithful: interrupts are
**not** masked (QEMU masks them by default; here that would leave the timeline). A step can
land in a handler; the stop says so, and `monitor finish-irq` runs to the matching return. A
step from HLT jumps to the next device event and reports the ticks skipped. The window keeps
its last frame; audio goes silent.

Device views are `monitor dev pic|pit|kbc|a20|cmos|vga`, from the existing diagnostic
sections. To add, each with a non-mutating `diagnostic_state` and mock-bus tests: Bochs
DISPI, IDE, DMA, floppy controller, UART, sound card. A port or MMIO breakpoint takes its
range out of in-process serving, so the access returns to the machine loop.

## 8. Where it lives; cost when off

| Piece | Home |
| --- | --- |
| Full-width registers and physical peeks; later write-watch accessors | `cpu`: `X86JitCpu`, and `Cpu` methods with no-op defaults, as the delivery log has |
| Non-mutating page/selector walks and Intel disassembly | `debug`, using the read-only CPU seam |
| Debug core and command interpreter: no sockets, no host clock, text in and out | new `debug` crate, `pc` layer, beside the planned `profile` crate |
| gdb adapter: `gdbstub`, our `Arch`, loopback listener | new `gdb` crate, `pc` layer, linked only by the programs |
| `unemupc run --gdb ADDR [--gdb-at N]`, `--debug-script FILE` | `unemupc`: headless, one thread; the stub's blocking loop runs slices and polls the socket |
| `unemupc-view --gdb ADDR` | Later; the session must lend its machine (unemu-host). Panes wait for mock-ups |

Without `--gdb` the runner takes today's path and no debug code is reached. Slice 1 adds
nothing to `machine` or the CPU hot path; the write marks are already in the pinned core. The
later x86jit stops fall under the profiler's rule: within 0.5 % on the DOOM timedemo and the
Earthworm Jim stage, or compiled out.

## 9. Commercial guests

- The debugger serves a live session to one local client. The listener binds to loopback or
  a Unix socket; any other address needs an explicit flag.
- Nothing is written unless the user names a path (`frame`, `dump`, an input log). No trace
  directory, no automatic export, no bundle command. Checkpoints stay in RAM.
- Two output classes, as in the profiler's export policy. **Structural**: addresses,
  selectors, counts, device registers, hashes. **Content**: memory bytes, disassembly,
  register and stack values. A batch script prints structural output only unless
  `--show-guest-bytes` is given, so an agent's probe of a commercial guest yields a summary
  that may be quoted and nothing else. Interactive gdb shows everything to the person
  attached.
- An input log can hold a product key: local, at a path the user chose, never a fixture.
- The debugger's tests use open guests only: FreeDOS, hand-encoded programs, test386.

## 10. Relation to the profiler

Shared with `design/profiler.md`: the guest context that names a location (regime, CPL, CS.D,
paging); the non-mutating guest reads; the symboliser, so `monitor where` prints the same
region names; the event ring as the source of catchpoints; the armed word of § 6; and the
clock, so a retired interval from a profile is a `goto` target. Different by design: the
profiler never moves a slice boundary and exports no bytes; the debugger does both.

## 11. Recommended first slice

**Core status:** the positions, read-only seam, interpreter stepping, address
translation and text commands described in § 2 are implemented. Open paging-ROM,
SeaBIOS POST and FreeDOS boot text goldens cover the core. The `gdb` adapter and
feature-gated runner flags implement read-only register/memory
access, monitor commands, single-step, interrupt and linear Z0/Z1 breakpoints.
Continue runs 4096-step slices without breakpoints and one-step caps while any
breakpoint is armed. `--gdb` forces interpreter assembly for either JIT selection
source. The feature remains off by default pending off-cost measurement.
Watchpoints, the watch log, batch commands and reverse execution remain later work.


"Set a write watchpoint on a page, see who writes, then disassemble that routine", on the
current x86jit pin.

1. `unemupc run --machine F --gdb 127.0.0.1:PORT --gdb-at N` runs to step N at full speed and
   waits for a client. Read-only: registers, linear memory, `pos`, `regs`, `xlat`, `xp`,
   `u`, `dev`; continue, step, interrupt, breakpoints by stepping.
2. `monitor watchlog phys ADDR LEN` (or `Z2` from gdb) marks the pages with `watch_range`,
   keeps a shadow copy, single-steps, and diffs the shadow after each step that dirtied a
   page: writer, address, old and new bytes. `monitor watchlog show` prints the folded
   writer table; `monitor u WRITER` and `monitor u TARGET` disassemble both routines.
3. A coarse mode runs full-speed slices and records only which step intervals dirtied the
   page; a second run with `--gdb-at` single-steps just those intervals.

Limits, stated in the output: a write of an equal value shows as "page written, no byte
changed"; stepping speed is *(to measure)*; that every machine store, DMA and host write
sets the page marks is *(to verify)*.

Acceptance: a golden on an open guest whose program rewrites a routine on every timer tick;
a protocol test with a scripted client; a local ignored test that reproduces the Earthworm
Jim churn finding with no probe patch.

## 12. Beads

**unemupc**

1. Debug core: positions, single step, `goto`, stops by stepping, full-width registers, non-mutating linear, physical and selector reads with a page walker.
2. Command interpreter: `pos regs gdt idt ldt tss pt xlat xp u dev`, with text goldens.
3. gdb adapter on `gdbstub`: own `Arch` and description, registers, memory, resume, step, interrupt, `Z0`–`Z4`, `monitor` pass-through, loopback only.
4. `unemupc run --gdb ADDR [--gdb-at N]`: usage text, `commands.md`, gdb in the devShell.
5. Write watch and watch log with writer attribution: open-guest golden, local Earthworm Jim test.
6. Batch mode `--debug-script FILE`, structural output by default; `hash` for engine lockstep.
7. In-memory machine checkpoint (machine, RAM, devices, CPU) with a twin-run proof and a save/restore round trip for every device.
8. Timeline: periodic checkpoints, backward `goto`, reverse step and continue.
9. Host event log in `unemu-pc-core`: record and replay input, media, reset and turbo by step.
10. Catchpoints: vector, `INT n` with AH, port and MMIO access, mode switch, CR3 load, reset, HLT.
11. Device views for DISPI, IDE, DMA, floppy, UART, sound card; `monitor frame PATH`.
12. Fast stops on the x86jit breakpoints and watch stops, with the measured off cost.
13. `unemupc-view --gdb`: attach to a window session.
14. Region names in `monitor where` from the profiler's symboliser.
15. `backlog/docs/design/debugger.md` and a decision record (protocol, linear `eip`, output classes); settle the overlap with upc-x83.18.

**x86jit**

1. Interpreter execute breakpoints on linear addresses, behind an armed word shared with the profiler.
2. Write and read watch stops with exact address, length, previous bytes and origin.
3. vCPU checkpoint and restore of private execution state; RAM restore procedure.
4. Public run-time engine switch for a machine vCPU.
5. Stop flags on the profile event ring (CR3 load, mode switch, delivery by vector).
6. Non-mutating linear-to-physical query; Intel-syntax option in `disasm`.

**unemu-host**

1. `machine-view` session: stop at a boundary and lend the machine to a debug server; show "stopped" without counting audio underruns.
2. Input capture for the host event log, stamped by the core.
3. Debugger panes in the shared front end, after approved mock-ups (with the unemu session).

## 13. Decisions (2026-11-30)

1. Outside flat code the gdb `eip` is linear (CS base + offset); the raw offset is `$ip_off`
   and is shown by `monitor regs`.
2. The snapshot deferral is lifted for in-memory checkpoints only, which reverse execution and
   backward `goto` need. On-disk save states stay deferred.
3. The debugger is read-only at first. Writing guest memory or registers (a forked timeline)
   is a later bead.
4. The first slice starts now. It needs no x86jit change.
5. Settled by standing rules: batch output is structural by default and guest bytes need an
   explicit flag; Intel syntax; lldb (native on macOS) is the default client, with gdb from
   the devShell where it works; the gdb adapter sits behind a Cargo feature until its off cost
   is measured; `unemupc-view --gdb` adds a flag only, no GUI change; upc-x83.18 is folded into
   this design and the profiler's.
