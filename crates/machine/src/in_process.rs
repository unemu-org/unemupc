// SPDX-License-Identifier: AGPL-3.0-or-later
//! Serving accesses while the CPU runs (§3.1; `backlog/docs/design/scheduler.md`
//! §In-process device access).
//!
//! The ordinary loop returns from the CPU at every port access and every
//! access to a trapped window, then charges the steps before it, services
//! the access on the bus, charges the access's own step and settles. The CPU
//! seam can instead call [`InProcess`] synchronously for accesses inside
//! [`SERVED_RANGES`] ([`cpu::Cpu::run_steps_serving`]). The handler does
//! what the loop would do for that stop, in the same order and at the same
//! virtual time, with the same helpers, and lets the run continue. One step
//! is cheaper: after a completed MMIO access it asks only the devices the
//! access reached and their declared access dependents for new deadlines,
//! where the loop asks every device. That gives the loop's answers under the
//! access-coupling contract ([`bus::Bus::add_access_coupling`]): a device
//! whose next event an MMIO access can change through shared state is
//! declared an access dependent. Debug builds check it after every served
//! MMIO access. Port and failed accesses drop every answer, as the loop
//! does. It
//! declines ([`AccessResult::Fallback`]) before changing anything whenever it
//! cannot prove the result equal: an access whose own step would reach the
//! next device deadline (whose visits may need DMA, which needs the CPU), an
//! MMIO access that reaches a DMA requester or controller, any access while
//! a requester already has DMA pending, one the bus would fault, a port write
//! on a machine whose memory-map hook must see every port write with the CPU
//! in hand, and a transfer owned by an exception delivery.
//!
//! DMA itself is left to the loop, which moves the bytes through the CPU's
//! memory with its dirty and self-modifying-code tracking. A port access that
//! leaves a requester with DMA pending (the last command byte of a floppy
//! READ DATA, a DSP command that starts a transfer, a DMA-enable bit) ends
//! the run right after it, and the loop charges its own step and settles as
//! after the ordinary stop, servicing DMA where it would. A request that
//! appears only when the accessed devices settle ends the run at the next
//! boundary, and the loop services it before anything else, as it does right
//! after that settle. An MMIO access is not served when it reaches a DMA
//! party: its instruction's step is charged only after it completes, after
//! the DMA the loop would already have run.
//!
//! The handler never visits a device's timer. The steps before an access
//! lie inside a deadline-free interval, so charging them only moves the
//! clocks, and a port access's own step is charged the same way unless the
//! access moved a deadline into it (a timer reprogrammed to fire within the
//! step). Then the run ends right after the access and the loop charges
//! that step itself, visiting each deadline at its own time with DMA
//! serviced between them, and settles the accessed devices. So no DMA can
//! become due inside a served access, which would need a timer visit or an
//! access to a DMA party: not between two deadlines of one step, and not
//! during an MMIO access, whose instruction completes before the loop could
//! service it. The machine serves only under the deadline engine.
//!
//! What only the loop can do with the CPU after an access ends the run at
//! the next boundary instead (after an MMIO access's instruction completes),
//! where the loop does it before the next instruction, as after the ordinary
//! stop: sync the A20 gate, notice a reset request, and acknowledge a request
//! pending at the interrupt controller, with the loop's own readiness check
//! (the CPU core's interrupt-ready stop is stricter about held single-step
//! traps and waiting events). A run that began with interrupts disabled and
//! a request pending stops by itself at the first boundary able to accept
//! it once an instruction sets IF, which is where the loop's check would
//! first acknowledge it, so it needs no such stop. A run that began with IF
//! set but the CPU not ready (in the shadow of MOV SS or STI) does: the
//! loop's check can acknowledge at the boundary after the shadowed
//! instruction while the CPU, holding that instruction's single-step trap,
//! delivers the trap first and does not stop. A deadline the access moves
//! earlier than the run's budget ends the run there. The next deadline's
//! step is kept between accesses.
//!
//! A plain-memory access ([`device::Device::plain_mmio`], the display
//! memory window) skips the work after the access once a served access has
//! left the run in a known state: every device's next event cached, the
//! next deadline's step known, no stop pending, no DMA pending, and the
//! wired lines sampled. Such an access changes no device's next event,
//! interrupt line, DMA request or reset signal, so the settle, the line
//! sampling, the controller poll and the deadline query that follow any
//! other access would find exactly that state again. It still charges the
//! steps before it and synchronizes its device, so the clock, the device
//! and its trace stamps match the full path. Any other access, and any
//! access while that state is unknown, takes the full path, which
//! establishes the state afresh.

use std::cell::Cell;
use std::num::NonZeroU64;
use std::ops::RangeInclusive;

use bus::Bus;
use cpu::{AccessControl, AccessResult, AccessSpace, DeviceAccess, ServedRange};
use device::{InterruptController, VClock};

use crate::{
    forward_irq_levels, next_device_deadline, scheduler_error, step_target, steps_until,
    DmaChannelWiring, DmaWiring, IrqLine, MachineError, SchedulerEngine,
};

/// The accesses served while the CPU runs (IBM Personal Computer AT
/// Technical Reference, Section 1, System Board, I/O Address Map and System
/// Memory Map): the DMA controllers and their page registers (00h–0Fh,
/// 81h–8Fh, C0h–DFh), the interrupt controllers (20h–21h, A0h–A1h), the
/// timer (40h–43h), the keyboard controller and system control port B
/// (60h–64h), the real-time clock and CMOS RAM (70h–71h), the diagnostic
/// checkpoint port 80h, the fixed-disk task file (1F0h–1F7h, ATA-2
/// §§6.1–6.2), the game port (201h), the sound card's base window
/// (220h–22Fh, Creative Sound Blaster Series Hardware Programming Guide,
/// §2), the parallel ports (278h–27Fh, 378h–37Fh) and the serial ports
/// (2F8h–2FFh, 3E8h–3EFh, 2E8h–2EFh, 3F8h–3FFh), the FM synthesizer
/// (388h–38Bh, Yamaha YMF262 datasheet, Register Map), the display
/// adapters' registers (3B0h–3DFh: VGA, monochrome and color adapters), the
/// floppy controller with the fixed-disk control register (3F0h–3F7h), the
/// emulator-only firmware debug port (402h) and firmware configuration ports
/// (510h–511h, QEMU Firmware Configuration Device specification, Guest-side
/// Hardware Interface) that open firmware polls through its boot, and the
/// display memory window A0000h–BFFFFh. A range names addresses, not
/// devices: each access is offered to the machine's handler, which serves it
/// only when it can prove the result equal, whatever device decodes it
/// (`backlog/docs/design/scheduler.md` §In-process device access). Every
/// other port and trapped window still returns from the CPU, among them the
/// coprocessor ports F0h–FFh, whose acknowledgement only the loop can pass
/// to the CPU, and system control port A (92h), which drives the A20 gate
/// and the fast reset.
pub const SERVED_RANGES: [ServedRange; 24] = [
    ServedRange::Ports(0x00..=0x0F),
    ServedRange::Ports(0x20..=0x21),
    ServedRange::Ports(0x40..=0x43),
    ServedRange::Ports(0x60..=0x64),
    ServedRange::Ports(0x70..=0x71),
    ServedRange::Ports(0x80..=0x8F),
    ServedRange::Ports(0xA0..=0xA1),
    ServedRange::Ports(0xC0..=0xDF),
    ServedRange::Ports(0x170..=0x177),
    ServedRange::Ports(0x1F0..=0x1F7),
    ServedRange::Ports(0x201..=0x201),
    ServedRange::Ports(0x220..=0x22F),
    ServedRange::Ports(0x278..=0x27F),
    ServedRange::Ports(0x2E8..=0x2EF),
    ServedRange::Ports(0x2F8..=0x2FF),
    ServedRange::Ports(0x378..=0x37F),
    ServedRange::Ports(0x388..=0x38B),
    ServedRange::Ports(0x3B0..=0x3DF),
    ServedRange::Ports(0x3E8..=0x3EF),
    ServedRange::Ports(0x3F0..=0x3F7),
    ServedRange::Ports(0x3F8..=0x3FF),
    ServedRange::Ports(0x402..=0x402),
    ServedRange::Ports(0x510..=0x511),
    ServedRange::Mmio(0xA0000..=0xBFFFF),
];

