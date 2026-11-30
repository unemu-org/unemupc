# Profiler

A guest-aware profiler for unemupc (upc-obn).

Status: **direction accepted** by the maintainer on 2026-11-30 (decisions in § 15); the
jitdump writer of slice 0 is implemented (§ 5). Grounded in unemupc `67270e9f` and x86jit
`ed6e439f` (0.4.0; unit metadata and host writer). Items marked *(to verify)*
are claims not yet confirmed from code or documentation.

## 1. Recommendation in short

Build two layers that open in the same viewer, the Firefox Profiler.

1. **Host layer: standardise on samply.** It runs on macOS and writes Firefox Profiler files.
   Give it guest names for compiled code through a jitdump file that x86jit can already feed.
   This is mostly wiring and build settings.
2. **Guest layer: our own recorder.** The CPU publishes "what guest code am I running, and on
   which engine path" in a small cell. A sampler thread reads the cell on host time. Counters
   and events are cut into intervals on the retired-instruction clock. A writer in the `pc`
   layer exports Firefox Profiler JSON plus a plain-text summary.
3. **Export policy.** A profile holds addresses, sizes, counts, and names read from a fixed list
   of loader structures. It never holds instruction bytes or memory contents.
4. **Experiments are separate from profiling.** Because guest work is deterministic, real A/B
   runs (optimisation level, worker count, an injected worker delay) answer "would X help"
   on macOS. Coz is an optional Linux-only extra.

The guest layer exists because no host profiler can say which guest code the interpreter is
running: its host stack is the same Rust functions for every guest address. In the Earthworm
Jim measurement that blind spot is the 51 % of time in interpreted paged execution.

## 2. What exists today

| Piece | Where | State |
| --- | --- | --- |
| Passive profiling seam `HostProfiler` (phases, CPU-run exits, scheduler events, port and MMIO access) | `crates/device/src/profile.rs`, Cargo feature `host-profile` | Compiled out by default; the only collector is test support in `pc-harness` |
| Code trail and delivery tap (rings filled between run slices) | `crates/machine/src/code_trail.rs`, `delivery_tap.rs` | Shipped; the pattern to copy: outside the CPU, one branch per slice when off |
| `Vm::time_stats` / `set_time_accounting` (interpreter, compiled, foreground and background compile nanoseconds) | x86jit-core `time_stats.rs` | Public; unemupc does not call it |
| `MachineJitCounters`, cold, class, segment and SMC censuses | x86jit-core `vm/legacy/compiled.rs` | `_for_test`, behind `test-hooks`; printed today by the throwaway probe patch |
| `Vm::relift_diagnostics` | x86jit-core `vm/legacy/diag.rs` | Public |
| Perf-map writer `PerfMap`, `set_compiled_code_observer` | x86jit-cranelift `perfmap.rs`, `lib.rs` | Public, but this observer pins code storage, so reclamation stops. Symbols come from the guest unit and carry the machine mode, CPL, paging and linear address, the same names as `--jitdump`. This is the pinning compiled-code observer; unemupc does not install it |
| `set_code_lifecycle_observer` (Publish, Retire, Release per unit) | x86jit-cranelift `reclamation.rs` | Public; does not pin storage. unemupc `--jitdump` installs it |
| `preserve_frame_pointers=true` in generated code; worker thread named `x86jit-tier` | x86jit-cranelift `lib.rs` | Shipped |
| Release profile | unemupc `Cargo.toml` | `debug = "line-tables-only"` since upc-obn.1 |

## 3. What to sample, and on which clock

Use both clocks. They answer different questions.

| Source | Clock | Attributes | Cost | Reproducible |
| --- | --- | --- | --- | --- |
| Interval counters | Retired instructions, cut at run-slice and frame boundaries | Rates over time: instr/s, compiled share, drops, relifts, IRQs, I/O | A few subtractions per interval | Guest-side counts yes; engine split no (background tier-up depends on host timing) |
| Activity samples | Host wall time, 1 kHz | Host time per guest region and engine path | One or two relaxed stores per dispatcher turn | No (statistical) |
| Exact attribution (later) | Retired instructions per dispatcher turn | Guest instructions per region and path, hence nanoseconds per instruction per region | A table update per turn | Per-region totals yes |
| Host stacks (samply) | Host wall time | Rust functions, compiled units by guest name, all threads | External process | No |

