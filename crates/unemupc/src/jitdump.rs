// SPDX-License-Identifier: AGPL-3.0-or-later
//! `--jitdump`: a jitdump file that names the JIT's compiled guest code for
//! host profilers. See backlog/docs/commands.md § Naming compiled guest code.
//!
//! A sampling profiler of the host (samply, Linux perf) sees the JIT's
//! compiled units as anonymous executable memory. The jitdump format (Linux
//! perf, `tools/perf/Documentation/jitdump-specification.txt`, specification
//! revision 2, file version 1) lets a JIT announce each unit with its host
//! address range, its size, a name and a host timestamp, so the profiler can
//! name samples inside it. This writer emits:
//!
//! - the file header (section III), little-endian, version 1, the host's ELF
//!   machine number, no flags;
//! - one `JIT_CODE_LOAD` record (section V) per published unit, named by
//!   [`name`];
//! - nothing when a unit is retired or released. The format has no unload
//!   record. A profiler applies each load from its timestamp on, so when the
//!   backend reuses a released range, the next unit's later load supersedes
//!   the old name.
//!
//! The record's code bytes are always zeros. A record would otherwise carry
//! a translation of guest code, and guest code that is commercial software
//! must not leave the machine in any form (`backlog/docs/design/profiler.md`
//! § 5). Profilers that name samples need only the address range and the
//! name.
//!
//! The writer is process-wide because the backend factory the core calls is
//! a plain function, and because profilers expect one `jit-<pid>.dump` per
//! process. Once enabled, every backend [`crate::run::jit_backend`] builds
//! afterwards reports to it, including the one a machine reset rebuilds.
//! The observer is x86jit-cranelift's code lifecycle observer, which, unlike
//! its compiled-code observer, does not keep released code storage alive, so
//! the backend reclaims code as it does without the writer. Records are
//! written on the thread that compiles, which may be the run thread; their
//! host timestamps never reach the guest, so guest results are the same with
//! the writer on or off.
//!
//! This lives in the host program, not in the core, because the core links
//! no code generator and touches nothing of the host
//! (`backlog/docs/design/core-contract.md` § 12.2 and § 12.7). It is an
//! interim: a writer inside the CPU core's JIT backend is to replace it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use x86jit_cranelift::{CodeLifecycleEvent, CodeLifecycleKind, CompiledCode, CompiledCodeKind};

/// Size of the jitdump file header (section III).
const HEADER_SIZE: usize = 40;

/// Size of a record header (section IV).
const RECORD_HEADER_SIZE: usize = 16;

/// The header's magic number, "JiTD" written as a native 32-bit value.
const MAGIC: u32 = 0x4A69_5444;

/// The file format version the header declares.
const VERSION: u32 = 1;

/// The `JIT_CODE_LOAD` record id.
const JIT_CODE_LOAD: u32 = 0;

/// The ELF machine number of the host the compiled code runs on: `EM_X86_64`
/// (62) or `EM_AARCH64` (183), as in the System V ABI's ELF `e_machine`
/// table; `EM_NONE` (0) elsewhere.
const ELF_MACHINE: u32 = if cfg!(target_arch = "x86_64") {
    62
} else if cfg!(target_arch = "aarch64") {
    183
} else {
    0
};

/// The longest path samply's macOS preload library reports for a file the
/// profiled process opens.
pub const SAMPLY_PATH_LIMIT: usize = 244;

/// The file name profilers look for: `jit-<pid>.dump`.
fn file_name(pid: u32) -> String {
    format!("jit-{pid}.dump")
}

/// The profiler's name for a unit: `x86 block eip 0x0000e05b` or
/// `x86 region eip 0x00403146`. The address is the guest entry the backend
/// reports: the instruction pointer, which in segmented code is the offset
/// within the code segment, not the linear address. The code segment,
/// regime, privilege level and linear address would make the name
/// unambiguous under segmentation once the backend reports them with each
/// unit.
fn name(code: &CompiledCode) -> String {
    let kind = match code.kind {
        CompiledCodeKind::Block => "block",
        CompiledCodeKind::Region => "region",
    };
    format!("x86 {kind} eip 0x{:08x}", code.guest_rip)
}

