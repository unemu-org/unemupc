// SPDX-License-Identifier: AGPL-3.0-or-later
//! The CPU memory map of the generic ISA boards' shadow RAM, following the
//! board's write-protect register (`devices::shadow_ram`).
//!
//! Assembly maps C0000h–FFFFFh as one CPU RAM region. While the mask is
//! clear nothing here touches it, so a machine whose firmware never writes
//! the register keeps exactly that map. When the mask changes, the area is
//! re-tiled: runs of granules with the same protection become one CPU region
//! each, unprotected runs RAM and protected runs ROM. The core drops guest
//! stores and DMA writes into a ROM region on every engine and still reads
//! and executes it at RAM speed (`X86JitCpu::map_rom`), which is the
//! read-only shadow behaviour. This is the same seam the Lo-tech EMS frame
//! uses to switch windows between RAM and ROM (`ems_frame.rs`).
//!
//! Unmapping a region releases its backing and mapping one gives it fresh
//! zeroed backing, so a re-tile first copies the whole area into a buffer.
//! It keeps that buffer, and a record of the regions the CPU actually holds
//! after each step, until every wanted region is mapped and loaded back
//! through the self-modifying-code-safe write path; no translation of the
//! old map can run. If a step fails, the error stops the run before any
//! guest instruction, and the next run start resumes from the regions that
//! exist, with the saved bytes, until the wanted map is complete.
//!
//! The mask follows the board, not the CPU: a CPU-only reset (8042 pulse,
//! port 92h, shutdown) keeps it, as chipset shadow registers survive one;
//! power-on and a device reset or restore set it, and the next run start
//! applies the change. Firmware unlocks the area itself before POST and
//! before it copies a pristine BIOS on reboot. See
//! `backlog/docs/design/firmware-and-machine-classes.md` §3.6.

use cpu::{CpuError, X86JitCpu};
use devices::shadow_ram::{ShadowRam, GRANULE, GRANULES, SHADOW_BASE};
use machine::MemoryMapSync;

/// The shadow RAM control's ports, the only writes that change the map.
pub(crate) const SHADOW_RAM_PORTS: std::ops::RangeInclusive<u16> =
    devices::shadow_ram::PROTECT_PORT..=devices::shadow_ram::ID_PORT + 1;

const AREA: usize = GRANULE as usize * GRANULES;

/// One CPU region over the area: first granule, end granule, protected.
type Tile = (usize, usize, bool);

/// The CPU map operations a re-tile uses, so a test can make one fail.
pub(crate) trait ShadowCpu {
    fn read(&self, base: u64, bytes: &mut [u8]) -> Result<(), CpuError>;
    fn unmap(&mut self, base: u64, size: u64) -> Result<(), CpuError>;
    fn map(&mut self, base: u64, size: u64, protected: bool) -> Result<(), CpuError>;
    fn load(&mut self, base: u64, bytes: &[u8]) -> Result<(), CpuError>;
}

impl ShadowCpu for X86JitCpu {
    fn read(&self, base: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        self.read_mem(base, bytes)
    }
    fn unmap(&mut self, base: u64, size: u64) -> Result<(), CpuError> {
        X86JitCpu::unmap(self, base, size)
    }
    fn map(&mut self, base: u64, size: u64, protected: bool) -> Result<(), CpuError> {
        if protected {
            self.map_rom_in_place(base, size)
        } else {
            self.map_ram(base, size)
        }
    }
    fn load(&mut self, base: u64, bytes: &[u8]) -> Result<(), CpuError> {
        self.write_mem(base, bytes)
    }
}

/// Keeps the CPU map of C0000h–FFFFFh in step with the board's mask.
pub(crate) struct ShadowRamMap {
    shadow: ShadowRam,
    /// The regions the CPU holds now, in address order; assembly maps the
    /// whole area as one writable region.
    held: Vec<Tile>,
    /// The area's bytes while a re-tile is unfinished; the held regions'
    /// contents are then not authoritative.
    saved: Option<Vec<u8>>,
}

impl ShadowRamMap {
    pub(crate) fn new(shadow: ShadowRam) -> Self {
        Self {
            shadow,
            held: vec![(0, GRANULES, false)],
            saved: None,
        }
    }

    pub(crate) fn sync(
        &mut self,
        cpu: &mut impl ShadowCpu,
        event: MemoryMapSync,
    ) -> Result<(), CpuError> {
        match event {
            MemoryMapSync::Apply => self.apply(cpu),
            MemoryMapSync::Flush => Ok(()),
        }
    }

    fn apply(&mut self, cpu: &mut impl ShadowCpu) -> Result<(), CpuError> {
        let wanted = tiles(self.shadow.protect());
        if self.saved.is_none() && self.held == wanted {
            return Ok(());
        }
        if self.saved.is_none() {
            // Every held region is mapped and loaded: the area reads whole.
            let mut bytes = vec![0; AREA];
            for &(first, end, _) in &self.held {
                cpu.read(granule_base(first), &mut bytes[offset(first)..offset(end)])?;
            }
            self.saved = Some(bytes);
        }
        while let Some(&(first, end, _)) = self.held.last() {
            cpu.unmap(granule_base(first), granule_base(end) - granule_base(first))?;
            self.held.pop();
        }
        let bytes = self.saved.as_deref().unwrap_or_default();
        for (first, end, protected) in wanted {
            let base = granule_base(first);
            cpu.map(base, granule_base(end) - base, protected)?;
            self.held.push((first, end, protected));
            cpu.load(base, &bytes[offset(first)..offset(end)])?;
        }
        self.saved = None;
        Ok(())
    }
}

fn granule_base(granule: usize) -> u64 {
    SHADOW_BASE + granule as u64 * GRANULE
}

fn offset(granule: usize) -> usize {
    granule * GRANULE as usize
}

/// Runs of granules with one protection, in address order.
fn tiles(mask: u16) -> Vec<Tile> {
    let mut tiles: Vec<Tile> = Vec::new();
    for granule in 0..GRANULES {
        let protected = mask & (1 << granule) != 0;
        match tiles.last_mut() {
            Some(last) if last.2 == protected => last.1 = granule + 1,
            _ => tiles.push((granule, granule + 1, protected)),
        }
    }
    tiles
}

#[cfg(test)]
#[path = "shadow_ram_map_tests.rs"]
mod tests;
