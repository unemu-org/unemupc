// SPDX-License-Identifier: AGPL-3.0-or-later
//! Interpreter/JIT comparisons at retired-instruction and raster boundaries.
//!
//! Intel 80386 Programmer's Reference Manual §2.3 (registers); IBM Personal
//! Computer AT Technical Reference, System Memory Map. This observes existing
//! hardware rather than modelling a new device. See `backlog/docs/commands.md`
//! §Differential engine campaign for checkpoint costs and coverage limits.

use anyhow::{ensure, Result};
use assembly::{AssembledMachine, CpuEngine, DeviceId, MachineConfig, OutputKind};
use cpu::Cpu;
use machine::RunOutcome;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    rc::Rc,
};

/// Inputs use the same keyboard injection path as the existing DOS sessions.
#[derive(Clone, Debug)]
pub struct Input {
    pub at: u64,
    pub scancodes: Vec<u8>,
}

/// Applied boundary events recorded by interactive private-media stages.
#[derive(Clone, Debug)]
pub enum ScriptedEvent {
    Keys {
        device: usize,
        bytes: Vec<u8>,
    },
    Mouse {
        device: usize,
        dx: i32,
        dy: i32,
        buttons: u8,
    },
    Reset,
    CdChange {
        controller: DeviceId,
        action: assembly::FloppyAction,
    },
    PortWrite {
        port: u16,
        size: u8,
        value: u32,
    },
}

impl ScriptedEvent {
    fn apply(&self, assembled: &mut AssembledMachine) -> Result<()> {
        match self {
            Self::Keys { device, bytes } => {
                assembly::inject_scancodes(&mut assembled.machine, *device, bytes)
            }
            Self::Mouse {
                device,
                dx,
                dy,
                buttons,
            } => {
                ensure!(
                    assembly::inject_mouse(&mut assembled.machine, *device, *dx, *dy, *buttons),
                    "scripted mouse target refused input"
                );
            }
            Self::CdChange { controller, action } => {
                assembled.change_cdrom(*controller, *action)?;
            }
            Self::PortWrite { port, size, value } => {
                assembled
                    .machine
                    .bus_mut()
                    .port_write(*port, *size, *value)?;
            }
            Self::Reset => {
                assembled.before_cpu_reset()?;
                assembled.machine.reset_cpu()?;
            }
        }
        Ok(())
    }
}

/// Absolute virtual-step limit, with periodic checkpoints measured in retired
/// instructions. Extra virtual-step milestones and inputs also cause checks.
#[derive(Clone, Debug)]
pub struct Campaign {
    frame_stops: bool,
    periodic: bool,
    phase: u64,
    replay: Vec<ReplayAction>,
    pub events: Vec<(u64, ScriptedEvent)>,
    pub interval: NonZeroU64,
    pub limit: u64,
    pub milestones: Vec<u64>,
    pub inputs: Vec<Input>,
}

impl Campaign {
    pub fn new(interval: NonZeroU64, limit: u64) -> Self {
        Self {
            frame_stops: true,
            periodic: true,
            phase: 0,
            replay: Vec::new(),
            interval,
            limit,
            milestones: Vec::new(),
            inputs: Vec::new(),
            events: Vec::new(),
        }
    }
}

/// Mutable execution settings are captured at each boundary, since a stage may
/// change HLT pacing or served accesses after assembling the machine.
#[derive(Clone, Copy, Debug, Default)]
struct RunPolicy {
    idle_limit: Option<u64>,
    in_process: bool,
    turbo: bool,
    step_limit: Option<NonZeroU64>,
    scheduler: machine::SchedulerEngine,
}

impl RunPolicy {
    fn capture(machine: &machine::Machine<cpu::X86JitCpu>) -> Self {
        Self {
            idle_limit: machine.idle_limit(),
            in_process: machine.in_process_devices(),
            turbo: machine.turbo_enabled(),
            step_limit: Some(machine.step_limit()),
            scheduler: machine.scheduler_engine(),
        }
    }

    fn apply(self, machine: &mut machine::Machine<cpu::X86JitCpu>) {
        machine.set_run_policy(
            self.idle_limit,
            self.step_limit.unwrap_or(machine.step_limit()),
            self.scheduler,
            self.in_process,
            self.turbo,
        );
    }
}

#[derive(Clone, Debug)]
enum ReplayAction {
    Run {
        cap: u64,
        policy: RunPolicy,
        frame_stops: bool,
    },
    Event(ScriptedEvent),
    Check,
}

fn private_error(category: &'static str) -> impl FnOnce(anyhow::Error) -> anyhow::Error {
    move |_| anyhow::anyhow!("private differential {category} failed")
}

/// One independently mounted machine. Factories must reopen the same immutable
/// bases with independent volatile overlays; never share a writable journal.
pub struct Prepared {
    pub config: MachineConfig,
    pub assembled: AssembledMachine,
    pictures: BTreeMap<DeviceId, (u64, u64)>,
    readonly_media: MediaState,
    applied_inputs: BTreeSet<usize>,
    applied_events: BTreeSet<usize>,
}

impl Prepared {
    pub fn new(config: MachineConfig, assembled: AssembledMachine) -> Self {
        Self {
            config,
            assembled,
            pictures: BTreeMap::new(),
            readonly_media: BTreeMap::new(),
            applied_inputs: BTreeSet::new(),
            applied_events: BTreeSet::new(),
        }
    }

    /// Assemble through the same file mount as machine-file tests. Only disk
    /// persistence is redirected: both engines get a fresh volatile overlay.
    pub fn assemble(config: &MachineConfig, engine: CpuEngine) -> Result<Self> {
        let mut config = config.clone();
        config.cpu.engine = engine;
        for drive in &mut config.drives {
            ensure!(
                !matches!(drive.write, assembly::WriteMode::Journal { .. }),
                "journal-backed differential runs require an independent replay factory"
            );
            if let Some(media) = &drive.media {
                ensure!(
                    media
                        .entries
                        .iter()
                        .all(|m| !matches!(m.write, assembly::WriteMode::Journal { .. })),
                    "journal-backed removable media require an independent replay factory"
                );
            }
            if !matches!(drive.write, assembly::WriteMode::ReadOnly) {
                drive.write = assembly::WriteMode::Volatile;
            }
        }
        let routes = config
            .devices
            .iter()
            .filter(|d| matches!(d.id, DeviceId::Vga | DeviceId::Mda))
            .map(|d| assembly::ObservationRequest {
                device: d.id,
                output: OutputKind::TextScanout,
                byte_limit: 0,
            })
            .collect();
        let assembled = assembly::assemble_mounted_with_jit(
            &config,
            &assembly::ObservationPolicy {
                routes,
                ..Default::default()
            },
            assembly::AssemblyOptions {
                allow_unlisted_firmware: true,
            },
            Rc::new(machine_file::FileMount::new()),
            Some(assembly::JitBackendFactory(|| {
                Box::new(crate::jit_backend())
            })),
        )?;
        ensure!(
            assembled.machine.cpu().engine() == engine,
            "engine selection failed"
        );
        Ok(Self::new(config, assembled))
    }

    /// Synchronise dormant devices before serialising them. Diagnostics name
    /// the differing component without formatting guest memory or code bytes.
    pub fn checkpoint(&mut self) -> Result<State> {
        checkpoint(
            &mut self.assembled,
            &self.config,
            &mut self.pictures,
            &mut self.readonly_media,
        )
    }

