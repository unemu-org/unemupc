// SPDX-License-Identifier: AGPL-3.0-or-later
//! A running PC behind the contract (core-contract.md §4).
//!
//! [`PcMachine`] owns an [`AssembledMachine`] and everything between it and a
//! front end: the scan-code FIFO with the 8042's back-pressure, the pointing
//! device's queue, the rasterised pictures of the observed displays, the
//! mixed sound since the last drain, the drive activity since the last look
//! and the lines the session reports. A run follows the boundary order the
//! desktop has always used: check the journals, deliver keyboard then mouse
//! input, run to a retired-instruction cap, sample the drives, settle the
//! journals. A guest-requested reset happens inside the run, as on the board
//! (IBM Personal Computer AT Technical Reference, System Board, Keyboard
//! Controller Output Port: the 8042's output-port pulse resets only the
//! processor), and the run continues to its deadline.

use crate::{
    pacing::{run_cap, CpuRate},
    HostKeyboard, PcMouse, PixelFrame, RasterSink,
};
use assembly::{AssembledMachine, DeviceId, DeviceKind, MachineConfig, OutputKind};
use audio::{AudioBlock, AudioSink, StereoFrame, FRAMES_PER_SECOND};
use device::clock::{PIT_HZ, TICKS_PER_PIT_CLOCK};
use machine::RunOutcome;
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    num::{NonZeroU16, NonZeroU64},
    rc::Rc,
};
use unemu_core_api::{
    AudioDescription, DisplayDescription, DisplayId, Error, ErrorKind, Features, Finished, Frame,
    InputEvent, InputKind, InputPortDescription, Machine, MachineDescription, MediaAction,
    MediumInfo, Message, MessageLevel, NewMedium, Outputs, PortId, Rate, ResetKind, RunLimit,
    SlotDescription, SlotId, SlotKind, SlotState, Status, Stop, Ticks, WriteKind,
};

/// Integer scale of the rasterised text cells: every picture of a PC is
/// drawn at twice the cell size of its text mode.
pub const RASTER_SCALE: u16 = 2;

/// How many entries an exception recording keeps
/// ([`PcMachine::start_delivery_recording`]).
pub const RECORDED_DELIVERIES: usize = ::machine::RECORDED_ENTRIES;

/// The keyboard's input port.
pub(crate) const KEYBOARD_PORT: PortId = PortId(0);
/// The pointing device's input port.
pub(crate) const POINTER_PORT: PortId = PortId(1);

/// What one PC can do: reset, floppy changes and clocked VGA frame stops.
pub(crate) const PC_FEATURES: Features = Features::NONE
    .with_resets(&[ResetKind::Soft])
    .with_media_changes(true)
    .with_frame_stops(true);

/// One boundary's delivered keyboard bytes, for replay at that virtual time:
/// the virtual time, the bytes and the keyboard-owned sequences among them.
#[cfg(feature = "test-support")]
pub type InputLogEntry = (u64, Vec<u8>, Vec<std::ops::Range<usize>>);

/// The mixed sound since the last drain; the front end decides whether it
/// wants any.
#[derive(Clone, Default)]
struct PulledAudio {
    frames: Rc<RefCell<Vec<StereoFrame>>>,
    enabled: Rc<Cell<bool>>,
}

impl AudioSink for PulledAudio {
    fn present(&mut self, block: AudioBlock<'_>) {
        if self.enabled.get() {
            self.frames.borrow_mut().extend_from_slice(block.frames());
        }
    }

    fn enabled(&self) -> bool {
        self.enabled.get()
    }
}

/// One observed display: the card, its rasteriser and its last picture.
struct Display {
    device: DeviceId,
    sink: RasterSink,
    picture: Option<PixelFrame>,
    boundary_picture: bool,
}

#[cfg(any(test, feature = "test-support"))]
type CaptureMeter = (fn() -> u64, Cell<u64>);

/// A running PC behind the contract: an assembled machine and the host-side
/// encoders.
pub struct PcMachine {
    assembled: AssembledMachine,
    config: MachineConfig,
    pub(crate) contract_failure: Option<crate::core::mount::Failures>,
    description: MachineDescription,
    displays: Vec<Display>,
    serial: u64,
    #[cfg(any(test, feature = "test-support"))]
    full_frame_capture: bool,
    #[cfg(any(test, feature = "test-support"))]
    capture_meter: Option<CaptureMeter>,
    audio: PulledAudio,
    keyboard: HostKeyboard,
    mouse: PcMouse,
    rate: CpuRate,
    /// Keep a split run's absolute budget: rounding again after each frame
    /// would add instructions at fractional CPU rates.
    frame_deadline_cap: Option<(Ticks, u64)>,
    clocked_display: bool,
    status: Status,
    /// Drive busy state at any boundary since the last look, as A:, B:, C:, D:.
    activity: [bool; 4],
    messages: Vec<Message>,
    reset_requests: u64,
    cpu_resets: u64,
    maintenance_reported: bool,
    /// The diagnosis of the CPU refusal that failed the machine.
    cpu_stop_report: Option<cpu::CpuStopReport>,
    guest_failure: Option<machine::MachineError>,
    /// Keyboard bytes delivered at each boundary, for the tests' replays.
    #[cfg(feature = "test-support")]
    pub input_log: Vec<InputLogEntry>,
    /// Mouse segments delivered at each boundary, for the tests' replays.
    #[cfg(feature = "test-support")]
    pub mouse_log: Vec<(u64, Vec<crate::MouseInput>)>,
}

/// Capture controls and inspection for tests in the PC harness layer.
#[cfg(feature = "test-support")]
impl PcMachine {
    /// Inspect the assembly without changing the execution boundary.
    pub fn assembled_for_test(&self) -> &AssembledMachine {
        &self.assembled
    }

    /// Program devices or queue synthetic DMA between bounded runs.
    pub fn assembled_mut_for_test(&mut self) -> &mut AssembledMachine {
        &mut self.assembled
    }

    /// Inspect the device ordering used by synthetic DMA probes.
    pub fn config_for_test(&self) -> &MachineConfig {
        &self.config
    }

