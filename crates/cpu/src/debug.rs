// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only legacy CPU view for the guest debugger.
//!
//! Intel 80386 Programmer's Reference Manual §§2.3, 5.1 and 5.2 (registers,
//! segmentation and paging); Intel486 Family Programmer's Reference Manual,
//! System Architecture, Control Registers. See `backlog/docs/design/debugger.md`
//! §4. Limits are inclusive byte limits and attributes use the access byte
//! in bits 7:0 and descriptor flags in bits 15:12, as in the existing stop view.

use crate::stop_report::{SegmentView, TableView};

/// Instruction decoding regime, independent of paging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugMode {
    Real,
    Protected16,
    Protected32,
    V86,
}

impl DebugMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Protected16 => "protected16",
            Self::Protected32 => "protected32",
            Self::V86 => "v86",
        }
    }

    pub fn bitness(self) -> u32 {
        if self == Self::Protected32 {
            32
        } else {
            16
        }
    }
}

/// Snapshot sampled only on demand; reading it changes no guest state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugRegisters {
    /// EAX, ECX, EDX, EBX, ESP, EBP, ESI, EDI, in x86 encoding order.
    pub gpr: [u32; 8],
    pub eip: u32,
    pub eflags: u32,
    /// CS, DS, ES, SS, FS, GS with the currently loaded hidden caches.
    pub segments: [SegmentView; 6],
    pub cr0: u32,
    pub cr2: u32,
    pub cr3: u32,
    /// Absent when the backend has no CR4 state; never inferred as zero.
    pub cr4: Option<u32>,
    pub gdtr: TableView,
    pub idtr: TableView,
    pub ldtr: SegmentView,
    pub tr: SegmentView,
    pub cpl: u8,
    pub mode: DebugMode,
    pub paging: bool,
    pub a20: bool,
    pub physical_bits: u8,
    /// Whether descriptors have the 80386 extensions. On the 80286, bytes
    /// 6–7 are reserved (Intel 80286 PRM §6.3, Segment Descriptors).
    pub descriptor_386: bool,
}
