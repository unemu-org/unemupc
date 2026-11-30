// SPDX-License-Identifier: AGPL-3.0-or-later
//! Debug seam tests; Intel 80386 PRM §§2, 5 and 15; debugger.md §4.

use super::*;
use crate::{debug::DebugMode, stop_report::SegmentView};

#[test]
fn debug_view_keeps_full_registers_six_caches_and_system_state_without_execution() {
    let mut cpu = X86JitCpu::new_i386_bare(0, 0, RealSegments::flat(0)).unwrap();
    cpu.cpu.cpu.gpr[..8].copy_from_slice(&[0x12345678, 2, 3, 4, 5, 6, 7, 0x87654321]);
    cpu.cpu.cpu.rip = 0x12345678;
    cpu.cpu.cpu.legacy.cr0 = 0x80000001;
    cpu.cpu.cpu.legacy.cr2 = 0xdeadbeef;
    cpu.cpu.cpu.legacy.cr3 = 0x12345000;
    cpu.cpu.cpu.legacy.cpl = 3;
    cpu.cpu.cpu.fs = 0x28;
    cpu.cpu.cpu.gs = 0x30;
    cpu.cpu.cpu.legacy.segments[0].attributes |= 0x4000;
    cpu.cpu.cpu.legacy.segments[5].base = 0x87650000;
    cpu.cpu.cpu.legacy.segments[5].limit = 0x12345678;
    let state = cpu.debug_registers().unwrap();
    assert_eq!(state.mode, DebugMode::Protected32);
    assert_eq!(state.gpr[0], 0x12345678);
    assert_eq!(state.gpr[7], 0x87654321);
    assert_eq!(state.eip, 0x12345678);
    assert_eq!(
        (state.cr0, state.cr2, state.cr3, state.cr4),
        (0x80000001, 0xdeadbeef, 0x12345000, None)
    );
    assert_eq!(state.cpl, 3);
    assert_eq!(state.segments[4].selector, 0x28);
    assert_eq!(
        state.segments[5],
        SegmentView {
            selector: 0x30,
            base: 0x87650000,
            limit: 0x12345678,
            attributes: cpu.cpu.cpu.legacy.segments[5].attributes,
            unusable: false
        }
    );
    assert_eq!(cpu.completed_steps(), 0);
    assert_eq!(cpu.retired(), 0);
    assert_eq!(cpu.debug_registers().unwrap(), state);
    cpu.cpu.cpu.rflags_system |= 1 << 17;
    let v86 = cpu.debug_registers().unwrap();
    assert_eq!(v86.mode, DebugMode::V86);
    assert_eq!(v86.eflags & (1 << 17), 1 << 17);
}

#[test]
fn physical_debug_peek_refuses_mmio_and_unmapped_without_side_effects() {
    let mut cpu = X86JitCpu::new_i386_bare(0, 0, RealSegments::flat(0)).unwrap();
    cpu.map_ram(0, 0x1000).unwrap();
    cpu.map_rom(0x1000, &[0x5a; 0x1000]).unwrap();
    cpu.map_mmio(0x2000, 0x1000).unwrap();
    cpu.write_mem(0, &[0xa5]).unwrap();
    assert_eq!(cpu.debug_read_physical(0), Some(0xa5));
    assert_eq!(cpu.debug_read_physical(0x1000), Some(0x5a));
    assert_eq!(cpu.debug_read_physical(0x2000), None);
    assert_eq!(cpu.debug_read_physical(0x3000), None);
    assert!(cpu.debug_can_step());
    assert_eq!(cpu.completed_steps(), 0);
}