/// Whether every port of an access of `size` bytes at `port` lies in the
/// served port range that holds its first port.
fn within_served_ports(port: u64, size: u8) -> bool {
    let last = port + u64::from(size.max(1)) - 1;
    SERVED_RANGES.iter().any(|range| match range {
        ServedRange::Ports(ports) => {
            u64::from(*ports.start()) <= port && last <= u64::from(*ports.end())
        }
        ServedRange::Mmio(_) => false,
    })
}

/// Accesses served while the CPU ran ([`crate::Machine::served_accesses`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServedAccesses {
    /// Port accesses.
    pub ports: u64,
    /// MMIO accesses.
    pub mmio: u64,
    /// Of the MMIO accesses, those served as plain memory, without the
    /// settle and deadline query after them (see the module docs).
    pub plain_mmio: u64,
}

impl ServedAccesses {
    pub(crate) fn add(&mut self, other: &Self) {
        self.ports += other.ports;
        self.mmio += other.mmio;
        self.plain_mmio += other.plain_mmio;
    }
}

/// Bulk PIO diagnostics, excluded from guest state and virtual time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StringAccesses {
    /// Calls to a device's bulk transfer handler.
    pub calls: u64,
    /// Whole elements moved by those calls; also included in served ports.
    pub elements: u64,
}

impl StringAccesses {
    pub(crate) fn add(&mut self, other: &Self) {
        self.calls += other.calls;
        self.elements += other.elements;
    }
}

/// What the loop finishes after a run served by [`InProcess`].
#[derive(Debug, Default)]
pub(crate) struct ServedRun {
    /// Steps of this run already charged to the clock.
    pub charged: u64,
    /// The board A20 line changed: the loop syncs it before the next
    /// instruction.
    pub sync_a20: bool,
    /// DMA became pending when the accessed devices settled after a served
    /// port access, which needs the CPU's memory: the run ended at the next
    /// boundary, and the loop services it before the run's stop, as right
    /// after that settle.
    pub settle: bool,
    /// The run ended right after an access whose remaining work the loop
    /// does itself, as after the ordinary stop: it charges the access's own
    /// step (a port access's), visiting every deadline in it with DMA
    /// serviced between them, then settles the accessed devices. A port
    /// access that leaves DMA pending ends the run this way.
    pub finish: bool,
    /// That access failed on the bus: the loop settles every device before
    /// the accessed ones, as after a failed ordinary stop.
    pub failed: bool,
    /// The error that ended the run, which the loop returns.
    pub error: Option<MachineError>,
    /// Accesses served in this run.
    pub served: ServedAccesses,
    /// Bulk PIO diagnostics for this run.
    pub strings: StringAccesses,
}

/// The port writes a memory-map hook observes.
#[derive(Clone, Copy)]
pub(crate) enum ObservedPorts<'a> {
    /// No hook is attached.
    None,
    /// The hook runs after every port write.
    All,
    /// The hook runs after writes to these ports.
    Only(&'a [RangeInclusive<u16>]),
}

impl ObservedPorts<'_> {
    fn observes(self, port: u64, size: u8) -> bool {
        let last = port + u64::from(size.max(1)) - 1;
        match self {
            Self::None => false,
            Self::All => true,
            Self::Only(ranges) => ranges
                .iter()
                .any(|range| u64::from(*range.start()) <= last && port <= u64::from(*range.end())),
        }
    }
}

/// Reads the board A20 line: (transition count, enabled).
type A20Line<'a> = &'a dyn Fn() -> (u64, bool);

/// The loop's state, borrowed apart from the CPU for one run.
pub(crate) struct InProcess<'a> {
    pub bus: &'a mut Bus,
    pub pic: &'a mut dyn InterruptController,
    pub clock: &'a mut VClock,
    pub completed_steps: &'a mut u64,
    pub clock_remainder: &'a mut u64,
    pub cpu_rate_numerator: NonZeroU64,
    pub cpu_tick_denominator: u128,
    pub irq_lines: &'a [IrqLine],
    pub last_levels: &'a mut [Option<bool>],
    pub dma_wirings: &'a [DmaWiring],
    pub dma_channel_wirings: &'a [DmaChannelWiring],
    /// The board A20 line and the change count the CPU last saw.
    pub a20_line: Option<(A20Line<'a>, u64)>,
    pub reset_signal: Option<&'a Cell<bool>>,
    /// Writes that can invalidate the run deadline must return to the loop.
    pub deadline_write: Option<&'a crate::DeadlineWrite<'a>>,
    /// The port writes an attached memory-map hook must observe; those are
    /// left to the loop, which applies the hook after each.
    pub memory_map: ObservedPorts<'a>,
    /// A trapped window served from guest RAM.
    pub ram_window: Option<&'a crate::RamWindow>,
    /// The run stops by itself at the first boundary that can accept a
    /// maskable interrupt, and began with IF clear, a request pending at the
    /// controller and none queued in the CPU: a request a served access
    /// leaves pending needs no stop of its own (see the module docs).
    pub irq_stop_armed: bool,
    /// The run's step budget.
    pub budget: u64,
    /// The step of this run at which the clock reaches the next device
    /// deadline (`u64::MAX` for none), as last computed with every device's
    /// answer cached and no device touched since but by plain-memory
    /// accesses; `None` when unknown.
    pub deadline_at: Option<u64>,
    /// The last served access took the full path and left no stop, DMA or
    /// unsampled line pending, and only plain-memory accesses followed it:
    /// a plain-memory access may skip the work after it (see the module
    /// docs). False at the start of a run.
    pub settled: bool,
    pub outcome: ServedRun,
}

