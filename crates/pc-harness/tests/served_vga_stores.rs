// SPDX-License-Identifier: AGPL-3.0-or-later
//! Project-owned mode-Y stores compared across CPU engines and serving policy.
//! IBM VGA Technical Reference, Sequencer Map Mask and Graphics Controller
//! Read Map Select define the per-plane checks. See
//! `backlog/docs/design/scheduler.md` §Served VGA stores.

#[allow(dead_code)]
#[path = "../examples/served_vga_stores.rs"]
mod probe;

use assembly::{CpuEngine, DeviceId};
use cpu::Cpu;
use machine::RunOutcome;

#[test]
fn unchained_byte_and_word_stores_match_returned_accesses_and_both_engines() {
    let mut reference = None;
    for engine in [CpuEngine::Interpreter, CpuEngine::Jit] {
        for serving in [false, true] {
            let mut rig = probe::rig(engine, 4);
            rig.machine.set_in_process_devices(serving);
            assert_eq!(
                rig.machine.run_bounded(Some(1_000_000)).unwrap(),
                RunOutcome::Halted
            );
            rig.machine.bus_mut().settle();
            let index = rig.device_index[&DeviceId::Vga];
            let result = (
                rig.machine.cpu().retired(),
                rig.machine.cpu().diagnostic_state(),
                rig.machine.virtual_time(),
                rig.machine.clock(),
                rig.machine.bus().device(index).unwrap().save(),
            );
            if let Some(expected) = &reference {
                assert_eq!(&result, expected, "{engine:?} serving={serving}");
            } else {
                reference = Some(result);
            }
            for plane in 0..4 {
                let bus = rig.machine.bus_mut();
                bus.port_write(0x3CE, 2, (plane << 8) | 4).unwrap();
                assert_eq!(
                    bus.mmio_read(0xA0000, 4).unwrap(),
                    0xA55A_005A,
                    "{engine:?} plane={plane}"
                );
                assert_eq!(
                    bus.mmio_read(0xAFFFC, 4).unwrap(),
                    0xA55A_005A,
                    "{engine:?} plane={plane}"
                );
            }
            if serving {
                assert!(rig.machine.served_accesses().plain_mmio > 100_000);
            } else {
                assert_eq!(rig.machine.served_accesses().mmio, 0);
            }
        }
    }
}
