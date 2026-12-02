// SPDX-License-Identifier: AGPL-3.0-or-later
//! Local Windows 95 setup, first boots and the VESA display driver on the
//! Bochs VBE card; user-media.md §Windows 95.

#[path = "support/windows.rs"]
mod windows;
use windows::{resume, run, run_cd, run_demos, run_sound, run_vbe, ResumeCopy, Stage, Staged};

/// Setup's disk after its file copy: a copy of a retained stage-2 directory
/// when UNEMUPC_USER_WIN95_STAGE2_DIR names one, else a fresh stage 2. The
/// copy's guard deletes it if a later stage fails.
fn installed_disk() -> Option<(Staged, Option<ResumeCopy>)> {
    match resume("UNEMUPC_USER_WIN95_STAGE2_DIR") {
        Some((disk, copy)) => Some((disk, Some(copy))),
        None => run(Stage::Win95FileCopy, None).map(|disk| (disk, None)),
    }
}

#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR and UNEMUPC_USER_DOS_FLOPPY"]
fn user_media_win95_stage1() {
    run(Stage::Win95, None);
}

#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY and UNEMUPC_USER_WIN95_KEY"]
fn user_media_win95_stage2() {
    run(Stage::Win95FileCopy, None);
}

#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY and UNEMUPC_USER_WIN95_KEY"]
fn user_media_win95_stage3() {
    if let Some((disk, _copy)) = installed_disk() {
        run(Stage::Win95FirstBoot, Some(disk));
    }
}

/// The disk after the first boot: a copy of a retained stage-3 directory
/// when UNEMUPC_USER_WIN95_STAGE3_DIR names one, else stages 2 and 3.
fn first_boot_disk() -> (Option<Staged>, Option<ResumeCopy>) {
    match resume("UNEMUPC_USER_WIN95_STAGE3_DIR") {
        Some((disk, copy)) => (Some(disk), Some(copy)),
        None => match installed_disk() {
            Some((disk, copy)) => (run(Stage::Win95FirstBoot, Some(disk)), copy),
            None => (None, None),
        },
    }
}

#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY and UNEMUPC_USER_WIN95_KEY"]
fn user_media_win95_stage4() {
    let (first, _copy) = first_boot_disk();
    if let Some(disk) = first {
        run(Stage::Win95SecondBoot, Some(disk));
    }
}

/// The system after the second boot: a copy of a retained stage-4
/// directory when UNEMUPC_USER_WIN95_STAGE4_DIR names one, else the earlier
/// stages first.
fn desktop_disk() -> (Option<Staged>, Option<ResumeCopy>) {
    match resume("UNEMUPC_USER_WIN95_STAGE4_DIR") {
        Some((disk, copy)) => (Some(disk), Some(copy)),
        None => {
            let (first, copy) = first_boot_disk();
            (
                first.and_then(|disk| run(Stage::Win95SecondBoot, Some(disk))),
                copy,
            )
        }
    }
}

/// The system with the VESA driver: stage 5 on the system of stage 4.
fn vbe_disk() -> (Option<Staged>, Option<ResumeCopy>) {
    let (desktop, copy) = desktop_disk();
    (desktop.and_then(run_vbe), copy)
}

/// The system of stage 4 with an ATAPI CD-ROM: files read from two
/// project-made discs, swapped through the core's media API.
#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY and UNEMUPC_USER_WIN95_KEY"]
fn user_media_win95_cdrom() {
    let (desktop, _copy) = desktop_disk();
    if let Some(disk) = desktop {
        run_cd(disk);
    }
}

/// The system of stage 4 with a Sound Blaster 16 at 220h, IRQ 5, DMA 1 and
/// 5: the hardware wizard installs the card's driver, then a system sound
/// plays through it.
#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY and UNEMUPC_USER_WIN95_KEY"]
fn user_media_win95_sb16() {
    let (desktop, _copy) = desktop_disk();
    if let Some(disk) = desktop {
        run_sound(disk);
    }
}

#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY, UNEMUPC_USER_WIN95_KEY and UNEMUPC_USER_VMDISP9X_DIR"]
fn user_media_win95_stage5_vbe() {
    if std::env::var_os("UNEMUPC_USER_VMDISP9X_DIR").is_none() {
        eprintln!("skipping: set UNEMUPC_USER_VMDISP9X_DIR");
        return;
    }
    let _ = vbe_disk();
}

#[test]
#[ignore = "local-only commercial media; set UNEMUPC_USER_WIN95_DIR, UNEMUPC_USER_DOS_FLOPPY, UNEMUPC_USER_WIN95_KEY, UNEMUPC_USER_VMDISP9X_DIR and UNEMUPC_USER_WIN95_DEMOS_DIR"]
fn user_media_win95_stage6_demos() {
    if std::env::var_os("UNEMUPC_USER_WIN95_DEMOS_DIR").is_none() {
        eprintln!("skipping: set UNEMUPC_USER_WIN95_DEMOS_DIR");
        return;
    }
    // A copy of a retained stage-5 directory when one is named, else stage 5
    // and what it needs first.
    let (vbe, _copy) = match resume("UNEMUPC_USER_WIN95_STAGE5_DIR") {
        Some((disk, copy)) => (Some(disk), Some(copy)),
        None => {
            if std::env::var_os("UNEMUPC_USER_VMDISP9X_DIR").is_none() {
                eprintln!("skipping: set UNEMUPC_USER_VMDISP9X_DIR");
                return;
            }
            vbe_disk()
        }
    };
    if let Some(disk) = vbe {
        run_demos(disk);
    }
}
