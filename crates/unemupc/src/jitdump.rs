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

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use x86jit_cranelift::jitdump::{monotonic_ns, Jitdump};

/// The longest path samply's macOS preload library reports for a file the
/// profiled process opens.
pub const SAMPLY_PATH_LIMIT: usize = 244;

struct Dump {
    path: PathBuf,
    writer: Jitdump<File>,
}

static ACTIVE: OnceLock<Arc<Dump>> = OnceLock::new();

/// Create `jit-<pid>.dump` in `dir` and send every compiled unit published
/// from now on to it. Returns the file's absolute path; samply on macOS
/// finds the file only through the path the process opened, so the path is
/// made absolute first. A second call keeps the first file.
pub fn enable(dir: &Path) -> io::Result<PathBuf> {
    if let Some(dump) = ACTIVE.get() {
        return Ok(dump.path.clone());
    }
    let pid = std::process::id();
    let path = std::path::absolute(dir.join(format!("jit-{pid}.dump")))?;
    let writer = Jitdump::new(File::create(&path)?, pid, monotonic_ns)?;
    let dump = ACTIVE.get_or_init(|| Arc::new(Dump { path, writer }));
    Ok(dump.path.clone())
}

/// Report `backend`'s compiled units to the enabled writer, if any. Must run
/// before the backend compiles anything.
pub(crate) fn attach(backend: &x86jit_cranelift::JitBackend) {
    let Some(dump) = ACTIVE.get().cloned() else {
        return;
    };
    backend.set_code_lifecycle_observer(move |event| dump.writer.record(event));
}

/// Report records lost to sink failures or queue exhaustion, if any. Call
/// after the run's machine and backends have dropped, so background publishes
/// are finished before reading the count.
pub fn report_lost(errors: &mut (impl Write + ?Sized)) -> io::Result<()> {
    if let Some(dump) = ACTIVE.get() {
        let lost = dump.writer.lost();
        if lost != 0 {
            writeln!(errors, "warning: jitdump lost {lost} records")?;
        }
    }
    Ok(())
}
