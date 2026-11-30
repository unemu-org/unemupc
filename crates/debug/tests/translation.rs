// SPDX-License-Identifier: AGPL-3.0-or-later
//! Intel 80386 PRM §§5.1–5.2, 15.3 address-translation tests; debugger.md §4.

use cpu::{
    stop_report::{SegmentView, TableView},
    DebugMode, DebugRegisters,
};
use debug::memory::{Address, DebugError, GuestMemory};

fn registers() -> DebugRegisters {
    DebugRegisters {
        gpr: [0; 8],
        eip: 0,
        eflags: 2,
        segments: [SegmentView {
            selector: 8,
            base: 0,
            limit: u32::MAX,
            attributes: 0xc09b,
            unusable: false,
        }; 6],
        cr0: 0x8000_0001,
        cr2: 0,
        cr3: 0x1000,
        cr4: Some(0),
        gdtr: TableView {
            base: 0x6000,
            limit: 0x1f,
        },
        idtr: TableView::default(),
        ldtr: SegmentView::default(),
        tr: SegmentView::default(),
        cpl: 0,
        mode: DebugMode::Protected32,
        paging: true,
        a20: true,
        physical_bits: 32,
        descriptor_386: true,
    }
}

fn put(memory: &mut [u8], address: usize, value: u32) {
    memory[address..address + 4].copy_from_slice(&value.to_le_bytes());
}

#[test]
fn four_kib_walk_uses_both_indexes_and_preserves_accessed_dirty_bits() {
    let state = registers();
    let mut bytes = vec![0; 0x5000];
    let linear = 0x48d5_6678;
    put(&mut bytes, 0x1000 + 0x123 * 4, 0x2007);
    put(&mut bytes, 0x2000 + 0x156 * 4, 0x3005);
    let before = bytes.clone();
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let walk = memory.walk(linear).unwrap();
    assert_eq!(walk.physical, 0x3678);
    assert_eq!(walk.page_bytes, 4096);
    assert_eq!(walk.pde, Some((0x148c, 0x2007)));
    assert_eq!(walk.pte, Some((0x2558, 0x3005)));
    assert!(walk.user);
    assert!(!walk.writable);
    assert_eq!(bytes, before);
}

#[test]
fn four_mib_pages_require_pse_and_check_reserved_bits() {
    let mut state = registers();
    let mut bytes = vec![0; 0x2000];
    put(&mut bytes, 0x1004, 0x0080_0087);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert!(memory
        .walk(0x0052_3456)
        .unwrap_err()
        .to_string()
        .contains("requires CR4.PSE"));
    state.cr4 = Some(0x10);
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let walk = memory.walk(0x0052_3456).unwrap();
    assert_eq!(walk.physical, 0x0092_3456);
    assert_eq!(walk.page_bytes, 0x400000);
    assert_eq!(walk.pte, None);
    state.cr4 = None;
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert!(memory
        .walk(0x0052_3456)
        .unwrap_err()
        .to_string()
        .contains("CR4 unavailable"));
    state.cr4 = Some(0x10);
    put(&mut bytes, 0x1004, 0x0080_1087);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert!(memory
        .walk(0x0052_3456)
        .unwrap_err()
        .to_string()
        .contains("reserved"));
}

#[test]
fn missing_directory_and_table_entries_report_faults_without_guest_delivery() {
    let state = registers();
    let mut bytes = vec![0; 0x3000];
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(
        memory.walk(0x00400000),
        Err(DebugError::Paging {
            linear: 0x00400000,
            reason: "PDE not present"
        })
    );
    put(&mut bytes, 0x1004, 0x2003);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(
        memory.walk(0x00400000),
        Err(DebugError::Paging {
            linear: 0x00400000,
            reason: "PTE not present"
        })
    );
    assert_eq!(state.cr2, 0);
}

#[test]
fn a20_and_physical_bus_width_apply_to_walks_but_not_physical_peeks() {
    let mut state = registers();
    state.paging = false;
    state.a20 = false;
    state.physical_bits = 24;
    let read = |at| Some((at >> 20) as u8);
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.walk(0xff10_1234).unwrap().physical, 0x1234);
    assert_eq!(memory.byte(Address::Physical(0x100000)).unwrap(), 1);
    assert_eq!(memory.byte(Address::Linear(0x100000)).unwrap(), 0);
}

#[test]
fn page_table_fetches_also_pass_through_the_a20_gate() {
    let mut state = registers();
    state.a20 = false;
    state.cr3 = 0x101000;
    let mut bytes = vec![0; 0x3000];
    put(&mut bytes, 0x1004, 0x102003);
    put(&mut bytes, 0x2000, 0x103003);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.walk(0x400567).unwrap().physical, 0x3567);
}

