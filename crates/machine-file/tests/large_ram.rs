// SPDX-License-Identifier: AGPL-3.0-or-later
//! Generic ISA RAM above 64 MiB through both CPU engines. Intel 80386
//! Programmer's Reference Manual, §5.2 Page Translation and §10.3 Switching
//! to Protected Mode. See machine-files.md §Generic 386 ISA board.

use assembly::{CpuEngine, JitBackendFactory};
use cpu::{Cpu, CpuReg};

const ITERATIONS: u32 = 1 << 18;

/// A project-owned BIOS enters flat protected mode and repeatedly stores and
/// loads the final dword of RAM. Paging optionally aliases that physical page
/// at 40000000h, exercising the TLB as well as the direct RAM view.
fn probe(top: u32, paged: bool) -> Vec<u8> {
    let mut rom = vec![0xF4; 0x20000];
    rom[0x1FFF0..0x1FFF5].copy_from_slice(&[0xEA, 0, 0x10, 0, 0xF0]);
    let real = [
        0xFA, // cli
        0xB0, 2, 0xE6, 0x92, // enable A20 through port 92h
        0x2E, 0x0F, 0x01, 0x16, 0, 0x40, // lgdt cs:[4000h]
        0x0F, 0x20, 0xC0, 0x0C, 1, 0x0F, 0x22, 0xC0, // set CR0.PE
        0x66, 0xEA, 0, 0x50, 0x0F, 0, 8, 0, // jmp dword 0008:000F5000
    ];
    rom[0x11000..0x11000 + real.len()].copy_from_slice(&real);
    let mut tables = vec![0x17, 0, 8, 0x40, 0x0F, 0, 0, 0];
    tables.extend_from_slice(&[0; 8]);
    tables.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x9A, 0xCF, 0]);
    tables.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0, 0x92, 0xCF, 0]);
    rom[0x14000..0x14000 + tables.len()].copy_from_slice(&tables);
    let mut code = vec![0x66, 0xB8, 0x10, 0, 0x8E, 0xD8]; // flat DS
    if paged {
        code.extend_from_slice(&[
            0xB8, 0, 0x20, 0, 0, 0x0F, 0x22, 0xD8, // mov cr3, 2000h
            0x0F, 0x20, 0xC0, 0x0D, 0, 0, 0, 0x80, 0x0F, 0x22, 0xC0, // set CR0.PG
        ]);
    }
    code.push(0xBF); // mov edi, address
    let address = if paged { 0x40000FFC } else { top - 4 };
    code.extend_from_slice(&address.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xDB, 0xB9]); // xor ebx, ebx; mov ecx, iterations
    code.extend_from_slice(&ITERATIONS.to_le_bytes());
    code.extend_from_slice(&[
        0x89, 0x0F, // mov [edi], ecx
        0x8B, 0x07, // mov eax, [edi]
        0x01, 0xC3, // add ebx, eax
        0x49, 0x75, 0xF7, // dec ecx; jnz store
        0xF4,
    ]);
    rom[0x15000..0x15000 + code.len()].copy_from_slice(&code);
    rom
}

#[test]
fn generic_isa_top_of_large_ram_round_trips_on_both_engines_and_through_paging() {
    large_ram_campaign(false);
}