A *turn* is one step of x86jit's Machine dispatcher: it picks the next block and either
enters a compiled unit or interprets the block. Both engines take turns, so the design
serves the interpreter, which is the default engine, as well as the JIT.

Sampling on forced retired-instruction boundaries is rejected. It would cut compiled chains
with a step budget and change the performance being measured. Run-slice ends are not used as
samples either: they cluster at I/O sites.

## 4. The guest layer

**Activity cell (x86jit).** An opt-in cell of two atomic words, outside `CpuState` and
`jit_abi`. At every turn the dispatcher stores the block's linear address, the physical code
page, CS selector, regime, CPL, CS.D, paging, and a path tag. The cold helpers set and restore
their own tag. Generated code does not change; a chain of compiled units is charged to the
unit that started it, which is a stated limit.

Path tags: compiled; interpreted with its cause (refused, by the existing refusal names; no
unit yet, by the existing names; engine is the interpreter); deferred to a helper; paging
resolve; self-modifying-code drain; lift; exception or interrupt delivery. The machine adds
its own: device I/O with port or MMIO page, scheduler, halted. The viewer adds paced sleep,
which is headroom, and presentation.

**Sampler (unemupc, `pc` layer).** A thread wakes at 1 kHz, reads the cell and a host
timestamp, and appends to a bounded ring. No signals, no unwinding, no `unsafe`. A torn read
costs one wrong sample.

**Counters and events.** x86jit promotes today's test-hook counters to a documented API
behind a `profile` feature, including the churn census of xj-to9.112, so that no further
`_for_test` census is needed. Rare events go to a bounded ring with a retired stamp:
tier-up request and publication, unit retire and release, code drops with cause and page.
Frequent events (TLB generation advances, CR3 loads) stay counters. The machine drains both
between slices, as the delivery tap does, and adds device events through the existing
`HostProfiler` seam: IRQ line raised and acknowledged, PIT reload, VGA and DISPI mode set,
disk command with sector count, frame presented and whether it changed.

**Worker threads.** In the first slice the tier worker's load is the per-interval delta of
`background_compile_ns`, which exists. Later each backend thread gets its own cell
(compiling unit at address, reclaiming, idle).

## 5. The host layer

**samply.** Checked in its source: on macOS it reads jitdump files, `/tmp/perf-<pid>.map`
and marker files. Its preload library reports a profiled process opening `jit-*.dump` or
`marker-*.txt`, which requires launching through `samply record -- <program>`. The perf map
is read by pid at the end, so it also works after attaching, but it has no timestamps: under
code churn, reused host addresses get the wrong name. The jitdump format is timestamped and
is the one to use.

What to build on top of what x86jit exposes:

- x86jit 0.4.0's `Jitdump` writer is fed by the lifecycle observer, so
  reclamation keeps running. `--jitdump [DIR]` on `unemupc run` and
  `unemupc-view` opens the file and attaches the observer in `unemupc`'s
  `jitdump` module (`commands.md` § Naming compiled guest code). The interim
  encoder has been removed. Non-zero `lost()` counts are reported on stderr
  at the end of a run.
- Each unit carries `GuestUnit` metadata: linear address, CPU regime, CPL and
  paging. Machine names use `real`, `bigreal`, `v86`, `pm16` or `pm32`, then
  `r<CPL>`, optional `pg`, and the linear address, for example
  `pm32 r3 pg 0x00412f40`. The decode IP is also available in metadata as the
  offset in CS; the symbol uses the linear address to avoid segmentation
  ambiguity.
- **Code bodies always zero-filled**, with no option for real bytes. A jitdump record
  carries the host code, which is a translation of guest code. Verified in samply's source
  (`shared/jitdump_manager.rs`, 0.13.1): it takes the code size from the body's
  length and does not read the bytes, so zeroed bodies name samples as real ones do.
