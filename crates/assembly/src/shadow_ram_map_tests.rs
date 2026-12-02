// SPDX-License-Identifier: AGPL-3.0-or-later
//! The shadow RAM map against a bare CPU with the generic boards' upper
//! RAM; see `shadow_ram_map.rs`.

use super::*;
use cpu::{x86jit_backend::RealSegments, Cpu, DmaAccess};
use device::Device;
use devices::shadow_ram::ShadowRamControl;

fn rig() -> (X86JitCpu, ShadowRamControl, ShadowRamMap) {
    let mut cpu = X86JitCpu::new_i386_bare(0, 0x1000, RealSegments::flat(0)).unwrap();
    cpu.map_ram(0, 0xA0000).unwrap();
    cpu.map_ram(SHADOW_BASE, AREA as u64).unwrap();
    let pattern: Vec<u8> = (0..AREA)
        .map(|i| (i / GRANULE as usize) as u8 ^ i as u8)
        .collect();
    cpu.write_mem(SHADOW_BASE, &pattern).unwrap();
    let control = ShadowRamControl::new();
    let map = ShadowRamMap::new(control.shadow().clone());
    (cpu, control, map)
}

fn byte(cpu: &X86JitCpu, address: u64) -> u8 {
    let mut value = [0];
    cpu.read_mem(address, &mut value).unwrap();
    value[0]
}

fn contents(cpu: &X86JitCpu) -> Vec<u8> {
    (0..GRANULES)
        .flat_map(|granule| {
            let mut bytes = vec![0; GRANULE as usize];
            cpu.read_mem(granule_base(granule), &mut bytes).unwrap();
            bytes
        })
        .collect()
}

#[test]
fn tiles_merge_runs_of_equal_protection() {
    assert_eq!(tiles(0), vec![(0, 16, false)]);
    assert_eq!(tiles(0xFFFF), vec![(0, 16, true)]);
    assert_eq!(
        tiles(0x8003),
        vec![(0, 2, true), (2, 15, false), (15, 16, true)]
    );
}

#[test]
fn an_untouched_register_leaves_the_assembled_region_alone() {
    let (mut cpu, _control, mut map) = rig();
    for event in [
        MemoryMapSync::Apply,
        MemoryMapSync::Flush,
        MemoryMapSync::Apply,
    ] {
        map.sync(&mut cpu, event).unwrap();
    }
    // Still the one region assembly mapped: it unmaps whole.
    cpu.unmap(SHADOW_BASE, AREA as u64).unwrap();
}

#[test]
fn protected_granules_drop_writes_and_keep_their_contents() {
    let (mut cpu, mut control, mut map) = rig();
    let before = contents(&cpu);
    // Granules 0-1 (C0000h-C7FFFh) and 12-15 (F0000h-FFFFFh), as firmware
    // locks the video BIOS and the system BIOS.
    control
        .port_write(devices::shadow_ram::PROTECT_PORT, 2, 0xF003)
        .unwrap();
    map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
    assert_eq!(contents(&cpu), before, "re-tiling keeps every byte");
    for (address, protected) in [
        (0xC0000, true),
        (0xC7FFF, true),
        (0xC8000, false),
        (0xEFFFF, false),
        (0xF0000, true),
        (0xFFFFF, true),
    ] {
        let old = byte(&cpu, address);
        assert_eq!(
            cpu.guest_dma_write(address as u32, !old),
            DmaAccess::Complete(())
        );
        let expected = if protected { old } else { !old };
        assert_eq!(byte(&cpu, address), expected, "{address:#x}");
        assert_eq!(
            cpu.guest_dma_read(address as u32),
            DmaAccess::Complete(expected),
            "a protected granule still reads its shadow RAM"
        );
    }
}

#[test]
fn device_reset_and_snapshot_restore_rebuild_the_map_at_the_next_apply() {
    let (mut cpu, mut control, mut map) = rig();
    control
        .port_write(devices::shadow_ram::PROTECT_PORT, 2, 0xFFFF)
        .unwrap();
    map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
    let locked = contents(&cpu);
    let snapshot = control.save();
    let _ = cpu.guest_dma_write(0xC1234, 0x5A);
    assert_eq!(byte(&cpu, 0xC1234), locked[0x1234]);
    control.reset();
    map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
    assert_eq!(contents(&cpu), locked);
    let _ = cpu.guest_dma_write(0xC1234, 0x5A);
    assert_eq!(byte(&cpu, 0xC1234), 0x5A);
    // Back to one RAM region over the whole area.
    cpu.unmap(SHADOW_BASE, AREA as u64).unwrap();
    cpu.map_ram(SHADOW_BASE, AREA as u64).unwrap();
    cpu.write_mem(SHADOW_BASE, &locked).unwrap();
    control.restore(&snapshot).unwrap();
    map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
    let _ = cpu.guest_dma_write(0xC1234, 0x5A);
    assert_eq!(byte(&cpu, 0xC1234), locked[0x1234], "restored lock");
    assert_eq!(contents(&cpu), locked);
}

