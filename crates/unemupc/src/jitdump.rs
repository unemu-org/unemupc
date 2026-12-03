// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--jitdump`: names compiled guest code for host profilers through x86jit's
//! `Jitdump` writer. See backlog/docs/commands.md § Naming compiled guest code
//! and backlog/docs/design/profiler.md § 5 and § 8.
//!
//! x86jit owns the jitdump format (Linux perf, jitdump file format version 1),
//! unit names and lifecycle handling. Each published unit has a host address
//! range and a name carrying its guest mode, CPL, paging and linear address.
//! Retire and Release write nothing: a later load at a reused range supersedes
//! the earlier name. The lifecycle observer never pins released code storage.
//!
//! Code bodies stay zero-filled, with no option for actual bytes: translations
//! of commercial guest code must never leave the machine. Profilers need only
//! the address range, size, name and timestamp to name their samples.
//!
//! The writer is process-wide because the backend factory is a plain function
//! and profilers expect one `jit-<pid>.dump`. Backends created after enabling,
//! including those rebuilt by a machine reset, all use it. x86jit's
//! `jitdump::monotonic_ns` reads the profiler's host clock (`CLOCK_UPTIME_RAW`
//! on macOS, `CLOCK_MONOTONIC` on Linux), replacing the interim `Instant` debug
//! parser. These timestamps never reach the guest. The file sink never waits
//! for a background compile, since the lifecycle observer may run on its worker.
//!
//! This wiring lives in the host program: the core links no code generator and
//! reads no host clock (`backlog/docs/design/core-contract.md` § 12.2 and § 12.7).

pub(crate) use pc_harness::jitdump::{attach_enabled, enable_from_env};
pub use pc_harness::jitdump::{enable, report_lost, SAMPLY_PATH_LIMIT};