- Checked in samply's source: it reads `JIT_CODE_LOAD`, `JIT_CODE_MOVE`, `JIT_CODE_CLOSE`
  and unwinding records and skips the rest; the format has no unload record. Loads apply
  from their timestamps, which on macOS must be `mach_absolute_time` in nanoseconds
  (`CLOCK_UPTIME_RAW`), so a later load at a reused range supersedes the old name.
  The clock comes from x86jit's `jitdump::monotonic_ns`: `CLOCK_UPTIME_RAW`
  on macOS and `CLOCK_MONOTONIC` on Linux. It replaces unemupc's parsing of
  `Instant`'s debug form and stays entirely in the host layer.
  On macOS the file need not be mapped: the preload library reports its `open`. On Linux,
  samply and perf find it only through an executable mapping of the file, which the writer
  does not make (std has no `mmap`, and the crates forbid `unsafe`).
- A marker file with our JIT and device events, so they appear on samply's timeline
  *(format and clock to verify)*.

Limit: samply names compiled frames only. Interpreted guest code stays anonymous there.

**Release profile.** `[profile.release]` sets `debug = "line-tables-only"`. Line tables
are not loaded at run time, so the cost is build time and artefact size, not speed; inlined
frames and source lines become visible. Measured on an ARM64 macOS host (2026-11-30):
the machine code is not byte-identical (the `unemupc` text section differs in size by 64
bytes), and speed stayed within run-to-run noise on both engines; the binaries grew by 15 %
(`unemupc` 34.6 to 39.7 MB), the release target directory from 0.8 to 1.5 GB. The
toolchain already emits v0-mangled symbols, so generic names come out readable without
`-C symbol-mangling-version=v0`. Frame pointers: the
`aarch64-apple-darwin` target spec keeps them in non-leaf functions, and samply recorded
whole stacks without `force-frame-pointers`; on x86-64 Linux it costs roughly 1–2 % and one
register. Putting this in the normal release profile avoids a second binary flavour.

`split-debuginfo` stays at Cargo's macOS default, `unpacked`: the line tables stay in the
object files under `target/release/deps/`, and the binary's debug map (`N_OSO` entries)
names them by absolute path; samply follows it. `atos` gives lines only from a dSYM
(`dsymutil target/release/unemupc`, about 3 s). `packed` would run `dsymutil` on every
release link and write a dSYM of about 110 MB per binary, and the binary still carries the
same debug map. The debug map puts the build directory's and the Rust sysroot's paths
into the macOS binary; `strip -S` removes them and returns the binary to its old size.

samply 0.13.1 needs no `samply setup` to launch a program; attaching to a running one
(`--pid`) fails until `samply setup` has signed it. Profiles carry thread names (the main
thread, `x86jit-tier`), and JIT-compiled frames are bare addresses outside any library.

**Allocations.** For the churn seen in the tier threads (BTreeMap in register allocation,
`Vec<Weak>` retain in reclamation) use dhat-rs: a global allocator behind a Cargo feature in
the headless `unemupc` binary, never in emulation crates. It slows allocation-heavy threads
several times, which changes the engine split but not guest results. Run it to a fixed
retired milestone and compare blocks allocated per compiled unit. dhat-rs can also assert
heap statistics in a test, which suits an x86jit regression test. Instruments' Allocations
template is the alternative without code changes. Valgrind DHAT, heaptrack and bytehound
are Linux-only.

**Other tools from the Rust Performance Book.** Keep macOS `sample` for quick looks.
`cargo flamegraph` on macOS uses DTrace and gives a static picture without JIT names. perf,
Cachegrind and Callgrind need Linux; Callgrind's instruction counts could later give stable
interpreter micro-benchmarks in x86jit's CI. VTune and μProf do not apply to this host.

## 6. Symbolisation without guest bytes

The symboliser runs on the emulation thread between run slices and reads guest memory through
non-mutating peeks (no accessed or dirty bits, no device reads), as `diagnostic_state` does.
It copies out only bounded, printable name fields from an allow-list of structures.

