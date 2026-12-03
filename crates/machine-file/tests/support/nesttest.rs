// SPDX-License-Identifier: AGPL-3.0-or-later
//! SeaBIOS extra-stack ownership across nested software interrupts and reboot.
//! Intel 80386 Programmer's Reference Manual, §12.3 Debug Exceptions (TF);
//! IBM Personal Computer AT Technical Reference, BIOS INT 15h and INT 19h.
//! See firmware-and-machine-classes.md §3.6.

use super::{freedos_config, freedos_text, jemm_source_available};
use assembly::{CpuChip, DeviceId};
use cpu::Cpu;
use sha2::Digest;
use std::process::Command;

pub fn seabios_nested_interrupt(mode: &str, jemm: bool) {
    let Some(mut config) = freedos_config(CpuChip::I80486Dx, false) else {
        return;
    };
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let temp = machine_file::test_support::TempDir::new("seabios-nesttest");
    let program = temp.path().join("NESTTEST.COM");
    assert!(Command::new("nasm")
        .args(["-f", "bin", "-o"])
        .arg(&program)
        .arg(root.join("tools/nesttest/nesttest.asm"))
        .status()
        .unwrap()
        .success());
    let mut files = vec!["NESTTEST.COM", "AUTOEXEC.BAT"];
    if jemm {
        let source = root.join("vendor/freedos/floppy-1.4/freedos-1.4-floppy-src.tar");
        if !jemm_source_available(
            &source,
            std::env::var_os("UNEMUPC_REQUIRE_FIXTURES").is_some(),
        ) {
            return;
        }
        assert_eq!(
            assembly::test_support::fixture_sha256(&std::fs::read(&source).unwrap()),
            "dfa7006e742cb9676a0a6401ce64214089923f055f4a7ba8f36960115b5362b6"
        );
        let package = Command::new("tar")
            .args(["-xOf"])
            .arg(source)
            .arg("freedos-1.4-floppy-src/packages/base/jemm.zip")
            .output()
            .unwrap();
        assert!(package.status.success());
        assert_eq!(
            assembly::test_support::fixture_sha256(&package.stdout),
            "c571724c2025cc493ba3b194ec68d29a2a9913a5e9b844828d3cdb4c21548994"
        );
        let zip = temp.path().join("jemm.zip");
        std::fs::write(&zip, package.stdout).unwrap();
        let executable = Command::new("unzip")
            .arg("-p")
            .arg(zip)
            .arg("BIN/JEMMEX.EXE")
            .output()
            .unwrap();
        assert!(executable.status.success());
        std::fs::write(temp.path().join("JEMMEX.EXE"), executable.stdout).unwrap();
        files.push("JEMMEX.EXE");
    }
    let autoexec = format!(
        "@ECHO OFF\r\n{}NESTTEST {mode}\r\nIF ERRORLEVEL 1 ECHO NESTTEST-EXIT-FAIL\r\n",
        if jemm {
            "JEMMEX LOAD NOEMS NORAM NOVMW\r\n"
        } else {
            ""
        }
    );
    std::fs::write(temp.path().join("AUTOEXEC.BAT"), autoexec).unwrap();
    let assembly::ImageSource::Inline(base) = &config.drives[0].image else {
        panic!("expected inline boot fixture")
    };
    assert_eq!(
        assembly::test_support::fixture_sha256(base),
        "b7b088333f7f30584d768941fecea8288b63f2d61e13ec6c9472439eda66e51f"
    );
    // Keep the verified fixture immutable; each run derives its own boot disk.
    let image = temp.path().join("boot.img");
    std::fs::write(&image, base).unwrap();
    for name in files {
        assert!(Command::new("mcopy")
            .env("SOURCE_DATE_EPOCH", "315532800")
            .env("TZ", "UTC")
            .env("MTOOLS_SKIP_CHECK", "1")
            .env("LC_ALL", "C.UTF-8")
            .arg("-i")
            .arg(&image)
            .arg(temp.path().join(name))
            .arg(format!("::{name}"))
            .status()
            .unwrap()
            .success());
    }
    let image = std::fs::read(image).unwrap();
    config.drives[0].expected_sha256 = Some(sha2::Sha256::digest(&image).into());
    config.drives[0].image = assembly::ImageSource::Inline(image);
    config.drives[0].write = assembly::WriteMode::ReadOnly;
    let policy = assembly::ObservationPolicy {
        routes: vec![assembly::ObservationRequest {
            device: DeviceId::Vga,
            output: assembly::OutputKind::TextScanout,
            byte_limit: 0,
        }],
        ..Default::default()
    };
    let mut assembled = machine_file::assemble_with_observation(&config, &policy).unwrap();
    // INT 15h AH=86h halts until the RTC interrupt wakes the nested handler.
    assembled.machine.set_idle_limit(Some(200_000_000));
    assembled.machine.enable_delivery_log().unwrap();
    let mut saw_v86_delivery = false;
    let mut saw_reboot = false;
    for cap in (100_000..=120_000_000).step_by(100_000) {
        let result = assembled.machine.run_bounded(Some(cap));
        let text = freedos_text(&assembled);
        assert!(
            result.is_ok(),
            "nested BIOS call failed: {result:?}\n{text}"
        );
        saw_v86_delivery |= assembled.machine.recent_deliveries().unwrap().entries.iter().any(|entry|
            matches!(entry, machine::DeliveryEntry::Deliveries { last, .. } if last.virtual_8086_before && !last.virtual_8086_after && last.cpl_before == 3 && last.cpl_after == 0));
        saw_reboot |= text.contains("NESTTEST after INT 19h");
        assert!(!text.contains("NESTTEST-FAIL"), "{text}");
        assert!(!text.contains("NESTTEST-EXIT-FAIL"), "{text}");
        assert!(!text.contains("JemmEx: exception"), "{text}");
        if text.contains("NESTTEST-PASS") {
            assert_eq!(saw_v86_delivery, jemm, "expected execution mode: {text}");
            assert_eq!(saw_reboot, mode == "R", "expected reboot: {text}");
            eprintln!(
                "NESTTEST mode={mode:?} jemm={jemm} retired={}\n{text}",
                assembled.machine.cpu().retired()
            );
            return;
        }
    }
    panic!(
        "nested BIOS call budget exhausted\n{}",
        freedos_text(&assembled)
    );
}
