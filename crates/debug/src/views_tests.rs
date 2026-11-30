// SPDX-License-Identifier: AGPL-3.0-or-later
//! Intel 80386 PRM §§5–7 descriptor-size, IDT and TSS view tests; debugger.md §4.

use super::*;
use cpu::{x86jit_backend::RealSegments, Cpu, X86JitCpu};

fn registers() -> DebugRegisters {
    X86JitCpu::new_i386_bare(0, 0, RealSegments::flat(0))
        .unwrap()
        .debug_registers()
        .unwrap()
}

#[test]
fn disassembly_obeys_selected_descriptor_d_bit_over_current_mode() {
    let mut state = registers();
    state.mode = DebugMode::Protected32;
    state.gdtr.base = 0x100;
    state.gdtr.limit = 15;
    let mut bytes = vec![0; 0x1000];
    bytes[0x108..0x110].copy_from_slice(&[0xff, 0xff, 0, 2, 0, 0x9b, 0, 0]);
    bytes[0x200..0x205].copy_from_slice(&[0xb8, 0x34, 0x12, 0x90, 0x90]);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let narrow = disassemble(Address::Selector(8, 0), 1, &memory).unwrap();
    assert!(narrow.contains("bytes=b83412 mov ax,1234h"), "{narrow}");
    let wide = disassemble(Address::Linear(0x200), 1, &memory).unwrap();
    assert!(
        wide.contains("bytes=b834129090 mov eax,90901234h"),
        "{wide}"
    );
}

#[test]
fn v86_idt_is_gates_and_real_idt_is_four_byte_vectors() {
    let mut state = registers();
    state.mode = DebugMode::V86;
    state.segments[0].attributes |= 0x4000;
    state.idtr.base = 0x100;
    state.idtr.limit = 7;
    let mut bytes = vec![0; 0x200];
    bytes[0x100..0x108].copy_from_slice(&[0x78, 0x56, 8, 0, 0, 0xee, 0x34, 0x12]);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert_eq!(memory.bitness(Address::Cached(0, 0)).unwrap(), 16);
    let text = execute(Command::Idt, &state, &memory).unwrap();
    assert!(
        text.contains("entries=1\n00 selector=0008 offset=12345678 type=e dpl=3 present=true"),
        "{text}"
    );
    state.mode = DebugMode::Real;
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let text = execute(Command::Idt, &state, &memory).unwrap();
    assert!(text.contains("entries=2\n00 target=0008:5678"), "{text}");
}

#[test]
fn tss_views_use_the_cached_type_and_check_minimum_limit() {
    for (kind, size, expected) in [(0x83, 44, "ip=5678\n"), (0x8b, 104, "eip=12345678\n")] {
        let mut state = registers();
        state.tr = SegmentView {
            selector: 0x28,
            base: 0x100,
            limit: size - 1,
            attributes: kind,
            unusable: false,
        };
        let mut bytes = vec![0; 0x200];
        let offset = if size == 44 { 14 } else { 32 };
        bytes[0x100 + offset..0x104 + offset].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]);
        let read = |at| bytes.get(at as usize).copied();
        let memory = GuestMemory {
            registers: &state,
            read_physical: &read,
        };
        assert!(tss(state.tr, &memory).unwrap().contains(expected));
        state.tr.limit -= 1;
        let memory = GuestMemory {
            registers: &state,
            read_physical: &read,
        };
        assert!(tss(state.tr, &memory)
            .unwrap_err()
            .to_string()
            .contains("minimum limit"));
    }
}

#[test]
fn active_ldt_command_decodes_the_loaded_table() {
    let mut state = registers();
    state.ldtr = SegmentView {
        selector: 0x18,
        base: 0x100,
        limit: 7,
        attributes: 0x82,
        unusable: false,
    };
    let mut bytes = vec![0; 0x200];
    bytes[0x100..0x108].copy_from_slice(&[0xff, 0xff, 0, 0x50, 0x12, 0x9b, 0x40, 0]);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let text = execute(Command::Ldt, &state, &memory).unwrap();
    assert!(
        text.contains("selector=0004 base=00125000 limit=0000ffff attr=409b"),
        "{text}"
    );
}