| Guest code | Source of names | Confidence |
| --- | --- | --- |
| Firmware and option ROMs | Machine config: what is mapped where, firmware catalogue names | Exact |
| Any code, no OS knowledge | Regime, CPL, CS selector with base and limit; linear page; for Windows 9x the fixed arenas (private, shared, ring-0 system) | Exact but coarse |
| DOS programs and TSRs | MCB chain with owner PSP and 8-character name; interrupt-vector owners; device-driver chain | Good. The chain is found by a validated scan, since we cannot call INT 21h |
| DOS-extender games (DOOM) | One region per code selector, labelled with the owning PSP's name | Best effort; nothing names the linear executable |
| Win32 modules on Windows 9x | From a hot page, walk back to the PE header; module name and export names from the export directory | Good for DLLs. An EXE without exports is "image at base". Export-relative names are approximate |
| Ring-0 VxDs | VMM's DDB chain gives 8-character names and control procedures | Names good; exact extents need VMM's internal location list, found only by a heuristic scan |
| Win16 modules (KRNL386, USER, GDI) | NE module database chain: selector to module | Needs per-build offset tables, as memory-forensics tools use |

Windows 9x uses one page directory for all processes, so CR3 does not identify a process.
The region key is therefore the pair (linear page, physical page), resolved while that
mapping is current and retried if it has changed.

Honestly out of reach: function names inside commercial executables, unless the user
supplies a map file (a later slice; useful for open guests and our own builds); guest call
stacks, so guest profiles are flat by region; per-thread attribution on Windows 9x without
per-build tables; any guest OS we have not written a reader for. Answering the Windows
kernel-debugger interrupt to get load notifications is ruled out: the guest would see a
debugger and results would differ.

## 7. Output format

| Format | Fits | Lacks |
| --- | --- | --- |
| **Firefox Profiler, processed format** | Several threads on one timeline, categories (engine path as colour), counters, typed markers, sample weights, local files; samply writes the same | Format is versioned, not a frozen standard (the viewer upgrades old versions) |
| speedscope | Simple flame graphs | No markers, no counters |
| Chrome trace / Perfetto | Events and counters | Weak for sampled stacks in JSON |
| pprof | Aggregates and diffs | No timeline |
| Our own | Internal records only | A viewer |

Recommend the Firefox Profiler format, written with the `fxprof-processed-profile` crate
that samply and Wasmtime's guest profiler use, in the `pc` layer only. Stack frames, root to
leaf: regime and CPL, module, page or function. Category: engine path. Every profile also
gets a text summary (top regions, path split, counters per second) from the same records,
because the supervisor and CI read text, not a UI.

**How the two layers share one viewer.** First, two files in two tabs. Second, without any
merge tool, samply's own profile gains guest names (jitdump) and our events (marker file).
A real merge of our threads and counters into samply's JSON is possible later, since both
are the same format.

## 8. Where each piece lives

| Repo | Owns |
| --- | --- |
| x86jit (its own session and workflow) | Activity cell; public counters and event ring behind a `profile` feature; richer unit metadata; jitdump writer next to `PerfMap`; thread names and worker cells; experiment knobs. Append-only, outside `CpuState` and `jit_abi`, generated code and other modes unchanged |
| unemupc `cpu` | `Cpu` trait methods with no-op defaults, as the delivery log has |
| unemupc `unemupc` | `--jitdump` file creation, lifecycle-observer wiring to x86jit's writer and monotonic clock, profiler warnings, and end-of-run loss reporting. The encoder and unit names belong to x86jit |
| unemupc `machine`, `device` | A profile tap drained between slices; device events through `HostProfiler`. No host clock in these crates |
| unemupc new `profile` crate, `pc` layer | Sampler, interval table, symboliser, Firefox writer, summary |
| unemupc `unemupc`, `unemupc-view` | `--profile FILE`, a headless window on the step clock, a capture chord. Both hold the concrete `PcMachine`, so no contract change is needed |
| unemu-host `machine-view` | Passive session observer: frame presented, paced sleep, audio underrun; thread names |
| unemu (front end) | Menu item and indicator, after maintainer-approved mock-ups; needs a contract-level API, deferred |

