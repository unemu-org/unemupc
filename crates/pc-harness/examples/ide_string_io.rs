// SPDX-License-Identifier: AGPL-3.0-or-later
//! Project-owned protected-mode ATA bulk I/O A/B probe. ATA-2 §§8.3–8.4
//! and Intel 80386 Programmer's Reference Manual, REP INS/OUTS.
//! See `backlog/docs/design/scheduler.md` §Bulk string port transfers.

use assembly::*;
use cpu::Cpu;
use machine::RunOutcome;
use sha2::{Digest, Sha256};
use std::rc::Rc;
#[path = "../tests/support/speed.rs"]
mod speed;

pub const BYTES: usize = 4 * 1024 * 1024;

pub fn rig(engine: CpuEngine, chunked: bool, base: u16) -> AssembledMachine {
    rig_sectors(engine, chunked, base, 8192)
}

pub fn rig_sectors(engine: CpuEngine, chunked: bool, base: u16, sectors: u32) -> AssembledMachine {
    let mut rom = include_bytes!("../../../tools/ide-string/rep-insw.bin").to_vec();
    for i in 0..rom.len() - 6 {
        if rom[i..i + 6] == [0x81, 0xFB, 0, 0x20, 0, 0] {
            rom[i + 2..i + 6].copy_from_slice(&sectors.to_le_bytes());
        }
    }
    if base == 0x170 {
        // Every MOV DX,1Fx immediate in the project-owned fixture has a
        // unique three-byte encoding; the secondary channel uses 17xh.
        for i in 0..rom.len() - 3 {
            if rom[i] == 0x66 && rom[i + 1] == 0xBA && rom[i + 3] == 1 {
                rom[i + 2] -= 0x80;
            }
        }
    }
    let mut config = speed::board(&rom, BoardModel::Generic486Isa);
    config.cpu.engine = engine;
    config.images[0].provides = vec![FirmwareService::FixedDisk];
    let ide = IdeCfg {
        model: AtaControllerModel::Ata,
        base,
        control: base + 0x206,
    };
    config.devices.push(
        DeviceConfig::new(DeviceId::Ide, DeviceKind::Ide(ide), ide.port_windows())
            .with_irq(ide.irq()),
    );
    let geometry = HardDiskGeometry {
        cylinders: 128,
        heads: 4,
        sectors_per_track: 16,
        bytes_per_sector: 512,
    };
    let image: Vec<u8> = (0..BYTES)
        .map(|i| (i as u8).wrapping_add((i >> 9) as u8))
        .collect();
    let hash: [u8; 32] = Sha256::digest(&image).into();
    config.drives.push(DriveConfig {
        media: None,
        controller: DeviceId::Ide,
        unit: 0,
        kind: DriveKind::HardDisk { geometry },
        image: ImageSource::Inline(image),
        expected_sha256: Some(hash),
        write: WriteMode::Volatile,
    });
    let rig = assemble_mounted_with_jit(
        &config,
        &ObservationPolicy::default(),
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
        Rc::new(InlineMount),
        Some(JitBackendFactory(|| Box::new(pc_harness::jit_backend()))),
    )
    .unwrap();
    rig.machine.cpu().set_string_io_enabled(chunked);
    rig
}

pub fn verify_data(rig: &AssembledMachine) {
    assert!(rig
        .machine
        .cpu()
        .diagnostic_state()
        .system
        .unwrap()
        .protected());
    let mut ram = vec![0; BYTES];
    rig.machine.cpu().read_mem(0x100000, &mut ram).unwrap();
    for (i, &byte) in ram.iter().enumerate() {
        assert_eq!(byte, (i as u8).wrapping_add((i >> 9) as u8), "byte {i}");
    }
}