/// Fails the `fail_at`-th CPU map operation of kind `kind`, once.
struct Flaky<'a> {
    cpu: &'a mut X86JitCpu,
    kind: &'static str,
    fail_at: usize,
    seen: usize,
}

impl Flaky<'_> {
    fn step(&mut self, kind: &'static str) -> Result<(), CpuError> {
        if kind == self.kind {
            self.seen += 1;
            if self.seen == self.fail_at {
                return Err(CpuError::Memory(format!("injected {kind} failure")));
            }
        }
        Ok(())
    }
}

impl ShadowCpu for Flaky<'_> {
    fn read(&self, base: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        if self.kind == "read" && self.fail_at == 1 {
            return Err(CpuError::Memory("injected read failure".into()));
        }
        self.cpu.read_mem(base, bytes)
    }
    fn unmap(&mut self, base: u64, size: u64) -> Result<(), CpuError> {
        self.step("unmap")?;
        ShadowCpu::unmap(&mut *self.cpu, base, size)
    }
    fn map(&mut self, base: u64, size: u64, protected: bool) -> Result<(), CpuError> {
        self.step("map")?;
        ShadowCpu::map(&mut *self.cpu, base, size, protected)
    }
    fn load(&mut self, base: u64, bytes: &[u8]) -> Result<(), CpuError> {
        self.step("load")?;
        ShadowCpu::load(&mut *self.cpu, base, bytes)
    }
}

/// A failure at any step of a re-tile, from either direction, leaves a
/// state the next apply completes with every byte kept.
#[test]
fn a_failed_retile_resumes_at_the_next_apply_without_losing_bytes() {
    for (from, to) in [(0, 0x8003), (0x8003, 0x0FF0), (0x0FF0, 0)] {
        for kind in ["read", "unmap", "map", "load"] {
            for fail_at in 1..=3 {
                let (mut cpu, mut control, mut map) = rig();
                control
                    .port_write(devices::shadow_ram::PROTECT_PORT, 2, from)
                    .unwrap();
                map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
                let before = contents(&cpu);
                control
                    .port_write(devices::shadow_ram::PROTECT_PORT, 2, to)
                    .unwrap();
                let mut flaky = Flaky {
                    cpu: &mut cpu,
                    kind,
                    fail_at,
                    seen: 0,
                };
                let failed = map.sync(&mut flaky, MemoryMapSync::Apply).is_err();
                if kind == "read" && fail_at > 1 {
                    assert!(!failed);
                }
                map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
                let case = format!("{from:#x}->{to:#x} {kind} #{fail_at} failed={failed}");
                assert_eq!(contents(&cpu), before, "{case}");
                assert_eq!(map.held, tiles(to as u16), "{case}");
                assert!(map.saved.is_none(), "{case}");
                for granule in 0..GRANULES {
                    let address = granule_base(granule) + 0x321;
                    let old = byte(&cpu, address);
                    let _ = cpu.guest_dma_write(address as u32, !old);
                    let expected = if to & (1 << granule) != 0 { old } else { !old };
                    assert_eq!(byte(&cpu, address), expected, "{case} granule {granule}");
                }
            }
        }
    }
}

#[test]
fn every_single_granule_locks_alone() {
    for granule in 0..GRANULES {
        let (mut cpu, mut control, mut map) = rig();
        control
            .port_write(devices::shadow_ram::PROTECT_PORT, 2, 1 << granule)
            .unwrap();
        map.sync(&mut cpu, MemoryMapSync::Apply).unwrap();
        for other in 0..GRANULES {
            let address = granule_base(other) + 0x123;
            let old = byte(&cpu, address);
            let _ = cpu.guest_dma_write(address as u32, !old);
            let expected = if other == granule { old } else { !old };
            assert_eq!(byte(&cpu, address), expected, "{granule} {other}");
        }
    }
}
