// SPDX-License-Identifier: AGPL-3.0-or-later
//! Open boot and SMC differential campaigns; see commands.md §Differential
//! engine campaign. Intel 80386 Programmer's Reference Manual §§5.2, 10.3.

use assembly::{BoardModel, ImageKind, ImageSource, LoadImage};
use pc_harness::differential::{self, Campaign};
use std::{num::NonZeroU64, process::Command};

#[path = "support/root.rs"]
mod fixture_root;
#[path = "support/speed.rs"]
mod speed;

fn campaign_file(name: &str, path: &str, limit: u64) {
    let config = machine_file::load(fixture_root::root().join(path)).unwrap();
    differential::report(name, &config, 1_000_000, limit).unwrap();
}

#[test]
#[ignore = "differential engine campaign: SeaBIOS POST"]
fn diff_engines_generic386_post() {
    campaign_file(
        "generic386-post",
        "machines/generic-386-seabios.toml",
        24_000_000,
    );
}

#[test]
#[ignore = "differential engine campaign: SeaBIOS POST"]
fn diff_engines_generic486_post() {
    campaign_file(
        "generic486-post",
        "machines/generic-486-seabios.toml",
        24_000_000,
    );
}

#[test]
#[ignore = "differential engine campaign: FreeDOS boot and scripted session"]
fn diff_engines_generic386_freedos_session() {
    freedos_session("generic386-freedos", "machines/generic-386-freedos.toml");
}

#[test]
#[ignore = "differential engine campaign: FreeDOS boot and scripted session"]
fn diff_engines_generic486_freedos_session() {
    freedos_session("generic486-freedos", "machines/generic-486-freedos.toml");
}

fn freedos_session(name: &str, path: &str) {
    let config = machine_file::load(fixture_root::root().join(path)).unwrap();
    let mut campaign = Campaign::new(NonZeroU64::new(1_000_000).unwrap(), 25_000_000);
    campaign.inputs.push(differential::Input {
        at: 20_000_000,
        scancodes: pc_harness::dos_write_file_script(),
    });
    let summary = differential::run(&config, &campaign).unwrap();
    summary.require_compiled().unwrap();
    eprintln!(
        "DIFF_RESULT|{name}|{}|{}|{}|{}|compiled_retired={:?}|controls={:?}",
        summary.instructions,
        summary.checkpoints,
        summary.compiled_blocks,
        summary.outcome,
        summary.compiled_retired,
        summary.control_compiled_retired
    );
}

fn smc(mode: u8) {
    let temp = machine_file::test_support::TempDir::new("differential-smc");
    let image = temp.path().join("smc.bin");
    assert!(Command::new("nasm")
        .args(["-f", "bin", &format!("-DMODE={mode}"), "-o"])
        .arg(&image)
        .arg(fixture_root::root().join("tools/differential/smc.asm"))
        .status()
        .unwrap()
        .success());
    let program = std::fs::read(image).unwrap();
    let mut rom = vec![0xf4; 32768];
    rom[32752..32757].copy_from_slice(&[0xea, 0, 0x80, 0, 0]);
    let mut config = speed::board(&rom, BoardModel::Generic486Isa);
    config.images.push(LoadImage {
        base: 0x8000,
        source: ImageSource::Inline(program),
        kind: ImageKind::RamLoad,
        provides: vec![],
    });
    let mut warm = differential::Prepared::assemble(&config, assembly::CpuEngine::Jit).unwrap();
    // Compilation must precede the marker; the comparison below still uses
    // background tier-up to cover its ordinary scheduling policy.
    warm.assembled.machine.set_jit_tier_up_background(false);
    let mut marked = false;
    warm.assembled
        .machine
        .run_bounded_until(
            Some(2_000_000),
            |_, port, size, value| port == 0x80 && size == 1 && value == 0x53,
            |_, now, changed| {
                marked |= changed;
                marked.then_some(now)
            },
        )
        .unwrap();
    assert!(marked, "SMC pre-patch marker was not reached");
    eprintln!(
        "DIFF_SMC_PREPATCH|mode={mode}|compiled_retired={:?}|outside_target_max=40000",
        differential::compiled_retired(warm.assembled.machine.cpu())
    );
    assert!(
        differential::compiled_retired(warm.assembled.machine.cpu()).unwrap_or(0) > 40_000,
        "patched target must execute compiled code before its first patch"
    );
    assert_eq!(
        warm.assembled
            .machine
            .run_bounded(Some(20_000_000))
            .unwrap(),
        machine::RunOutcome::Halted
    );
    let summary =
        differential::report(&format!("smc-mode-{mode}"), &config, 100_000, 20_000_000).unwrap();
    assert!(
        summary
            .final_state
            .difference(&warm.checkpoint().unwrap())
            .is_none(),
        "SMC run with confirmed pre-patch compilation must reach the same final state"
    );
    assert_eq!(summary.outcome, "Halted");
    assert!(summary.instructions > 5_000_000);
}

