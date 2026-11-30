// SPDX-License-Identifier: AGPL-3.0-or-later
//! i386 wire registers; Intel 80386 PRM §§2.3 and 5.1.
//! See `backlog/docs/design/debugger.md` §4. The wire PC is linear even
//! with a nonzero CS base; `ip_off` retains the architectural offset.

use gdbstub::arch::{Arch, RegId, Registers};
use std::num::NonZeroUsize;

pub const REGISTER_COUNT: usize = 42;

/// Read-only i386 register layout, including loaded segment bases.
pub enum I386 {}

impl Arch for I386 {
    type Usize = u32;
    type Registers = WireRegisters;
    type RegId = RegisterId;
    type BreakpointKind = usize;

    fn target_description_xml() -> Option<&'static str> {
        Some(include_str!("target.xml"))
    }
}

#[derive(Debug)]
pub struct RegisterId(pub usize);

impl RegId for RegisterId {
    fn from_raw_id(id: usize) -> Option<(Self, Option<NonZeroUsize>)> {
        (id < REGISTER_COUNT).then(|| (Self(id), NonZeroUsize::new(register_bytes(id))))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WireRegisters(pub [u32; REGISTER_COUNT]);

pub const WIRE_BYTES: usize = 216;

pub const fn register_bytes(id: usize) -> usize {
    if id >= 16 && id < 24 {
        10
    } else {
        4
    }
}

impl Default for WireRegisters {
    fn default() -> Self {
        Self([0; REGISTER_COUNT])
    }
}

impl From<&cpu::DebugRegisters> for WireRegisters {
    fn from(r: &cpu::DebugRegisters) -> Self {
        let mut words = [0; REGISTER_COUNT];
        words[..8].copy_from_slice(&r.gpr);
        words[8] = r.segments[0].base.wrapping_add(r.eip);
        words[9] = r.eflags;
        for (wire, core) in [0, 3, 1, 2, 4, 5].into_iter().enumerate() {
            words[10 + wire] = u32::from(r.segments[core].selector);
            words[32 + wire] = r.segments[core].base;
        }
        words[38..].copy_from_slice(&[r.cr0, r.cr2, r.cr3, r.eip]);
        Self(words)
    }
}

impl Registers for WireRegisters {
    type ProgramCounter = u32;

    fn pc(&self) -> u32 {
        self.0[8]
    }

    fn gdb_serialize(&self, mut write: impl FnMut(Option<u8>)) {
        for (id, word) in self.0.into_iter().enumerate() {
            // The read-only CPU snapshot has no x87 state. GDB requires its
            // core register slots even when their values are unavailable.
            if (16..32).contains(&id) {
                for _ in 0..register_bytes(id) {
                    write(None);
                }
            } else {
                for byte in word.to_le_bytes() {
                    write(Some(byte));
                }
            }
        }
    }

    fn gdb_deserialize(&mut self, bytes: &[u8]) -> Result<(), ()> {
        if bytes.len() != WIRE_BYTES {
            return Err(());
        }
        let mut offset = 0;
        for (id, word) in self.0.iter_mut().enumerate() {
            if !(16..32).contains(&id) {
                *word = u32::from_le_bytes(bytes[offset..offset + 4].try_into().map_err(|_| ())?);
            }
            offset += register_bytes(id);
        }
        Ok(())
    }
}