    /// Recover the owned assembly when rebuilding a test's DMA wiring.
    pub fn into_assembled_for_test(self) -> AssembledMachine {
        self.assembled
    }

    /// Select the unconditional reference without changing guest execution.
    pub fn set_full_frame_capture_for_test(&mut self, full: bool) {
        self.full_frame_capture = full;
    }

    /// Meter only capture work with a host counter supplied by the test.
    pub fn set_capture_meter_for_test(&mut self, read: fn() -> u64) {
        self.capture_meter = Some((read, Cell::new(0)));
    }

    /// Read the accumulated capture work without another presentation.
    pub fn capture_instructions_for_test(&self) -> Option<u64> {
        self.capture_meter.as_ref().map(|(_, total)| total.get())
    }

    /// Read the retained serial without triggering a capture-now request.
    pub fn picture_serial_for_test(&self) -> u64 {
        self.serial
    }

    /// Check whether a capture reached the sink before frame consumption.
    pub fn has_pending_frame_for_test(&self, display: DisplayId) -> bool {
        self.displays
            .get(usize::from(display.0))
            .is_some_and(|display| display.sink.latest.borrow().is_some())
    }
}

fn error(kind: ErrorKind, error: impl std::fmt::Display) -> Error {
    Error::new(kind, error.to_string())
}

fn display_label(device: DeviceId) -> &'static str {
    match device {
        DeviceId::Mda => "MDA",
        DeviceId::Vga => "VGA",
        _ => "Display",
    }
}

/// The slot id of a drive: its place among A:, B:, C: and D:.
fn slot_of(controller: DeviceId, unit: u8) -> Option<SlotId> {
    match (controller, unit) {
        (DeviceId::Fdc, 0 | 1) => Some(SlotId(unit)),
        (DeviceId::Ide, 0 | 1) => Some(SlotId(2 + unit)),
        (DeviceId::IdeSecondary, 0 | 1) => Some(SlotId(4 + unit)),
        _ => None,
    }
}

impl PcMachine {
    fn capture_display(&self, device: DeviceId) -> Result<(), assembly::ObservationError> {
        #[cfg(any(test, feature = "test-support"))]
        let before = self.capture_meter.as_ref().map(|(read, _)| read());
        let result = self.capture_display_unmetered(device);
        #[cfg(any(test, feature = "test-support"))]
        if let (Some(before), Some((read, total))) = (before, &self.capture_meter) {
            total.set(total.get() + read() - before);
        }
        result
    }

    fn capture_display_unmetered(
        &self,
        device: DeviceId,
    ) -> Result<(), assembly::ObservationError> {
        #[cfg(any(test, feature = "test-support"))]
        if self.full_frame_capture {
            self.assembled.capture_text(device)?;
            return Ok(());
        }
        self.assembled.capture_display_if_changed(device)?;
        Ok(())
    }

    /// Wrap a machine the caller assembled, for machine-file starts and
    /// preset-based tests. Stored-image starts use [`crate::PcCore::create_machine`]
    /// over the provider's launch document and content/storage objects.
    ///
    /// Every display the machine's observation routes to a text scanout is a
    /// display of this machine, in route order. HLT waits for an interrupt
    /// without an idle limit: the run's deadline bounds idle time.
    pub fn from_assembled(
        config: &MachineConfig,
        mut assembled: AssembledMachine,
    ) -> Result<Self, Error> {
        let mut messages: Vec<Message> = assembled
            .unlisted_firmware
            .iter()
            .map(|unlisted| Message::new(MessageLevel::Warning, unlisted.to_string()))
            .collect();
        if assembled.observation.speaker_trace_enabled() {
            messages.push(Message::new(
                MessageLevel::Note,
                "speaker trace on: machine assembled, guest time starts at 0",
            ));
        }
        let clock = &config.clock;
        assembled.machine.set_idle_limit(Some(u64::MAX));
        let scale = NonZeroU16::new(RASTER_SCALE)
            .ok_or_else(|| Error::new(ErrorKind::Unsupported, "invalid raster scale"))?;
        let routes: Vec<DeviceId> = assembled
            .observation
            .routes()
            .iter()
            .filter(|route| route.output == OutputKind::TextScanout)
            .map(|route| route.device)
            .collect();
        let mut displays = Vec::new();
        for device in routes {
            let sink = RasterSink::new(scale).map_err(|e| error(ErrorKind::Unsupported, e))?;
            assembled
                .observation
                .subscribe(device, Box::new(sink.clone()))
                .map_err(|e| error(ErrorKind::Config, e))?;
            displays.push(Display {
                device,
                sink,
                picture: None,
                boundary_picture: false,
            });
        }
        let audio = PulledAudio::default();
        assembled
            .observation
            .subscribe_audio(Box::new(audio.clone()));
        let rate = CpuRate {
            numerator: NonZeroU64::new(clock.retired_per_pit_clock)
                .ok_or_else(|| Error::new(ErrorKind::Config, "zero CPU rate"))?,
            denominator: NonZeroU64::new(clock.retired_per_pit_clock_denominator)
                .ok_or_else(|| Error::new(ErrorKind::Config, "zero CPU rate denominator"))?,
        };
        let mut inputs = Vec::new();
        if config
            .devices
            .iter()
            .any(|device| matches!(device.kind, DeviceKind::Keyboard(_)))
        {
            inputs.push(InputPortDescription::new(
                KEYBOARD_PORT,
                InputKind::Keyboard,
                "Keyboard",
            ));
        }
        if config.devices.iter().any(|device| {
            matches!(&device.kind, DeviceKind::Keyboard(controller) if controller.mouse)
                || matches!(&device.kind, DeviceKind::Uart(uart) if uart.mouse)
        }) {
            inputs.push(InputPortDescription::new(
                POINTER_PORT,
                InputKind::relative_pointer(3),
                "Mouse",
            ));
        }
        let mut slots: Vec<SlotDescription> = config
            .drives
            .iter()
            .filter_map(|drive| {
                let id = slot_of(drive.controller, drive.unit)?;
                let floppy = drive.controller == DeviceId::Fdc;
                let cdrom = drive.kind == assembly::DriveKind::AtapiCdrom;
                Some(SlotDescription::new(
                    id,
                    if cdrom {
                        SlotKind::Optical
                    } else if floppy {
                        SlotKind::Floppy
                    } else {
                        SlotKind::FixedDisk
                    },
                    format!("{}:", char::from(b'A' + id.0)),
                    floppy || cdrom,
                ))
            })
            .collect();
        slots.sort_by_key(|slot| slot.id);
        slots.dedup_by_key(|slot| slot.id);
        let has_cdrom = slots.iter().any(|slot| slot.kind == SlotKind::Optical);
        let description = MachineDescription::new(
            Rate::new(
                PIT_HZ.numerator() * TICKS_PER_PIT_CLOCK,
                PIT_HZ.denominator(),
            ),
            "instruction",
        )
        .with_displays(
            displays
                .iter()
                .enumerate()
                .map(|(index, display)| {
                    DisplayDescription::new(DisplayId(index as u8), display_label(display.device))
                })
                .collect(),
        )
        .with_audio(Some(AudioDescription::new(Rate::new(
            u64::from(FRAMES_PER_SECOND),
            1,
        ))))
        .with_inputs(inputs)
        .with_slots(slots)
        .with_features(PC_FEATURES.with_media_additions(has_cdrom));
        let clocked_display = assembled
            .observation
            .next_frame_after(assembled.machine.bus(), assembled.machine.clock())
            .is_some();
        Ok(Self {
            config: config.clone(),
            contract_failure: None,
            assembled,
            description,
            displays,
            serial: 0,
            #[cfg(any(test, feature = "test-support"))]
            full_frame_capture: false,
            #[cfg(any(test, feature = "test-support"))]
            capture_meter: None,
            audio,
            keyboard: HostKeyboard::default(),
            mouse: PcMouse::default(),
            rate,
            frame_deadline_cap: None,
            clocked_display,
            status: Status::Ready,
            activity: [false; 4],
            messages,
            reset_requests: 0,
            cpu_resets: 0,
            maintenance_reported: false,
            cpu_stop_report: None,
            guest_failure: None,
            #[cfg(feature = "test-support")]
            input_log: Vec::new(),
            #[cfg(feature = "test-support")]
            mouse_log: Vec::new(),
        })
    }

