// SPDX-License-Identifier: AGPL-3.0-or-later
//! Project-owned segmented firmware for debugger protocol tests; Intel 80386
//! PRM §5.1; see `backlog/docs/design/debugger.md` §11.
use assembly::{AssemblyOptions, BoardModel, CpuChip, FpuChip, RamRegion};
pub fn rig() -> assembly::AssembledMachine {
    let mut rom = vec![0x90; 131072];
    rom[0x1fff0..0x1fff5].copy_from_slice(&[0xea, 0x00, 0x01, 0x00, 0xf0]);
    rom[0x10100..0x10108].copy_from_slice(&[0xfa, 0xb8, 0x34, 0x12, 0x90, 0x90, 0xeb, 0xfd]);
    assemble_rom(rom, 1)
}

pub fn assemble_rom(rom: Vec<u8>, at: u64) -> assembly::AssembledMachine {
    let mut config = assembly::bios(rom, None);
    let uart = config
        .devices
        .iter()
        .find(|device| device.id == assembly::DeviceId::Uart)
        .unwrap()
        .clone();
    config.images[0].base = 0xe0000;
    config.board = BoardModel::Generic486Isa;
    config.clock = config.board.default_clock();
    config.cpu.chip = CpuChip::I80486Dx;
    config.cpu.fpu = FpuChip::Integrated;
    config.devices = config.board.motherboard_devices();
    config.devices.push(uart);
    config.drives.clear();
    config.memory.address_space_bytes = 0x1000000;
    config.memory.mmio.clear();
    config.memory.ram = vec![
        RamRegion::new(0, 0xa0000),
        RamRegion::new(0xc0000, 0x40000),
        RamRegion::new(0x100000, 15 << 20),
    ];
    let mut rig = assembly::assemble_with_options(
        &config,
        AssemblyOptions {
            allow_unlisted_firmware: true,
        },
    )
    .unwrap();
    rig.machine.run_bounded(Some(at)).unwrap();
    rig
}
