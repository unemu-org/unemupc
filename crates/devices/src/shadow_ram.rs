// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shadow RAM control of the generic ISA boards, ports 51Ch–51Fh.
//!
//! This is our own board register, not a model of a period chip; no
//! datasheet describes it. It exists so firmware can do on these boards what
//! every shadowing chipset lets it do: write-protect the shadow copies of the
//! video BIOS, the other option ROMs and the system BIOS once POST is over.
//! See `backlog/docs/design/firmware-and-machine-classes.md` §3.6.
//!
//! Background, how real chipsets do it: the Intel 82437FX (TSC) and 82441FX
//! (PMC) keep seven Programmable Attribute Map registers (PAM0–PAM6) in PCI
//! configuration space. Each holds a read-enable and a write-enable bit per
//! 16 KiB of C0000h–EFFFFh, and one pair for the 64 KiB at F0000h. With read
//! enabled and write disabled the area reads the shadow RAM and drops
//! writes; SeaBIOS sets exactly that at the end of POST. Period ISA chipsets
//! keep comparable per-segment shadow controls in their own configuration
//! registers. The generic boards have no PCI configuration space, so they
//! carry this small register instead.
//!
//! ## Registers
//!
//! | Port | Width | Access | Contents |
//! |------|-------|--------|----------|
//! | 51Ch–51Dh | word | read/write | write-protect mask; 51Ch is bits 0–7, 51Dh bits 8–15 |
//! | 51Eh–51Fh | word | read-only | identification word 5355h ("US"); writes are ignored |
//!
//! Bit n of the mask write-protects granule n, the 16 KiB at
//! C0000h + n × 4000h, so bits 0–7 cover C0000h–DFFFFh and bits 8–15
//! E0000h–FFFFFh. A protected granule still reads its shadow RAM and runs
//! code from it; CPU stores and DMA writes into it are dropped. Every bit
//! reads back as written. Byte, word and doubleword accesses all work; a
//! doubleword at 51Ch writes the mask and reads the mask with the
//! identification word in its upper half.
//!
//! The mask is 0000h at power-on and after a device reset. A CPU-only reset
//! (the 8042's reset pulse, port 92h, a shutdown) keeps it, as chipset shadow
//! registers survive one: a shutdown-code resume returns to the OS without
//! POST and must find the area still protected. Firmware clears the mask
//! itself before POST and before it copies a pristine BIOS on reboot.
//! Firmware finds the register by reading the identification word, which an
//! absent device never returns (an open ISA bus reads FFFFh).
//!
//! The ports are free on the generic boards: the board's own devices end at
//! 402h (debug console) and 510h–511h (firmware configuration), and the
//! QEMU-style firmware interface reserves 510h–51Bh, so 51Ch–51Fh follow
//! it without overlap. No card sits there at its usual address (a card
//! configured onto them fails the port-overlap validation), and the 10-bit
//! alias a card that ignores A10–A15 would see, 11Ch–11Fh, lies in the
//! 100h–1EFh range the IBM AT leaves to the I/O channel, which none of the
//! modelled cards uses at its usual address either.
//!
//! This device only holds the register. The machine's memory map follows
//! the mask through [`ShadowRam`], the handle assembly shares with it, at
//! the next run start after any change, a restored snapshot included.

use std::{cell::Cell, rc::Rc};

use device::{AccessDir, Device, DeviceError, NextEvent, TraceEvent, VClock};

/// The write-protect mask, low byte at this port and high byte at the next.
pub const PROTECT_PORT: u16 = 0x51C;
/// The read-only identification word.
pub const ID_PORT: u16 = 0x51E;
/// The identification word, "US" in little-endian byte order.
pub const ID: u16 = 0x5355;
/// The first byte the mask covers.
pub const SHADOW_BASE: u64 = 0xC0000;
/// The bytes each mask bit covers.
pub const GRANULE: u64 = 0x4000;
/// The number of granules, one per mask bit.
pub const GRANULES: usize = 16;