    /// The effective hardware and catalogues this machine started with.
    pub fn config(&self) -> &MachineConfig {
        &self.config
    }

    /// The assembled machine, for PC code that needs more than the
    /// contract: the text grid, the floppy catalogue, device state in tests.
    pub fn assembled(&mut self) -> &mut AssembledMachine {
        &mut self.assembled
    }

    /// The assembled machine, read only.
    pub fn assembled_ref(&self) -> &AssembledMachine {
        &self.assembled
    }

    /// The keyboard's FIFO: what waits for the 8042.
    pub fn keyboard(&self) -> &HostKeyboard {
        &self.keyboard
    }

    /// Drive busy state seen at the boundaries since the slots were last
    /// read, as A:, B:, C:, D:, without taking it.
    pub fn drive_activity(&self) -> [bool; 4] {
        self.activity
    }

    /// Deliver the queued keyboard bytes the 8042 takes now, as a run
    /// boundary does, without running.
    #[cfg(feature = "test-support")]
    pub fn deliver_keys_for_test(&mut self) -> Vec<u8> {
        self.keyboard.inject_at_boundary(&mut self.assembled)
    }

    /// Deliver the queued mouse segments the device takes now, as a run
    /// boundary does, without running.
    #[cfg(feature = "test-support")]
    pub fn deliver_pointer_for_test(&mut self) -> Vec<crate::MouseInput> {
        self.mouse.inject_at_boundary(&mut self.assembled)
    }

    /// Queue the keyboard-owned Ctrl+Alt+Del reset chord, which reaches the
    /// keyboard buffer whole even while the interface is inhibited (see
    /// [`HostKeyboard::ctrl_alt_del`]); three key events would not.
    pub fn ctrl_alt_del(&mut self) {
        self.keyboard.ctrl_alt_del();
    }

    /// The catalogue entry a floppy drive holds now.
    pub fn inserted_floppy(&mut self, unit: usize) -> Option<usize> {
        self.fdc()?.inserted_medium(unit)
    }

    /// Guest-requested resets seen so far.
    pub fn reset_requests(&self) -> u64 {
        self.reset_requests
    }

    /// CPU resets performed so far, guest-requested and from the host.
    pub fn cpu_resets(&self) -> u64 {
        self.cpu_resets
    }

    /// The diagnosis of the stop when the CPU core refused an operation, met
    /// an instruction it does not lift or faulted outward and so failed the
    /// machine: registers, descriptor tables, the bytes at CS:IP and the
    /// descriptors the instruction reaches; see [`cpu::stop_report`]. `None`
    /// while the machine runs and after any other failure. A front end shows
    /// it beside the error, which states only the operation and CS:IP.
    pub fn cpu_stop_report(&self) -> Option<&cpu::CpuStopReport> {
        self.cpu_stop_report.as_ref()
    }

    /// Take the typed run failure so PC commands can preserve its error
    /// source chain, which the contract's flat diagnostic does not carry.
    pub fn take_guest_failure(&mut self) -> Option<machine::MachineError> {
        self.guest_failure.take()
    }

    /// Record the CPU's CS:IP after every run slice from now on, for the
    /// trail of [`Self::diagnostic_report`]; see `machine::CodeTrail`. The
    /// trail stays outside the CPU's execution path: retired counts, virtual
    /// time and every guest effect are the same with it on or off.
    pub fn enable_code_trail(&mut self) {
        self.assembled.machine.enable_code_trail();
    }

    /// Keep the last exceptions and interrupts the guest takes, for the
    /// deliveries of [`Self::diagnostic_report`]; see
    /// `machine::delivery_tap`. The CPU's delivery log stays outside the
    /// state the guest executes on: retired counts, virtual time and every
    /// guest effect are the same with it on or off.
    pub fn enable_delivery_log(&mut self) -> Result<(), cpu::DeliveryLogError> {
        self.assembled.enable_delivery_log()
    }