/// The file header (section III), with no flags: timestamps come from the
/// host's monotonic clock, not an architecture-specific counter.
fn header(pid: u32, timestamp: u64) -> [u8; HEADER_SIZE] {
    let mut bytes = [0; HEADER_SIZE];
    bytes[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    bytes[4..8].copy_from_slice(&VERSION.to_le_bytes());
    bytes[8..12].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
    bytes[12..16].copy_from_slice(&ELF_MACHINE.to_le_bytes());
    // 16..20 is the reserved padding word.
    bytes[20..24].copy_from_slice(&pid.to_le_bytes());
    bytes[24..32].copy_from_slice(&timestamp.to_le_bytes());
    // 32..40 holds the flags, none set.
    bytes
}

/// One `JIT_CODE_LOAD` record (section V): the record header, process and
/// thread id, the host range (`vma` and `code_addr` both the unit's start),
/// the code size and index, the NUL-terminated name, then `code_size` zero
/// bytes in place of the host code, streamed without a buffer of that size.
fn write_code_load(
    out: &mut impl Write,
    pid: u32,
    tid: u32,
    timestamp: u64,
    code: &CompiledCode,
    code_index: u64,
) -> io::Result<()> {
    let name = name(code);
    let fixed = RECORD_HEADER_SIZE + 4 + 4 + 8 + 8 + 8 + 8 + name.len() + 1;
    // A unit is at most a few megabytes, far below the 32-bit record size.
    let total = fixed as u32 + code.host_len;
    let start = code.host_start as u64;
    let mut prefix = Vec::with_capacity(fixed);
    prefix.extend_from_slice(&JIT_CODE_LOAD.to_le_bytes());
    prefix.extend_from_slice(&total.to_le_bytes());
    prefix.extend_from_slice(&timestamp.to_le_bytes());
    prefix.extend_from_slice(&pid.to_le_bytes());
    prefix.extend_from_slice(&tid.to_le_bytes());
    prefix.extend_from_slice(&start.to_le_bytes());
    prefix.extend_from_slice(&start.to_le_bytes());
    prefix.extend_from_slice(&u64::from(code.host_len).to_le_bytes());
    prefix.extend_from_slice(&code_index.to_le_bytes());
    prefix.extend_from_slice(name.as_bytes());
    prefix.push(0);
    out.write_all(&prefix)?;
    io::copy(&mut io::repeat(0).take(u64::from(code.host_len)), out)?;
    Ok(())
}

/// A jitdump stream on an opened sink.
///
/// Each record is flushed at once: profilers read the file while the
/// process still runs, and a process-wide writer is never dropped to flush
/// a buffer. After the first write error the writer stops and stays silent,
/// so a full disk never interrupts compilation.
struct JitDumpWriter<W: Write> {
    out: W,
    pid: u32,
    failed: bool,
}

impl<W: Write> JitDumpWriter<W> {
    /// Write the file header and return the writer. `timestamp` is the
    /// file's creation time on the clock every later record uses.
    fn new(mut out: W, pid: u32, timestamp: u64) -> io::Result<Self> {
        out.write_all(&header(pid, timestamp))?;
        out.flush()?;
        Ok(Self {
            out,
            pid,
            failed: false,
        })
    }

    /// Record a published unit. Returns the error of the write that stopped
    /// the writer, once; later calls write nothing and succeed. The thread
    /// id is the process id: samply reads only the range, the name and the
    /// timestamp of a record.
    fn publish(&mut self, code: &CompiledCode, code_index: u64, timestamp: u64) -> io::Result<()> {
        if self.failed {
            return Ok(());
        }
        let written = write_code_load(
            &mut self.out,
            self.pid,
            self.pid,
            timestamp,
            code,
            code_index,
        )
        .and_then(|()| self.out.flush());
        self.failed = written.is_err();
        written
    }
}

struct Dump {
    path: PathBuf,
    writer: Mutex<JitDumpWriter<File>>,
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
    let path = std::path::absolute(dir.join(file_name(pid)))?;
    let timestamp = host_clock_ns()
        .ok_or_else(|| io::Error::other("jitdump: this host's monotonic clock cannot be read"))?;
    let writer = JitDumpWriter::new(File::create(&path)?, pid, timestamp)?;
    let dump = ACTIVE.get_or_init(|| {
        Arc::new(Dump {
            path,
            writer: Mutex::new(writer),
        })
    });
    Ok(dump.path.clone())
}

/// Report `backend`'s compiled units to the enabled writer, if any. Must run
/// before the backend compiles anything.
pub(crate) fn attach(backend: &x86jit_cranelift::JitBackend) {
    let Some(dump) = ACTIVE.get().cloned() else {
        return;
    };
    backend.set_code_lifecycle_observer(move |event| record(&dump, event));
}

fn record(dump: &Dump, event: CodeLifecycleEvent) {
    // Retire and release need no record: a later load at a reused range
    // supersedes the old name.
    if event.kind != CodeLifecycleKind::Publish {
        return;
    }
    let written = {
        let mut writer = dump.writer.lock().unwrap_or_else(|e| e.into_inner());
        // The timestamp is read under the lock, so the file's records stay
        // in time order when several threads publish at once; profilers
        // apply them in file order.
        let Some(timestamp) = host_clock_ns() else {
            return;
        };
        writer.publish(&event.code, event.unit.generation, timestamp)
    };
    if let Err(error) = written {
        let _ = writeln!(io::stderr(), "warning: jitdump stopped: {error}");
    }
}

/// The host's monotonic clock in nanoseconds, the clock host profilers stamp
/// their samples with: `CLOCK_UPTIME_RAW` on macOS (what samply reads through
/// `mach_absolute_time`) and `CLOCK_MONOTONIC` on Linux. The standard
/// library's `Instant` reads exactly these clocks but exposes no absolute
/// value, and this crate allows no `unsafe` to call the C clock directly,
/// so the value is taken from `Instant`'s debug form,
/// `Instant { tv_sec: S, tv_nsec: N }`. `None` if that form ever changes;
/// a test pins it, and enabling then fails rather than writing wrong times.
/// This reading is replaced once the CPU core's JIT backend owns the writer
/// or a host-only crate may call `clock_gettime`.
fn host_clock_ns() -> Option<u64> {
    parse_instant(&format!("{:?}", std::time::Instant::now()))
}

fn parse_instant(text: &str) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        let rest = &text[text.find(name)? + name.len()..];
        let digits = rest.trim_start();
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        digits[..end].parse().ok()
    };
    let nanos = field("tv_nsec:")?;
    (nanos < 1_000_000_000).then_some(())?;
    field("tv_sec:")?
        .checked_mul(1_000_000_000)?
        .checked_add(nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit() -> CompiledCode {
        CompiledCode {
            host_start: 0x0000_0001_0203_0400,
            host_len: 5,
            guest_rip: 0xE05B,
            kind: CompiledCodeKind::Block,
        }
    }

    fn code_load(pid: u32, tid: u32, timestamp: u64, code: &CompiledCode, index: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_code_load(&mut out, pid, tid, timestamp, code, index).unwrap();
        out
    }

    #[test]
    fn header_matches_the_specification_layout() {
        let bytes = header(0x0102_0304, 0x1122_3344_5566_7788);
        let mut expected = Vec::new();
        expected.extend_from_slice(b"DTiJ"); // 0x4A695444 little-endian
        expected.extend_from_slice(&[1, 0, 0, 0]); // version
        expected.extend_from_slice(&[40, 0, 0, 0]); // total_size
        expected.extend_from_slice(&ELF_MACHINE.to_le_bytes());
        expected.extend_from_slice(&[0, 0, 0, 0]); // pad1
        expected.extend_from_slice(&[4, 3, 2, 1]); // pid
        expected.extend_from_slice(&[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
        expected.extend_from_slice(&[0; 8]); // flags
        assert_eq!(bytes.as_slice(), expected.as_slice());
    }

    #[test]
    fn elf_machine_names_the_host_architecture() {
        if cfg!(target_arch = "aarch64") {
            assert_eq!(ELF_MACHINE, 183);
        } else if cfg!(target_arch = "x86_64") {
            assert_eq!(ELF_MACHINE, 62);
        }
    }

    #[test]
    fn code_load_matches_the_specification_layout_with_zeroed_code() {
        let record = code_load(7, 9, 0x0A0B, &unit(), 0x11);
        let name = b"x86 block eip 0x0000e05b\0";
        let total = 16 + 40 + name.len() + 5;
        let mut expected = Vec::new();
        expected.extend_from_slice(&[0, 0, 0, 0]); // id JIT_CODE_LOAD
        expected.extend_from_slice(&(total as u32).to_le_bytes());
        expected.extend_from_slice(&0x0A0Bu64.to_le_bytes());
        expected.extend_from_slice(&7u32.to_le_bytes()); // pid
        expected.extend_from_slice(&9u32.to_le_bytes()); // tid
        expected.extend_from_slice(&[0x00, 0x04, 0x03, 0x02, 0x01, 0, 0, 0]); // vma
        expected.extend_from_slice(&[0x00, 0x04, 0x03, 0x02, 0x01, 0, 0, 0]); // code_addr
        expected.extend_from_slice(&5u64.to_le_bytes()); // code_size
        expected.extend_from_slice(&0x11u64.to_le_bytes()); // code_index
        expected.extend_from_slice(name);
        expected.extend_from_slice(&[0; 5]); // code bytes, zeroed
        assert_eq!(record, expected);
        assert_eq!(record.len(), total);
    }

    #[test]
    fn names_carry_the_kind_and_the_guest_entry() {
        assert_eq!(name(&unit()), "x86 block eip 0x0000e05b");
        let region = CompiledCode {
            kind: CompiledCodeKind::Region,
            guest_rip: 0x0040_3146,
            ..unit()
        };
        assert_eq!(name(&region), "x86 region eip 0x00403146");
    }

    #[test]
    fn writer_starts_with_the_header_and_appends_whole_records() {
        let mut writer = JitDumpWriter::new(Vec::new(), 42, 1).unwrap();
        assert_eq!(writer.out.as_slice(), header(42, 1).as_slice());
        writer.publish(&unit(), 3, 2).unwrap();
        let mut expected = header(42, 1).to_vec();
        expected.extend_from_slice(&code_load(42, 42, 2, &unit(), 3));
        assert_eq!(writer.out, expected);
        assert_eq!(file_name(42), "jit-42.dump");
    }

    /// A sink that accepts the header and then refuses every write.
    struct FailsAfter(usize, Vec<u8>);
    impl Write for FailsAfter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.1.len() + buf.len() > self.0 {
                return Err(io::Error::other("full"));
            }
            self.1.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writer_reports_the_first_failure_once_and_then_stays_silent() {
        let mut writer = JitDumpWriter::new(FailsAfter(HEADER_SIZE, Vec::new()), 1, 0).unwrap();
        assert!(writer.publish(&unit(), 1, 1).is_err());
        assert!(writer.publish(&unit(), 2, 2).is_ok());
        assert_eq!(writer.out.1.len(), HEADER_SIZE);
    }

    #[test]
    fn instant_debug_form_parses_to_nanoseconds() {
        assert_eq!(
            parse_instant("Instant { tv_sec: 1718415, tv_nsec: 521360583 }"),
            Some(1_718_415_521_360_583)
        );
        for text in [
            "Instant { t: 5 }",
            "Instant { tv_sec: 1 }",
            "Instant { tv_sec: x, tv_nsec: 1 }",
            "Instant { tv_sec: 1, tv_nsec: 1000000000 }",
        ] {
            assert_eq!(parse_instant(text), None, "{text}");
        }
    }

    /// Pins the standard library's `Instant` debug form on this toolchain:
    /// if it changes, this fails here instead of `--jitdump` failing for users.
    #[test]
    fn host_clock_reads_and_runs_forward_with_instant() {
        let start = std::time::Instant::now();
        let first = host_clock_ns().expect("Instant's debug form is readable");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = host_clock_ns().unwrap();
        let elapsed = start.elapsed().as_nanos() as u64;
        assert!(second > first);
        assert!(second - first <= elapsed, "{first} {second} {elapsed}");
    }
}