#[test]
#[ignore = "differential engine campaign: real-mode SMC stress"]
fn diff_engines_smc_real() {
    smc(0);
}
#[test]
#[ignore = "differential engine campaign: protected 16-bit SMC stress"]
fn diff_engines_smc_protected16() {
    smc(1);
}
#[test]
#[ignore = "differential engine campaign: flat 32-bit SMC stress"]
fn diff_engines_smc_flat32() {
    smc(2);
}
#[test]
#[ignore = "differential engine campaign: paged linear-alias SMC stress"]
fn diff_engines_smc_paged32() {
    smc(3);
}

#[test]
#[ignore = "differential engine campaign: every CPU ceiling fixture"]
fn diff_engines_cpu_speed_ceiling() {
    for (name, image) in [
        (
            "real",
            include_bytes!("fixtures/cpu-ceiling-real.bin").as_slice(),
        ),
        (
            "protected",
            include_bytes!("fixtures/cpu-ceiling-protected.bin").as_slice(),
        ),
        (
            "protected32",
            include_bytes!("fixtures/cpu-ceiling-protected32.bin").as_slice(),
        ),
        (
            "flat32",
            include_bytes!("fixtures/cpu-ceiling-flat32.bin").as_slice(),
        ),
        (
            "paged32",
            include_bytes!("fixtures/cpu-ceiling-paged32.bin").as_slice(),
        ),
        (
            "flat-paged32",
            include_bytes!("fixtures/cpu-ceiling-flat-paged32.bin").as_slice(),
        ),
        (
            "flat32-cpl3",
            include_bytes!("fixtures/cpu-ceiling-flat32-cpl3.bin").as_slice(),
        ),
        (
            "flat-paged32-cpl3",
            include_bytes!("fixtures/cpu-ceiling-flat-paged32-cpl3.bin").as_slice(),
        ),
        (
            "flat-paged32-cpl3-farcall",
            include_bytes!("fixtures/cpu-ceiling-flat-paged32-cpl3-farcall.bin").as_slice(),
        ),
        (
            "paged-protected16-cpl3",
            include_bytes!("fixtures/cpu-ceiling-paged-protected16-cpl3.bin").as_slice(),
        ),
        (
            "paged-v86",
            include_bytes!("fixtures/cpu-ceiling-paged-v86.bin").as_slice(),
        ),
        (
            "paged-v86-iopl0",
            include_bytes!("fixtures/cpu-ceiling-paged-v86-iopl0.bin").as_slice(),
        ),
    ] {
        differential::report(
            &format!("ceiling-{name}"),
            &speed::board(image, BoardModel::Generic486Isa),
            100_000,
            1_000_000,
        )
        .unwrap();
    }
}

#[test]
#[ignore = "differential engine campaign: FreeDOS IDE session"]
fn diff_engines_generic386_ide_session() {
    freedos_session("generic386-ide", "machines/generic-386-ide.toml");
}
#[test]
#[ignore = "differential engine campaign: FreeDOS IDE session"]
fn diff_engines_generic486_ide_session() {
    freedos_session("generic486-ide", "machines/generic-486-ide.toml");
}

#[test]
fn at_cpu_explicitly_refuses_a_jit_campaign() {
    let config = assembly::bios(vec![0xf4; 32768], None);
    let error = differential::Prepared::assemble(&config, assembly::CpuEngine::Jit)
        .err()
        .unwrap();
    assert!(error.to_string().contains("80286"), "{error}");
}
