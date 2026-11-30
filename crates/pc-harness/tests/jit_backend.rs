// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host JIT configuration stays independent of the VM's tier-up policy.
//! See `backlog/docs/design/machine-files.md` §CPU engine.

use x86jit_core::{Backend, Exit, Prot, Reg, RegionKind, Vm, VmConfig};
use x86jit_cranelift::OptLevel;

#[test]
fn opt_level_stays_none_with_tiering() {
    let backend = pc_harness::jit_backend();
    assert_eq!(backend.opt_level(), OptLevel::None);
    backend.set_tiering(true);
    assert_eq!(backend.opt_level(), OptLevel::None);
    backend.set_tiering(false);
    assert_eq!(backend.opt_level(), OptLevel::None);
}

#[test]
fn background_compilation_uses_one_worker() {
    let backend = pc_harness::jit_backend();
    let handle = backend.tier_up_handle();
    let mut vm = Vm::with_backend(VmConfig::flat(0x2000), Box::new(backend));
    vm.map(0, 0x2000, Prot::RWX, RegionKind::Ram).unwrap();
    vm.write_bytes(0x1000, &[0xeb, 0xfe]).unwrap();
    vm.set_tier_up_after(Some(1));
    vm.set_tier_up_background(true);
    let mut cpu = vm.new_vcpu();
    cpu.set_reg(Reg::Rip, 0x1000);
    assert!(matches!(cpu.run(&vm, Some(100)), Exit::BudgetExhausted));
    handle.wait_idle();
    drop(cpu);
    assert_eq!(vm.shutdown().unwrap().workers_joined, 1);
}