    /// Whether [`Self::enable_delivery_log`] enabled the report's
    /// deliveries.
    pub fn delivery_log_enabled(&self) -> bool {
        self.assembled.machine.recent_deliveries().is_some()
    }

    /// Start recording every exception and interrupt the guest takes, the
    /// last `machine::RECORDED_ENTRIES` entries with exact totals; see
    /// `machine::DeliveryRecording`. Like [`Self::enable_delivery_log`], it
    /// leaves the run unchanged.
    pub fn start_delivery_recording(&mut self) -> Result<(), cpu::DeliveryLogError> {
        self.assembled.start_delivery_recording()
    }

    /// Whether a recording runs.
    pub fn delivery_recording_active(&self) -> bool {
        self.assembled.machine.delivery_recording_active()
    }

    /// The recording's text so far; `None` while none runs.
    pub fn delivery_recording(&self) -> Option<String> {
        self.assembled.machine.delivery_recording()
    }

    /// End the recording; its text, `None` when none ran.
    pub fn stop_delivery_recording(&mut self) -> Option<String> {
        self.assembled.machine.stop_delivery_recording()
    }

    /// The diagnostic report of the machine at its completed run boundary:
    /// the retired count, virtual time and status, the CPU, the code trail,
    /// the 8259s, the 8042, the PIT, A20 and the CMOS shutdown byte and NMI
    /// mask; see `assembly::diagnostic`. It performs no guest access and
    /// changes nothing the guest can see, so a front end may take it while
    /// the machine runs, between two runs. The status is the machine's
    /// contract status; whether a front end holds the machine paused is the
    /// front end's to add.
    pub fn diagnostic_report(&mut self) -> assembly::MachineDiagnostic {
        let status = match self.status {
            Status::Ready => "ready",
            Status::Halted => "halted (waits for a reset)",
            Status::Off => "off",
            Status::Failed => "failed",
            _ => "unknown",
        };
        self.assembled.diagnostic_report(status)
    }

    /// An owned image of every system RAM region at this completed run boundary,
    /// in physical address order, independent of A20. ROM and device windows
    /// are omitted; no guest access or device synchronisation occurs, so the
    /// run stays unchanged. Contains guest bytes for local diagnosis only;
    /// never add an image to a repository. See `assembly::memory_image` and
    /// `backlog/docs/design/observation.md` §Guest RAM image.
    pub fn memory_image(&self) -> Result<assembly::MemoryImage, cpu::CpuError> {
        self.assembled.memory_image(&self.config.memory)
    }

    /// The session's reset total, for its end; nothing when none happened.
    pub fn reset_summary(&self) -> Option<String> {
        (self.cpu_resets != 0).then(|| format!("cpu resets in session: {}", self.cpu_resets))
    }

    /// Count one performed CPU reset; only the first is reported.
    pub fn record_cpu_reset(&mut self) {
        self.cpu_resets = self.cpu_resets.saturating_add(1);
        if self.cpu_resets == 1 {
            self.messages
                .push(Message::new(MessageLevel::Note, "cpu reset"));
        }
    }

    fn fdc(&mut self) -> Option<&mut devices::Upd765> {
        let index = *self.assembled.device_index.get(&DeviceId::Fdc)?;
        self.assembled
            .machine
            .bus_mut()
            .device_mut(index)?
            .as_any_mut()?
            .downcast_mut()
    }

    fn ata(&mut self) -> Option<&mut devices::Ata> {
        let index = *self.assembled.device_index.get(&DeviceId::Ide)?;
        self.assembled
            .machine
            .bus_mut()
            .device_mut(index)?
            .as_any_mut()?
            .downcast_mut()
    }

    /// Read each drive's busy state at a completed run boundary, for the
    /// front end's drive lights. `device_mut` syncs each controller to the
    /// bus clock and clears its cached deadline, which only repeats the
    /// settle the next run starts with; the accessors themselves change no
    /// device state.
    fn sample_drive_busy(&mut self) {
        let floppy: [bool; 2] =
            std::array::from_fn(|unit| self.fdc().is_some_and(|fdc| fdc.drive_active(unit)));
        let fixed: [bool; 2] =
            std::array::from_fn(|unit| self.ata().is_some_and(|ata| ata.activity(unit)));
        for (seen, busy) in self
            .activity
            .iter_mut()
            .zip(floppy.into_iter().chain(fixed))
        {
            *seen |= busy;
        }
    }

    /// One message per traced speaker or reset event; nothing without the trace.
    fn take_speaker_trace(&mut self) {
        let clock = self.assembled.machine.clock();
        for event in self.assembled.observation.take_speaker_trace(clock) {
            self.messages
                .push(Message::new(MessageLevel::Note, event.to_string()));
        }
    }

    fn storage(&mut self, failure: assembly::PersistenceError) -> Error {
        self.status = Status::Failed;
        self.contract_error(ErrorKind::Storage, failure)
    }

    fn contract_error(&self, kind: ErrorKind, failure: impl std::error::Error + 'static) -> Error {
        self.contract_failure
            .as_ref()
            .and_then(|errors| errors.error_for(&failure))
            .unwrap_or_else(|| error(kind, failure))
    }

    fn live(&self) -> Result<(), Error> {
        if matches!(self.status, Status::Failed | Status::Finished) {
            Err(Error::new(ErrorKind::Usage, "the session has ended"))
        } else {
            Ok(())
        }
    }

    fn interactive(&self) -> Result<(), Error> {
        self.live()?;
        if self.status == Status::Off {
            Err(Error::new(ErrorKind::Usage, "the machine is powered off"))
        } else {
            Ok(())
        }
    }