const FIRST_PORT: u16 = PROTECT_PORT;
const LAST_PORT: u16 = ID_PORT + 1;
const NAME: &str = "shadow-ram";
const SNAPSHOT_VERSION: u8 = 1;
const SNAPSHOT_LEN: usize = 11;

#[derive(Default)]
struct State {
    protect: Cell<u16>,
    /// Bumped on every mask write and reset, so a follower can tell that it
    /// must look at the mask again.
    changes: Cell<u64>,
}

/// The board's write-protect mask, shared between the register device and
/// the memory map that applies it. Clones share one mask.
#[derive(Clone, Default)]
pub struct ShadowRam {
    state: Rc<State>,
}

impl ShadowRam {
    /// A writable board: every granule unprotected.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The write-protect mask; bit n covers granule n.
    #[must_use]
    pub fn protect(&self) -> u16 {
        self.state.protect.get()
    }

    /// Whether granule `index` drops writes.
    #[must_use]
    pub fn granule_protected(&self, index: usize) -> bool {
        index < GRANULES && self.protect() & (1 << index) != 0
    }

    /// Mask writes and resets so far, for a follower of the mask.
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.state.changes.get()
    }

    /// Power-on and device reset clear the mask: every granule writable.
    pub fn board_reset(&self) {
        self.set(0);
    }

    fn set(&self, protect: u16) {
        self.state.protect.set(protect);
        self.state.changes.set(self.changes().wrapping_add(1));
    }
}

/// The shadow RAM control register of the generic ISA boards; see the module
/// documentation for the register layout.
pub struct ShadowRamControl {
    shadow: ShadowRam,
    trace: device::TraceBuffer,
    now: VClock,
}

impl ShadowRamControl {
    /// A power-on register with its own mask, for isolation tests.
    #[must_use]
    pub fn new() -> Self {
        Self::with_shadow(ShadowRam::new())
    }

    /// A power-on register driving the board's shared mask.
    #[must_use]
    pub fn with_shadow(shadow: ShadowRam) -> Self {
        shadow.board_reset();
        Self {
            shadow,
            trace: device::TraceBuffer::default(),
            now: VClock::ZERO,
        }
    }

    /// The mask this register drives.
    #[must_use]
    pub fn shadow(&self) -> &ShadowRam {
        &self.shadow
    }

    fn check(port: u16, size: u8) -> Result<(), DeviceError> {
        let last = u32::from(port) + u32::from(size.max(1)) - 1;
        if (1..=4).contains(&size) && port >= FIRST_PORT && last <= u32::from(LAST_PORT) {
            Ok(())
        } else {
            Err(DeviceError::UnmappedRegister {
                kind: "port",
                offset: u64::from(port),
            })
        }
    }

    fn read_byte(&self, port: u16) -> u8 {
        let word = if port < ID_PORT {
            self.shadow.protect()
        } else {
            ID
        };
        word.to_le_bytes()[usize::from(port & 1)]
    }
}

impl Default for ShadowRamControl {
    fn default() -> Self {
        Self::new()
    }
}