/// Stable guest state, including all RAM, CPU registers, virtual clocks,
/// mounted disk content and every settled device snapshot.
pub fn fingerprint(rig: &mut AssembledMachine) -> String {
    rig.machine.bus_mut().settle();
    let cpu = rig.machine.cpu();
    let mut ram = vec![0; BYTES];
    cpu.read_mem(0x100000, &mut ram).unwrap();
    let data_hash = Sha256::digest(&ram);
    let mut all_ram = vec![0; 0xA0000];
    cpu.read_mem(0, &mut all_ram).unwrap();
    let mut memory_hash = Sha256::new();
    memory_hash.update(&all_ram);
    for (base, len) in [(0xC0000, 0x40000), (0x100000, 15 << 20)] {
        all_ram.resize(len, 0);
        cpu.read_mem(base, &mut all_ram).unwrap();
        memory_hash.update(&all_ram);
    }
    let memory = memory_hash.finalize();
    let registers = cpu.comparison_registers();
    let diagnostic = cpu.diagnostic_state();
    let retired = cpu.retired();
    let steps = cpu.completed_steps();
    let virtual_time = rig.machine.virtual_time();
    let clock = rig.machine.clock();
    let mut state = Sha256::new();
    for &index in rig.device_index.values() {
        state.update(rig.machine.bus().device(index).unwrap().save());
    }
    let disk = rig
        .machine
        .bus_mut()
        .device_mut(rig.device_index[&DeviceId::Ide])
        .unwrap()
        .as_any_mut()
        .unwrap()
        .downcast_mut::<devices::Ata>()
        .unwrap()
        .drive(0)
        .unwrap()
        .image();
    let disk_hash = Sha256::digest(&disk);
    format!("retired={retired} steps={steps} virtual_time={virtual_time} clock={clock:?} cpu={diagnostic:?} registers={registers:?} ram={data_hash:x} memory={memory:x} disk={disk_hash:x} devices={:x}", state.finalize())
}

#[cfg(feature = "host-profile")]
#[derive(Default)]
struct Calls {
    ports: std::cell::Cell<u64>,
    data: std::cell::Cell<u64>,
}

#[cfg(feature = "host-profile")]
impl device::profile::HostProfiler for Calls {
    fn enter(&self, _: device::profile::ProfilePhase) {}
    fn leave(&self, _: device::profile::ProfilePhase) {}
    fn cpu_run(&self, _: u64, _: u64, _: u64, _: device::profile::ProfileExit) {}
    fn event(&self, _: device::profile::ProfileEvent) {}
    fn access(&self, space: device::profile::ProfileSpace, address: u64, _: bool) {
        if space == device::profile::ProfileSpace::Port {
            self.ports.set(self.ports.get() + 1);
            if address == 0x1F0 {
                self.data.set(self.data.get() + 1);
            }
        }
    }
}

/// Darwin libproc's rusage_info_v4 exposes process-wide retired host
/// instructions without the sysctl required by the command-line time tool.
#[cfg(target_os = "macos")]
fn host_instructions() -> Option<u64> {
    // Darwin sys/resource.h: a UUID followed by 35 u64 counters; the 30th
    // is ri_instructions. The v4 layout is fixed at 296 bytes.
    #[repr(C)]
    struct RusageV4 {
        uuid: [u8; 16],
        counters: [u64; 35],
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
    }
    let mut usage = RusageV4 {
        uuid: [0; 16],
        counters: [0; 35],
    };
    // SAFETY: the aligned writable buffer has the complete v4 ABI layout.
    // Only this host process is queried; no guest pointer is passed to libc.
    let result = unsafe {
        proc_pid_rusage(
            std::process::id() as i32,
            4,
            std::ptr::from_mut(&mut usage).cast(),
        )
    };
    (result == 0).then_some(usage.counters[29])
}

#[cfg(not(target_os = "macos"))]
fn host_instructions() -> Option<u64> {
    None
}

fn main() {
    let engine = match std::env::args().nth(1).as_deref() {
        Some("interp") => CpuEngine::Interpreter,
        _ => CpuEngine::Jit,
    };
    let chunked = std::env::var_os("UNEMUPC_DISABLE_STRING_IO").is_none();
    let mut rig = rig(engine, chunked, 0x1F0);
    #[cfg(feature = "host-profile")]
    let calls = {
        let calls = Rc::new(Calls::default());
        rig.machine
            .bus_mut()
            .set_profile(device::profile::ProfileHook::new(calls.clone()));
        calls
    };
    let before = host_instructions();
    assert_eq!(
        rig.machine.run_bounded(Some(3_000_000)).unwrap(),
        RunOutcome::Halted
    );
    if let (Some(before), Some(after)) = (before, host_instructions()) {
        println!("host_instructions={}", after - before);
    }
    #[cfg(feature = "host-profile")]
    println!(
        "device_handler_calls={} data_handler_calls={}",
        calls.ports.get(),
        calls.data.get()
    );
    #[cfg(feature = "jit-counters")]
    println!("compiled={:?}", rig.machine.cpu().compiled_counters());
    verify_data(&rig);
    let counts = rig.machine.served_accesses();
    let strings = rig.machine.string_accesses();
    println!("{}", fingerprint(&mut rig));
    println!("engine={engine:?} chunked={chunked} read_bytes={BYTES} handler_calls={} string_calls={} string_elements={} port_elements={}", counts.ports - strings.elements + strings.calls, strings.calls, strings.elements, counts.ports);
}
