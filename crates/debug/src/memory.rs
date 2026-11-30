// SPDX-License-Identifier: AGPL-3.0-or-later
//! Non-mutating x86 address translation.
//!
//! Intel 80386 Programmer's Reference Manual §§5.1 (segment descriptors,
//! expand-down limits), 5.2 (two-level paging) and 15.3 (V86 segmentation).
//! Intel 80286 PRM §6.3 defines the earlier descriptor layout; bytes 6–7
//! are reserved and supply neither address bits nor size/granularity flags.
//! Intel Pentium Processor Family Developer's Manual Vol. 3 §3.6.2 describes
//! CR4.PSE and 4 MiB pages on processors that implement that extension. The
//! pinned 486 backend has no CR4/PSE; large pages are decoded only when an
//! explicit CR4.PSE is supplied. See `backlog/docs/design/debugger.md` §4.
//! Reads inspect RAM/ROM only, never update A/D bits, never deliver a guest
//! exception, and ignore page R/W and U/S restrictions for inspection.

use cpu::{stop_report::SegmentView, DebugMode, DebugRegisters};

/// A debugger error, never an exception injected into the guest.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DebugError {
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("invalid command: {0}")]
    Command(&'static str),
    #[error("address overflow")]
    Overflow,
    #[error("physical {0:08x}: unmapped or device memory")]
    Memory(u32),
    #[error("linear {linear:08x}: {reason}")]
    Paging { linear: u32, reason: &'static str },
    #[error("selector {selector:04x}: {reason}")]
    Segment { selector: u16, reason: &'static str },
    #[error("guest content is disabled")]
    ContentDisabled,
    #[error("execution: {0}")]
    Execution(String),
}

/// An explicitly selected address space. Named segments use the loaded cache;
/// numeric selectors read the descriptor table even when that selector is loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address {
    Physical(u32),
    Linear(u32),
    Selector(u16, u32),
    Cached(usize, u32),
}

impl Address {
    pub(crate) fn advance(self, bytes: u32) -> Result<Self, DebugError> {
        let add = |offset: u32| offset.checked_add(bytes).ok_or(DebugError::Overflow);
        Ok(match self {
            Self::Physical(at) => Self::Physical(add(at)?),
            Self::Linear(at) => Self::Linear(add(at)?),
            Self::Selector(seg, at) => Self::Selector(seg, add(at)?),
            Self::Cached(seg, at) => Self::Cached(seg, add(at)?),
        })
    }
}

/// The page entries used by a successful translation; absent levels were bypassed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageWalk {
    pub linear: u32,
    pub physical: u32,
    pub pde: Option<(u32, u32)>,
    pub pte: Option<(u32, u32)>,
    pub page_bytes: u32,
    pub writable: bool,
    pub user: bool,
}

/// A borrowed physical peek and CPU snapshot, with no mutable guest capability.
/// The caller's reader must refuse MMIO. Intel 80386 PRM §5; debugger.md §4.
pub struct GuestMemory<'a> {
    pub registers: &'a DebugRegisters,
    pub read_physical: &'a dyn Fn(u32) -> Option<u8>,
}