## 9. Determinism and overhead

- **Invariant.** Profiling only reads. It never changes a budget, a slice boundary, a
  compile decision or guest memory. Guest-visible state and the retired-instruction sequence
  are identical with profiling on or off. The compiled share is not, and already is not:
  background tier-up depends on host timing.
- **Proof.** An A/B golden on an open guest (FreeDOS) comparing milestone retired counts,
  frame hashes and delivery totals; the same check as a local ignored test on Windows 95;
  x86jit lockstep with the feature on.
- **Off.** Feature compiled in but disabled: one untaken branch per turn and per slice,
  generated code identical. Accept this in default builds only if a measured A/B on the DOOM
  timedemo and the Earthworm Jim stage stays within 0.5 %; otherwise compile it out by
  default and prove absence with the symbol check used for `host-profile`.
- **On, estimates to be measured.** Activity cell and sampler: about 1 % (3–4 million turns
  per second, a store each). Exact attribution with a direct-mapped page table: target under
  5 %. Symbolisation: microseconds per new page, bounded per slice. dhat-rs: several times
  slower, headless only.

## 10. What-if experiments: A/B knobs and Coz

Coz estimates what speeding up one source line would gain by slowing every other thread
down, and counts progress points. It fits one of our questions well: the coupling between
the emulation thread, the tier worker and the reclamation thread ("would a faster compile
worker raise guest instructions per second?"). Progress points would be frames presented
and each million retired instructions; the Rust `coz` crate's macros do nothing unless run
under Coz. Guest results stay deterministic, since only host timing changes.

Its limits here are hard. It runs only on Linux, and the host is macOS. It needs DWARF
lines, so compiled guest code is invisible to it; it can only reason about Rust lines in the
interpreter, lifter and Cranelift. It must run unpaced, or the pacing sleep caps progress.
Rust's standard locks on Linux do not go through the pthread calls Coz intercepts, which
may distort its accounting across thread hand-offs *(to verify)*.

Direct A/B knobs answer the same question with real speedups and no model, on macOS:

- optimisation level None against Speed (x86jit has `OptLevel` and `X86JIT_OPT_LEVEL`);
- the number of compile workers;
- synchronous compilation as a bound;
- an injected delay in the worker (for example +50 % and +100 %): if the frame rate does
  not react to a slower worker, a faster one will not help either.

Because the guest's work to a milestone is identical in every run, host seconds to that
milestone compare cleanly. Recommend the knobs as the standard method and Coz as an optional
experiment in `x86jit-bench` if a Linux machine is available.

## 11. Prior art and what to borrow

| Project | Borrow |
| --- | --- |
| QEMU TCG plugins (hotblocks, hotpages); the old TCG profiler; `-perfmap`, `-jitdump` | The observer-only rule; hot-page tables; JIT health counters; jitdump |
| Bochs instrumentation callbacks | Compile-time gating of the expensive tier; the hook list (interrupt, I/O, TLB control, CR3) |
| Dolphin JIT block profiling and perf map | Per-block counters as an optional tier |
| DOSBox and DOSBox-X debuggers | MCB, PSP and device-chain naming |
| perf with `perf-PID.map` and jitdump | Naming JIT code for host profilers; timestamps against address reuse |
| Firefox Profiler, samply, Wasmtime's guest profiler | The format, categories, markers, the writer crate; a guest profiler that emits it |
| PANDA's OS introspection, LibVMI, Volatility | Reading OS structures from outside with per-build offset tables |
| Callgrind | Instruction counts as a deterministic cost unit |
| Coz | Progress points; the idea of what-if runs (§10) |
| dhat-rs | Allocation sites and heap assertions in tests |

## 12. Phasing

- **Slice 0, host layer.** Line tables in release; jitdump from the lifecycle observer;
  samply workflow documented. No new x86jit API needed for a first cut with `guest_rip` names.
- **Slice 1, "why is this game slow".** Activity cell, public counters, sampler, interval
  table, coarse region names, Firefox writer and text summary, `--profile` on both binaries,
  the determinism A/B test.
- **Slice 2.** Event ring and device markers; DOS and ROM names; marker file for samply;
  worker cells.
- **Slice 3.** Windows 9x names: PE modules and exports, then VxDs, then Win16 modules;
  user map files.
- **Slice 4.** Exact attribution and nanoseconds per instruction per region; profile diff;
  experiment knobs; dhat feature; contract-level API and front-end UI after mock-ups.

## 13. Recommended first slice

Slices 0 and 1 together. The result: the maintainer starts
`unemupc-view --machine F --profile out.json.gz`, plays, and opens the file. It shows the
emulation thread coloured by engine path over time; a tree of regime, CPL and region with the
cause of every interpreted share; tracks for instructions per second, compiled share, drops
and relifts per second and tier-worker load; and frame markers. A text summary with the same
numbers goes to stderr. For host detail the same session runs under `samply record`, where
compiled code now carries guest names. This reproduces the Earthworm Jim finding without a
throwaway binary and adds which guest pages the interpreted half is.

## 14. Beads

**unemupc**

1. Release profile carries line tables; document the samply workflow in `commands.md`.
2. Write a jitdump file from x86jit's lifecycle observer (`--jitdump`), bodies zero-filled.
3. `Cpu` seam: activity cell, counter snapshot and time statistics, with no-op defaults.
4. New `profile` crate: sampler thread, interval table, bounded rings.
5. Coarse region naming: regime, CPL, selector, arenas, ROM names from the machine config.
6. Firefox Profiler writer and text summary; `unemupc profile summary FILE`.
7. `unemupc run --profile` with a step-clock window; `unemupc-view --profile` with a chord.
8. Determinism A/B golden, off-cost symbol check, measured overhead recorded in `status.md`.
9. Device and frame events as markers through the `HostProfiler` seam; samply marker file.
10. DOS symboliser: MCB and PSP names, vector owners, device chain.
11. Windows 9x symboliser I: PE walk-back and export names.
12. Windows 9x symboliser II: VxD DDB chain and Win16 module database, per-build tables.
13. User-supplied symbol map files.
14. Exact attribution consumer and profile diff.
15. `dhat-heap` feature in the headless binary for allocation-churn runs.
16. Design document under `backlog/docs/design/` and a decision record (format, export policy).

**x86jit**

1. Activity cell: the dispatcher publishes guest location, context and path tag per turn.
2. Public profile counters behind a `profile` feature, replacing `_for_test` censuses (folds in xj-to9.112).
3. Bounded event ring: tier-up, publication, retire, release, drops by cause and page.
4. Unit metadata carries linear address, regime, CPL and paging.
5. Jitdump writer beside `PerfMap`, with an option to omit code bodies.
6. Name every backend thread; activity cells for the tier and reclamation threads.
7. Experiment knobs through the API: worker count, optimisation level, injected worker delay.
8. Exact per-turn retired attribution with a direct-mapped page table.
9. dhat-rs heap test for tier compilation and reclamation (blocks per compiled unit).
10. Optional: Coz progress points in `x86jit-bench` (Linux).

**unemu-host**

1. Passive session observer in `machine-view`: frame presented, paced sleep, audio underrun.
2. Name the session and audio threads.
3. Capture control and indicator for the shared front end, after approved mock-ups (with the unemu session).

## 15. Decisions (2026-11-30)

1. The guest layer is compiled into default builds and switched on at run time with
   `--profile`, provided the measured off cost stays within 0.5 %.
2. Line tables go into the normal release profile.
3. Raw profiles of commercial guests stay on the machine that recorded them; beads, docs and
   other repositories get summaries only (numbers, addresses, region names), as before.
4. Coz is dropped for now; cross-thread questions are answered with A/B knobs on macOS.
5. Standing rules settle the rest: a capture chord or indicator in the viewer is a GUI change
   and waits for approved mock-ups; the interpreter, the default engine, gets the same
   path-tag detail as the JIT; Windows 9x names come before DOS names because the games are
   there; a contract-level profiling API waits for the Windows 9x phases.