    fn advance(&mut self, cap: u64, campaign: &Campaign) -> Result<Boundary> {
        let now = self.assembled.machine.virtual_time();
        // Halted time can round a fractional CPU clock past a requested cap.
        for (index, input) in campaign.inputs.iter().enumerate() {
            if input.at <= now && self.applied_inputs.insert(index) {
                let keyboard = self.assembled.device_index[&DeviceId::Keyboard];
                assembly::inject_scancodes(&mut self.assembled.machine, keyboard, &input.scancodes);
            }
        }
        for (index, (at, event)) in campaign.events.iter().enumerate() {
            if *at <= now && self.applied_events.insert(index) {
                event.apply(&mut self.assembled)?;
            }
        }
        let observation = &self.assembled.observation;
        let mut edge = observation
            .next_frame_after(self.assembled.machine.bus(), self.assembled.machine.clock());
        let mut frame = None;
        let result = if campaign.frame_stops && edge.is_some() {
            self.assembled.machine.run_bounded_until(
                Some(cap),
                |bus, port, size, value| observation.changes_frame_timing(bus, port, size, value),
                |bus, now, changed| {
                    if changed && edge.is_none_or(|(_, at)| at > now) {
                        edge = observation.next_frame_after(bus, now);
                    }
                    if let Some((id, at)) = edge {
                        if at <= now {
                            frame = Some(id);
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
        // Errors can include stop reports with code bytes. Keep them out of
        // private-media diagnostics, while still comparing the stopped state.
        let outcome = match result {
            Ok(outcome) => format!("{outcome:?}"),
            Err(_) => "execution error".to_string(),
        };
        Ok(Boundary { outcome, frame })
    }
}

fn checkpoint(
    assembled: &mut AssembledMachine,
    config: &MachineConfig,
    pictures: &mut BTreeMap<DeviceId, (u64, u64)>,
    readonly_media: &mut MediaState,
) -> Result<State> {
    assembled.machine.bus_mut().settle();
    let cpu = assembled.machine.cpu();
    let mut ram = Vec::new();
    let mut ranges: Vec<_> = config
        .memory
        .ram
        .iter()
        .map(|r| r.base..r.base + r.size)
        .chain(cpu.comparison_ram_regions())
        .collect();
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<u64>> = Vec::new();
    for range in ranges {
        if let Some(previous) = merged
            .last_mut()
            .filter(|previous| range.start <= previous.end)
        {
            previous.end = previous.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    for region in merged {
        let size = region.end - region.start;
        let mut digest = Sha256::new();
        let mut bytes = [0; 4096];
        let mut address = region.start;
        while address < region.end {
            let count = (region.end - address).min(bytes.len() as u64) as usize;
            cpu.read_mem(address, &mut bytes[..count])
                .map_err(|error| {
                    anyhow::anyhow!("RAM observation at {address:08x}, length {count}: {error}")
                })?;
            digest.update(&bytes[..count]);
            address += count as u64;
        }
        ram.push((region.start, size, digest.finalize().into()));
    }
    let sectors = media_state(assembled, readonly_media);
    let registers = cpu.comparison_registers();
    let view = cpu.debug_registers();
    let address = cpu.code_address();
    let mode = view.as_ref().map_or("application", |r| r.mode.name());
    let paging = view.as_ref().is_some_and(|r| r.paging);
    let retired = cpu.retired();
    let devices = (0..)
        .map_while(|index| {
            assembled
                .machine
                .bus()
                .device(index)
                .map(|d| (index, d.name().to_string(), d.save()))
        })
        .collect();
    let displays: Vec<_> = assembled
        .observation
        .routes()
        .iter()
        .filter(|r| r.output == OutputKind::TextScanout)
        .map(|r| r.device)
        .collect();
    for display in displays {
        let frame = assembled.capture_text(display)?.frame;
        let digest = picture_hash(&frame);
        let previous = pictures.entry(display).or_insert((0, !digest));
        if previous.1 != digest {
            previous.0 += 1;
            previous.1 = digest;
        }
    }
    Ok(State {
        retired,
        clock: assembled.machine.clock().0,
        steps: assembled.machine.virtual_time(),
        registers,
        sectors,
        ram,
        devices,
        pictures: pictures.clone(),
        address,
        mode,
        paging,
    })
}

type MediaState = BTreeMap<(usize, usize, usize), Vec<[u8; 32]>>;

// Read through the controller's media view: ATA's completed command prefix has
// not necessarily reached its backing overlay yet. Streaming also bounds memory
// when the immutable base is much larger than its written overlay.
fn media_state(assembled: &AssembledMachine, readonly: &mut MediaState) -> MediaState {
    // Fixed write-protected media cannot acquire overlay writes. Cache only
    // after reading every sector once; removable catalogues remain live reads.
    let mut sectors = BTreeMap::new();
    for index in 0.. {
        let Some(device) = assembled.machine.bus().device(index) else {
            break;
        };
        let Some(any) = device.as_any() else { continue };
        if let Some(ata) = any.downcast_ref::<devices::Ata>() {
            for unit in 0..2 {
                if let Some(drive) = ata.drive(unit) {
                    let key = (index, unit, 0);
                    if drive.write_protected() {
                        if let Some(cached) = readonly.get(&key) {
                            sectors.insert(key, cached.clone());
                            continue;
                        }
                    }
                    sectors.insert((index, unit, 0), {
                        let mut digests = Vec::with_capacity(drive.capacity() as usize);
                        let mut buffer = vec![[0; 512]; 2048];
                        for first in (0..drive.capacity()).step_by(buffer.len()) {
                            let count = ((drive.capacity() - first) as usize).min(buffer.len());
                            drive.read_batch(first, &mut buffer[..count]);
                            digests.extend(
                                buffer[..count]
                                    .iter()
                                    .map(|sector| <[u8; 32]>::from(Sha256::digest(sector))),
                            );
                        }
                        digests
                    });
                    if drive.write_protected() {
                        readonly.insert(key, sectors[&key].clone());
                    }
                }
            }
        }
        if let Some(fdc) = any.downcast_ref::<devices::Upd765>() {
            for unit in 0..4 {
                for (medium, drive) in fdc.catalogue(unit).enumerate() {
                    sectors.insert(
                        (index, unit, medium),
                        (0..drive.geometry.sector_count())
                            .map(|lba| Sha256::digest(drive.read_sector(lba)).into())
                            .collect(),
                    );
                }
            }
        }
    }
    sectors
}

/// A compact diagnostic fingerprint, independent of host hash seeds. RAM
/// retains all 256 SHA bits; picture summaries retain the first 64. Device snapshots compare byte-for-byte.
pub fn hash(bytes: &[u8]) -> u64 {
    let digest = Sha256::digest(bytes);
    u64::from_le_bytes(std::array::from_fn(|index| digest[index]))
}

fn picture_hash(frame: &video::Frame) -> u64 {
    match frame {
        video::Frame::Text(text) => hash(format!("{text:?}").as_bytes()),
        video::Frame::Pixels(p) => {
            let metadata = format!("{:?}", (p.width, p.height, p.repeat));
            hash(metadata.as_bytes()) ^ hash(&p.indices) ^ hash(p.palette.as_flattened())
        }
        video::Frame::Direct(p) => {
            hash(format!("{:?}", (p.width, p.height, p.repeat, p.format, p.stride)).as_bytes())
                ^ hash(&p.bytes)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Boundary {
    outcome: String,
    frame: Option<DeviceId>,
}

/// Checkpoint data deliberately has no Debug implementation: assertion failures
/// must not accidentally dump RAM, pictures, or registers from private media.
#[derive(Clone, PartialEq, Eq)]
pub struct State {
    pub retired: u64,
    pub clock: u64,
    pub steps: u64,
    registers: Vec<(&'static str, String)>,
    ram: Vec<(u64, u64, [u8; 32])>,
    sectors: MediaState,
    devices: Vec<(usize, String, Vec<u8>)>,
    pictures: BTreeMap<DeviceId, (u64, u64)>,
    pub address: (u16, u64),
    pub mode: &'static str,
    pub paging: bool,
}

impl State {
    pub fn difference(&self, other: &Self) -> Option<String> {
        if self.retired != other.retired {
            return Some("retired count".into());
        }
        if self.clock != other.clock || self.steps != other.steps {
            return Some("virtual clock".into());
        }
        if self.registers.len() != other.registers.len() {
            return Some("CPU register layout".into());
        }
        for ((name, value), (_, right)) in self.registers.iter().zip(&other.registers) {
            if value != right {
                return Some(format!("CPU {name}"));
            }
        }
        for key in self.sectors.keys().chain(other.sectors.keys()) {
            match (self.sectors.get(key), other.sectors.get(key)) {
                (Some(left), Some(right)) if left.len() == right.len() => {
                    if let Some(lba) = left.iter().zip(right).position(|(a, b)| a != b) {
                        return Some(format!(
                            "media device {} unit {} medium {} sector {lba}",
                            key.0, key.1, key.2
                        ));
                    }
                }
                _ => {
                    return Some(format!(
                        "media layout device {} unit {} medium {}",
                        key.0, key.1, key.2
                    ))
                }
            }
        }
        if self.ram != other.ram {
            return Some("RAM hash".into());
        }
        for (left, right) in self.devices.iter().zip(&other.devices) {
            if left != right {
                return Some(format!("device {} ({})", left.0, left.1));
            }
        }
        if self.devices.len() != other.devices.len() {
            return Some("device count".into());
        }
        if self.pictures != other.pictures {
            return Some("display picture serial/hash".into());
        }
        None
    }
}

#[derive(Clone)]
pub struct Summary {
    pub final_state: State,
    pub instructions: u64,
    pub checkpoints: u64,
    pub compiled_blocks: u64,
    pub compiled_retired: Option<u64>,
    pub control_compiled_retired: Vec<Option<u64>>,
    pub outcome: String,
}

impl std::fmt::Debug for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Summary")
            .field("instructions", &self.instructions)
            .field("checkpoints", &self.checkpoints)
            .field("outcome", &self.outcome)
            .finish()
    }
}

impl Summary {
    /// A publication count alone does not establish compiled execution.
    pub fn require_compiled(&self) -> Result<()> {
        ensure!(
            self.compiled_retired.is_some_and(|count| count > 0),
            "campaign requires compiled execution; enable jit-counters"
        );
        // Background tier-up decides when compiled units are published, so a
        // short control schedule can finish before any unit runs on one host
        // and not on another. Requiring compiled execution in at least one
        // control keeps the evidence without making the gate timing-dependent.
        ensure!(
            self.control_compiled_retired.is_empty()
                || self
                    .control_compiled_retired
                    .iter()
                    .any(|count| count.is_some_and(|count| count > 0)),
            "campaign control requires compiled execution; enable jit-counters"
        );
        Ok(())
    }
}

fn final_difference(left: &State, right: &State) -> Option<String> {
    let mut left = left.clone();
    let mut right = right.clone();
    // Picture serials count observations, so different sampling schedules have
    // different serials even when their final displayed pixels agree.
    for pictures in [&mut left.pictures, &mut right.pictures] {
        for (serial, _) in pictures.values_mut() {
            *serial = 0;
        }
    }
    left.difference(&right)
}

/// Reruns preserve every matching cap and input boundary before narrowing the
/// first observed mismatch. No snapshot restore can invalidate or warm JIT code.
pub fn compare(
    factory: impl Fn(CpuEngine) -> Result<Prepared>,
    campaign: &Campaign,
) -> Result<Summary> {
    let mut summary = compare_schedule(&factory, campaign)?;
    if campaign.replay.is_empty() {
        let mut control = campaign.clone();
        control.periodic = false;
        control.frame_stops = false;
        control.milestones.clear();
        let unbroken = compare_schedule(&factory, &control)?;
        ensure!(
            summary.outcome == unbroken.outcome
                && final_difference(&summary.final_state, &unbroken.final_state).is_none(),
            "final state differs without periodic/frame checkpoints: {}",
            final_difference(&summary.final_state, &unbroken.final_state)
                .unwrap_or_else(|| "run stop".into())
        );
        control = campaign.clone();
        control.interval = NonZeroU64::new(campaign.interval.get().saturating_mul(7) / 5 + 1)
            .unwrap_or(NonZeroU64::MIN);
        control.phase = control.interval.get() / 3;
        let shifted = compare_schedule(&factory, &control)?;
        summary.control_compiled_retired =
            vec![unbroken.compiled_retired, shifted.compiled_retired];
        ensure!(
            summary.outcome == shifted.outcome
                && final_difference(&summary.final_state, &shifted.final_state).is_none(),
            "final state differs with shifted checkpoints: {}",
            final_difference(&summary.final_state, &shifted.final_state)
                .unwrap_or_else(|| "run stop".into())
        );
    }
    Ok(summary)
}

fn compare_schedule(
    factory: &impl Fn(CpuEngine) -> Result<Prepared>,
    campaign: &Campaign,
) -> Result<Summary> {
    let mut prefix: Vec<ReplayAction> = campaign.replay.clone();
    let mut interval = campaign.interval.get();
    let mut limit = campaign.limit;
    let mut original = None;
    loop {
        let mut left = factory(CpuEngine::Interpreter)?;
        let mut right = factory(CpuEngine::Jit)?;
        ensure!(
            left.assembled.machine.cpu().engine() == CpuEngine::Interpreter
                && right.assembled.machine.cpu().engine() == CpuEngine::Jit,
            "factory did not select both CPU engines"
        );
        let mut a = left.checkpoint()?;
        let b = right.checkpoint()?;
        ensure!(
            a.difference(&b).is_none(),
            "initial state differs: {}",
            a.difference(&b).unwrap_or_default()
        );
        let mut last = a.clone();
        let mut index = 0;
        let replay_prefix = prefix.clone();
        let mut replay = replay_prefix.iter();
        let mut history = Vec::new();
        let mut matching_history = 0;
        let mut stop_a = Boundary {
            outcome: "RetiredCapReached".into(),
            frame: None,
        };
        let mut stop_b = stop_a.clone();
        loop {
            let action = replay.next().cloned();
            if let Some(ReplayAction::Event(event)) = &action {
                event.apply(&mut left.assembled)?;
                event.apply(&mut right.assembled)?;
                for (index, (at, _)) in campaign.events.iter().enumerate() {
                    if *at <= left.assembled.machine.virtual_time() {
                        left.applied_events.insert(index);
                        right.applied_events.insert(index);
                    }
                }
                history.push(ReplayAction::Event(event.clone()));
                continue;
            }
            let phase = if original.is_some() {
                0
            } else {
                campaign.phase
            };
            let target = a
                .retired
                .saturating_sub(phase)
                .checked_div(interval)
                .unwrap_or(0)
                .saturating_add(1)
                .saturating_mul(interval)
                .saturating_add(phase);
            let cap = if let Some(ReplayAction::Run { cap, policy, .. }) = &action {
                policy.apply(&mut left.assembled.machine);
                policy.apply(&mut right.assembled.machine);
                *cap
            } else if matches!(action, Some(ReplayAction::Check)) {
                left.assembled.machine.virtual_time()
            } else {
                let mut cap = if campaign.periodic || original.is_some() {
                    a.steps
                        .saturating_add(target.saturating_sub(a.retired))
                        .min(limit)
                } else {
                    limit
                };
                for at in campaign
                    .milestones
                    .iter()
                    .copied()
                    .chain(campaign.inputs.iter().map(|i| i.at))
                    .chain(campaign.events.iter().map(|(at, _)| *at))
                {
                    if at > a.steps {
                        cap = cap.min(at);
                    }
                }
                cap
            };
            if !matches!(action, Some(ReplayAction::Check)) {
                let mut execution = campaign.clone();
                if let Some(ReplayAction::Run { frame_stops, .. }) = &action {
                    execution.frame_stops = *frame_stops;
                }
                stop_a = left.advance(cap, &execution)?;
                stop_b = right.advance(cap, &execution)?;
                if let Some(action) = action {
                    history.push(action);
                    continue;
                }
                history.push(ReplayAction::Run {
                    cap,
                    policy: RunPolicy::capture(&left.assembled.machine),
                    frame_stops: campaign.frame_stops,
                });
            }
            history.push(ReplayAction::Check);
            a = left.checkpoint()?;
            let b = right.checkpoint()?;
            index += 1;
            let difference = a
                .difference(&b)
                .or_else(|| (stop_a != stop_b).then(|| "run/frame stop".into()));
            if let Some(component) = difference {
                let context = format!("checkpoint {index}, {component}; last matching retired={} steps={}; interpreter retired={} CS:EIP={:04x}:{:08x} mode={} paging={}; JIT retired={} CS:EIP={:04x}:{:08x} mode={} paging={}",
                    last.retired, last.steps, a.retired, a.address.0, a.address.1, a.mode, a.paging,
                    b.retired, b.address.0, b.address.1, b.mode, b.paging);
                eprintln!("differential: {context}");
                original.get_or_insert_with(|| context.clone());
                if a.steps.saturating_sub(last.steps) <= 1 {
                    anyhow::bail!(
                        "{}; first differing boundary: {context}",
                        original.unwrap_or_default()
                    );
                }
                // A mismatch may move into a previously matching replay prefix.
                // Discard everything after the last actual matching observation.
                ensure!(cap.saturating_sub(last.steps) > 1 || a.steps <= cap || a.retired != last.retired,
                    "{}; first reachable halted boundary: {context}; virtual clock rounding prevents a smaller window", original.clone().unwrap_or_default());
                prefix = history[..matching_history].to_vec();
                limit = a.steps;
                interval = (a.steps.saturating_sub(last.steps) / 16).max(1);
                break;
            }
            matching_history = history.len();
            last = a.clone();
            if replay.as_slice().is_empty()
                && (a.steps >= limit
                    || !matches!(
                        stop_a.outcome.as_str(),
                        "RetiredCapReached" | "ResetRequested"
                    ))
            {
                ensure!(
                    original.is_none(),
                    "divergence did not reproduce during refinement; original: {}",
                    original.unwrap_or_default()
                );
                ensure!(stop_a.outcome != "execution error", "both engines stopped with an execution error at retired={} CS:EIP={:04x}:{:08x} mode={}; code bytes withheld", a.retired, a.address.0, a.address.1, a.mode);
                return Ok(Summary {
                    control_compiled_retired: Vec::new(),
                    final_state: a.clone(),
                    instructions: a.retired,
                    checkpoints: index,
                    compiled_blocks: right.assembled.machine.cpu().published_compiled_blocks(),
                    compiled_retired: compiled_retired(right.assembled.machine.cpu()),
                    outcome: stop_a.outcome,
                });
            }
        }
    }
}

/// Expensive matrix variants are an explicit host-side campaign selection.
pub fn long_campaign_enabled() -> bool {
    std::env::var_os("UNEMUPC_DIFF_LONG").is_some_and(|value| value == "1")
}

/// Convenience campaign for a configuration with immutable file or inline bases.
pub fn run(config: &MachineConfig, campaign: &Campaign) -> Result<Summary> {
    compare(|engine| Prepared::assemble(config, engine), campaign)
}

/// Retired compiled instructions when the campaign counter feature is enabled.
pub fn compiled_retired(cpu: &cpu::X86JitCpu) -> Option<u64> {
    #[cfg(feature = "jit-counters")]
    {
        Some(cpu.compiled_counters().compiled_retired)
    }
    #[cfg(not(feature = "jit-counters"))]
    {
        let _ = cpu;
        None
    }
}

/// One machine-readable result line per workload, including compiled-block
/// evidence. A matching run with zero publications cannot establish JIT coverage.
pub fn report(name: &str, config: &MachineConfig, interval: u64, limit: u64) -> Result<Summary> {
    let interval = NonZeroU64::new(interval)
        .ok_or_else(|| anyhow::anyhow!("nonzero checkpoint interval required"))?;
    let summary = run(config, &Campaign::new(interval, limit))
        .map_err(|error| anyhow::anyhow!("{name}: {error}"))?;
    let cold = (name == "bochs-window" && summary.instructions == 112)
        || (name.starts_with("v86-") && summary.instructions == 867);
    if cold {
        eprintln!("DIFF_COLD|{name}|fixed-length fixture; compiled execution is not required");
    } else {
        summary.require_compiled()?;
    }
    eprintln!(
        "DIFF_RESULT|{name}|{}|{}|{}|{}|compiled_retired={:?}|controls={:?}",
        summary.instructions,
        summary.checkpoints,
        summary.compiled_blocks,
        summary.outcome,
        summary.compiled_retired,
        summary.control_compiled_retired
    );
    Ok(summary)
}

/// Optional shadow run for the existing private stage runner. The caller records
/// its already scripted events, and samples stage milestones explicitly. Journal
/// seeds are copied before execution so both engines replay the same generations;
/// bases remain immutable and retain their full expected SHA-256 identities.
pub struct LiveComparison {
    shadow: Prepared,
    factory: Box<dyn Fn(CpuEngine) -> Result<Prepared>>,
    config: MachineConfig,
    pictures: BTreeMap<DeviceId, (u64, u64)>,
    campaign: Campaign,
    readonly_media: MediaState,
    last: Option<State>,
    checkpoints: u64,
    policy: Rc<std::cell::Cell<RunPolicy>>,
}

impl LiveComparison {
    pub fn new(
        config: &MachineConfig,
        policy: &assembly::ObservationPolicy,
        scratch: &std::path::Path,
        interval: NonZeroU64,
    ) -> Result<Self> {
        Self::new_inner(config, policy, scratch, interval).map_err(private_error("assembly"))
    }

    fn new_inner(
        config: &MachineConfig,
        policy: &assembly::ObservationPolicy,
        scratch: &std::path::Path,
        interval: NonZeroU64,
    ) -> Result<Self> {
        std::fs::create_dir_all(scratch)?;
        let mut seed = config.clone();
        for (index, drive) in seed.drives.iter_mut().enumerate() {
            if let assembly::WriteMode::Journal { path, .. } = &mut drive.write {
                let target = scratch.join(format!("seed-{index}.journal"));
                if path.exists() {
                    std::fs::copy(&*path, &target)?;
                } else {
                    std::fs::write(&target, [])?;
                }
                *path = target;
            }
        }
        let directory = scratch.to_path_buf();
        let policy = policy.clone();
        let counter = std::cell::Cell::new(0u64);
        let run_policy = Rc::new(std::cell::Cell::new(RunPolicy::default()));
        let policy_for_factory = run_policy.clone();
        let factory = Box::new(move |engine| {
            let result = (|| {
                let run = counter.get();
                counter.set(run + 1);
                let mut config = seed.clone();
                config.cpu.engine = engine;
                for (index, drive) in config.drives.iter_mut().enumerate() {
                    if let assembly::WriteMode::Journal { path, .. } = &mut drive.write {
                        let target = directory.join(format!("run-{run}-{index}.journal"));
                        std::fs::copy(&*path, &target)?;
                        *path = target;
                    }
                }
                let assembled = assembly::assemble_mounted_with_jit(
                    &config,
                    &policy,
                    assembly::AssemblyOptions {
                        allow_unlisted_firmware: true,
                    },
                    Rc::new(machine_file::FileMount::new()),
                    Some(assembly::JitBackendFactory(|| {
                        Box::new(crate::jit_backend())
                    })),
                )?;
                let mut assembled = assembled;
                policy_for_factory.get().apply(&mut assembled.machine);
                Ok(Prepared::new(config, assembled))
            })();
            result.map_err(private_error("replay assembly"))
        });
        let shadow = factory(CpuEngine::Jit)?;
        Ok(Self {
            shadow,
            factory,
            config: config.clone(),
            pictures: BTreeMap::new(),
            campaign: Campaign::new(interval, u64::MAX),
            readonly_media: BTreeMap::new(),
            last: None,
            checkpoints: 0,
            policy: run_policy,
        })
    }

    pub fn event(&mut self, event: ScriptedEvent) -> Result<()> {
        let at = self.shadow.assembled.machine.virtual_time();
        event
            .apply(&mut self.shadow.assembled)
            .map_err(private_error("input"))?;
        self.campaign
            .replay
            .push(ReplayAction::Event(event.clone()));
        self.campaign.events.push((at, event));
        Ok(())
    }

    pub fn run_to(&mut self, primary: &mut AssembledMachine, cap: u64) -> Result<RunOutcome> {
        loop {
            self.sync_policy(primary);
            let retired = primary.machine.cpu().retired();
            let next = (retired / self.campaign.interval.get() + 1)
                .saturating_mul(self.campaign.interval.get());
            let slice = primary
                .machine
                .virtual_time()
                .saturating_add(next.saturating_sub(retired))
                .min(cap);
            self.campaign.replay.push(ReplayAction::Run {
                cap: slice,
                policy: self.policy.get(),
                frame_stops: false,
            });
            let left = primary.machine.run_bounded(Some(slice));
            let right = self.shadow.assembled.machine.run_bounded(Some(slice));
            if format!("{:?}", left.as_ref().map_err(std::mem::discriminant))
                != format!("{:?}", right.as_ref().map_err(std::mem::discriminant))
            {
                self.check(primary, Some("run stop"))?;
            }
            let now_retired = primary.machine.cpu().retired();
            let due = now_retired.is_multiple_of(self.campaign.interval.get())
                && self
                    .last
                    .as_ref()
                    .is_none_or(|last| last.retired != now_retired);
            if due || !matches!(left, Ok(RunOutcome::RetiredCapReached)) {
                self.milestone(primary)?;
            }
            if primary.machine.virtual_time() >= cap
                || !matches!(left, Ok(RunOutcome::RetiredCapReached))
            {
                return left.map_err(|_| {
                    anyhow::anyhow!(
                        "private guest execution stopped with an error; code bytes withheld"
                    )
                });
            }
        }
    }

    pub fn finish(&mut self) -> Result<()> {
        self.shadow
            .assembled
            .finish_persistence()
            .map_err(|_| anyhow::anyhow!("private differential persistence failed"))?;
        Ok(())
    }

    fn sync_policy(&mut self, primary: &AssembledMachine) {
        let policy = RunPolicy::capture(&primary.machine);
        self.policy.set(policy);
        policy.apply(&mut self.shadow.assembled.machine);
    }

    pub fn milestone(&mut self, primary: &mut AssembledMachine) -> Result<()> {
        self.sync_policy(primary);
        self.check(primary, None)
    }

    fn check(&mut self, primary: &mut AssembledMachine, forced: Option<&str>) -> Result<()> {
        self.campaign.replay.push(ReplayAction::Check);
        let left = checkpoint(
            primary,
            &self.config,
            &mut self.pictures,
            &mut self.readonly_media,
        )
        .map_err(private_error("observation"))?;
        let right = self
            .shadow
            .checkpoint()
            .map_err(private_error("observation"))?;
        self.checkpoints += 1;
        if let Some(component) = left
            .difference(&right)
            .or_else(|| forced.map(str::to_string))
        {
            eprintln!("private differential: checkpoint {}, {}; last matching retired={}; interpreter retired={} CS:EIP={:04x}:{:08x} mode={} paging={}; JIT retired={} CS:EIP={:04x}:{:08x} mode={} paging={}", self.checkpoints, component, self.last.as_ref().map_or(0, |s| s.retired), left.retired, left.address.0, left.address.1, left.mode, left.paging, right.retired, right.address.0, right.address.1, right.mode, right.paging);
            self.campaign.limit = left.steps;
            compare(&self.factory, &self.campaign).map_err(private_error("refinement"))?;
            anyhow::bail!("private engine mismatch did not reproduce; original component={component}, retired={}", left.retired);
        }
        eprintln!(
            "DIFF_PRIVATE|{}|{}|{}",
            left.retired,
            self.checkpoints,
            self.shadow
                .assembled
                .machine
                .cpu()
                .published_compiled_blocks()
        );
        self.campaign.milestones.push(left.steps);
        self.last = Some(left);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use device::{Device, DeviceError, NextEvent, VClock};

    struct ReadValue(u32);
    impl Device for ReadValue {
        fn name(&self) -> &'static str {
            "differential-read-probe"
        }
        fn port_read(&mut self, _: u16, _: u8) -> Result<u32, DeviceError> {
            Ok(self.0)
        }
        fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), DeviceError> {
            Ok(())
        }
        fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, DeviceError> {
            Ok(0)
        }
        fn mmio_write(&mut self, _: u64, _: u8, _: u64) -> Result<(), DeviceError> {
            Ok(())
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

    fn config() -> MachineConfig {
        let mut rom = vec![0xf4; 0x20000];
        rom[0x1fff0..0x1fff5].copy_from_slice(&[0xea, 0, 0, 0, 0xf0]);
        let mut program = vec![0xfa];
        program.extend_from_slice(&[0x90; 30]);
        program.extend_from_slice(&[0xba, 0xf8, 3, 0xec, 0xf4]);
        rom[0x10000..0x10000 + program.len()].copy_from_slice(&program);
        let mut config = assembly::bios(rom, None);
        let uart = config
            .devices
            .iter()
            .find(|d| d.id == DeviceId::Uart)
            .unwrap()
            .clone();
        config.images[0].base = 0xe0000;
        config.board = assembly::BoardModel::Generic486Isa;
        config.cpu.chip = assembly::CpuChip::I80486Dx;
        config.cpu.fpu = assembly::FpuChip::Integrated;
        config.clock = config.board.default_clock();
        config.devices = config.board.motherboard_devices();
        config.devices.push(uart);
        config.drives.clear();
        config.memory.ram = vec![
            assembly::RamRegion::new(0, 0xa0000),
            assembly::RamRegion::new(0xc0000, 0x40000),
        ];
        config.memory.mmio.clear();
        config
    }

    #[test]
    fn comparison_covers_registers_ram_devices_clocks_and_pictures() {
        let config = config();
        let mut prepared = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        let state = prepared.checkpoint().unwrap();
        let mut changed = state.clone();
        changed.registers[0].1.push('1');
        assert_eq!(state.difference(&changed).as_deref(), Some("CPU gpr"));
        changed = state.clone();
        changed.retired += 1;
        assert_eq!(state.difference(&changed).as_deref(), Some("retired count"));
        changed = state.clone();
        changed.clock += 1;
        assert_eq!(state.difference(&changed).as_deref(), Some("virtual clock"));
        changed = state.clone();
        changed.ram[0].2[0] ^= 1;
        assert_eq!(state.difference(&changed).as_deref(), Some("RAM hash"));
        changed = state.clone();
        changed.devices[0].2.push(1);
        assert!(state.difference(&changed).unwrap().starts_with("device 0"));
        changed = state.clone();
        changed.pictures.insert(DeviceId::Vga, (1, 0));
        assert_eq!(
            state.difference(&changed).as_deref(),
            Some("display picture serial/hash")
        );
        assert!(state.difference(&prepared.checkpoint().unwrap()).is_none());
    }

    #[test]
    fn wrong_port_value_is_narrowed_to_its_first_instruction_without_code_bytes() {
        let mut probe = testkit::MockBus::new(Box::new(ReadValue(7)));
        assert_eq!(probe.port_read(0x3f8, 1).unwrap(), 7);
        let config = config();
        let failure = compare(
            |engine| {
                let mut prepared = Prepared::assemble(&config, engine)?;
                let index = prepared.assembled.device_index[&DeviceId::Uart];
                *prepared
                    .assembled
                    .machine
                    .bus_mut()
                    .device_mut(index)
                    .unwrap() = Box::new(ReadValue(u32::from(engine == CpuEngine::Jit)));
                Ok(prepared)
            },
            &Campaign::new(NonZeroU64::new(100).unwrap(), 100),
        )
        .unwrap_err()
        .to_string();
        assert!(failure.contains("CPU gpr"), "{failure}");
        assert!(failure.contains("last matching retired=33"), "{failure}");
        assert!(
            failure.contains("retired=34 CS:EIP=f000:00000023 mode=real"),
            "{failure}"
        );
        assert!(!failure.contains("bytes"), "{failure}");
    }

    #[test]
    fn equal_engines_are_checked_at_exact_retired_milestones() {
        let mut campaign = Campaign::new(NonZeroU64::new(7).unwrap(), 100);
        campaign.milestones.push(3);
        let result = run(&config(), &campaign).unwrap();
        assert_eq!(result.instructions, 35);
        assert_eq!(result.checkpoints, 7);
        assert_eq!(result.outcome, "Halted");
    }
    #[test]
    fn ram_observation_includes_cpu_backed_device_memory_outside_system_ram() {
        let mut config = config();
        let vbe = assembly::BochsVbeCfg { memory_mib: 4 };
        config.devices.push(assembly::DeviceConfig::new(
            DeviceId::Vga,
            assembly::DeviceKind::BochsVbe(vbe),
            assembly::BochsVbeCfg::port_windows(),
        ));
        config
            .memory
            .mmio
            .push(assembly::MmioWindow::new(0xa0000, 0x20000, DeviceId::Vga));
        let mut prepared = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        let state = prepared.checkpoint().unwrap();
        assert!(state
            .ram
            .iter()
            .any(|(base, size, _)| *base == devices::bochs_vbe::LFB_BASE && *size == 4 << 20));
    }

    #[test]
    fn clocked_frames_partition_a_long_retired_interval() {
        let mut config = config();
        let assembly::ImageSource::Inline(rom) = &mut config.images[0].source else {
            panic!("inline fixture");
        };
        rom[0x10000..0x10003].copy_from_slice(&[0xfa, 0xeb, 0xfe]);
        config.clock.retired_per_pit_clock = 1;
        config.clock.retired_per_pit_clock_denominator = 1;
        config.devices.push(assembly::DeviceConfig::new(
            DeviceId::Vga,
            assembly::DeviceKind::VgaRegisters(assembly::VgaCfg {}),
            assembly::VgaCfg::port_windows(),
        ));
        config
            .memory
            .mmio
            .push(assembly::MmioWindow::new(0xa0000, 0x20000, DeviceId::Vga));
        let result = run(
            &config,
            &Campaign::new(NonZeroU64::new(1_000_000).unwrap(), 100_000),
        )
        .unwrap();
        assert!(
            result.checkpoints > 1,
            "frame stops must add checkpoints between periodic checks"
        );
        assert_eq!(result.instructions, 100_000);
    }

    #[test]
    fn scripted_keyboard_input_adds_an_identical_virtual_boundary() {
        let mut campaign = Campaign::new(NonZeroU64::new(100).unwrap(), 100);
        campaign.inputs.push(Input {
            at: 5,
            scancodes: vec![0x1e, 0x9e],
        });
        let result = run(&config(), &campaign).unwrap();
        assert_eq!(result.instructions, 35);
        assert_eq!(result.checkpoints, 2);
        campaign.inputs[0].at = 4;
        for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
            let mut prepared = Prepared::assemble(&config(), engine).unwrap();
            prepared.advance(5, &campaign).unwrap();
            assert_eq!(
                prepared
                    .assembled
                    .machine
                    .bus_mut()
                    .port_read(0x64, 1)
                    .unwrap()
                    & 1,
                0,
                "input must wait for its boundary"
            );
            prepared.advance(100, &campaign).unwrap();
            assert_eq!(
                prepared
                    .assembled
                    .machine
                    .bus_mut()
                    .port_read(0x60, 1)
                    .unwrap(),
                0x1e
            );
        }
    }

    #[test]
    fn private_companion_runs_synthetic_input_and_milestones_without_private_media() {
        let config = config();
        let temp = machine_file::test_support::TempDir::new("differential-companion");
        let mut primary = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        let mut comparison = LiveComparison::new(
            &config,
            &Default::default(),
            temp.path(),
            NonZeroU64::new(7).unwrap(),
        )
        .unwrap();
        comparison.milestone(&mut primary.assembled).unwrap();
        comparison.run_to(&mut primary.assembled, 5).unwrap();
        let keyboard = primary.assembled.device_index[&DeviceId::Keyboard];
        let event = ScriptedEvent::Keys {
            device: keyboard,
            bytes: vec![0x1e, 0x9e],
        };
        event.apply(&mut primary.assembled).unwrap();
        comparison.event(event).unwrap();
        assert_eq!(
            primary
                .assembled
                .machine
                .bus_mut()
                .port_read(0x60, 1)
                .unwrap(),
            0x1e
        );
        assert_eq!(
            comparison
                .shadow
                .assembled
                .machine
                .bus_mut()
                .port_read(0x60, 1)
                .unwrap(),
            0x1e
        );
        comparison.run_to(&mut primary.assembled, 100).unwrap();
        comparison.milestone(&mut primary.assembled).unwrap();
        for retired in [7, 14, 21, 28, 35] {
            assert!(comparison.campaign.milestones.contains(&retired));
        }
    }
    #[test]
    fn private_halt_policy_waits_for_a_later_timer_irq_and_replays_every_slice() {
        let mut config = config();
        let assembly::ImageSource::Inline(rom) = &mut config.images[0].source else {
            panic!("inline ROM")
        };
        let program = [
            0xfa, 0x31, 0xc0, 0x8e, 0xd0, 0xbc, 0x00, 0x80, 0xfb, 0xf4, 0xb8, 0x34, 0x12, 0xfa,
            0xf4,
        ];
        rom[0x10000..0x10000 + program.len()].copy_from_slice(&program);
        rom[0x10100..0x10108].copy_from_slice(&[0xbb, 0xef, 0xbe, 0xb0, 0x20, 0xe6, 0x20, 0xcf]);
        config.devices.push(assembly::DeviceConfig::new(
            DeviceId::Vga,
            assembly::DeviceKind::VgaRegisters(assembly::VgaCfg {}),
            assembly::VgaCfg::port_windows(),
        ));
        config
            .memory
            .mmio
            .push(assembly::MmioWindow::new(0xa0000, 0x20000, DeviceId::Vga));
        config.images.push(assembly::LoadImage {
            base: 0x80,
            source: assembly::ImageSource::Inline(vec![0, 1, 0, 0xf0]),
            kind: assembly::ImageKind::RamLoad,
            provides: vec![],
        });
        let temp = machine_file::test_support::TempDir::new("differential-halt");
        let mut primary = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        primary.assembled.machine.set_idle_limit(Some(u64::MAX));
        primary.assembled.machine = primary
            .assembled
            .machine
            .with_step_limit(NonZeroU64::new(13).unwrap())
            .with_scheduler_engine(machine::SchedulerEngine::PerClock);
        primary.assembled.machine.set_in_process_devices(false);
        let mut comparison = LiveComparison::new(
            &config,
            &assembly::ObservationPolicy {
                routes: vec![assembly::ObservationRequest {
                    device: DeviceId::Vga,
                    output: OutputKind::TextScanout,
                    byte_limit: 0,
                }],
                ..Default::default()
            },
            temp.path(),
            NonZeroU64::new(10_000).unwrap(),
        )
        .unwrap();
        comparison.milestone(&mut primary.assembled).unwrap();
        for (port, value) in [
            (0x20, 0x11),
            (0x21, 0x20),
            (0x21, 4),
            (0x21, 1),
            (0x21, 0xfe),
            (0x43, 0x34),
            (0x40, 0xa0),
            (0x40, 0x0f),
        ] {
            let event = ScriptedEvent::PortWrite {
                port,
                size: 1,
                value,
            };
            event.apply(&mut primary.assembled).unwrap();
            comparison.event(event).unwrap();
        }
        assert_eq!(
            comparison.run_to(&mut primary.assembled, 100).unwrap(),
            RunOutcome::RetiredCapReached
        );
        assert!(primary.assembled.machine.halted());
        assert_eq!(primary.assembled.machine.cpu().reg(cpu::CpuReg::Rbx), 0);
        comparison.run_to(&mut primary.assembled, 101).unwrap();
        comparison.run_to(&mut primary.assembled, 200_000).unwrap();
        comparison.milestone(&mut primary.assembled).unwrap();
        assert_eq!(
            primary.assembled.machine.cpu().reg(cpu::CpuReg::Rbx),
            0xbeef
        );
        assert_eq!(
            primary.assembled.machine.cpu().reg(cpu::CpuReg::Rax),
            0x1234
        );
        let replayed = compare_schedule(
            &comparison.factory,
            &Campaign {
                limit: primary.assembled.machine.virtual_time(),
                ..comparison.campaign.clone()
            },
        )
        .unwrap();
        assert!(
            final_difference(comparison.last.as_ref().unwrap(), &replayed.final_state).is_none()
        );
        assert_eq!(replayed.checkpoints, comparison.checkpoints);
        let replay = (comparison.factory)(CpuEngine::Jit).unwrap();
        assert_eq!(replay.assembled.machine.idle_limit(), Some(u64::MAX));
        assert_eq!(replay.assembled.machine.step_limit().get(), 13);
        assert_eq!(
            replay.assembled.machine.scheduler_engine(),
            machine::SchedulerEngine::PerClock
        );
        assert!(!replay.assembled.machine.in_process_devices());
        assert!(comparison.campaign.replay.iter().any(|a| matches!(
            a,
            ReplayAction::Run {
                cap: 101,
                frame_stops: false,
                ..
            }
        )));
    }

    struct TwoReads {
        reads: u8,
        early: u32,
        late: u32,
    }
    impl Device for TwoReads {
        fn name(&self) -> &'static str {
            "differential-two-reads"
        }
        fn port_read(&mut self, _: u16, _: u8) -> Result<u32, DeviceError> {
            self.reads += 1;
            Ok(if self.reads == 1 {
                self.early
            } else {
                self.late
            })
        }
        fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), DeviceError> {
            Ok(())
        }
        fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, DeviceError> {
            Ok(0)
        }
        fn mmio_write(&mut self, _: u64, _: u8, _: u64) -> Result<(), DeviceError> {
            Ok(())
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

    #[test]
    fn narrowing_reopens_a_wide_prefix_even_after_the_interval_reaches_one() {
        let mut config = config();
        let assembly::ImageSource::Inline(rom) = &mut config.images[0].source else {
            panic!("inline ROM")
        };
        rom[0x10023..0x10087].fill(0x90);
        rom[0x10087..0x10089].copy_from_slice(&[0xec, 0xf4]);
        let constructed = std::cell::Cell::new(0);
        let error = compare(
            |engine| {
                let round = constructed.get() / 2;
                constructed.set(constructed.get() + 1);
                let mut prepared = Prepared::assemble(&config, engine)?;
                let index = prepared.assembled.device_index[&DeviceId::Uart];
                *prepared
                    .assembled
                    .machine
                    .bus_mut()
                    .device_mut(index)
                    .unwrap() = Box::new(TwoReads {
                    reads: 0,
                    early: u32::from(round >= 2 && engine == CpuEngine::Jit),
                    late: u32::from(engine == CpuEngine::Jit),
                });
                Ok(prepared)
            },
            &Campaign::new(NonZeroU64::new(100).unwrap(), 300),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error
                .split("first differing boundary:")
                .nth(1)
                .unwrap()
                .contains("retired=34 CS:EIP=f000:00000023"),
            "{error}"
        );
    }

    #[test]
    fn media_fingerprints_include_completed_ata_sectors_before_command_submission() {
        let config = config();
        let mut prepared = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        let geometry = devices::AtaGeometry::new(1, 1, 4).unwrap();
        let drive = devices::AtaDrive::new(geometry, vec![0; 4 * 512]).unwrap();
        let mut bus = testkit::MockBus::new(Box::new(
            devices::Ata::with_drives([Some(drive), None]).unwrap(),
        ));
        for (offset, value) in [(6, 0xe0), (2, 2), (3, 1), (4, 0), (5, 0), (7, 0x30)] {
            bus.port_write(0x1f0 + offset, 1, value).unwrap();
        }
        for _ in 0..256 {
            bus.port_write(0x1f0, 2, 0x5555).unwrap();
        }
        bus.port_write(0x1f0, 2, 0x1234).unwrap();
        let ata = bus
            .device()
            .as_any()
            .unwrap()
            .downcast_ref::<devices::Ata>()
            .unwrap();
        assert_eq!(ata.drive(0).unwrap().read_sector(1), [0x55; 512]);
        assert_eq!(ata.drive(0).unwrap().read_sector(2), [0; 512]);
        let index = prepared.assembled.device_index[&DeviceId::Uart];
        let mut controller = devices::Ata::with_drives([
            Some(devices::AtaDrive::new(geometry, vec![0; 4 * 512]).unwrap()),
            None,
        ])
        .unwrap();
        let initial = controller.save();
        for (offset, value) in [(6, 0xe0), (2, 1), (3, 1), (4, 0), (5, 0), (7, 0x30)] {
            controller.port_write(0x1f0 + offset, 1, value).unwrap();
        }
        for _ in 0..256 {
            controller.port_write(0x1f0, 2, 0x5555).unwrap();
        }
        controller.restore(&initial).unwrap();
        *prepared
            .assembled
            .machine
            .bus_mut()
            .device_mut(index)
            .unwrap() = Box::new(controller);
        let written = prepared.checkpoint().unwrap();
        let clean = devices::Ata::with_drives([
            Some(devices::AtaDrive::new(geometry, vec![0; 4 * 512]).unwrap()),
            None,
        ])
        .unwrap();
        *prepared
            .assembled
            .machine
            .bus_mut()
            .device_mut(index)
            .unwrap() = Box::new(clean);
        let before = prepared.checkpoint().unwrap();
        assert!(written.devices == before.devices);
        assert_eq!(
            before.difference(&written).unwrap(),
            format!("media device {index} unit 0 medium 0 sector 1")
        );
    }

    #[test]
    fn private_errors_drop_paths_and_keep_only_a_category() {
        let safe = private_error("replay assembly")(anyhow::anyhow!(
            "image read failed: /example/private/media.img"
        ));
        assert_eq!(
            safe.to_string(),
            "private differential replay assembly failed"
        );
        let temp = machine_file::test_support::TempDir::new("differential-error");
        let mut config = config();
        config.images[0].source = assembly::ImageSource::File(temp.path().join("missing.img"));
        let error = LiveComparison::new(&config, &Default::default(), temp.path(), NonZeroU64::MIN)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "private differential assembly failed");
        assert!(!format!("{error:?}").contains(temp.path().to_str().unwrap()));
    }

    #[test]
    fn media_fingerprints_cover_floppy_catalogues_and_secondary_drives() {
        let config = config();
        let mut prepared = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        let make = |changed| {
            let geometry = devices::FloppyGeometry::DD360;
            let mut media = device::InMemoryMedia::new(
                vec![0; geometry.image_bytes()],
                geometry.sector_count(),
                false,
            );
            if changed {
                device::SectorMedia::write_batch(
                    &mut media,
                    &[device::SectorWrite {
                        lba: 17,
                        bytes: [0x33; 512],
                    }],
                );
            }
            devices::Drive::with_media(geometry, Box::new(media))
        };
        let index = prepared.assembled.device_index[&DeviceId::Uart];
        let clean = devices::Upd765::with_drives([None, Some(make(false)), None, None]);
        let bus = testkit::MockBus::new(Box::new(clean));
        assert_eq!(
            bus.device()
                .as_any()
                .unwrap()
                .downcast_ref::<devices::Upd765>()
                .unwrap()
                .catalogue(1)
                .next()
                .unwrap()
                .read_sector(17),
            [0; 512]
        );
        *prepared
            .assembled
            .machine
            .bus_mut()
            .device_mut(index)
            .unwrap() = Box::new(devices::Upd765::with_drives([
            None,
            Some(make(false)),
            None,
            None,
        ]));
        let before = prepared.checkpoint().unwrap();
        *prepared
            .assembled
            .machine
            .bus_mut()
            .device_mut(index)
            .unwrap() = Box::new(devices::Upd765::with_drives([
            None,
            Some(make(true)),
            None,
            None,
        ]));
        let after = prepared.checkpoint().unwrap();
        assert!(before.devices == after.devices);
        assert_eq!(
            before.difference(&after).unwrap(),
            format!("media device {index} unit 1 medium 0 sector 17")
        );
    }

    struct OnSave(std::cell::Cell<u32>);
    impl Device for OnSave {
        fn name(&self) -> &'static str {
            "differential-observation-probe"
        }
        fn port_read(&mut self, _: u16, _: u8) -> Result<u32, DeviceError> {
            Ok(self.0.get())
        }
        fn port_write(&mut self, _: u16, _: u8, _: u32) -> Result<(), DeviceError> {
            Ok(())
        }
        fn mmio_read(&mut self, _: u64, _: u8) -> Result<u64, DeviceError> {
            Ok(0)
        }
        fn mmio_write(&mut self, _: u64, _: u8, _: u64) -> Result<(), DeviceError> {
            Ok(())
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
            self.0.set(self.0.get() + 1);
            Vec::new()
        }
        fn restore(&mut self, _: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }
    }

    #[test]
    fn control_runs_detect_a_checkpoint_dependent_final_result() {
        let config = config();
        let failure = compare(
            |engine| {
                let mut prepared = Prepared::assemble(&config, engine)?;
                let index = prepared.assembled.device_index[&DeviceId::Uart];
                *prepared
                    .assembled
                    .machine
                    .bus_mut()
                    .device_mut(index)
                    .unwrap() = Box::new(OnSave(std::cell::Cell::new(0)));
                Ok(prepared)
            },
            &Campaign::new(NonZeroU64::new(7).unwrap(), 100),
        )
        .unwrap_err()
        .to_string();
        assert!(
            failure.contains("final state differs without periodic/frame checkpoints: CPU gpr"),
            "{failure}"
        );
    }
    #[test]
    fn immutable_fixed_media_are_fully_fingerprinted_once_per_mount() {
        struct ReadOnly(std::rc::Rc<std::cell::Cell<u64>>);
        impl device::SectorMedia for ReadOnly {
            fn sector_count(&self) -> u64 {
                4
            }
            fn read_sector(&self, _: u64) -> [u8; 512] {
                self.0.set(self.0.get() + 1);
                [0; 512]
            }
            fn write_batch(&mut self, _: &[device::SectorWrite]) {
                panic!("read-only writes")
            }
            fn write_protected(&self) -> bool {
                true
            }
        }
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let geometry = devices::AtaGeometry::new(1, 1, 4).unwrap();
        let drive =
            devices::AtaDrive::with_media(geometry, 4, Box::new(ReadOnly(reads.clone()))).unwrap();
        let config = config();
        let mut prepared = Prepared::assemble(&config, CpuEngine::Interpreter).unwrap();
        let index = prepared.assembled.device_index[&DeviceId::Uart];
        *prepared
            .assembled
            .machine
            .bus_mut()
            .device_mut(index)
            .unwrap() = Box::new(devices::Ata::with_drives([Some(drive), None]).unwrap());
        let first = prepared.checkpoint().unwrap();
        assert_eq!(reads.get(), 4);
        let second = prepared.checkpoint().unwrap();
        assert!(first.difference(&second).is_none());
        assert_eq!(reads.get(), 4);
        assert_eq!(first.sectors[&(index, 0, 0)].len(), 4);
    }
}

#[cfg(test)]
#[path = "differential_media_tests.rs"]
mod media_tests;
