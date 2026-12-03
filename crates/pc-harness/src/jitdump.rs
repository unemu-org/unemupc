// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host profiling names compiled guest code for host profilers through x86jit's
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
//! This wiring lives in the host harness: the core links no code generator and
//! reads no host clock (`backlog/docs/design/core-contract.md` § 12.2 and § 12.7).

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use x86jit_cranelift::jitdump::{monotonic_ns, Jitdump};

/// The longest path samply's macOS preload library reports for a file the
/// profiled process opens.
pub const SAMPLY_PATH_LIMIT: usize = 244;

struct Dump {
    path: PathBuf,
    writer: Jitdump<File>,
    #[cfg(target_os = "linux")]
    _marker: PerfMarker,
}

static ACTIVE: OnceLock<Arc<Dump>> = OnceLock::new();
static INITIALIZE: Mutex<()> = Mutex::new(());

#[cfg(target_os = "linux")]
struct PerfMarker(usize);

#[cfg(target_os = "linux")]
impl PerfMarker {
    fn new(file: &File) -> io::Result<Self> {
        use std::os::fd::AsRawFd;

        // perf discovers a jitdump through an executable file mapping. The
        // marker is never read or executed; all code records remain zero-filled.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(address as usize))
    }
}

#[cfg(target_os = "linux")]
impl Drop for PerfMarker {
    fn drop(&mut self) {
        // This owns only the marker mapping, which no code can access.
        unsafe { libc::munmap(self.0 as *mut libc::c_void, 4096) };
    }
}

/// Create `jit-<pid>.dump` in `dir` and send every compiled unit published
/// from now on to it. Returns the file's absolute path; samply on macOS
/// finds the file only through the path the process opened, so the path is
/// made absolute first. A second call keeps the first file.
pub fn enable(dir: &Path) -> io::Result<PathBuf> {
    // Opening the losing candidate would truncate the active writer's file.
    let _initializing = INITIALIZE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dump) = ACTIVE.get() {
        return Ok(dump.path.clone());
    }
    let pid = std::process::id();
    let path = std::path::absolute(dir.join(format!("jit-{pid}.dump")))?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    #[cfg(target_os = "linux")]
    let marker = PerfMarker::new(&file)?;
    let writer = Jitdump::new(file, pid, monotonic_ns)?;
    let dump = ACTIVE.get_or_init(|| {
        Arc::new(Dump {
            path,
            writer,
            #[cfg(target_os = "linux")]
            _marker: marker,
        })
    });
    Ok(dump.path.clone())
}

/// Report `backend`'s compiled units to the enabled writer, if any. Must run
/// before the backend compiles anything. `UNEMUPC_JITDUMP_DIR` enables the
/// same zero-filled writer for standalone harness tests and examples; the
/// directory must already exist. An unset variable leaves profiling off.
pub fn attach(backend: &x86jit_cranelift::JitBackend) {
    let _ = enable_from_env(&mut io::stderr());
    attach_enabled(backend);
}

/// Initialize profiling selected by `UNEMUPC_JITDUMP_DIR`, reporting optional
/// setup failures through the caller's stream. Diagnostic write failures propagate.
pub fn enable_from_env(errors: &mut (impl Write + ?Sized)) -> io::Result<()> {
    if let Some(dir) = std::env::var_os("UNEMUPC_JITDUMP_DIR") {
        if enable(Path::new(&dir)).is_err() {
            writeln!(errors, "warning: harness jitdump unavailable")?;
        }
    }
    Ok(())
}

/// Attach only the already enabled profiler. Backend factories use this after
/// setup so resets cannot emit diagnostics outside the command's streams.
pub fn attach_enabled(backend: &x86jit_cranelift::JitBackend) {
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
