//! Host test harness for kernel algorithms that do not access hardware.
//!
//! Modules are included directly so tests exercise the kernel implementation.
//! This does not emulate context switches, user-copy faults or interrupt entry.

#![deny(unsafe_op_in_unsafe_fn)]
#![allow(dead_code)] // Hardware-facing entry points are not called by host tests.

extern crate alloc;

#[cfg(all(test, feature = "serial_debug", feature = "lpss_debug"))]
mod serial_support;
#[cfg(all(
    test,
    feature = "serial_debug",
    feature = "lpss_debug",
    feature = "system76_ec_debug"
))]
use serial_support::system76_ec;
#[cfg(all(test, feature = "serial_debug", feature = "lpss_debug"))]
use serial_support::{devices, memory, syscall};
#[cfg(all(test, feature = "serial_debug", feature = "lpss_debug"))]
#[path = "../src/arch/x86_shared/device/serial.rs"]
mod x86_serial;

#[path = "../src/arch/x86_shared/device/apic_id.rs"]
mod apic_id;
#[path = "../src/context/borrow_fmap.rs"]
mod borrow_fmap;
#[cfg(test)]
mod borrow_fmap_shootdown;
#[path = "../src/scheme/chown.rs"]
mod chown;
#[path = "../src/cpu_set.rs"]
mod cpu_set;
#[path = "../src/syscall/cursor.rs"]
mod cursor;
#[path = "../src/common/endian.rs"]
mod endian;
#[path = "../src/context/fault_access.rs"]
mod fault_access;
#[path = "../src/memory/fault_outcome.rs"]
mod fault_outcome;
#[path = "../src/context/fmap_reply.rs"]
mod fmap_reply;
#[path = "../src/percpu/global_flush.rs"]
mod global_flush;
#[path = "../src/context/handoff.rs"]
mod handoff;
#[path = "../src/arch/x86_64/ibpb/policy.rs"]
mod ibpb_policy;
#[path = "../src/context/idle.rs"]
mod idle;
#[path = "../src/sync/records.rs"]
mod records;
#[path = "../src/context/reweight.rs"]
mod reweight;
#[cfg(test)]
mod scheme_completion;
#[path = "../src/sync/spin_wait.rs"]
mod spin_wait;
#[path = "../src/context/tickless.rs"]
mod tickless;
#[path = "../src/memory/tlb.rs"]
mod tlb;
#[path = "../src/devices/uart_tx.rs"]
mod uart_tx;
#[cfg(test)]
mod uart_tx_tests;

#[cfg(test)]
mod tlb_ack;
#[cfg(test)]
mod trace_host_map;
#[cfg(test)]
mod wait_support;
#[cfg(test)]
use wait_support::{context, percpu};
#[cfg(test)]
#[path = "../src/sync/ordered.rs"]
mod ordered;
#[cfg(test)]
#[path = "../src/stack_frame.rs"]
mod stack_frame;
#[cfg(test)]
mod stack_frame_tests;
#[cfg(test)]
#[path = "../src/sync/wait_condition.rs"]
pub(crate) mod wait_condition;
#[cfg(test)]
mod sync {
    pub(crate) use crate::ordered::*;
}

#[test]
fn empty_wait_condition_destruction_does_not_acquire_a_lock_or_recreate_a_token() {
    // SAFETY: This test starts without locks and keeps only this clean token.
    let mut token = unsafe { sync::CleanLockToken::new() };
    let outer = sync::Mutex::<sync::L2, _>::new(());
    let _guard = outer.lock(token.token());
    let accesses = percpu::accesses();
    drop(wait_condition::WaitCondition::new());
    assert_eq!(percpu::accesses(), accesses);
}