impl InProcess<'_> {
    /// Whether a wired requester has DMA pending, which the loop's settle
    /// would service.
    fn dma_pending(&self) -> bool {
        self.dma_wirings.iter().any(|wiring| {
            self.bus
                .device(wiring.requester)
                .is_some_and(|device| device.dma_request_pending())
        })
    }

    fn sample_irq_lines(&mut self) {
        forward_irq_levels(self.bus, self.pic, self.irq_lines, self.last_levels);
    }

    /// `Machine::charge_steps` inside a deadline-free interval: the caller
    /// knows from [`Self::deadline_at`] that no device is due before the
    /// target and every device's next event is cached, so
    /// `Machine::advance_to` would only move the clocks (`Bus::tick_due`
    /// visits nothing due and refills no answer, IRQ sampling finds no change
    /// since the last sample, and no DMA becomes due).
    #[inline]
    fn advance(&mut self, steps: u64) -> Result<(), MachineError> {
        *self.completed_steps = self
            .completed_steps
            .checked_add(steps)
            .ok_or_else(|| scheduler_error("step counter exhausted"))?;
        self.outcome.charged += steps;
        let (target, remainder) = step_target(
            *self.clock,
            steps,
            *self.clock_remainder,
            self.cpu_rate_numerator,
            self.cpu_tick_denominator,
        )?;
        *self.clock_remainder = remainder;
        if *self.clock < target {
            *self.clock = target;
            self.bus.advance_quiet(target);
        }
        Ok(())
    }

    /// Charge a served port access's own step as the loop does right after
    /// the access, when no device is due within the step; false, with
    /// nothing charged, when the access moved a deadline into its own step
    /// or a counter or the deadline query fails. The loop then charges the
    /// step itself ([`ServedRun::finish`]): it visits each deadline at its
    /// own time and services DMA between them, which only it can do, since
    /// DMA needs the CPU's memory.
    fn own_step(&mut self) -> bool {
        let Ok((target, remainder)) = step_target(
            *self.clock,
            1,
            *self.clock_remainder,
            self.cpu_rate_numerator,
            self.cpu_tick_denominator,
        ) else {
            return false;
        };
        // The query `Machine::advance_to` makes first, with every answer
        // the access invalidated computed again.
        match next_device_deadline(SchedulerEngine::Deadline, self.bus, *self.clock) {
            Ok(Some(deadline)) if deadline <= target => return false,
            Err(_) => return false,
            Ok(_) => {}
        }
        let Some(completed) = self.completed_steps.checked_add(1) else {
            return false;
        };
        *self.completed_steps = completed;
        *self.clock_remainder = remainder;
        self.outcome.charged += 1;
        if *self.clock < target {
            *self.clock = target;
            self.bus.advance_quiet(target);
            // `Machine::advance_to` samples once the clock moves, before the
            // accessed devices settle; the access may have moved a line.
            self.sample_irq_lines();
        }
        true
    }

    /// Whether the device at bus index `index` is a wired DMA requester or
    /// controller.
    fn dma_party(&self, index: usize) -> bool {
        self.dma_wirings
            .iter()
            .any(|wiring| wiring.requester == index || wiring.controller == index)
            || self
                .dma_channel_wirings
                .iter()
                .any(|route| route.requester == index || route.controller == index)
    }

    /// The bus index of the device a plain-memory MMIO access reaches, when
    /// it may skip the work after it: the run's state is settled, the
    /// access's charge stays short of the next deadline, and the bus admits
    /// it ([`Bus::plain_mmio_device`]) for a device that is no DMA party.
    /// Nothing changes here.
    #[inline(always)]
    fn plain_device(&self, access: &DeviceAccess) -> Option<usize> {
        if access.space != AccessSpace::Mmio || access.delivery || !self.settled {
            return None;
        }
        if !self.deadline_at.is_some_and(|at| access.steps < at) {
            return None;
        }
        self.bus
            .plain_mmio_device(access.address, access.size, access.write, |index| {
                !self.dma_party(index)
            })
    }

    /// Debug builds check after a plain-memory access that it left the state
    /// the work after a full access would have found: every cached answer
    /// current, every wired line at its last sampled level, and no DMA
    /// pending.
    #[cfg(debug_assertions)]
    fn check_plain(&self) {
        let stale = self.bus.stale_deadlines();
        debug_assert!(
            stale.is_empty(),
            "a plain-memory access changed the next event of devices {stale:?}"
        );
        for (line, last) in self.irq_lines.iter().zip(self.last_levels.iter()) {
            let level = self.bus.device_irq_output(line.device, line.output);
            debug_assert!(
                level.is_none() || level == *last,
                "a plain-memory access moved interrupt line {}",
                line.irq
            );
        }
        debug_assert!(!self.dma_pending(), "a plain-memory access raised DMA");
    }

    /// Whether the access may be served here at all; see the module docs.
    fn eligible(&mut self, access: &DeviceAccess) -> bool {
        if access.delivery {
            return false;
        }
        let port = access.space == AccessSpace::Port;
        if port && access.write && self.memory_map.observes(access.address, access.size) {
            return false;
        }
        // The CPU core matches an access by its first port only; a wider
        // access running past the end of its served range (a doubleword OUT
        // at 8Fh reaches 92h) returns, so the ports outside stay on the exit
        // path.
        if port && !within_served_ports(access.address, access.size) {
            return false;
        }
        // A port access that leaves DMA pending ends the run for the loop
        // to service it (see the module docs). An MMIO access to a DMA
        // requester or controller could start a transfer the loop would run
        // before the access's instruction completes and its step is charged.
        let free = |index: usize| !self.dma_party(index);
        let reaches = if port {
            // Only whether the bus would fault.
            self.bus
                .port_access_reaches_only(access.address as u16, access.size, |_| true)
        } else {
            self.bus
                .mmio_access_reaches_only(access.address, access.size, free)
        };
        if !reaches || self.dma_pending() {
            return false;
        }

        if self.deadline_at.is_none() {
            self.deadline_at = self.deadline_from_now();
        }
        // `access.steps` is the run's position once this access is charged.
        self.deadline_at.is_some_and(|at| access.steps < at)
    }

    /// The step of this run at which the clock reaches the next device
    /// deadline, `u64::MAX` for none; `None` when the query fails, which the
    /// loop then reports at its own point.
    fn deadline_from_now(&mut self) -> Option<u64> {
        match next_device_deadline(SchedulerEngine::Deadline, self.bus, *self.clock) {
            Ok(None) => Some(u64::MAX),
            Ok(Some(deadline)) => Some(self.outcome.charged.saturating_add(steps_until(
                deadline,
                *self.clock,
                *self.clock_remainder,
                self.cpu_rate_numerator,
                self.cpu_tick_denominator,
            ))),
            Err(_) => None,
        }
    }

    /// Record an error that ends the run.
    fn fail(&mut self, error: MachineError) -> AccessResult {
        self.outcome.error.get_or_insert(error);
        AccessResult::Fault
    }
}

impl cpu::DeviceAccessHandler for InProcess<'_> {
    fn string_transfer(
        &mut self,
        request: &cpu::StringAccess,
        buf: &mut [u8],
        control: &mut AccessControl,
    ) -> cpu::StringAccessResult {
        use cpu::StringAccessResult as R;
        let first = &request.first;
        // These are the streaming disk ports. Other devices keep their
        // existing handler and scheduler path, including diagnostic traces.
        if !matches!(first.address, 0x170 | 0x1F0) {
            return R::NotSupported;
        }
        if first.size != 2 || (first.write && self.deadline_write.is_some()) {
            return self.string_single(request, buf, control);
        }
        if !self.eligible(first) {
            return R::Fallback;
        }
        let Some(charge) = first
            .steps
            .checked_sub(self.outcome.charged)
            .filter(|n| *n > 0)
        else {
            return R::Fallback;
        };
        // Leave the cap/deadline element to the ordinary path, which may
        // keep an INS answer pending until the next run's cap check.
        let end = self.deadline_at.unwrap_or(0).min(self.budget);
        let offered = request
            .elements
            .min(end.saturating_sub(first.steps).min(u64::from(u32::MAX)) as u32);
        if offered == 0 {
            return self.string_single(request, buf, control);
        }
        if let Err(error) = self.advance(charge - 1) {
            self.fail(error);
            return R::Fault;
        }
        let port = first.address as u16;
        let k = self
            .bus
            .port_string_limit(port, first.size, first.write, offered);
        if k == 0 {
            return self.string_single(request, buf, control);
        }
        // Interior elements have no observable transitions. Move to the
        // last element's start before its shared completion logic runs:
        // a read-block timer must be anchored there, not at element zero.
        if let Err(error) = self.advance(u64::from(k - 1)) {
            self.fail(error);
            return R::Fault;
        }
        let count = self.bus.port_string_transfer(
            port,
            first.size,
            first.write,
            &mut buf[..k as usize * usize::from(first.size)],
        );
        assert_eq!(count, k, "device violated its bulk transfer admission");
        let last = DeviceAccess {
            steps: if k == request.elements {
                request.last_steps
            } else {
                first.steps + u64::from(k - 1)
            },
            ..*first
        };
        self.outcome.strings.calls += 1;
        self.outcome.strings.elements += u64::from(k);
        self.outcome.served.ports += u64::from(k - 1);
        match self.finish_access(&last, control, Ok(0)) {
            AccessResult::Handled(_) => R::Handled(k),
            _ => R::Fault,
        }
    }

    fn access(&mut self, access: &DeviceAccess, control: &mut AccessControl) -> AccessResult {
        self.serve(access, control, None)
    }

    fn access_with_ram(
        &mut self,
        access: &DeviceAccess,
        control: &mut AccessControl,
        ram: &mut dyn cpu::GuestRam,
    ) -> AccessResult {
        self.serve(access, control, Some(ram))
    }
}