    /// Deliver the queued keyboard bytes and mouse segments the devices take
    /// now, keyboard first.
    fn deliver_input(&mut self) {
        let delivered = self.keyboard.inject_at_boundary(&mut self.assembled);
        #[cfg(feature = "test-support")]
        if !delivered.is_empty() {
            self.input_log.push((
                self.assembled.machine.virtual_time(),
                delivered,
                self.keyboard.typed_ranges().to_vec(),
            ));
        }
        #[cfg(not(feature = "test-support"))]
        drop(delivered);
        let mouse_input = self.mouse.inject_at_boundary(&mut self.assembled);
        #[cfg(feature = "test-support")]
        if !mouse_input.is_empty() {
            self.mouse_log
                .push((self.assembled.machine.virtual_time(), mouse_input));
        }
        #[cfg(not(feature = "test-support"))]
        drop(mouse_input);
    }
}

impl Machine for PcMachine {
    fn description(&self) -> &MachineDescription {
        &self.description
    }

    fn now(&self) -> Ticks {
        Ticks(self.assembled.machine.clock().0)
    }

    fn steps(&self) -> u64 {
        self.assembled.machine.virtual_time()
    }

    fn status(&self) -> Status {
        self.status
    }

    /// Run to the earliest limit or routed VGA vertical retrace start when
    /// `stop_on_frame` is requested. Retrace uses the programmed CRTC raster
    /// (also for DISPI) seen through Input Status 1, and captures the picture
    /// before returning `Stop::Frame`. Timing writes move the live deadline.
    /// Frame returns to the same caller deadline retain its original absolute
    /// cap, so repeated ceiling conversion cannot add fractional-rate steps.
    /// A frame stop completes the crossing instruction and its bus/DMA effects;
    /// active-time precision is one retired instruction, while HLT reaches the
    /// exact virtual tick. IBM VGA/XGA Technical Reference Manual, Input Status
    /// 1 and CRT Controller Registers, Vertical Retrace Start. See
    /// `backlog/docs/design/observation.md` §Frame stops. A
    /// deadline becomes a retired-instruction cap at the machine's configured
    /// rate; reaching the cap ends the run with [`Stop::Deadline`], even when
    /// halted time leaves the clock a fraction of a tick short of `until` (the
    /// front end runs again). Exhausted counters fail the session before
    /// further execution.
    ///
    /// A guest-requested reset happens inside the run, which continues to
    /// the same deadline. A reset retires nothing, so a guest that resets
    /// again right after every reset would barely move virtual time; the
    /// machine stops such a storm (`CpuError::ResetStorm`, a `Guest` error),
    /// so a run does at most 63 resets in a row that are close together, and
    /// every other reset follows at least 128 retired instructions, which
    /// count toward the deadline's cap.
    fn run(&mut self, limit: RunLimit) -> Result<Stop, Error> {
        self.live()?;
        match self.status {
            Status::Halted => return Ok(Stop::Halted),
            Status::Off => return Ok(Stop::PoweredOff),
            _ => {}
        }
        if !limit.stop_on_frame
            || self
                .frame_deadline_cap
                .is_some_and(|(until, _)| Some(until) != limit.until)
        {
            self.frame_deadline_cap = None;
        }
        if !limit.stop_on_frame {
            for display in &mut self.displays {
                display.boundary_picture = false;
            }
        }
        if let Err(failure) = self.assembled.check_persistence() {
            return Err(self.storage(failure));
        }
        loop {
            self.deliver_input();
            let clock = self.assembled.machine.clock().0;
            let time = self.assembled.machine.virtual_time();
            let mut cap = u64::MAX;
            if let Some(until) = limit.until {
                if clock >= until.0 {
                    self.frame_deadline_cap = None;
                    return Ok(Stop::Deadline);
                }
                cap = if let Some((_, cap)) = self.frame_deadline_cap {
                    cap
                } else {
                    let cap = run_cap(until.0, clock, time, self.rate);
                    if limit.stop_on_frame {
                        self.frame_deadline_cap = Some((until, cap));
                    }
                    cap
                };
            }
            if let Some(steps) = limit.steps {
                if time >= steps {
                    return Ok(Stop::Steps);
                }
                cap = cap.min(steps);
            }
            if cap == time {
                self.status = Status::Failed;
                return Err(Error::new(ErrorKind::Guest, "virtual counter exhausted"));
            }
            if let Err(failure) = self.assembled.check_persistence() {
                return Err(self.storage(failure));
            }
            let mut frame_edge = None;
            let observation = &self.assembled.observation;
            let mut next_frame = (limit.stop_on_frame && self.clocked_display)
                .then(|| {
                    observation
                        .next_frame_after(self.assembled.machine.bus(), device::VClock(clock))
                })
                .flatten();
            let mut outcome = if next_frame.is_some() {
                self.assembled.machine.run_bounded_until(
                    Some(cap),
                    |bus, port, size, value| {
                        observation.changes_frame_timing(bus, port, size, value)
                    },
                    |bus, now, changed| {
                        // Preserve an edge already reached before the write;
                        // new timing only governs edges after the write.
                        if changed && next_frame.is_none_or(|(_, at)| at > now) {
                            next_frame = observation.next_frame_after(bus, now);
                        }
                        if let Some((device, at)) = next_frame {
                            if at <= now && limit.until.is_none_or(|until| at.0 <= until.0) {
                                frame_edge = Some(device);
                            }
                            Some(at)
                        } else {
                            None
                        }
                    },
                )
            } else {
                self.assembled.machine.run_bounded(Some(cap))
            };
            if matches!(outcome, Ok(RunOutcome::RetiredCapReached))
                && self.assembled.machine.halted()
                && !cpu::Cpu::interrupts_enabled(self.assembled.machine.cpu())
            {
                outcome = Ok(RunOutcome::Halted);
            }
            self.sample_drive_busy();
            if outcome.is_err() {
                if let Err(failure) = self.assembled.flush_persistence() {
                    return Err(self.storage(failure));
                }
            }
            if matches!(outcome, Ok(RunOutcome::ResetRequested)) {
                self.reset_requests = self.reset_requests.saturating_add(1);
            }
            if let Err(failure) = self.assembled.check_persistence() {
                return Err(self.storage(failure));
            }
            match outcome {
                Ok(RunOutcome::RetiredCapReached) => {
                    self.take_speaker_trace();
                    if let Some(device) = frame_edge {
                        if let Err(failure) = self.capture_display(device) {
                            self.status = Status::Failed;
                            return Err(error(ErrorKind::Guest, failure));
                        }
                        if let Some(index) = self
                            .displays
                            .iter()
                            .position(|display| display.device == device)
                        {
                            self.displays[index].boundary_picture = true;
                            return Ok(Stop::Frame(DisplayId(index as u8)));
                        }
                    }
                    if limit.until.is_some_and(|until| self.now() >= until) {
                        self.frame_deadline_cap = None;
                        return Ok(Stop::Deadline);
                    }
                    if limit.steps.is_some_and(|steps| self.steps() >= steps) {
                        return Ok(Stop::Steps);
                    }
                    if cap == u64::MAX {
                        self.status = Status::Failed;
                        return Err(Error::new(ErrorKind::Guest, "virtual counter exhausted"));
                    }
                    self.frame_deadline_cap = None;
                    return Ok(Stop::Deadline);
                }
                Ok(RunOutcome::ResetRequested) => {
                    self.frame_deadline_cap = None;
                    if let Err(failure) = self.assembled.before_cpu_reset() {
                        return Err(self.storage(failure));
                    }
                    if let Err(failure) = self.assembled.reset_cpu(assembly::ResetCause::Requested)
                    {
                        self.status = Status::Failed;
                        let error = error(ErrorKind::Guest, &failure);
                        self.guest_failure = Some(failure);
                        return Err(error);
                    }
                    self.record_cpu_reset();
                    self.take_speaker_trace();
                }
                Ok(RunOutcome::Halted) => {
                    self.status = Status::Halted;
                    // The session stays open for a reset, but what the guest
                    // wrote up to the halt becomes durable now, as before a
                    // reset: changed CMOS RAM and completed ATA sectors.
                    // A failure here leaves the machine halted, so Stop can
                    // still finish its media.
                    self.assembled
                        .before_cpu_reset()
                        .map_err(|failure| self.contract_error(ErrorKind::Storage, failure))?;
                    self.take_speaker_trace();
                    return Ok(Stop::Halted);
                }
                Err(failure) => {
                    self.status = Status::Failed;
                    // The core refuses without a guest effect, so the CPU still
                    // holds the state of the refused instruction.
                    if let machine::MachineError::Cpu(refusal) = &failure {
                        self.cpu_stop_report = self.assembled.machine.cpu().stop_report(refusal);
                    }
                    self.take_speaker_trace();
                    let error = error(ErrorKind::Guest, &failure);
                    self.guest_failure = Some(failure);
                    return Err(error);
                }
            }
        }
    }