#[test]
fn i286_descriptors_ignore_nonzero_reserved_bytes() {
    let mut state = X86JitCpu::new_i286_bare(1 << 24, 0, 0, RealSegments::flat(0))
        .unwrap()
        .debug_registers()
        .unwrap();
    state.mode = DebugMode::Protected16;
    state.gdtr.base = 0x100;
    state.gdtr.limit = 15;
    let mut bytes = vec![0; 0x200];
    bytes[0x108..0x110].copy_from_slice(&[0x34, 0x12, 0x78, 0x56, 0x12, 0x9b, 0xcf, 0xab]);
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let descriptor = memory.descriptor(8).unwrap();
    assert_eq!(
        (descriptor.base, descriptor.limit, descriptor.attributes),
        (0x125678, 0x1234, 0x9b)
    );
    assert_eq!(memory.bitness(Address::Selector(8, 0)).unwrap(), 16);
    let text = execute(Command::Gdt, &state, &memory).unwrap();
    assert!(
        text.contains("selector=0008 base=00125678 limit=00001234 attr=009b"),
        "{text}"
    );
}

#[test]
fn gdt_and_ldt_render_each_gate_kind_as_a_target() {
    for (kind, name, wide, parameters) in [
        (4, "call16", false, 7),
        (5, "task", false, 0),
        (6, "interrupt16", false, 0),
        (7, "trap16", false, 0),
        (12, "call32", true, 7),
        (14, "interrupt32", true, 0),
        (15, "trap32", true, 0),
    ] {
        for ldt in [false, true] {
            let mut state = registers();
            state.gdtr.base = 0x100;
            state.gdtr.limit = 7;
            state.ldtr = SegmentView {
                selector: 0x18,
                base: 0x100,
                limit: 7,
                attributes: 0x82,
                unusable: false,
            };
            let mut bytes = vec![0; 0x200];
            bytes[0x100..0x108].copy_from_slice(&[
                0x78,
                0x56,
                0x28,
                0,
                0xe7,
                0xe0 | kind,
                0x34,
                0x12,
            ]);
            let read = |at| bytes.get(at as usize).copied();
            let memory = GuestMemory {
                registers: &state,
                read_physical: &read,
            };
            let text = execute(
                if ldt { Command::Ldt } else { Command::Gdt },
                &state,
                &memory,
            )
            .unwrap();
            let offset = if kind == 5 {
                0
            } else if wide {
                0x12345678
            } else {
                0x5678
            };
            let expected = format!(
                "type={name} target=0028:{offset:08x} parameters={parameters} dpl=3 present=true"
            );
            assert!(text.contains(&expected), "{text}, expected {expected}");
            assert!(!text.contains("base=12340028"), "{text}");
        }
    }
}

#[test]
fn gdt_render_each_system_descriptor_type_name() {
    for (kind, name) in [
        (1, "tss16-available"),
        (2, "ldt"),
        (3, "tss16-busy"),
        (9, "tss32-available"),
        (11, "tss32-busy"),
    ] {
        let mut state = registers();
        state.gdtr.base = 0x100;
        state.gdtr.limit = 7;
        let mut bytes = vec![0; 0x200];
        bytes[0x100..0x108].copy_from_slice(&[0x67, 0, 0, 0x50, 0x12, 0x80 | kind, 0, 0]);
        let read = |at| bytes.get(at as usize).copied();
        let memory = GuestMemory {
            registers: &state,
            read_physical: &read,
        };
        let text = execute(Command::Gdt, &state, &memory).unwrap();
        assert!(
            text.contains(&format!(
                "type={name} base=00125000 limit=00000067 dpl=0 present=true"
            )),
            "{text}"
        );
    }
}

#[test]
fn disassembly_wraps_sixteen_bit_ip_between_instructions_only() {
    let mut state = registers();
    state.segments[0].base = 0x10000;
    state.segments[0].limit = 0xffff;
    state.segments[0].attributes = 0x9b;
    let mut bytes = vec![0; 0x20000];
    bytes[0x1ffff] = 0x90;
    bytes[0x10000] = 0x40;
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    let text = disassemble(Address::Cached(0, 0xffff), 2, &memory).unwrap();
    let numeric = disassemble(Address::Selector(0x1000, 0xffff), 2, &memory).unwrap();
    assert!(
        numeric.contains("1000:00000000 linear=00010000"),
        "{numeric}"
    );
    assert!(
        text.contains(":0000ffff linear=0001ffff physical=0001ffff bytes=90 nop\n"),
        "{text}"
    );
    assert!(
        text.contains(":00000000 linear=00010000 physical=00010000 bytes=40 inc ax\n"),
        "{text}"
    );
    bytes[0x1ffff] = 0xb8;
    let read = |at| bytes.get(at as usize).copied();
    let memory = GuestMemory {
        registers: &state,
        read_physical: &read,
    };
    assert!(matches!(
        disassemble(Address::Cached(0, 0xffff), 1, &memory),
        Err(DebugError::Segment { .. })
    ));
}