impl InProcess<'_> {
    /// A temporary bulk refusal retains the existing in-process single
    /// callback, including its trace and cap behavior. Returning Fallback
    /// directly would instead force this access out to the machine loop.
    fn string_single(
        &mut self,
        request: &cpu::StringAccess,
        buf: &mut [u8],
        control: &mut AccessControl,
    ) -> cpu::StringAccessResult {
        use cpu::StringAccessResult as R;
        let mut access = request.first;
        let len = usize::from(access.size);
        if access.write {
            let mut value = [0; 8];
            value[..len].copy_from_slice(&buf[..len]);
            access.value = u64::from_le_bytes(value);
        }
        match self.serve(&access, control, None) {
            AccessResult::Handled(value) => {
                if !access.write {
                    buf[..len].copy_from_slice(&value.to_le_bytes()[..len]);
                }
                R::Handled(1)
            }
            AccessResult::Fallback => R::Fallback,
            AccessResult::Fault => R::Fault,
        }
    }

    /// Without a RAM window, the RAM capability is unused. Separate the
    /// entry so it need not stay live across device calls on every store.
    #[inline]
    fn serve(
        &mut self,
        access: &DeviceAccess,
        control: &mut AccessControl,
        ram: Option<&mut dyn cpu::GuestRam>,
    ) -> AccessResult {
        if self.ram_window.is_none() {
            self.serve_without_window(access, control)
        } else {
            self.serve_regular(access, control, ram)
        }
    }

    /// Serve a validated plain-memory store without entering the general
    /// port and RAM-window dispatch frame. Classification is repeated for
    /// every access: live Sequencer Map Mask and Graphics Controller registers
    /// still govern the device write (IBM VGA Technical Reference, CPU Access
    /// to Display Memory). The same charge, synchronization and failure
    /// completion apply; no additional settle or deadline work is skipped.
    fn serve_without_window(
        &mut self,
        access: &DeviceAccess,
        control: &mut AccessControl,
    ) -> AccessResult {
        if access.write {
            if let Some(index) = self.plain_device(access) {
                let Some(charge) = access.steps.checked_sub(self.outcome.charged) else {
                    return AccessResult::Fallback;
                };
                if let Err(error) = self.advance(charge) {
                    return self.fail(error);
                }
                let result =
                    self.bus
                        .plain_mmio(index, access.address, access.size, Some(access.value));
                if let Ok(value) = result {
                    self.record_access(access, true);
                    #[cfg(debug_assertions)]
                    self.check_plain();
                    return AccessResult::Handled(value);
                }
                return self.finish_access(access, control, result);
            }
        }
        self.serve_regular(access, control, None)
    }

    /// Serve other accesses in the loop's original order. Keeping this frame
    /// separate avoids reserving its RAM and port temporaries on every store.
    #[inline(never)]
    fn serve_regular(
        &mut self,
        access: &DeviceAccess,
        control: &mut AccessControl,
        ram: Option<&mut dyn cpu::GuestRam>,
    ) -> AccessResult {
        let port = access.space == AccessSpace::Port;
        if port
            && access.write
            && self.deadline_write.is_some_and(|changes| {
                changes(
                    self.bus,
                    access.address as u16,
                    access.size,
                    access.value as u32,
                )
            })
        {
            return AccessResult::Fallback;
        }
        // An access the RAM window maps reaches guest RAM, as in the loop;
        // without RAM at hand it returns to the loop.
        let in_ram = (!port)
            .then(|| {
                self.ram_window
                    .and_then(|w| w.route(access.address, access.size))
            })
            .flatten();
        if in_ram.is_some() && ram.is_none() {
            return AccessResult::Fallback;
        }
        // The loop charges a port access's own step after the access, and an
        // MMIO access's when its instruction completes.
        let Some(charge) = access.steps.checked_sub(self.outcome.charged) else {
            return AccessResult::Fallback;
        };
        // A port read in the run's last step returns: the ordinary stop
        // ends the run with the read's answer pending, so a string input's
        // store and everything after it wait for the next run, after the
        // loop's cap check. Served, the store and the next element would run
        // first, past the cap when the store exits to the loop.
        if port && !access.write && access.steps >= self.budget {
            return AccessResult::Fallback;
        }
        // A RAM-window access reaches guest RAM, never the device, so the
        // device's plain-memory classification does not apply to it.
        let plain = in_ram
            .is_none()
            .then(|| self.plain_device(access))
            .flatten();
        if plain.is_none() && ((port && charge == 0) || !self.eligible(access)) {
            return AccessResult::Fallback;
        }
        // `plain_device` or `eligible` proved the clock stays short of the
        // next deadline.
        if let Err(error) = self.advance(charge - u64::from(port)) {
            return self.fail(error);
        }
        if let Some(index) = plain {
            let result = self.bus.plain_mmio(
                index,
                access.address,
                access.size,
                access.write.then_some(access.value),
            );
            if let Ok(value) = result {
                self.record_access(access, true);
                #[cfg(debug_assertions)]
                self.check_plain();
                return AccessResult::Handled(value);
            }
            return self.finish_access(access, control, result);
        }
        self.serve_device(access, control, ram, in_ram)
    }

    /// Keep general device dispatch out of the plain-memory access's call frame.
    /// A VGA memory write still applies the Sequencer Map Mask and Graphics
    /// Controller registers inside the device (IBM VGA Technical Reference,
    /// CPU Access to Display Memory); only the already-proven plain-memory
    /// completion above avoids this frame and the general dispatch branches.
    fn serve_device(
        &mut self,
        access: &DeviceAccess,
        control: &mut AccessControl,
        ram: Option<&mut dyn cpu::GuestRam>,
        in_ram: Option<u64>,
    ) -> AccessResult {
        let result = match (access.space, access.write) {
            (AccessSpace::Mmio, write) if in_ram.is_some() => {
                let (Some(base), Some(ram)) = (in_ram, ram) else {
                    return AccessResult::Fallback;
                };
                let len = usize::from(access.size.min(8));
                if write {
                    // As in the loop, bytes outside RAM are dropped.
                    let _ = ram.write(base, &access.value.to_le_bytes()[..len]);
                    Ok(0)
                } else {
                    let mut bytes = [0xFF; 8];
                    if !ram.read(base, &mut bytes[..len]) {
                        bytes = [0xFF; 8];
                    }
                    Ok(u64::from_le_bytes(bytes) & (u64::MAX >> (64 - 8 * len)))
                }
            }
            (AccessSpace::Port, true) => self
                .bus
                .port_write(access.address as u16, access.size, access.value as u32)
                .map(|()| 0),
            (AccessSpace::Port, false) => self
                .bus
                .port_read(access.address as u16, access.size)
                .map(u64::from),
            (AccessSpace::Mmio, true) => self
                .bus
                .mmio_write(access.address, access.size, access.value)
                .map(|()| 0),
            (AccessSpace::Mmio, false) => self.bus.mmio_read(access.address, access.size),
        };
        self.finish_access(access, control, result)
    }

    #[inline]
    fn record_access(&mut self, access: &DeviceAccess, plain: bool) {
        let port = access.space == AccessSpace::Port;
        if port {
            self.outcome.served.ports += 1;
        } else {
            self.outcome.served.mmio += 1;
        }
        self.outcome.served.plain_mmio += u64::from(plain);
        #[cfg(feature = "host-profile")]
        {
            use device::profile::{ProfileEvent, ProfileSpace};
            let profile = self.bus.profile();
            let (event, space) = if port {
                (ProfileEvent::ServedPortIo, ProfileSpace::Port)
            } else {
                (ProfileEvent::ServedMmio, ProfileSpace::Mmio)
            };
            profile.event(event);
            profile.access(space, access.address, true);
        }
    }

    /// Complete a general access in the loop's original order, including
    /// failed accesses attempted through the plain-memory path.
    fn finish_access(
        &mut self,
        access: &DeviceAccess,
        control: &mut AccessControl,
        result: Result<u64, bus::BusError>,
    ) -> AccessResult {
        let port = access.space == AccessSpace::Port;
        self.record_access(access, false);
        // Known again only once this access's full path ends without a stop.
        self.settled = false;
        // What the loop does after the access, in its order.
        let mut stop = false;
        if port && access.write {
            if let Some((line, seen)) = self.a20_line {
                stop |= line().0 != seen;
                self.outcome.sync_a20 |= stop;
            }
        }
        // The loop asks every device again after any access. By the
        // access-coupling contract (`Bus::add_access_coupling`), a completed
        // MMIO access changes the timers only of the devices it reached and
        // their declared access dependents, whose answers the bus dropped
        // when it synchronized them. Every other device keeps the state its
        // cached answer came from, and an answer does not change while the
        // clock moves towards it, so asking those devices again would return
        // the same deadlines. A port access can reach board lines and timers
        // shared beyond its devices, and a failed access ends the run, so
        // both still drop every answer.
        if port || result.is_err() {
            self.bus.invalidate_deadlines();
        }
        self.deadline_at = None;
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                // The run ends here; the loop charges the own step and
                // settles, as after a failed ordinary stop.
                self.outcome.finish = true;
                self.outcome.failed = true;
                return self.fail(error.into());
            }
        };
        // A request the access raised: the loop services DMA inside the
        // access's own step, at the first deadline visit in it, or else
        // right after the accessed devices settle, so it charges that step
        // and settles itself.
        if port && (self.dma_pending() || !self.own_step()) {
            self.outcome.finish = true;
            control.stop_at(access.steps);
            return AccessResult::Handled(value);
        }
        self.bus.settle_accessed();
        self.sample_irq_lines();
        self.outcome.settle |= self.dma_pending();
        stop |= self.outcome.settle;
        stop |= self.reset_signal.is_some_and(Cell::get);
        // A request at the controller: the loop's own acceptance check runs
        // at the boundary after this access, as after the ordinary stop.
        stop |= !self.irq_stop_armed && self.pic.poll().is_some();
        // A failed query also stops here: the loop repeats it after its
        // reset and cap checks, where the ordinary stop's loop would fail.
        self.deadline_at = self.deadline_from_now();
        // The answers kept across an MMIO access must be the ones the loop's
        // full re-query would get, which holds only while every device an
        // MMIO access can retime through shared state is declared an access
        // dependent of the accessed device.
        #[cfg(debug_assertions)]
        if !port {
            let stale = self.bus.stale_deadlines();
            debug_assert!(
                stale.is_empty(),
                "an MMIO access changed the next event of devices {stale:?} \
                 that are not declared access dependents of the devices it reached"
            );
        }
        match self.deadline_at {
            Some(at) if !stop => {
                if at < self.budget {
                    control.stop_at(at);
                }
                self.settled = true;
            }
            _ => control.stop_at(self.outcome.charged),
        }
        AccessResult::Handled(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus::{DecodeMap, MmioRange};
    use cpu::DeviceAccessHandler;
    use device::{Device, DeviceError, NextEvent};
    use std::rc::Rc;

    #[test]
    fn bulk_sector_completion_anchors_irq_and_read_deadline_at_the_last_word() {
        fn run(
            chunked: bool,
            write: bool,
            numerator: u64,
            denominator: u64,
            offered: u32,
        ) -> (Vec<u8>, Vec<u8>, VClock, u64, u64, NextEvent, bool) {
            use bus::{PortRange, PortWidth};
            use devices::ata::{Ata, AtaDrive, AtaGeometry};
            let geometry = AtaGeometry::new(1, 1, 4).unwrap();
            let drive = AtaDrive::new(geometry, vec![0xA5; 2048]).unwrap();
            let mut bus = Bus::new(
                vec![Box::new(Ata::with_drives([Some(drive), None]).unwrap())],
                DecodeMap {
                    ports: vec![PortRange {
                        ports: 0x1F0..=0x1F7,
                        device: 0,
                        width: PortWidth::Word,
                    }],
                    mmio: vec![],
                },
            );
            for (offset, value) in [
                (6, 0xE0),
                (2, 2),
                (3, 0),
                (4, 0),
                (5, 0),
                (7, if write { 0x30 } else { 0x20 }),
            ] {
                bus.port_write(0x1F0 + offset, 1, value).unwrap();
            }
            // Clear the initial read IRQ, so only this sector's completion
            // can affect the comparison's pending line.
            bus.port_read(0x1F7, 1).unwrap();
            bus.next_event();
            let mut pic = chipset::NoInterruptController;
            let mut clock = VClock::ZERO;
            let (mut completed, mut remainder) = (0, 0);
            let mut handler = InProcess {
                bus: &mut bus,
                pic: &mut pic,
                clock: &mut clock,
                completed_steps: &mut completed,
                clock_remainder: &mut remainder,
                cpu_rate_numerator: NonZeroU64::new(numerator).unwrap(),
                cpu_tick_denominator: u128::from(denominator),
                irq_lines: &[],
                last_levels: &mut [],
                dma_wirings: &[],
                dma_channel_wirings: &[],
                a20_line: None,
                reset_signal: None,
                deadline_write: None,
                memory_map: ObservedPorts::None,
                ram_window: None,
                irq_stop_armed: false,
                budget: 10000,
                deadline_at: None,
                settled: true,
                outcome: ServedRun::default(),
            };
            let access = DeviceAccess {
                space: AccessSpace::Port,
                write,
                address: 0x1F0,
                size: 2,
                value: 0x5A5A,
                steps: 1,
                delivery: false,
            };
            let mut data = vec![0x5A; 512];
            if chunked {
                let mut control = AccessControl::default();
                assert_eq!(
                    handler.string_transfer(
                        &cpu::StringAccess {
                            first: access,
                            elements: offered,
                            last_steps: u64::from(offered),
                        },
                        &mut data,
                        &mut control
                    ),
                    cpu::StringAccessResult::Handled(256)
                );
                assert!(control.stop().is_none_or(|at| at >= 256));
            } else {
                for (i, word) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let AccessResult::Handled(value) = handler.access(
                        &DeviceAccess {
                            steps: i as u64 + 1,
                            ..access
                        },
                        &mut AccessControl::default(),
                    ) else {
                        panic!("word was not served");
                    };
                    if !write {
                        word.copy_from_slice(&(value as u16).to_le_bytes());
                    }
                }
            }
            let next = bus.next_event();
            bus.settle();
            (
                data,
                bus.device(0).unwrap().save(),
                clock,
                completed,
                remainder,
                next,
                bus.device(0).unwrap().irq_pending(),
            )
        }
        // The large step crosses the newly armed read timer, so charging
        // must return to the loop at this word rather than inside the chunk.
        for (num, den) in [(1, 1), (3, 2), (2, 5), (1, 100_000)] {
            for write in [false, true] {
                let expected = run(false, write, num, den, 256);
                for offered in [256, 999] {
                    let actual = run(true, write, num, den, offered);
                    assert_eq!(
                        actual, expected,
                        "write={write} rate={num}/{den} offer={offered}"
                    );
                    if write {
                        assert!(actual.6);
                    } else {
                        assert!(matches!(actual.5, NextEvent::At(_)));
                    }
                }
            }
        }
    }

    const WINDOW: u64 = 0xA0000;

    /// A display window whose stores fail once `reject` is set.
    struct Window {
        reject: bool,
    }

    impl Device for Window {
        fn name(&self) -> &'static str {
            "test-window"
        }
        fn port_read(&mut self, _: u16, _: u8) -> Result<u32, DeviceError> {
            Ok(0xFF)
        }
        fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), DeviceError> {
            Ok(())
        }
        fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, DeviceError> {
            Ok(0xFF)
        }
        fn mmio_write(&mut self, addr: u64, _: u8, _: u64) -> Result<(), DeviceError> {
            if self.reject {
                return Err(DeviceError::UnmappedRegister {
                    kind: "mmio",
                    offset: addr,
                });
            }
            Ok(())
        }
        fn plain_mmio(&self, _: u64, _: u8, _: bool) -> bool {
            true
        }
        fn tick(&mut self, _: VClock) {}
        fn next_event(&self, _: VClock) -> NextEvent {
            NextEvent::Dormant
        }
        fn irq_pending(&self) -> bool {
            false
        }
        fn reset(&mut self) {}
        fn save(&self) -> Vec<u8> {
            Vec::new()
        }
        fn restore(&mut self, _: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }
    }

    /// A device no access reaches, counting how often it is asked for its
    /// next event.
    struct Bystander(Rc<Cell<u64>>);

    impl Device for Bystander {
        fn name(&self) -> &'static str {
            "test-bystander"
        }
        fn port_read(&mut self, _: u16, _: u8) -> Result<u32, DeviceError> {
            Ok(0xFF)
        }
        fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), DeviceError> {
            Ok(())
        }
        fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, DeviceError> {
            Ok(0xFF)
        }
        fn mmio_write(&mut self, _: u64, _: u8, _: u64) -> Result<(), DeviceError> {
            Ok(())
        }
        fn tick(&mut self, _: VClock) {}
        fn next_event(&self, _: VClock) -> NextEvent {
            self.0.set(self.0.get() + 1);
            NextEvent::At(VClock(1 << 40))
        }
        fn irq_pending(&self) -> bool {
            false
        }
        fn reset(&mut self) {}
        fn save(&self) -> Vec<u8> {
            Vec::new()
        }
        fn restore(&mut self, _: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }
    }

    /// Serve one store to the window, rejected or not, and report whether
    /// it was handled and how often the bystander was asked from the store
    /// until the next deadline query after it.
    fn store(reject: bool, settled: bool) -> (bool, u64) {
        let queries = Rc::new(Cell::new(0));
        let mut bus = Bus::new(
            vec![
                Box::new(Window { reject }),
                Box::new(Bystander(queries.clone())),
            ],
            DecodeMap {
                ports: Vec::new(),
                mmio: vec![MmioRange {
                    addrs: WINDOW..=0xBFFFF,
                    device: 0,
                }],
            },
        );
        bus.next_event();
        let mut pic = chipset::NoInterruptController;
        let mut clock = VClock::ZERO;
        let (mut completed, mut remainder) = (0, 0);
        let mut handler = InProcess {
            bus: &mut bus,
            pic: &mut pic,
            clock: &mut clock,
            completed_steps: &mut completed,
            clock_remainder: &mut remainder,
            cpu_rate_numerator: NonZeroU64::MIN,
            cpu_tick_denominator: 1,
            irq_lines: &[],
            last_levels: &mut [],
            dma_wirings: &[],
            dma_channel_wirings: &[],
            a20_line: None,
            reset_signal: None,
            deadline_write: None,
            memory_map: ObservedPorts::None,
            ram_window: None,
            irq_stop_armed: false,
            budget: 100,
            deadline_at: settled.then_some(100),
            settled,
            outcome: ServedRun::default(),
        };
        let before = queries.get();
        let result = handler.access(
            &DeviceAccess {
                space: AccessSpace::Mmio,
                write: true,
                address: WINDOW,
                size: 1,
                value: 0x55,
                steps: 2,
                delivery: false,
            },
            &mut AccessControl::default(),
        );
        let handled = matches!(result, AccessResult::Handled(_));
        assert_eq!(handled, !handler.outcome.failed);
        assert_eq!(handler.outcome.served.mmio, 1);
        assert_eq!(
            handler.outcome.served.plain_mmio,
            u64::from(settled && !reject)
        );
        assert_eq!(handler.outcome.failed, reject);
        assert_eq!(handler.outcome.finish, reject);
        assert_eq!(handler.outcome.charged, 2);
        assert_eq!(*handler.completed_steps, 2);
        assert_eq!(*handler.clock, VClock(2));
        if reject {
            assert!(!handler.settled);
            assert!(handler.deadline_at.is_none());
        }
        bus.next_event();
        (handled, queries.get() - before)
    }

    /// A completed store keeps the deadlines of devices it did not reach;
    /// a failed one drops every answer before the loop charges its step,
    /// as after a failed ordinary stop.
    #[test]
    fn a_failed_served_store_drops_every_cached_deadline() {
        // Debug builds ask every device once more after a completed store,
        // to check the answers kept.
        assert_eq!(
            store(false, false),
            (true, u64::from(cfg!(debug_assertions)))
        );
        let (handled, queries) = store(true, false);
        assert!(!handled);
        assert!(queries >= 1, "{queries} queries after the failed store");
    }

    /// Even an opted-in device can fail. The compact path must count the
    /// attempted access once, invalidate all deadlines and leave completion
    /// of the instruction to the loop, just like general device dispatch.
    #[test]
    fn a_failed_plain_access_uses_general_failure_completion() {
        assert_eq!(
            store(false, true),
            (true, u64::from(cfg!(debug_assertions)))
        );
        let (handled, queries) = store(true, true);
        assert!(!handled);
        assert!(queries >= 1);
    }

    const SIGNAL: u64 = 0xC0000;

    /// A device that does not classify any access as plain memory: a store
    /// sets its interrupt line to the stored value's low bit.
    #[derive(Default)]
    struct Signal {
        level: bool,
    }

    impl Device for Signal {
        fn name(&self) -> &'static str {
            "test-signal"
        }
        fn port_read(&mut self, _: u16, _: u8) -> Result<u32, DeviceError> {
            Ok(0xFF)
        }
        fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), DeviceError> {
            Ok(())
        }
        fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, DeviceError> {
            Ok(u64::from(self.level))
        }
        fn mmio_write(&mut self, _: u64, _: u8, value: u64) -> Result<(), DeviceError> {
            self.level = value & 1 != 0;
            Ok(())
        }
        fn tick(&mut self, _: VClock) {}
        fn next_event(&self, _: VClock) -> NextEvent {
            NextEvent::Dormant
        }
        fn irq_pending(&self) -> bool {
            self.level
        }
        fn reset(&mut self) {}
        fn save(&self) -> Vec<u8> {
            Vec::new()
        }
        fn restore(&mut self, _: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }
    }

    /// The VGA with its plain-memory classification withheld, so every
    /// access to it takes the full path.
    struct Withheld(devices::Vga);

    impl Device for Withheld {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn port_read(&mut self, port: u16, size: u8) -> Result<u32, DeviceError> {
            self.0.port_read(port, size)
        }
        fn port_write(&mut self, port: u16, size: u8, value: u32) -> Result<(), DeviceError> {
            self.0.port_write(port, size, value)
        }
        fn mmio_read(&mut self, addr: u64, size: u8) -> Result<u64, DeviceError> {
            self.0.mmio_read(addr, size)
        }
        fn mmio_write(&mut self, addr: u64, size: u8, value: u64) -> Result<(), DeviceError> {
            self.0.mmio_write(addr, size, value)
        }
        fn tick(&mut self, now: VClock) {
            self.0.tick(now);
        }
        fn sync(&mut self, now: VClock) {
            self.0.sync(now);
        }
        fn next_event(&self, now: VClock) -> NextEvent {
            self.0.next_event(now)
        }
        fn irq_pending(&self) -> bool {
            self.0.irq_pending()
        }
        fn reset(&mut self) {
            self.0.reset();
        }
        fn save(&self) -> Vec<u8> {
            self.0.save()
        }
        fn restore(&mut self, blob: &[u8]) -> Result<(), DeviceError> {
            self.0.restore(blob)
        }
    }

    /// One served access: a byte store, or a word OUT.
    #[derive(Clone, Copy)]
    enum Op {
        Store(u64, u8),
        StoreWide(u64, u8, u64),
        Out(u16, u16),
    }

    /// What serving a sequence of accesses left behind.
    #[derive(Debug, PartialEq, Eq)]
    struct Served {
        /// The handler's next-deadline step after each access.
        deadlines: Vec<Option<u64>>,
        /// The wired line's sampled level after each access.
        levels: Vec<Option<bool>>,
        /// The earliest stop asked for, which is the one the CPU keeps.
        stop: Option<u64>,
        clock: VClock,
        vga: Vec<u8>,
    }

    /// The outcome of [`serve`]: what it left, the stop each access asked
    /// for, and how many accesses took the plain-memory path.
    struct Outcome {
        served: Served,
        stops: Vec<Option<u64>>,
        plain: u64,
        /// Per access: handled, and whether it took the plain-memory path.
        paths: Vec<(bool, bool)>,
    }

    /// The step at which a full re-query of every device would put the
    /// next deadline, asking each device directly so no cached answer is
    /// used or refilled.
    fn fresh_deadline(handler: &InProcess<'_>) -> Option<u64> {
        let now = *handler.clock;
        let deadline = (0..)
            .map_while(|index| handler.bus.device(index))
            .filter_map(|device| match device.next_event(now) {
                NextEvent::At(at) => Some(at),
                NextEvent::Dormant => None,
                NextEvent::EveryPitClock => unreachable!("no test device asks for every clock"),
            })
            .min();
        Some(deadline.map_or(u64::MAX, |deadline| {
            handler.outcome.charged
                + steps_until(
                    deadline,
                    now,
                    *handler.clock_remainder,
                    handler.cpu_rate_numerator,
                    handler.cpu_tick_denominator,
                )
        }))
    }

    /// A VGA programmed for 320x200 in 256 colours (IBM VGA/XGA Technical
    /// Reference, mode 13h register values), with its decode window and
    /// registers at bus index 0 and a [`Signal`] at index 1 wired to IRQ 5,
    /// serving `ops` at their step positions in one run, with `pic` as the
    /// interrupt controller. Every handled access is checked against a full
    /// re-query of the next deadline.
    fn serve(
        vga: Box<dyn Device>,
        ops: &[(u64, Op)],
        pic: &mut dyn InterruptController,
    ) -> Outcome {
        let mut bus = Bus::new(
            vec![vga, Box::new(Signal::default())],
            DecodeMap {
                ports: vec![bus::PortRange {
                    ports: 0x3B0..=0x3DF,
                    device: 0,
                    width: bus::PortWidth::Byte,
                }],
                mmio: vec![
                    MmioRange {
                        addrs: WINDOW..=0xBFFFF,
                        device: 0,
                    },
                    MmioRange {
                        addrs: SIGNAL..=SIGNAL + 0xFFF,
                        device: 1,
                    },
                ],
            },
        );
        let crtc: [u8; 24] = [
            0x5F, 0x4F, 0x50, 0x82, 0x54, 0x80, 0xBF, 0x1F, 0x00, 0x41, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x9C, 0x0E, 0x8F, 0x28, 0x40, 0x96, 0xB9, 0xA3,
        ];
        bus.port_write(0x3C2, 1, 0x63).unwrap();
        for (index, value) in [(1, 0x01), (2, 0x0F), (4, 0x0E)] {
            bus.port_write(0x3C4, 2, value << 8 | index).unwrap();
        }
        for (index, value) in crtc.into_iter().enumerate() {
            bus.port_write(0x3D4, 2, u32::from(value) << 8 | index as u32)
                .unwrap();
        }
        bus.settle();
        bus.next_event();
        let lines = [IrqLine {
            device: 1,
            output: 0,
            irq: 5,
        }];
        let mut levels = [None];
        let mut clock = VClock::ZERO;
        let (mut completed, mut remainder) = (0, 0);
        let mut handler = InProcess {
            bus: &mut bus,
            pic,
            clock: &mut clock,
            completed_steps: &mut completed,
            clock_remainder: &mut remainder,
            cpu_rate_numerator: NonZeroU64::MIN,
            cpu_tick_denominator: 1,
            irq_lines: &lines,
            last_levels: &mut levels,
            dma_wirings: &[],
            dma_channel_wirings: &[],
            a20_line: None,
            reset_signal: None,
            deadline_write: None,
            memory_map: ObservedPorts::None,
            ram_window: None,
            irq_stop_armed: false,
            budget: 1 << 40,
            deadline_at: None,
            settled: false,
            outcome: ServedRun::default(),
        };
        let (mut deadlines, mut levels_after, mut stops) = (Vec::new(), Vec::new(), Vec::new());
        let mut paths = Vec::new();
        for (index, &(steps, op)) in ops.iter().enumerate() {
            let (space, address, size, value) = match op {
                Op::Store(address, value) => (AccessSpace::Mmio, address, 1, u64::from(value)),
                Op::StoreWide(address, size, value) => (AccessSpace::Mmio, address, size, value),
                Op::Out(port, value) => (AccessSpace::Port, u64::from(port), 2, u64::from(value)),
            };
            let mut control = AccessControl::default();
            let plain_before = handler.outcome.served.plain_mmio;
            let result = handler.access(
                &DeviceAccess {
                    space,
                    write: true,
                    address,
                    size,
                    value,
                    steps,
                    delivery: false,
                },
                &mut control,
            );
            let handled = matches!(result, AccessResult::Handled(_));
            paths.push((handled, false));
            if !handled {
                continue;
            }
            assert_eq!(
                handler.deadline_at,
                fresh_deadline(&handler),
                "access {index}"
            );
            deadlines.push(handler.deadline_at);
            levels_after.push(handler.last_levels[0]);
            stops.push(control.stop());
            if let Some(path) = paths.last_mut() {
                path.1 = handler.outcome.served.plain_mmio > plain_before;
            }
        }
        let plain = handler.outcome.served.plain_mmio;
        assert_eq!(
            handler.outcome.served.mmio + handler.outcome.served.ports,
            paths.iter().filter(|path| path.0).count() as u64
        );
        bus.settle();
        let served = Served {
            deadlines,
            levels: levels_after,
            stop: stops.iter().flatten().copied().min(),
            clock,
            vga: bus.device(0).unwrap().save(),
        };
        Outcome {
            served,
            stops,
            plain,
            paths,
        }
    }

    /// `ops` two steps apart, from step 1.
    fn spaced(ops: &[Op]) -> Vec<(u64, Op)> {
        ops.iter()
            .enumerate()
            .map(|(index, &op)| (2 * index as u64 + 1, op))
            .collect()
    }

    fn serve_spaced(vga: Box<dyn Device>, ops: &[Op]) -> Outcome {
        serve(vga, &spaced(ops), &mut chipset::NoInterruptController)
    }

    /// Display-memory stores around a start-address write (which makes the
    /// display latch pending at the next vertical retrace), a Clocking Mode
    /// write that halves the dot clock (which moves that retrace) and a
    /// store that raises an interrupt line.
    const OPS: [Op; 8] = [
        Op::Store(WINDOW, 0x11),
        Op::Store(WINDOW + 1, 0x22),
        Op::Out(0x3D4, 0x120C),
        Op::Store(WINDOW + 2, 0x33),
        Op::Out(0x3C4, 0x0901),
        Op::Store(WINDOW + 3, 0x44),
        Op::Store(SIGNAL, 1),
        Op::Store(WINDOW + 4, 0x55),
    ];

    /// A display-memory store after a settled full-path access skips the
    /// work after it; the first store of a run, register writes and a store
    /// to a device that does not opt in take the full path.
    #[test]
    fn display_memory_stores_skip_the_work_after_a_served_access() {
        assert_eq!(serve_spaced(Box::new(devices::Vga::new()), &OPS).plain, 4);
    }

    /// Register writes that set or move the display latch's deadline, and a
    /// store that raises an interrupt line, still move the deadline, ask for
    /// the stop and sample the line, between plain-memory stores; the
    /// result equals serving every access through the full path.
    #[test]
    fn plain_memory_stores_leave_what_the_full_path_leaves() {
        let plain = serve_spaced(Box::new(devices::Vga::new()), &OPS);
        let full = serve_spaced(Box::new(Withheld(devices::Vga::new())), &OPS);
        assert_eq!(
            full.plain, 0,
            "a device that does not opt in takes the full path"
        );
        assert_eq!(plain.plain, 4);
        assert_eq!(plain.served, full.served);
        let deadlines = &plain.served.deadlines;
        // No latch pending, then the retrace after the start-address write,
        // then another once the dot clock is halved.
        assert_eq!(deadlines[..2], [Some(u64::MAX); 2]);
        let latched = deadlines[2].unwrap();
        assert!(latched < u64::MAX);
        assert_eq!(plain.stops[2], Some(latched));
        let halved = deadlines[4].unwrap();
        assert_ne!(halved, latched);
        assert_eq!(plain.stops[4], Some(halved));
        assert_eq!(deadlines[5..], [Some(halved); 3]);
        assert_eq!(
            plain.served.levels[5..],
            [Some(false), Some(true), Some(true)]
        );
    }

    /// IBM VGA Technical Reference, Sequencer Map Mask / Memory Mode and
    /// Graphics Controller Miscellaneous: every access uses the current plane
    /// mask and window selection, including a word that crosses plane offsets.
    #[test]
    fn plain_stores_follow_live_plane_masks_and_aperture_selection() {
        let ops = [
            Op::Out(0x3C4, 0x0604),
            Op::Out(0x3CE, 0x4005),
            Op::Out(0x3CE, 0x0506),
            Op::Out(0x3CE, 0xFF08),
            Op::Out(0x3C4, 0x0102),
            Op::Store(WINDOW, 0x11),
            Op::StoreWide(WINDOW + 1, 2, 0x3322),
            Op::Out(0x3C4, 0x0202),
            Op::StoreWide(WINDOW, 2, 0x5544),
            Op::Out(0x3CE, 0x0D06),
            Op::Store(WINDOW, 0x66),
            Op::StoreWide(0xB8000, 2, 0x8877),
            Op::Out(0x3CE, 0x0506),
            Op::Store(WINDOW + 3, 0x99),
        ];
        let plain = serve_spaced(Box::new(devices::Vga::new()), &ops);
        let full = serve_spaced(Box::new(Withheld(devices::Vga::new())), &ops);
        assert_eq!(plain.plain, 6);
        assert_eq!(plain.served, full.served);
    }

    /// An 8259A initialized as the master (ICW1 11h, ICW2 08h, ICW3 04h,
    /// ICW4 01h: edge-triggered, cascaded, 8086 mode; Intel 8259A datasheet,
    /// Initialization Command Words), every input unmasked.
    fn master_pic() -> devices::Pic8259 {
        let mut pic = devices::Pic8259::new();
        for (port, value) in [(0x20, 0x11), (0x21, 0x08), (0x21, 0x04), (0x21, 0x01)] {
            pic.port_write(port, 1, value).unwrap();
        }
        pic
    }

    /// A full-path access that asks for a stop (here a request it raises at
    /// the interrupt controller, which the loop's acceptance check must see)
    /// leaves the run's state unsettled: the display stores after it in the
    /// same run take the full path again and ask for the stop again.
    #[test]
    fn a_display_store_after_a_stop_takes_the_full_path() {
        let ops = spaced(&[
            Op::Store(WINDOW, 0x11),
            Op::Store(WINDOW + 1, 0x22),
            Op::Store(SIGNAL, 1),
            Op::Store(WINDOW + 2, 0x33),
            Op::Store(WINDOW + 3, 0x44),
        ]);
        let mut pic = master_pic();
        let outcome = serve(Box::new(devices::Vga::new()), &ops, &mut pic);
        assert_eq!(pic.poll(), Some(0x0D), "IRQ 5 pending at the controller");
        assert_eq!(
            outcome.paths,
            [
                (true, false),
                (true, true),
                (true, false),
                (true, false),
                (true, false)
            ]
        );
        // Each access after the request ends the run at its own boundary.
        assert_eq!(outcome.stops[2..], [Some(5), Some(7), Some(9)]);
        // Without a request, the same stores after the IRQ store are plain.
        let quiet = serve(
            Box::new(devices::Vga::new()),
            &ops,
            &mut chipset::NoInterruptController,
        );
        assert_eq!(quiet.paths[3..], [(true, true); 2]);
    }

    /// A display store whose steps stop one short of the next deadline is
    /// plain; one at the deadline's step is not served at all, since its
    /// charge would reach the deadline the loop must visit.
    #[test]
    fn a_display_store_at_the_deadline_step_is_not_plain() {
        let prefix = spaced(&[Op::Store(WINDOW, 0x11), Op::Out(0x3D4, 0x120C)]);
        let probe = serve(
            Box::new(devices::Vga::new()),
            &prefix,
            &mut chipset::NoInterruptController,
        );
        let deadline = probe.served.deadlines[1].unwrap();
        assert!(deadline > 10 && deadline < u64::MAX);
        let mut ops = prefix;
        ops.push((deadline - 1, Op::Store(WINDOW + 1, 0x22)));
        ops.push((deadline, Op::Store(WINDOW + 2, 0x33)));
        let outcome = serve(
            Box::new(devices::Vga::new()),
            &ops,
            &mut chipset::NoInterruptController,
        );
        assert_eq!(
            outcome.paths,
            [(true, false), (true, false), (true, true), (false, false)]
        );
        assert_eq!(outcome.served.deadlines[2], Some(deadline));
    }
}