    /// Return the picture captured by the last frame stop, rasterised with
    /// the bundled fonts. Later framebuffer writes cannot change that picture.
    /// Runs without `stop_on_frame` retain capture-now behavior, including
    /// legacy text-only cards without a clocked raster. After an error the
    /// last picture stays readable. See observation.md §Frame stops.
    fn frame(&mut self, display: DisplayId) -> Result<Frame<'_>, Error> {
        if self.displays.is_empty() {
            return Err(Error::new(ErrorKind::Unsupported, "no picture output"));
        }
        let index = usize::from(display.0);
        let device = self
            .displays
            .get(index)
            .ok_or_else(|| Error::new(ErrorKind::Usage, "no such display"))?
            .device;
        if !self.displays[index].boundary_picture {
            self.capture_display(device)
                .map_err(|e| error(ErrorKind::Unsupported, e))?;
        }
        let display = &mut self.displays[index];
        if let Some(picture) = display.sink.latest.borrow_mut().take() {
            // An idle screen rasterises to the same pixels on every capture;
            // only a changed picture gets a new serial.
            if display.picture.as_ref() != Some(&picture) {
                display.picture = Some(picture);
                self.serial = self.serial.wrapping_add(1);
            }
        }
        if let Some(failure) = display.sink.error() {
            return Err(error(ErrorKind::Unsupported, failure));
        }
        let picture = display
            .picture
            .as_ref()
            .ok_or_else(|| Error::new(ErrorKind::Usage, "no picture yet"))?;
        Ok(Frame::new(
            picture.width,
            picture.height,
            &picture.pixels,
            (4, 3),
            self.serial,
        ))
    }

    /// Render sound through `now()`, including after a failed session.
    fn drain_audio(&mut self, out: &mut Vec<[i16; 2]>) -> Result<(), Error> {
        let captured = self.assembled.capture_audio();
        out.append(&mut self.audio.frames.borrow_mut());
        captured.map_err(|e| error(ErrorKind::Unsupported, e))
    }

    fn set_outputs(&mut self, outputs: Outputs) {
        if self.live().is_err() {
            return;
        }
        if !outputs.audio {
            self.audio.frames.borrow_mut().clear();
        }
        self.audio.enabled.set(outputs.audio);
    }

    fn input(&mut self, event: InputEvent) -> Result<(), Error> {
        self.interactive()?;
        let valid = match &event {
            InputEvent::ReleaseAll => true,
            InputEvent::Key { port, .. }
            | InputEvent::PointerMotion { port, .. }
            | InputEvent::PointerButton { port, .. }
            | InputEvent::PointerPosition { port, .. }
            | InputEvent::Pad { port, .. } => self.description.inputs.iter().any(|input| {
                input.id == *port
                    && match (&event, &input.kind) {
                        (InputEvent::Key { .. }, InputKind::Keyboard)
                        | (InputEvent::PointerMotion { .. }, InputKind::RelativePointer { .. }) => {
                            true
                        }
                        (
                            InputEvent::PointerButton { button, .. },
                            InputKind::RelativePointer { buttons, .. },
                        ) => button < buttons,
                        _ => false,
                    }
            }),
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "unknown input operation",
                ))
            }
        };
        if !valid {
            return Err(Error::new(
                ErrorKind::Usage,
                "invalid input port or control",
            ));
        }
        match event {
            InputEvent::Key {
                port, key, state, ..
            } if port == KEYBOARD_PORT => {
                self.keyboard.key_event(key, state);
            }
            InputEvent::PointerMotion { port, dx, dy, .. } if port == POINTER_PORT => {
                self.mouse.motion(dx, dy);
            }
            InputEvent::PointerButton {
                port,
                button,
                pressed,
                ..
            } if port == POINTER_PORT => self.mouse.button(button, pressed),
            InputEvent::ReleaseAll => {
                self.mouse.release();
                self.keyboard.release_all();
            }
            _ => {}
        }
        Ok(())
    }

    /// The drives with their floppy catalogues: each entry's name and what
    /// becomes of the guest's writes, as the controller holds them. Digests,
    /// sizes and formats stay with the provider's machine config in this
    /// stage, so they are reported empty.
    fn slot_states(&mut self) -> Vec<SlotState> {
        let activity = std::mem::take(&mut self.activity);
        let takes_changes = matches!(self.status, Status::Ready | Status::Halted);
        let slots: Vec<(SlotId, bool)> = self
            .description
            .slots
            .iter()
            .map(|slot| (slot.id, slot.removable))
            .collect();
        slots
            .into_iter()
            .map(|(id, removable)| {
                let mut state = SlotState::new(id)
                    .with_active(activity.get(usize::from(id.0)).copied().unwrap_or(false))
                    .with_accepts_changes(removable && takes_changes);
                let controller = if id.0 >= 4 {
                    DeviceId::IdeSecondary
                } else {
                    DeviceId::Ide
                };
                if id.0 >= 2 {
                    if let Some(cd) = self.assembled.cdrom(controller) {
                        state = state
                            .with_active(cd.activity())
                            .with_catalogue(
                                cd.catalogue()
                                    .map(|m| {
                                        MediumInfo::new(
                                            m.name(),
                                            if m.identity_verified() {
                                                m.sha256()
                                            } else {
                                                [0; 32]
                                            },
                                            u64::from(m.sector_count()) * 2048,
                                            "iso",
                                            WriteKind::ReadOnly,
                                        )
                                    })
                                    .collect(),
                            )
                            .with_inserted(cd.inserted());
                    }
                }
                if id.0 < 2 {
                    let unit = usize::from(id.0);
                    let names = self
                        .assembled
                        .floppy_names
                        .get(&(DeviceId::Fdc, id.0))
                        .cloned()
                        .unwrap_or_default();
                    let writes: Vec<WriteKind> = self
                        .fdc()
                        .map(|fdc| {
                            fdc.catalogue(unit)
                                .map(|drive| {
                                    if drive.write_protected() {
                                        WriteKind::ReadOnly
                                    } else if drive.journaled() {
                                        WriteKind::Kept
                                    } else {
                                        WriteKind::Discarded
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    state = state
                        .with_catalogue(
                            names
                                .into_iter()
                                .zip(writes)
                                .map(|(name, writes)| MediumInfo::new(name, [0; 32], 0, "", writes))
                                .collect(),
                        )
                        .with_inserted(self.inserted_floppy(unit));
                }
                state
            })
            .collect()
    }

    /// Media join a running PC through the PC provider's own code in this
    /// stage; see [`PcMachine::assembled`].
    fn add_medium(&mut self, slot: SlotId, medium: NewMedium<'_>) -> Result<usize, Error> {
        self.interactive()?;
        if self
            .description
            .slots
            .iter()
            .any(|s| s.id == slot && s.kind == SlotKind::Optical)
        {
            if !matches!(medium.writes, unemu_core_api::WriteTarget::ReadOnly) {
                return Err(Error::new(
                    ErrorKind::Usage,
                    "CD-ROM requires readonly media",
                ));
            }
            let iso = match medium.content {
                unemu_core_api::Content::Bytes(bytes) if bytes.len() as u64 == medium.size => {
                    assembly::cdrom::IsoMedia::new(bytes, Some(medium.sha256), medium.name.into())
                }
                unemu_core_api::Content::Reader(reader) if reader.size() == medium.size => {
                    assembly::cdrom::IsoMedia::from_reader(
                        reader,
                        Some(medium.sha256),
                        medium.name.into(),
                    )
                }
                _ => {
                    return Err(Error::new(
                        ErrorKind::Content,
                        "unsupported ISO content or size mismatch",
                    ))
                }
            }
            .map_err(|e| error(ErrorKind::Content, e))?;
            let controller = if slot.0 >= 4 {
                DeviceId::IdeSecondary
            } else {
                DeviceId::Ide
            };
            return self
                .assembled
                .cdrom(controller)
                .ok_or_else(|| Error::new(ErrorKind::Usage, "CD-ROM unavailable"))?
                .add_medium(Box::new(iso))
                .map_err(|e| error(ErrorKind::Usage, e));
        }
        Err(Error::new(
            ErrorKind::Unsupported,
            "media join a running PC through its provider",
        ))
    }

    /// Changes a floppy drive now: between runs the machine is at a boundary.
    fn change_medium(&mut self, slot: SlotId, action: MediaAction) -> Result<(), Error> {
        self.interactive()?;
        let unit = slot.0;
        if !self
            .description
            .slots
            .iter()
            .any(|entry| entry.id == slot && entry.removable)
        {
            return Err(Error::new(ErrorKind::Usage, "not a removable drive"));
        }
        let action = match action {
            MediaAction::Eject => assembly::FloppyAction::Eject,
            MediaAction::Insert(index) => assembly::FloppyAction::Insert(index),
            MediaAction::Next => assembly::FloppyAction::Next,
            _ => return Err(Error::new(ErrorKind::Unsupported, "unknown media action")),
        };
        if self
            .description
            .slots
            .iter()
            .any(|s| s.id == slot && s.kind == SlotKind::Optical)
        {
            let controller = if slot.0 >= 4 {
                DeviceId::IdeSecondary
            } else {
                DeviceId::Ide
            };
            let result = self.assembled.change_cdrom(controller, action);
            if let Err(devices::atapi::CdChangeError::Verification(source)) = &result {
                // Sessions ignore refused media operations, so preserve verification
                // failures in their normal diagnostics without stopping the guest.
                self.messages
                    .push(Message::new(MessageLevel::Warning, source.to_string()));
            }
            return result.map_err(|e| error(ErrorKind::Usage, e));
        }
        let old = self.inserted_floppy(usize::from(unit));
        let same = match action {
            assembly::FloppyAction::Insert(index) => old == Some(index),
            assembly::FloppyAction::Next => {
                old == Some(0)
                    && self
                        .fdc()
                        .is_some_and(|fdc| fdc.catalogue(usize::from(unit)).count() == 1)
            }
            assembly::FloppyAction::Eject => false,
        };
        if same {
            // Compatible selections reuse the held record under the contract.
            return self
                .fdc()
                .ok_or_else(|| Error::new(ErrorKind::Usage, "floppy unavailable"))?
                .check_media_boundary()
                .map_err(|failure| error(ErrorKind::Usage, failure));
        }
        self.assembled
            .change_floppy(DeviceId::Fdc, unit, action)
            .map_err(|failure| {
                let kind = match failure {
                    assembly::FloppyError::Unavailable => ErrorKind::Usage,
                    assembly::FloppyError::Persistence(_) => ErrorKind::Storage,
                    assembly::FloppyError::Device(_) => ErrorKind::Usage,
                    _ => ErrorKind::Storage,
                };
                let error = self.contract_error(kind, failure);
                if error.kind == ErrorKind::StorageUncertain {
                    self.status = Status::Failed;
                } else if error.kind == ErrorKind::Storage {
                    for handle in &mut self.assembled.persistence {
                        if handle.floppy.is_some_and(|(controller, drive, index)| {
                            controller == DeviceId::Fdc && drive == unit && Some(index) == old
                        }) {
                            if let Err(failure) = handle.restore_failed_eject() {
                                return self.contract_error(ErrorKind::Storage, failure);
                            }
                        }
                    }
                }
                error
            })
    }

    /// The reset button of a PC. This asserts only the CPU reset line,
    /// the one the 8042 output-port pulse and the shutdown cycle assert (IBM
    /// Personal Computer AT Technical Reference, System Board, Keyboard
    /// Controller Output Port); unlike a hardware reset button it resets no
    /// board device. The CPU restarts at its reset vector, RAM, the devices
    /// and the inserted media keep their state, and POST initialises the
    /// board again. The reset takes no virtual time. Host controls belong to
    /// the old boot: queued input is discarded and the attached mouse returns
    /// to its power-on protocol state so delivered buttons are released too.
    /// IBM PS/2 Hardware Interface Technical Reference, Pointing Device, Reset;
    /// Microsoft Mouse Programmer's Reference, serial protocol initialization.
    fn reset(&mut self, kind: ResetKind) -> Result<(), Error> {
        self.live()?;
        if self.status == Status::Off && kind != ResetKind::Hard {
            return Err(Error::new(ErrorKind::Usage, "the machine is powered off"));
        }
        if kind != ResetKind::Soft {
            return Err(Error::new(ErrorKind::Unsupported, "only the reset button"));
        }
        self.assembled.before_cpu_reset().map_err(|failure| {
            let error = self.contract_error(ErrorKind::Storage, failure);
            if error.kind == ErrorKind::StorageUncertain && self.status != Status::Halted {
                self.status = Status::Failed;
            }
            error
        })?;
        self.assembled
            .reset_cpu(assembly::ResetCause::Host)
            .map_err(|failure| error(ErrorKind::Guest, failure))?;
        self.record_cpu_reset();
        self.take_speaker_trace();
        self.keyboard = HostKeyboard::default();
        if let Some(index) = self.assembled.mouse_device_index() {
            if let Some(dev) = self
                .assembled
                .machine
                .bus_mut()
                .device_mut(index)
                .and_then(|d| d.as_any_mut())
            {
                if let Some(uart) = dev.downcast_mut::<devices::Uart16550>() {
                    uart.reset_serial_device();
                } else if let Some(mouse) = dev
                    .downcast_mut::<devices::I8042>()
                    .and_then(devices::I8042::aux_device_mut)
                {
                    mouse.reset();
                }
            }
        }
        self.mouse = PcMouse::default();
        self.status = Status::Ready;
        Ok(())
    }

    fn state_identity(&self) -> Option<String> {
        None
    }

    fn save_state(&mut self, _out: &mut dyn Write) -> Result<(), Error> {
        self.live()?;
        Err(Error::new(
            ErrorKind::Unsupported,
            "a PC has no saved state yet",
        ))
    }

    fn load_state(&mut self, _state: &mut dyn Read) -> Result<(), Error> {
        self.live()?;
        Err(Error::new(
            ErrorKind::Unsupported,
            "a PC has no saved state yet",
        ))
    }

    /// Seals every journal. Dropping the machine instead never writes a
    /// clean generation marker, and a failed execution stays unsealed.
    /// Journal maintenance that could not run is reported once, as warnings
    /// of a clean end or as messages of a failed one.
    fn finish(&mut self) -> Result<Finished, Error> {
        self.live()?;
        let result = self.assembled.finish_persistence();
        let mut warnings = Vec::new();
        if !self.maintenance_reported {
            for handle in &self.assembled.persistence {
                if let Some(outcome) = handle.maintenance_failure() {
                    warnings.push(format!("{}: {outcome}", handle.owner()));
                }
            }
            self.maintenance_reported = true;
        }
        match result {
            Ok(()) => {
                self.status = Status::Finished;
                Ok(Finished::new().with_warnings(warnings))
            }
            Err(failure) => {
                self.status = Status::Failed;
                for warning in warnings {
                    self.messages.push(Message::new(
                        MessageLevel::Warning,
                        format!("warning: {warning}"),
                    ));
                }
                Err(if self.contract_failure.is_some() {
                    self.storage(failure)
                } else {
                    error(ErrorKind::Storage, failure)
                })
            }
        }
    }

    fn drain_messages(&mut self, out: &mut Vec<Message>) {
        out.append(&mut self.messages);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod contract_tests;