#[test]
fn real_and_v86_numeric_selectors_use_paragraphs_and_sixteen_bit_limits() {
    let read = |_| None;
    for mode in [DebugMode::Real, DebugMode::V86] {
        let mut state = registers();
        state.mode = mode;
        state.segments[0].attributes &= !0x4000;
        state.paging = false;
        let memory = GuestMemory {
            registers: &state,
            read_physical: &read,
        };
        assert_eq!(
            memory.linear(Address::Selector(0x1234, 0x5678)).unwrap(),
            0x179b8
        );
        assert!(memory.linear(Address::Selector(0x1234, 0x10000)).is_err());
        assert_eq!(memory.bitness(Address::Selector(0x1234, 0)).unwrap(), 16);
    }
}

#[test]
fn named_real_segments_retain_reset_base_but_v86_ignores_hidden_caches() {
    let read = |_| None;
    let mut state = registers();
    state.mode = DebugMode::Real;
    state.paging = false;
    state.segments[0] = SegmentView {
        selector: 0xf000,
        base: 0xffff0000,
        limit: 0xffff,
        attributes: 0x9b,
        unusable: false,
    };
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(
        memory.linear(Address::Cached(0, 0xfff0)).unwrap(),
        0xfffffff0
    );
    assert_eq!(
        memory.linear(Address::Selector(0xf000, 0xfff0)).unwrap(),
        0xffff0
    );
    state.mode = DebugMode::V86;
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.linear(Address::Cached(0, 0xfff0)).unwrap(), 0xffff0);
}

#[test]
fn protected_gdt_and_ldt_walks_check_base_granularity_limits_and_bitness() {
    let mut state = registers();
    state.paging = false;
    let mut bytes = vec![0; 0x8000];
    bytes[0x6008..0x6010].copy_from_slice(&[0xff, 0x01, 0x00, 0x50, 0x00, 0x9b, 0x40, 0x00]);
    bytes[0x7000..0x7008].copy_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x80, 0x93, 0x80, 0x00]);
    state.ldtr = SegmentView {
        selector: 0x18,
        base: 0x7000,
        limit: 7,
        attributes: 0x82,
        unusable: false,
    };
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.linear(Address::Selector(8, 0x1ff)).unwrap(), 0x51ff);
    assert!(memory.linear(Address::Selector(8, 0x200)).is_err());
    assert_eq!(memory.bitness(Address::Selector(8, 0)).unwrap(), 32);
    assert_eq!(
        memory.linear(Address::Selector(4, 0x1fff)).unwrap(),
        0x801fff
    );
    assert_eq!(memory.bitness(Address::Selector(4, 0)).unwrap(), 16);
    assert!(memory.linear(Address::Selector(4, 0x2000)).is_err());
    assert!(memory.descriptor(0).is_err());
    assert!(memory.descriptor(0x20).is_err());
    assert!(memory.descriptor(0xc).is_err());
    // Numeric selectors follow the table, independently of stale loaded caches.
    assert_eq!(memory.linear(Address::Cached(0, 0x200)).unwrap(), 0x200);
}

#[test]
fn expand_down_checks_inclusive_lower_limit_and_db_upper_limit() {
    let read = |_| None;
    let mut state = registers();
    state.paging = false;
    state.segments[3] = SegmentView {
        selector: 0x10,
        base: 0x1000,
        limit: 0xff,
        attributes: 0x96,
        unusable: false,
    };
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert!(memory.linear(Address::Cached(3, 0xff)).is_err());
    assert_eq!(memory.linear(Address::Cached(3, 0x100)).unwrap(), 0x1100);
    assert!(memory.linear(Address::Cached(3, 0xffff)).is_ok());
    assert!(memory.linear(Address::Cached(3, 0x10000)).is_err());
    state.segments[3].attributes |= 0x4000;
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.linear(Address::Cached(3, u32::MAX)).unwrap(), 0xfff);
}

#[test]
fn descriptor_and_operand_reads_can_cross_pages_and_refuse_devices() {
    let mut state = registers();
    state.gdtr.base = 0x00400ff4;
    let mut bytes = vec![0; 0x7000];
    put(&mut bytes, 0x1004, 0x2003);
    put(&mut bytes, 0x2000, 0x3003);
    put(&mut bytes, 0x2004, 0x5003);
    bytes[0x3ffc..0x4000].copy_from_slice(&[0xff, 0xff, 0, 0]);
    bytes[0x5000..0x5004].copy_from_slice(&[0x12, 0x9b, 0, 0]);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.descriptor(8).unwrap().base, 0x120000);
    let refusing = |at| if at == 0x5000 { None } else { read(at) };
    let memory = GuestMemory {
        registers: &state,
        read_physical: &refusing,
    };
    assert_eq!(memory.descriptor(8), Err(DebugError::Memory(0x5000)));
}
