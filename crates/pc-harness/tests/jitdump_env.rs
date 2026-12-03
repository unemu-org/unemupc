// SPDX-License-Identifier: AGPL-3.0-or-later
//! The host profiler hook names compiled units without changing guest results.
//! Intel 80386 Programmer's Reference Manual §10.3 defines the probe's
//! protected-mode entry. See backlog/docs/commands.md §Speed A/B on the bench runner.

use cpu::{Cpu, CpuReg};
use std::process::Command;

#[path = "support/speed.rs"]
mod speed;

#[test]
fn profile_child() {
    if std::env::var_os("UNEMUPC_PROFILE_CHILD").is_none() {
        return;
    }
    if std::env::var_os("UNEMUPC_PROFILE_CONCURRENT").is_some() {
        let root = std::path::PathBuf::from(std::env::var_os("UNEMUPC_JITDUMP_DIR").unwrap());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(32));
        let threads = (0..32)
            .map(|index| {
                let directory = root.join(index.to_string());
                std::fs::create_dir(&directory).unwrap();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    pc_harness::jitdump::enable(&directory).unwrap()
                })
            })
            .collect::<Vec<_>>();
        let paths = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        assert!(paths.iter().all(|path| path == &paths[0]));
        let files = std::fs::read_dir(&root)
            .unwrap()
            .map(|directory| {
                std::fs::read_dir(directory.unwrap().path())
                    .unwrap()
                    .count()
            })
            .sum::<usize>();
        assert_eq!(files, 1, "only the winning initializer may open a dump");
    }
    let mut config = speed::board(
        include_bytes!("fixtures/cpu-ceiling-protected32.bin"),
        assembly::BoardModel::Generic486Isa,
    );
    config.cpu.engine = assembly::CpuEngine::Jit;
    for _ in 0..2 {
        let mut rig = assembly::assemble_mounted_with_jit(
            &config,
            &Default::default(),
            assembly::AssemblyOptions {
                allow_unlisted_firmware: true,
            },
            std::rc::Rc::new(machine_file::FileMount::new()),
            Some(assembly::JitBackendFactory(|| {
                Box::new(pc_harness::jit_backend())
            })),
        )
        .unwrap();
        rig.machine.set_jit_tier_up_background(false);
        assert_eq!(
            rig.machine.run_bounded(Some(1_000_000)).unwrap(),
            machine::RunOutcome::RetiredCapReached
        );
        println!(
            "PROFILE_GUEST {} {} {}",
            rig.machine.cpu().retired(),
            rig.machine.cpu().reg(CpuReg::Rip),
            rig.machine.cpu().reg(CpuReg::Rax)
        );
    }
    #[cfg(target_os = "linux")]
    if let Some(directory) = std::env::var_os("UNEMUPC_JITDUMP_DIR") {
        let path = pc_harness::jitdump::enable(std::path::Path::new(&directory)).unwrap();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        assert!(
            maps.lines().any(|line| {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                fields.len() >= 6 && fields[1].contains('x') && fields[5] == path.to_str().unwrap()
            }),
            "perf must see an executable mapping of the active dump"
        );
    }
}

#[test]
fn environment_hook_records_zero_filled_units_and_preserves_guest_results() {
    let temp = machine_file::test_support::TempDir::new("harness-jitdump");
    let mut results = Vec::new();
    for enabled in [false, true] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "profile_child", "--nocapture"])
            .env("UNEMUPC_PROFILE_CHILD", "1")
            .env_remove("UNEMUPC_JITDUMP_DIR");
        if enabled {
            command.env("UNEMUPC_JITDUMP_DIR", temp.path());
        }
        let run = command.output().unwrap();
        assert!(run.status.success(), "{run:?}");
        let text = String::from_utf8(run.stdout).unwrap();
        results.push(
            text.lines()
                .filter(|line| line.starts_with("PROFILE_GUEST "))
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
        if !enabled {
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        }
    }
    assert_eq!(results[0].len(), 2);
    assert_eq!(results[0], results[1]);
    let files = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 1);
    assert_zero_filled_loads(&files[0]);
}

fn assert_zero_filled_loads(path: &std::path::Path) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], &0x4a69_5444u32.to_ne_bytes());
    let mut at = 40;
    let mut loads = 0;
    while at < bytes.len() {
        assert_eq!(&bytes[at..at + 4], &0u32.to_ne_bytes());
        let size = u32::from_ne_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let code_size = u64::from_ne_bytes(bytes[at + 40..at + 48].try_into().unwrap()) as usize;
        let name_end = at
            + 56
            + bytes[at + 56..at + size]
                .iter()
                .position(|&b| b == 0)
                .unwrap();
        let code = &bytes[name_end + 1..at + size];
        assert_eq!(code.len(), code_size);
        assert!(code.iter().all(|&b| b == 0));
        loads += 1;
        at += size;
    }
    assert_eq!(at, bytes.len());
    assert!(
        loads >= 2,
        "both backend lifetimes must publish compiled units"
    );
}

#[test]
fn concurrent_first_use_opens_only_one_dump_and_preserves_records() {
    let temp = machine_file::test_support::TempDir::new("harness-jitdump-concurrent");
    let run = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "profile_child", "--nocapture"])
        .env("UNEMUPC_PROFILE_CHILD", "1")
        .env("UNEMUPC_PROFILE_CONCURRENT", "1")
        .env("UNEMUPC_JITDUMP_DIR", temp.path())
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let files = std::fs::read_dir(temp.path())
        .unwrap()
        .flat_map(|directory| {
            std::fs::read_dir(directory.unwrap().path())
                .unwrap()
                .map(|file| file.unwrap().path())
        })
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 1);
    assert_zero_filled_loads(&files[0]);
}