impl Device for ShadowRamControl {
    fn name(&self) -> &'static str {
        NAME
    }

    fn port_read(&mut self, port: u16, size: u8) -> Result<u32, DeviceError> {
        Self::check(port, size)?;
        let value = (0..u16::from(size)).fold(0u32, |value, i| {
            value | u32::from(self.read_byte(port + i)) << (8 * i)
        });
        self.trace.push(TraceEvent::Port {
            at: self.now,
            port,
            size,
            dir: AccessDir::Read,
            value,
        });
        Ok(value)
    }

    fn port_write(&mut self, port: u16, size: u8, value: u32) -> Result<(), DeviceError> {
        Self::check(port, size)?;
        let mut protect = self.shadow.protect().to_le_bytes();
        let mut touched = false;
        for i in 0..u16::from(size) {
            let target = port + i;
            if target < ID_PORT {
                protect[usize::from(target & 1)] = (value >> (8 * i)) as u8;
                touched = true;
            }
        }
        if touched {
            self.shadow.set(u16::from_le_bytes(protect));
        }
        self.trace.push(TraceEvent::Port {
            at: self.now,
            port,
            size,
            dir: AccessDir::Write,
            value,
        });
        Ok(())
    }

    fn mmio_read(&mut self, addr: u64, _size: u8) -> Result<u64, DeviceError> {
        Err(DeviceError::UnmappedRegister {
            kind: "mmio",
            offset: addr,
        })
    }

    fn mmio_write(&mut self, addr: u64, _size: u8, _value: u64) -> Result<(), DeviceError> {
        Err(DeviceError::UnmappedRegister {
            kind: "mmio",
            offset: addr,
        })
    }

    fn tick(&mut self, now: VClock) {
        debug_assert!(now >= self.now, "device clock moved backwards");
        if now >= self.now {
            self.now = now;
        }
    }

    fn next_event(&self, _now: VClock) -> NextEvent {
        NextEvent::Dormant
    }

    fn irq_pending(&self) -> bool {
        false
    }

    fn reset(&mut self) {
        self.shadow.board_reset();
        self.now = VClock::ZERO;
        self.trace.clear();
    }

    fn save(&self) -> Vec<u8> {
        let mut blob = Vec::with_capacity(SNAPSHOT_LEN);
        blob.push(SNAPSHOT_VERSION);
        blob.extend_from_slice(&self.shadow.protect().to_le_bytes());
        blob.extend_from_slice(&self.now.0.to_le_bytes());
        blob
    }

    fn restore(&mut self, snapshot: &[u8]) -> Result<(), DeviceError> {
        let reason = if snapshot.len() != SNAPSHOT_LEN {
            Some("snapshot length mismatch")
        } else if snapshot[0] != SNAPSHOT_VERSION {
            Some("unsupported snapshot version")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(DeviceError::InvalidSnapshot {
                device: NAME,
                reason,
            });
        }
        self.shadow
            .set(u16::from_le_bytes([snapshot[1], snapshot[2]]));
        self.now = VClock(u64::from_le_bytes(std::array::from_fn(|i| snapshot[3 + i])));
        Ok(())
    }

    fn set_trace_policy(&mut self, policy: device::TracePolicy) {
        self.trace.set_policy(policy);
    }
    fn trace_dropped(&self) -> u64 {
        self.trace.dropped()
    }
    fn take_trace(&mut self) -> Vec<TraceEvent> {
        self.trace.take()
    }
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use testkit::MockBus;

    fn rig() -> (MockBus, ShadowRam) {
        let shadow = ShadowRam::new();
        let bus = MockBus::new(Box::new(ShadowRamControl::with_shadow(shadow.clone())));
        (bus, shadow)
    }

    #[test]
    fn power_on_mask_is_clear_and_the_id_word_reads_back() {
        let (mut bus, shadow) = rig();
        assert_eq!(bus.port_read(PROTECT_PORT, 2).unwrap(), 0);
        assert_eq!(bus.port_read(ID_PORT, 2).unwrap(), 0x5355);
        assert_eq!(bus.port_read(ID_PORT, 1).unwrap(), 0x55);
        assert_eq!(bus.port_read(ID_PORT + 1, 1).unwrap(), 0x53);
        assert_eq!(bus.port_read(PROTECT_PORT, 4).unwrap(), 0x5355_0000);
        assert!((0..GRANULES).all(|granule| !shadow.granule_protected(granule)));
    }

    #[test]
    fn every_mask_bit_reads_back_and_names_its_granule() {
        let (mut bus, shadow) = rig();
        for bit in 0..GRANULES {
            let mask = 1u32 << bit;
            bus.port_write(PROTECT_PORT, 2, mask).unwrap();
            assert_eq!(bus.port_read(PROTECT_PORT, 2).unwrap(), mask);
            assert_eq!(shadow.protect(), mask as u16);
            for granule in 0..GRANULES {
                assert_eq!(shadow.granule_protected(granule), granule == bit);
            }
        }
        assert!(!shadow.granule_protected(GRANULES));
    }

    #[test]
    fn byte_writes_set_one_half_and_the_id_word_ignores_writes() {
        let (mut bus, shadow) = rig();
        bus.port_write(PROTECT_PORT, 1, 0x3F).unwrap();
        bus.port_write(PROTECT_PORT + 1, 1, 0xF0).unwrap();
        assert_eq!(shadow.protect(), 0xF03F);
        assert_eq!(bus.port_read(PROTECT_PORT + 1, 1).unwrap(), 0xF0);
        bus.port_write(ID_PORT, 2, 0).unwrap();
        bus.port_write(ID_PORT + 1, 1, 0).unwrap();
        assert_eq!(bus.port_read(ID_PORT, 2).unwrap(), u32::from(ID));
        assert_eq!(shadow.protect(), 0xF03F);
        // A doubleword writes the mask; its upper half meets the read-only word.
        bus.port_write(PROTECT_PORT, 4, 0xFFFF_1234).unwrap();
        assert_eq!(shadow.protect(), 0x1234);
        assert_eq!(bus.port_read(ID_PORT, 2).unwrap(), u32::from(ID));
    }

    #[test]
    fn writes_and_resets_are_counted_for_the_memory_map() {
        let (mut bus, shadow) = rig();
        let before = shadow.changes();
        bus.port_write(PROTECT_PORT, 2, 0xF00F).unwrap();
        assert_ne!(shadow.changes(), before);
        let written = shadow.changes();
        bus.port_read(PROTECT_PORT, 2).unwrap();
        bus.port_write(ID_PORT, 2, 1).unwrap();
        assert_eq!(
            shadow.changes(),
            written,
            "reads and ID writes change nothing"
        );
        shadow.board_reset();
        assert_eq!(shadow.protect(), 0);
        assert_ne!(shadow.changes(), written);
    }

    #[test]
    fn device_reset_clears_the_mask() {
        let shadow = ShadowRam::new();
        let mut control = ShadowRamControl::with_shadow(shadow.clone());
        control.port_write(PROTECT_PORT, 2, 0xFFFF).unwrap();
        control.reset();
        assert_eq!(shadow.protect(), 0);
        assert_eq!(control.port_read(PROTECT_PORT, 2).unwrap(), 0);
    }

    #[test]
    fn accesses_outside_the_four_ports_are_refused() {
        let mut control = ShadowRamControl::new();
        assert!(control.port_read(PROTECT_PORT - 1, 1).is_err());
        assert!(control.port_read(ID_PORT + 1, 2).is_err());
        assert!(control.port_write(ID_PORT + 2, 1, 0).is_err());
        assert!(control.port_read(PROTECT_PORT, 0).is_err());
        assert!(control.mmio_read(0xC0000, 1).is_err());
    }

    #[test]
    fn snapshot_round_trips_the_mask_and_rejects_bad_blobs() {
        let mut control = ShadowRamControl::new();
        control.port_write(PROTECT_PORT, 2, 0xA5C3).unwrap();
        let blob = control.save();
        let shadow = ShadowRam::new();
        let mut restored = ShadowRamControl::with_shadow(shadow.clone());
        restored.restore(&blob).unwrap();
        assert_eq!(shadow.protect(), 0xA5C3);
        assert!(restored.restore(&blob[..4]).is_err());
        let mut bad = blob.clone();
        bad[0] = 9;
        assert!(restored.restore(&bad).is_err());
        assert_eq!(shadow.protect(), 0xA5C3);
    }
}