impl GuestMemory<'_> {
    pub fn physical_byte(&self, address: u32) -> Result<u8, DebugError> {
        (self.read_physical)(address).ok_or(DebugError::Memory(address))
    }

    fn bus_address(&self, address: u32) -> u32 {
        let bits = self.registers.physical_bits;
        let mask = if bits >= 32 {
            u32::MAX
        } else {
            u32::MAX >> (32 - bits)
        };
        let address = address & mask;
        if self.registers.a20 {
            address
        } else {
            address & !0x10_0000
        }
    }

    fn physical_word(&self, address: u32) -> Result<u32, DebugError> {
        let mut bytes = [0; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            let at = address
                .checked_add(index as u32)
                .ok_or(DebugError::Overflow)?;
            *byte = self.physical_byte(self.bus_address(at))?;
        }
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn walk(&self, linear: u32) -> Result<PageWalk, DebugError> {
        if !self.registers.paging {
            return Ok(PageWalk {
                linear,
                physical: self.bus_address(linear),
                pde: None,
                pte: None,
                page_bytes: 0,
                writable: true,
                user: true,
            });
        }
        let fault = |reason| DebugError::Paging { linear, reason };
        let directory = (self.registers.cr3 & 0xffff_f000) + ((linear >> 22) * 4);
        let pde = self.physical_word(directory)?;
        if pde & 1 == 0 {
            return Err(fault("PDE not present"));
        }
        if pde & 0x80 != 0 {
            match self.registers.cr4 {
                Some(cr4) if cr4 & 0x10 != 0 => {}
                Some(_) => return Err(fault("4 MiB page requires CR4.PSE")),
                None => return Err(fault("4 MiB page requires CR4.PSE; CR4 unavailable")),
            }
            if pde & 0x003f_f000 != 0 {
                return Err(fault("reserved 4 MiB PDE bits"));
            }
            return Ok(PageWalk {
                linear,
                physical: self.bus_address((pde & 0xffc0_0000) | (linear & 0x3f_ffff)),
                pde: Some((self.bus_address(directory), pde)),
                pte: None,
                page_bytes: 0x40_0000,
                writable: pde & 2 != 0,
                user: pde & 4 != 0,
            });
        }
        let table = (pde & 0xffff_f000) + (((linear >> 12) & 0x3ff) * 4);
        let pte = self.physical_word(table)?;
        if pte & 1 == 0 {
            return Err(fault("PTE not present"));
        }
        Ok(PageWalk {
            linear,
            physical: self.bus_address((pte & 0xffff_f000) | (linear & 0xfff)),
            pde: Some((self.bus_address(directory), pde)),
            pte: Some((self.bus_address(table), pte)),
            page_bytes: 4096,
            writable: pde & pte & 2 != 0,
            user: pde & pte & 4 != 0,
        })
    }

    pub fn linear_bytes(&self, address: u32, count: usize) -> Result<Vec<u8>, DebugError> {
        (0..count)
            .map(|index| {
                let linear = address
                    .checked_add(index as u32)
                    .ok_or(DebugError::Overflow)?;
                self.physical_byte(self.walk(linear)?.physical)
            })
            .collect()
    }

    pub fn descriptor(&self, selector: u16) -> Result<SegmentView, DebugError> {
        let fail = |reason| DebugError::Segment { selector, reason };
        let (base, limit) = if selector & 4 == 0 {
            if selector & !7 == 0 {
                return Err(fail("null selector"));
            }
            (
                self.registers.gdtr.base,
                u32::from(self.registers.gdtr.limit),
            )
        } else {
            let ldt = self.registers.ldtr;
            if ldt.unusable || ldt.selector & !3 == 0 || ldt.attributes & 0x9f != 0x82 {
                return Err(fail("LDT unavailable"));
            }
            (ldt.base, ldt.limit)
        };
        let offset = u32::from(selector & !7);
        if offset + 7 > limit {
            return Err(fail("descriptor beyond table limit"));
        }
        let bytes = self.linear_bytes(base.checked_add(offset).ok_or(DebugError::Overflow)?, 8)?;
        Ok(decode_descriptor(
            selector,
            &bytes,
            self.registers.descriptor_386,
        ))
    }

    pub fn segment_linear(&self, segment: SegmentView, offset: u32) -> Result<u32, DebugError> {
        let fail = |reason| DebugError::Segment {
            selector: segment.selector,
            reason,
        };
        if segment.unusable {
            return Err(fail("unusable segment"));
        }
        if segment.attributes & 0x80 == 0 {
            return Err(fail("segment not present"));
        }
        if segment.attributes & 0x10 == 0 {
            return Err(fail("system descriptor is not a code/data segment"));
        }
        let expand_down = segment.attributes & 0x1c == 0x14;
        let valid = if expand_down {
            let upper = if segment.attributes & 0x4000 != 0 {
                u32::MAX
            } else {
                0xffff
            };
            offset > segment.limit && offset <= upper
        } else {
            offset <= segment.limit
        };
        if !valid {
            return Err(fail("offset beyond segment limit"));
        }
        Ok(segment.base.wrapping_add(offset))
    }

    pub fn linear(&self, address: Address) -> Result<u32, DebugError> {
        let (selector, offset, cached) = match address {
            Address::Linear(at) => return Ok(at),
            Address::Physical(_) => {
                return Err(DebugError::Command(
                    "physical address has no linear translation",
                ))
            }
            Address::Selector(seg, at) => (seg, at, None),
            Address::Cached(index, at) => {
                let cache = self
                    .registers
                    .segments
                    .get(index)
                    .ok_or(DebugError::Command("unknown segment"))?;
                (cache.selector, at, Some(*cache))
            }
        };
        if matches!(self.registers.mode, DebugMode::Real | DebugMode::V86) {
            // Numeric real selectors use paragraphs; named real segments retain
            // hidden reset/unreal caches. V86 always uses paragraph addressing.
            let segment = if self.registers.mode == DebugMode::Real {
                cached
            } else {
                None
            };
            let base = segment.map_or(u32::from(selector) << 4, |cache| cache.base);
            let limit = segment.map_or(0xffff, |cache| cache.limit);
            if offset > limit {
                return Err(DebugError::Segment {
                    selector,
                    reason: "offset beyond segment limit",
                });
            }
            return Ok(base.wrapping_add(offset));
        }
        self.segment_linear(
            match cached {
                Some(cache) => cache,
                None => self.descriptor(selector)?,
            },
            offset,
        )
    }

    pub fn translate(&self, address: Address) -> Result<u32, DebugError> {
        match address {
            Address::Physical(at) => Ok(at),
            _ => Ok(self.walk(self.linear(address)?)?.physical),
        }
    }

    pub fn byte(&self, address: Address) -> Result<u8, DebugError> {
        self.physical_byte(self.translate(address)?)
    }

    pub fn bitness(&self, address: Address) -> Result<u32, DebugError> {
        if self.registers.mode == DebugMode::V86 {
            return Ok(16);
        }
        // Clearing PE retains CS.D until CS is reloaded (Intel 80386 PRM
        // §14.5, Switching Back to Real-Address Mode).
        if self.registers.mode == DebugMode::Real {
            return Ok(if self.registers.segments[0].attributes & 0x4000 != 0 {
                32
            } else {
                16
            });
        }
        let segment = match address {
            Address::Selector(selector, _) => self.descriptor(selector)?,
            Address::Cached(index, _) => *self
                .registers
                .segments
                .get(index)
                .ok_or(DebugError::Command("unknown segment"))?,
            _ => return Ok(self.registers.mode.bitness()),
        };
        Ok(if segment.attributes & 0x4000 != 0 {
            32
        } else {
            16
        })
    }
}

pub(crate) fn decode_descriptor(selector: u16, bytes: &[u8], descriptor_386: bool) -> SegmentView {
    let extension = if descriptor_386 { bytes[6] } else { 0 };
    let high_base = if descriptor_386 { bytes[7] } else { 0 };
    let flags = u16::from(bytes[5]) | (u16::from(extension & 0xf0) << 8);
    let limit =
        u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(extension & 15) << 16);
    SegmentView {
        selector,
        base: u32::from(bytes[2])
            | (u32::from(bytes[3]) << 8)
            | (u32::from(bytes[4]) << 16)
            | (u32::from(high_base) << 24),
        limit: if flags & 0x8000 != 0 {
            (limit << 12) | 0xfff
        } else {
            limit
        },
        attributes: flags,
        unusable: false,
    }
}