fn large_ram_campaign(differential: bool) {
    let temp = machine_file::test_support::TempDir::new("large-isa-ram");
    for (board, chip) in [
        ("generic-386-isa", "80386dx"),
        ("generic-486-isa", "80486dx"),
    ] {
        for total_mib in [128, 255, 256] {
            if differential
                && !pc_harness::differential::long_campaign_enabled()
                && !((board == "generic-386-isa" && total_mib == 128)
                    || (board == "generic-486-isa" && total_mib == 256))
            {
                continue;
            }
            for paged in [false, true] {
                let top = total_mib << 20;
                std::fs::write(temp.path().join("bios.bin"), probe(top, paged)).unwrap();
                let path = temp.path().join("machine.toml");
                std::fs::write(
                    &path,
                    format!(
                        "schema=1\n[board]\nmodel='{board}'\n[cpu]\nmodel='{chip}'\n\
                     [memory]\nextended_kib={}\n[firmware.bios]\nimage='bios.bin'\n\
                     [[card]]\nkind='uart-16550'\n",
                        (total_mib - 1) * 1024
                    ),
                )
                .unwrap();
                let options = assembly::AssemblyOptions {
                    allow_unlisted_firmware: true,
                };
                let config = machine_file::load_with_options(&path, options).unwrap();
                for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
                    if differential && engine == CpuEngine::Jit {
                        continue;
                    }
                    let mut config = config.clone();
                    config.cpu.engine = engine;
                    if paged {
                        let mut directory = vec![0u8; 4096];
                        directory[..4].copy_from_slice(&0x3003u32.to_le_bytes());
                        directory[1024..1028].copy_from_slice(&0x4003u32.to_le_bytes());
                        let mut identity = vec![0u8; 4096];
                        for (index, entry) in identity.as_chunks_mut::<4>().0.iter_mut().enumerate()
                        {
                            entry.copy_from_slice(&((index as u32 * 4096) | 3).to_le_bytes());
                        }
                        let mut high = vec![0u8; 4096];
                        high[..4].copy_from_slice(&((top - 4096) | 3).to_le_bytes());
                        for (base, bytes) in
                            [(0x2000, directory), (0x3000, identity), (0x4000, high)]
                        {
                            config.images.push(assembly::LoadImage {
                                base,
                                source: assembly::ImageSource::Inline(bytes),
                                kind: assembly::ImageKind::RamLoad,
                                provides: vec![],
                            });
                        }
                    }
                    if differential {
                        pc_harness::differential::report(
                            &format!("large-ram-{board}-{total_mib}-paged-{paged}"),
                            &config,
                            100_000,
                            2_000_000,
                        )
                        .unwrap();
                        continue;
                    }
                    let mut assembled = assembly::assemble_mounted_with_jit(
                        &config,
                        &Default::default(),
                        options,
                        std::rc::Rc::new(machine_file::FileMount::new()),
                        Some(JitBackendFactory(|| Box::new(pc_harness::jit_backend()))),
                    )
                    .unwrap();
                    assembled.machine.set_jit_tier_up_background(false);
                    assert_eq!(
                        assembled.machine.run_bounded(Some(2_000_000)).unwrap(),
                        machine::RunOutcome::Halted
                    );
                    let cpu = assembled.machine.cpu();
                    assert_eq!(cpu.engine(), engine);
                    assert_eq!(cpu.reg(CpuReg::Rax), 1);
                    assert_eq!(
                        cpu.reg(CpuReg::Rbx),
                        (u64::from(ITERATIONS) * u64::from(ITERATIONS + 1) / 2) as u32 as u64
                    );
                    let mut value = [0; 4];
                    cpu.read_mem(u64::from(top - 4), &mut value).unwrap();
                    assert_eq!(u32::from_le_bytes(value), 1);
                    assert!(cpu.read_mem(u64::from(top), &mut value).is_err());
                    if engine == CpuEngine::Jit && !paged {
                        assert!(cpu.published_compiled_blocks() > 0);
                        #[cfg(feature = "jit-counters")]
                        assert!(cpu.compiled_counters().compiled_retired > 0);
                    }
                    eprintln!("{board} {total_mib} MiB {engine:?} paged={paged}: top dword=1, sum={}, retired={}", cpu.reg(CpuReg::Rbx), cpu.retired());
                }
            }
        }
    }
}

#[test]
#[ignore = "differential engine campaign: 128/255/256 MiB RAM, flat and paged"]
fn diff_engines_large_ram() {
    large_ram_campaign(true);
}
