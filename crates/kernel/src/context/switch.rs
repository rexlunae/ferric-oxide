//! EEVDF timeslice selection and physical context switching.
//!
//! Direct scheme calls can run a handler on a client's timeslice. Scheduler
//! selection retains locked owners until the physical handoff is decided;
//! retaining an owner can still require switching away from a parked handler.

// TODO(refactor): split this module into a scheduler and a switch module

use crate::{
    context::{
        self, arch,
        handoff::{ResolvedHandoff, Scheduled},
        memory::AddrSpaceSwitchReadGuard,
        reweight::{self, Placement},
        ArcContextLockWriteGuard, Context, ContextLock, ContextQueueKey, ContextQueueValue,
        RunContextData, WeakContextRef,
    },
    cpu_set::{LogicalCpuId, MAX_CPU_COUNT},
    cpu_stats::{self, CpuState},
    percpu::{get_percpu_block, PercpuBlock},
    sync::{ArcRwLockWriteGuard, CleanLockToken, Mutex, L4},
};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    cell::{Cell, Ref, RefCell},
    cmp::Reverse,
    matches, mem,
    option::Option::{None, Some},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};
pub use ferric_sched_core::ScheduleReason;
use ferric_sched_core::{wakeup, CpuActivity, ReweightOutcome, VirtualTime};
use smallvec::SmallVec;
use spin::mutex::SpinMutex;
use syscall::PtraceFlags;

enum UpdateResult {
    CanSwitch,
    Skip,
    Blocked,
}

// The legacy interrupt cadence is retained independently of real slice units.
const TICK_INTERVAL: usize = 3;
pub const MAX_STEAL: usize = 2;
const WAKEUP_FORWARD_TARGET_WORDS: usize = (MAX_CPU_COUNT as usize).div_ceil(64);

/// Determines if a given context is eligible to be scheduled on a given CPU (in
/// principle, the current CPU).
///
/// # Parameters
/// - `context`: The context (process/thread) to be checked.
/// - `cpu_id`: The logical ID of the CPU on which the context is being scheduled.
///
/// # Returns
/// - `UpdateResult::CanSwitch`: If the context can be switched to.
/// - `UpdateResult::Skip`: If the context should be skipped (e.g., it's running on another CPU).
fn update_runnable(
    context: &mut Context,
    cpu_id: LogicalCpuId,
    schedule_time: u128,
    next_is_current_sched: bool,
    next_is_current_ctxt: bool,
) -> UpdateResult {
    // Ignore contexts that are already running - on other threads. If the scheduler would normally
    // have chosen that context A switch to Runnable context B, but context A had already
    // direct-switched to B, then B should still be switched to.
    if context.running && !next_is_current_ctxt {
        return UpdateResult::Skip;
    }

    // Ignore contexts that are currently scheduled, unless scheduled on the current hardware
    // thread.
    if context.currently_scheduled && !next_is_current_sched {
        return UpdateResult::Skip;
    }

    // Ignore contexts assigned to other CPUs.
    if !context.sched_affinity.contains(cpu_id) {
        return UpdateResult::Skip;
    }

    // If context is soft-blocked and has a wake-up time, check if it should wake up.
    if context.status.is_soft_blocked()
        && let Some(wake) = context.wake
        && schedule_time >= wake
    {
        context.wake = None;
        context.unblock_no_ipi();
    }

    // If the context is runnable, indicate it can be switched to.
    if context.status.is_runnable() {
        UpdateResult::CanSwitch
    } else {
        UpdateResult::Blocked
    }
}

struct SwitchResultInner {
    _prev_guard: ArcContextLockWriteGuard,
    _next_guard: ArcContextLockWriteGuard,
    #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
    kind: crate::context::tickless::SwitchKind,
}

/// Preserves the legacy periodic switch cadence; accounts real elapsed time.
///
/// Called periodically, this function increments a per-CPU interrupt counter and
/// reconsiders the timeslice owner after three interrupts. The count controls
/// event delivery only; it is never converted into execution time.
///
/// The function also calls the signal handler after switching contexts.
pub fn tick(token: &mut CleanLockToken) {
    #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
    {
        if crate::context::tickless_kernel::tick_suppressed() {
            return;
        }
        // One busy-preemption owner: while the one-shot timer is active, it
        // owns the preemption and signal pass; the PIT tick only refreshes the
        // selected deadline.
        if !crate::context::tickless_kernel::periodic_schedule_pass() {
            crate::context::tickless_kernel::on_tick(token);
            return;
        }
    }

    let ticks_cell = &PercpuBlock::current().switch_internals.pit_ticks;

    let new_ticks = ticks_cell.get() + 1;
    ticks_cell.set(new_ticks);

    // Preserve the legacy three-interrupt cadence; elapsed time is measured.
    if new_ticks >= TICK_INTERVAL {
        switch(ScheduleReason::Preempt, token);
        crate::context::signal::signal_handler(token);
    }
    #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
    crate::context::tickless_kernel::on_tick(token);
}

/// Finishes the context switch by clearing any temporary data and resetting the lock.
///
/// This function is called after a context switch is completed to perform cleanup, including
/// clearing the switch result data and releasing the context switch lock.
///
/// # Safety
/// This function involves unsafe operations such as resetting state and releasing locks.
pub unsafe extern "C" fn switch_finish_hook() {
    unsafe {
        let switch_result = match PercpuBlock::current().switch_internals.switch_result.take() {
            Some(switch_result) => switch_result,
            _ => {
                // TODO: unreachable_unchecked()?
                crate::arch::stop::emergency_reset();
            }
        };
        #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
        let switch_kind = switch_result.kind;
        drop(switch_result);
        crate::percpu::switch_arch_hook();
        // Ferric Oxide (`kernel.time.tickless_idle`): both context guards and
        // the address-space guard have been released with interrupts off, so
        // program the CPU-owned one-shot timer for the incoming context now.
        #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
        {
            let mut token = CleanLockToken::new();
            crate::context::tickless_kernel::on_switch_finish(&mut token, switch_kind);
        }
    }
}

/// Drains the cross_cpu_wakeup_list into local_wakeup_list.
///
/// This is called from the wake-up IPI handler and, in Ferric Oxide, at the start of every
/// `schedule`. A cross-CPU wake-up sends its IPI only to the CPU that owns the list, so no
/// other CPU's IPI drains it as a side effect; draining here as well means a wake-up whose
/// IPI was not delivered (the target's APIC ID not yet known, or a port whose IPIs are not
/// implemented) still runs at that CPU's next switch instead of waiting for another wake-up.
pub fn drain_ipi_context_wakeups(token: &mut CleanLockToken) {
    let percpu = PercpuBlock::current();
    let mut cross_cpu_wake = percpu
        .switch_internals
        .ipi_context_wakeup_list
        .lock(token.token());
    if cross_cpu_wake.is_empty() {
        return;
    }

    let mut local_wake = percpu.switch_internals.local_wakeup_list.borrow_mut();
    wakeup::drain_remote(cross_cpu_wake.drain(..), &mut *local_wake);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwitchResult {
    Switched,
    AllContextsIdle,
    /// Ferric Oxide: nothing was switched to, but a runnable context was passed over because a
    /// lock it needs (its own, or its address space's) was held elsewhere for a moment. The
    /// caller should try again soon rather than halt: halting waits for the next timer
    /// interrupt, as the wake-up that made the context runnable has already been spent.
    Contended,
}

/// Reconsiders scheduling for `reason`, then switches to the selected context.
///
/// The explicit reason distinguishes a voluntary user yield from short timer,
/// wake and blocking intervals. Execution is charged to the timeslice owner,
/// including execution borrowed by a directly called scheme handler.
///
/// # Warning
/// This is not memory-unsafe to call. But do NOT call this while holding locks!
///
/// # Returns
/// - `SwitchResult::Switched`: Indicates a successful switch to a new context.
/// - `SwitchResult::AllContextsIdle`: Indicates all contexts are idle, and the CPU will switch
///   to an idle context.
/// - `SwitchResult::Contended`: As `AllContextsIdle`, but a runnable context was passed over
///   for a lock held elsewhere, so the idle loop should retry instead of halting.
pub fn switch(reason: ScheduleReason, token: &mut CleanLockToken) -> SwitchResult {
    let percpu = PercpuBlock::current();
    let schedule_time = crate::time::monotonic(token);

    switch_inner(percpu, schedule_time, reason, token)
}
fn switch_inner(
    percpu: &PercpuBlock,
    schedule_time: u128,
    reason: ScheduleReason,
    token: &mut CleanLockToken,
) -> SwitchResult {
    if reason != ScheduleReason::Yield && try_direct_switch_back(percpu, schedule_time, token) {
        return SwitchResult::Switched;
    }

    let selection = schedule(percpu, schedule_time, reason, token);
    let current_context_lock_ref = percpu.switch_internals.current_context();
    let current_is_idle = Arc::ptr_eq(
        &*current_context_lock_ref,
        &*percpu.switch_internals.idle_context(),
    );
    let (previous, next_sched_guard, next_addrsp_guard) = match selection.resolve(
        |owner| {
            Arc::ptr_eq(
                &*current_context_lock_ref,
                ArcContextLockWriteGuard::rwlock(owner),
            )
        },
        current_is_idle,
        percpu.switch_internals.passed_over.get(),
    ) {
        ResolvedHandoff::Continue => return SwitchResult::Switched,
        ResolvedHandoff::Idle => {
            // Only the actual idle context reaches these two arms.
            percpu.stats.set_state(cpu_stats::CpuState::Idle);
            return SwitchResult::AllContextsIdle;
        }
        ResolvedHandoff::Contended => {
            percpu.stats.set_state(cpu_stats::CpuState::Idle);
            return SwitchResult::Contended;
        }
        ResolvedHandoff::Switch {
            previous,
            next,
            address_space,
        } => (previous, next, address_space),
    };

    let current_context_guard = match previous {
        Some(previous)
            if Arc::ptr_eq(
                &*current_context_lock_ref,
                ArcContextLockWriteGuard::rwlock(&previous),
            ) =>
        {
            previous
        }
        previous => {
            drop(previous);
            // SAFETY: Selection holds only the distinct next context now. No
            // current-context guard or run-queue lock remains held.
            unsafe { current_context_lock_ref.write_arc() }
        }
    };

    let was_idle = Arc::ptr_eq(
        &current_context_lock_ref,
        percpu.switch_internals.idle_ctxt.borrow().as_ref().unwrap(),
    );
    drop(current_context_lock_ref);

    let switch_time = schedule_time;

    // SAFETY: Both distinct contexts are locked, percpu is this CPU, and the
    // selected address-space guard is retained until switch_finish_hook.
    unsafe {
        switch_to(
            percpu,
            current_context_guard,
            next_sched_guard,
            next_addrsp_guard,
            switch_time,
            was_idle,
            #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
            crate::context::tickless::SwitchKind::Scheduled,
            token,
        );
    }

    SwitchResult::Switched
}
type ScheduleResult = Scheduled<ArcContextLockWriteGuard, Option<AddrSpaceSwitchReadGuard>>;

// There's a separation between the sched context and current context: the former context is the
// owner of the current timeslice, and may be blocked or even Dead, whereas the latter is the
// context whose state the CPU and the rest of the kernel is currently "configured to run" (e.g.
// address space, registers). This function only modifies the sched context.
//
// Unless the new sched context is the current context (i.e. context A holds the timeslice,
// direct-switches to B, A's timeslice expires, and the scheduler picked B), the caller should then
// *switch* to the new context.
fn schedule(
    percpu: &PercpuBlock,
    schedule_time: u128,
    reason: ScheduleReason,
    token: &mut CleanLockToken,
) -> ScheduleResult {
    percpu.stats.add_context_switch(percpu.inside_syscall.get());

    //set PIT Interrupt counter to 0, giving each process same amount of PIT ticks
    percpu.switch_internals.pit_ticks.set(0);
    percpu.switch_internals.passed_over.set(false);

    // Lock the previous (sched) context.
    let mut prev_context_guard = {
        let lock_ref = percpu.switch_internals.sched_context();
        // We are careful not to lock this context twice
        unsafe { lock_ref.write_arc() }
    };
    let prev_context_ptr = Arc::as_ptr(ArcContextLockWriteGuard::rwlock(&prev_context_guard));
    let cur_context_ptr = Arc::as_ptr(&*percpu.switch_internals.current_context());

    /*
    if !prev_context_guard.is_preemptable() {
        // Pretend to have finished switching, so CPU is not idled
        return ScheduleResult::Switched;
    }
    */

    // Task execution keeps its own interval: a remote steal may have settled
    // the shared CPU clock in the middle without charging this owner yet.
    let elapsed = Duration::from_nanos(
        u64::try_from(schedule_time.saturating_sub(percpu.switch_internals.schedule_time.get()))
            .unwrap_or(u64::MAX),
    );
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let was_idle = percpu.stats.add_time(elapsed_ms) == CpuState::Idle as u8;
    percpu.switch_internals.schedule_time.set(schedule_time);
    {
        let mut run_queue = percpu.switch_internals.run_queue.lock();
        run_queue.clock.settle(crate::time::monotonic(token));
    }

    // Ferric Oxide: contexts woken here whose affinity excludes this CPU, with the CPU to hand
    // each to (see below).
    let mut forward: SmallVec<[(LogicalCpuId, WeakContextRef); 4]> = SmallVec::new();
    {
        // Alarm (previously in update_runnable)
        let mut wakeups = percpu.switch_internals.tmp_wakeups.borrow_mut();

        // These timers coukd have expired
        let mut timers = percpu.switch_internals.tmp_timers.borrow_mut();
        timers.clear();
        {
            let mut run_queue = percpu.switch_internals.run_queue.lock();
            let split_key = (schedule_time.saturating_add(1), WeakContextRef(Weak::new()));

            timers.extend(run_queue.timers.extract_if(..split_key, |_| true));
        }

        timers.retain(|(wake, context_ref)| {
            let Some(context_lock) = context_ref.upgrade() else {
                return false;
            };

            if let Some(guard) = context_lock.try_read(token.token()) {
                if guard.status.is_soft_blocked() && guard.wake == Some(*wake) {
                    wakeups.push((Some(*wake), context_ref.clone()));
                }
                false
            } else {
                true
            }
        });

        // A context can be locked by another CPU when its timer expires. Retry those
        // timers next time instead of discarding them with the temporary buffer.
        percpu
            .switch_internals
            .run_queue
            .lock()
            .timers
            .extend(timers.drain(..));

        // Drain from percpu
        // Ferric Oxide: cross-CPU wake-ups too (see `drain_ipi_context_wakeups`).
        drain_ipi_context_wakeups(token);
        {
            let mut local_wake = percpu.switch_internals.local_wakeup_list.borrow_mut();
            wakeups.extend(local_wake.drain(..).map(|ctx| (None, ctx)));
        }

        if !wakeups.is_empty() {
            let mut run_queue = percpu.switch_internals.run_queue.lock();
            for (wake_opt, context_ref) in wakeups.drain(..) {
                let context_ptr = Weak::as_ptr(&context_ref.0);

                if context_ptr == prev_context_ptr {
                    continue;
                }

                let Some(context_lock) = context_ref.upgrade() else {
                    continue;
                };

                let Some(mut guard) = (unsafe { context_lock.try_write_arc() }) else {
                    percpu.switch_internals.passed_over.set(true);
                    if let Some(wake) = wake_opt {
                        run_queue.timers.insert((wake, context_ref));
                    } else {
                        percpu
                            .switch_internals
                            .local_wakeup_list
                            .borrow_mut()
                            .push(context_ref);
                    }
                    continue;
                };

                if let Some(wake) = wake_opt
                    && guard.status.is_soft_blocked()
                    && guard.wake == Some(wake)
                {
                    guard.wake = None;
                    guard.unblock_no_ipi();
                }

                // Non-runnable contexts should obviously not be pushed to the runqueue.
                //
                // Currently scheduled contexts shouldn't either, as they must by construction be
                // scheduled on another thread (otherwise guard and prev_context_guard would be the
                // same object, which is also forbidden).
                //
                // The idle context is runnable, but also should not be pushed.
                if !guard.status.is_runnable() || guard.currently_scheduled || !guard.userspace {
                    continue;
                }

                // Nor should runnable contexts, except when it was runnable only because it was
                // directly-switched to temporarily, from a different sched context.
                if guard.running
                    && !(context_ptr == cur_context_ptr && context_ptr != prev_context_ptr)
                {
                    continue;
                }

                // Ferric Oxide: a wake-up lands on the CPU the context last ran on (or the
                // waker's), which its affinity may no longer include (see
                // `affinity_elsewhere`).
                if let Some(target) = affinity_elsewhere(&guard, percpu.cpu_id) {
                    drop(guard);
                    forward.push((target, context_ref));
                    continue;
                }

                let weight = guard.scheduling_weight();
                let admission_time = crate::time::monotonic(token);
                run_queue.clock.settle(admission_time);
                guard.fair.activate(run_queue.clock.time(), weight);
                let new_vtime = guard.fair.runtime();
                let weight = weight.get();

                if !guard.is_active {
                    guard.is_active = true;
                    let total_weight = run_queue.clock.total_weight().saturating_add(weight);
                    run_queue.clock.set_weight(admission_time, total_weight);
                    percpu
                        .switch_internals
                        .total_weight
                        .store(total_weight, Ordering::Relaxed);
                }

                if let Some(old_key) = guard.queue_key.take() {
                    run_queue.queue.remove(&old_key);
                    percpu
                        .switch_internals
                        .queue_len
                        .store(run_queue.queue.len(), Ordering::Relaxed);
                }

                let key = ContextQueueKey::new(guard.debug_id, &guard.fair);
                guard.queue_key = Some(key);

                // Keep the context locked through insertion so a concurrent live
                // reweight sees a consistent queue key and queue entry.
                run_queue.queue_insert(
                    key,
                    ContextQueueValue {
                        vtime: new_vtime,
                        weight,
                        context_ref,
                    },
                );
                drop(guard);
                percpu
                    .switch_internals
                    .queue_len
                    .store(run_queue.queue.len(), Ordering::Relaxed);
            }
        }
    }

    // Ferric Oxide: the run queue lock is released.
    forward_contexts(&mut forward, token);

    /* // uncomment to debug contexts count
    let cpu_count = crate::cpu_count() as usize;
    let len_idle = idle_contexts(token.downgrade()).len();
    let all_contexts = context::contexts(token.downgrade())
        .len()
        .saturating_sub(cpu_count); // ignore kmain
    crate::print!(
        "\r TIME {}.{} IDLE {} WAKEUPS {} ALL {} ",
        schedule_time / 1000_000_000,
        (schedule_time / 100_000_000) % 10,
        len_idle,
        wakeups_len,
        all_contexts
    );
    */

    let next = select_next_context(
        percpu,
        percpu.cpu_id,
        schedule_time,
        reason,
        was_idle,
        &mut prev_context_guard,
        &mut forward,
        token,
    );
    forward_contexts(&mut forward, token);
    let Some((mut next_sched_context, next_address_space)) = next else {
        // A client may have become runnable since try_direct_switch_back.
        // Keep its lock until the caller decides the physical handoff: leaving
        // a borrowed handler running here would return from its blocked wait.
        return ScheduleResult::Retained(prev_context_guard);
    };

    *percpu.switch_internals.sched_ctxt.borrow_mut() = Some(Arc::clone(
        ArcContextLockWriteGuard::rwlock(&next_sched_context),
    ));

    prev_context_guard.currently_scheduled = false;
    next_sched_context.currently_scheduled = true;

    if !was_idle {
        prev_context_guard.sched_cpu_time +=
            schedule_time.saturating_sub(prev_context_guard.schedule_time);
    }
    // The fair-accounting boundary follows the timestamp actually charged for
    // the outgoing owner and never moves backward: if a live reweight charged
    // through a later timestamp after this pass sampled `schedule_time`, the
    // incoming owner starts at that later boundary rather than being charged
    // for an interval already settled at the old weight. Periodic scheduling
    // and CPU statistics keep the original `schedule_time`.
    let fair_boundary = schedule_time
        .max(prev_context_guard.fair_accounted_at)
        .max(next_sched_context.fair_accounted_at);
    next_sched_context.schedule_time = schedule_time;
    next_sched_context.fair_accounted_at = fair_boundary;

    ScheduleResult::Replaced {
        previous: prev_context_guard,
        next: next_sched_context,
        address_space: next_address_space,
    }
}

/// Applies a live priority change to `context`, which must be write-locked.
///
/// `priority` is clamped to `0..=39` and mapped through `Weight::for_priority`,
/// then applied through `ferric-sched-core`'s reweight event. A queued context
/// is removed from its old run-queue key, reweighted, and reinserted under the
/// new key while keeping the owning CPU's queue-length and aggregate-weight
/// atomics consistent. A running context first charges its unaccounted owner
/// execution at the old weight, then updates its deadline and the owning CPU's
/// aggregate weight. A blocked context keeps the new weight for its next
/// activation. The owning run-queue lock is taken only after the context lock
/// and never while another run-queue lock is held, and the reweight timestamp
/// is sampled inside that lock so an intervening clock observation cannot
/// backdate the weight change.
pub(crate) fn apply_priority(
    context: &mut Context,
    priority: usize,
    token: &mut CleanLockToken,
) -> ReweightOutcome {
    let old_priority = context.prio;
    let requested = reweight::clamp_priority(priority);
    let placement = Placement::classify(context.is_active, context.queue_key.is_some());

    let outcome = match placement {
        Placement::Running => reweight_running(context, old_priority, requested, token),
        Placement::Queued => {
            let change = reweight::reweight_fair(
                &mut context.fair,
                placement,
                old_priority,
                requested,
                Duration::ZERO,
            );
            if change.adjusts_clock() {
                reweight_queued(context, &change, token);
            }
            change.outcome
        }
        Placement::Blocked => {
            reweight::reweight_fair(
                &mut context.fair,
                placement,
                old_priority,
                requested,
                Duration::ZERO,
            )
            .outcome
        }
    };
    context.prio = requested;
    outcome
}

/// Updates an active (running, unqueued) context's fair state and its owning
/// run-queue clock. Elapsed owner execution is charged at the old weight before
/// the deadline is recomputed, and the monotonic timestamp is sampled under the
/// run-queue lock so an intervening observation cannot backdate the change.
/// The accounting timestamp never moves backward, and the clock is settled at
/// the boundary that was actually charged.
fn reweight_running(
    context: &mut Context,
    old_priority: usize,
    requested_priority: usize,
    token: &mut CleanLockToken,
) -> ReweightOutcome {
    let cpu_id = context.cpu_id.unwrap_or_else(crate::cpu_id);
    let Some(percpu) = get_percpu_block(cpu_id) else {
        return reweight::reweight_fair(
            &mut context.fair,
            Placement::Running,
            old_priority,
            requested_priority,
            Duration::ZERO,
        )
        .outcome;
    };
    let mut run_queue = percpu.switch_internals.run_queue.lock();
    let now = crate::time::monotonic(token);
    let Context {
        fair,
        fair_accounted_at,
        ..
    } = context;
    let (change, charged_at) = reweight::reweight_owner(
        fair,
        fair_accounted_at,
        now,
        old_priority,
        requested_priority,
    );
    if !change.adjusts_clock() {
        return change.outcome;
    }
    let total_weight = reweight::settle_clock(&mut run_queue.clock, &change, charged_at);
    percpu
        .switch_internals
        .total_weight
        .store(total_weight, Ordering::Relaxed);
    change.outcome
}

/// Removes, reweights and reinserts a queued context under the owning CPU's
/// run-queue lock. The context's CPU is checked first, then the other CPUs for
/// a context the scheduler moved without updating `cpu_id` (for example by work
/// stealing); each queue is locked alone.
fn reweight_queued(
    context: &mut Context,
    change: &reweight::PriorityChange,
    token: &mut CleanLockToken,
) {
    let Some(old_key) = context.queue_key else {
        return;
    };
    let preferred = context.cpu_id;
    if let Some(cpu_id) = preferred
        && let Some(percpu) = get_percpu_block(cpu_id)
        && reweight_in_queue(percpu, context, old_key, change, token)
    {
        return;
    }
    for percpu in crate::percpu::all_percpu_blocks() {
        if Some(percpu.cpu_id) == preferred {
            continue;
        }
        if reweight_in_queue(percpu, context, old_key, change, token) {
            return;
        }
    }
}

/// Applies the queued reweight to `percpu`'s run queue if it holds `old_key`.
/// The timestamp is sampled under the locked queue for the same reason as
/// [`reweight_running`].
fn reweight_in_queue(
    percpu: &'static PercpuBlock,
    context: &mut Context,
    old_key: ContextQueueKey,
    change: &reweight::PriorityChange,
    token: &mut CleanLockToken,
) -> bool {
    let mut run_queue = percpu.switch_internals.run_queue.lock();
    let Some(mut value) = run_queue.queue.remove(&old_key) else {
        return false;
    };
    let now = crate::time::monotonic(token);
    let new_key = ContextQueueKey::new(context.debug_id, &context.fair);
    context.queue_key = Some(new_key);
    value.vtime = context.fair.runtime();
    value.weight = change.new_weight.get();
    run_queue.queue_insert(new_key, value);

    let total_weight = reweight::settle_clock(&mut run_queue.clock, change, now);
    percpu
        .switch_internals
        .queue_len
        .store(run_queue.queue.len(), Ordering::Relaxed);
    percpu
        .switch_internals
        .total_weight
        .store(total_weight, Ordering::Relaxed);
    true
}

/// This is the scheduler function which currently utilises EEVDF Scheduler
/// Ferric Oxide: the first online CPU `context` may run on, when its affinity excludes
/// `cpu_id`: a context queued or woken on a CPU it may not use (a thread that pinned itself
/// while running elsewhere) is never run there, and work stealing takes it only from a much
/// longer queue, so it is handed to such a CPU instead.
fn affinity_elsewhere(context: &Context, cpu_id: LogicalCpuId) -> Option<LogicalCpuId> {
    if context.sched_affinity.contains(cpu_id) {
        return None;
    }
    context
        .sched_affinity
        .iter()
        .find(|&cpu| get_percpu_block(cpu).is_some())
}

/// Ferric Oxide: queues each of `forward` on its CPU's cross-CPU wake-up list and sends each
/// such CPU one wake-up IPI, as a wake-up from another CPU does (`context::wakeup_context`).
/// The caller holds no run queue lock.
fn forward_contexts(
    forward: &mut SmallVec<[(LogicalCpuId, WeakContextRef); 4]>,
    token: &mut CleanLockToken,
) {
    wakeup::forward_wakeups::<_, _, WAKEUP_FORWARD_TARGET_WORDS>(
        forward.drain(..),
        |target, context_ref| {
            if let Some(percpu) = get_percpu_block(target) {
                percpu
                    .switch_internals
                    .ipi_context_wakeup_list
                    .lock(token.token())
                    .push(context_ref);
                true
            } else {
                false
            }
        },
        |target| {
            if let Some(percpu) = get_percpu_block(target) {
                crate::ipi::ipi_single(crate::ipi::IpiKind::Wakeup, percpu);
            }
        },
    );
}

fn select_next_context(
    percpu: &PercpuBlock,
    cpu_id: LogicalCpuId,
    schedule_time: u128,
    reason: ScheduleReason,
    was_idle: bool,
    prev_context_guard: &mut ArcRwLockWriteGuard<L4, Context>,
    forward: &mut SmallVec<[(LogicalCpuId, WeakContextRef); 4]>,
    token: &mut CleanLockToken,
) -> Option<(ArcContextLockWriteGuard, Option<AddrSpaceSwitchReadGuard>)> {
    let mut contexts_data = percpu.switch_internals.run_queue.lock();
    contexts_data.clock.settle(crate::time::monotonic(token));
    let idle_context = percpu.switch_internals.idle_context();

    // Lock the previous context.
    let prev_context_lock = Arc::clone(ArcRwLockWriteGuard::rwlock(prev_context_guard));
    let is_idle = Arc::ptr_eq(&prev_context_lock, &idle_context);
    // Ferric Oxide: a running context whose affinity no longer includes this CPU (it pinned
    // itself elsewhere while running) does not keep running here: it leaves the queue like a
    // blocked one, and goes on this CPU's local wake-up list, whose next drain (once it is no
    // longer running) forwards it to a CPU it may use.
    let prev_elsewhere = !is_idle
        && prev_context_guard.status.is_runnable()
        && affinity_elsewhere(prev_context_guard, cpu_id).is_some();
    let prev_runnable = !is_idle && prev_context_guard.status.is_runnable() && !prev_elsewhere;

    if !is_idle {
        let weight = prev_context_guard.scheduling_weight();
        let Context {
            fair,
            fair_accounted_at,
            ..
        } = &mut **prev_context_guard;
        // Clamp the older tick sample to the recorded boundary: a remote
        // reweight may have already charged the owner through a later
        // timestamp at the old weight, and that interval must not be charged
        // again at the new weight or the boundary moved backward.
        reweight::charge_owner(fair, fair_accounted_at, schedule_time, weight, reason);
    }

    if !prev_runnable && !is_idle {
        if prev_context_guard.is_active {
            prev_context_guard.is_active = false;
            let weight = prev_context_guard.scheduling_weight().get();
            let total_weight = contexts_data.clock.total_weight().saturating_sub(weight);
            contexts_data
                .clock
                .set_weight(crate::time::monotonic(token), total_weight);
        }
        prev_context_guard.fair.deactivate();

        if prev_elsewhere {
            if let Some(old_key) = prev_context_guard.queue_key.take() {
                contexts_data.queue.remove(&old_key);
                percpu
                    .switch_internals
                    .queue_len
                    .store(contexts_data.queue.len(), Ordering::Relaxed);
            }
            percpu
                .switch_internals
                .local_wakeup_list
                .borrow_mut()
                .push(WeakContextRef(Arc::downgrade(&prev_context_lock)));
        } else if let Some(wake) = prev_context_guard.wake {
            contexts_data
                .timers
                .insert((wake, WeakContextRef(Arc::downgrade(&prev_context_lock))));
        }
    }

    let mut eligible_best = None;
    let mut prev_is_eligible = false;

    let mut ineligible_best = None;
    let mut ineligible_min_vtime = VirtualTime::MAX;
    let mut ineligible_vd = VirtualTime::MAX;

    if prev_runnable {
        if prev_context_guard.fair.runtime() <= contexts_data.clock.time() {
            prev_is_eligible = true;
        } else {
            ineligible_min_vtime = prev_context_guard.fair.runtime();
            ineligible_vd = prev_context_guard.fair.deadline();
        }
    }

    // New BTreeMap based walk
    let mut weight_change: u64 = 0;
    let mut contexts_to_remove: SmallVec<[ContextQueueKey; 16]> = SmallVec::new();
    let virtual_time = contexts_data.clock.time();
    let RunContextData { queue, timers, .. } = &mut *contexts_data;
    for (
        ContextQueueKey {
            vd,
            rem_slice,
            ctxt_id,
        },
        ContextQueueValue {
            vtime,
            weight: context_weight,
            context_ref,
        },
    ) in queue.iter()
    {
        if *vtime > ineligible_min_vtime && *vtime > virtual_time {
            continue;
        }

        let Some(context_lock) = context_ref.upgrade() else {
            weight_change += *context_weight;
            contexts_to_remove.push(ContextQueueKey {
                vd: *vd,
                rem_slice: *rem_slice,
                ctxt_id: *ctxt_id,
            });
            continue;
        };

        let next_is_current_sched = Arc::ptr_eq(&context_lock, &prev_context_lock);
        let next_is_current_ctxt = context::is_current(&context_lock);

        if Arc::ptr_eq(&context_lock, &idle_context) || next_is_current_sched {
            continue;
        }

        let Some(mut guard) = (unsafe { context_lock.try_write_arc() }) else {
            percpu.switch_internals.passed_over.set(true);
            continue;
        };

        // Ferric Oxide: a context this CPU may not run leaves its queue for one it may.
        if guard.status.is_runnable()
            && !guard.running
            && !guard.currently_scheduled
            && let Some(target) = affinity_elsewhere(&guard, cpu_id)
        {
            if guard.is_active {
                guard.is_active = false;
                weight_change = weight_change.saturating_add(*context_weight);
            }
            guard.queue_key = None;
            contexts_to_remove.push(ContextQueueKey {
                vd: *vd,
                rem_slice: *rem_slice,
                ctxt_id: *ctxt_id,
            });
            drop(guard);
            forward.push((target, context_ref.clone()));
            continue;
        }

        // next_is_current_sched is false by the above check
        let sw = update_runnable(
            &mut guard,
            cpu_id,
            schedule_time,
            next_is_current_sched,
            next_is_current_ctxt,
        );

        if matches!(sw, UpdateResult::Blocked) {
            if guard.is_active {
                guard.is_active = false;
                weight_change += context_weight;
            }
            guard.fair.deactivate();
            guard.queue_key = None;

            // A directly switched scheme handler can sleep while another context owns
            // the timeslice. Preserve its deadline before removing it from this queue.
            if let Some(wake) = guard.wake {
                timers.insert((wake, context_ref.clone()));
            }

            contexts_to_remove.push(ContextQueueKey {
                vd: *vd,
                rem_slice: *rem_slice,
                ctxt_id: *ctxt_id,
            });
            drop(guard);
            continue;
        }

        if !matches!(sw, UpdateResult::CanSwitch) {
            continue;
        }

        let mut best_addr_space = None;
        if let Some(addr_space) = &guard.addr_space {
            let mut t = unsafe { CleanLockToken::new() };
            if let Some(addr) = addr_space.inner.try_read(t.token()) {
                best_addr_space = Some(unsafe { AddrSpaceSwitchReadGuard::new(addr) });
            } else {
                // Ferric Oxide: another thread of the process is mapping or unmapping (a scheme
                // daemon does for each request it serves).
                percpu.switch_internals.passed_over.set(true);
                continue;
            }
        }

        if *vtime <= virtual_time {
            // Eligible
            eligible_best = Some((guard, best_addr_space));
            break;
        } else {
            // Ineligible
            if *vtime < ineligible_min_vtime {
                ineligible_min_vtime = *vtime;
                ineligible_vd = *vd;
                if let Some((old_guard, old_addr_space)) = ineligible_best {
                    drop(old_guard);
                    drop(old_addr_space);
                }
                ineligible_best = Some((guard, best_addr_space));
            }
        }
    }

    let total_weight = contexts_data
        .clock
        .total_weight()
        .saturating_sub(weight_change);
    contexts_data
        .clock
        .set_weight(crate::time::monotonic(token), total_weight);
    percpu
        .switch_internals
        .total_weight
        .store(total_weight, Ordering::Relaxed);

    for old_key in contexts_to_remove {
        contexts_data.queue.remove(&old_key);
    }
    percpu
        .switch_internals
        .queue_len
        .store(contexts_data.queue.len(), Ordering::Relaxed);

    // No eligible context was found
    if !(prev_is_eligible || eligible_best.is_some()) && ineligible_min_vtime != VirtualTime::MAX {
        contexts_data
            .clock
            .advance_to(crate::time::monotonic(token), ineligible_min_vtime);

        let prev_is_earliest =
            prev_runnable && prev_context_guard.fair.runtime() <= ineligible_min_vtime;

        if prev_is_earliest {
            eligible_best = None;
        } else if ineligible_best.is_some() {
            let prev_has_slice = prev_runnable && !prev_context_guard.fair.remaining().is_zero();

            if prev_has_slice && prev_context_guard.fair.deadline() <= ineligible_vd {
                eligible_best = None;
            } else {
                eligible_best = ineligible_best.take();
            }
        }
    } else if prev_is_eligible
        && eligible_best.is_some()
        && let Some((ref guard, _)) = eligible_best
        && (prev_context_guard.fair.deadline() < guard.fair.deadline()
            || (prev_context_guard.fair.deadline() == guard.fair.deadline()
                && prev_context_guard.fair.remaining() > guard.fair.remaining()))
    {
        eligible_best = None;
    }

    let mut final_winner = None;

    if let Some((mut chosen_guard, addr_space)) = eligible_best {
        if let Some(key) = chosen_guard.queue_key.take() {
            contexts_data.queue.remove(&key);
            percpu
                .switch_internals
                .queue_len
                .store(contexts_data.queue.len(), Ordering::Relaxed);
        }
        final_winner = Some((chosen_guard, addr_space));
    }

    // Work Stealing
    {
        let num_cpu = crate::cpu_count();
        let curr_cpu = cpu_id.get();

        if !contexts_data.is_stealable() {
            let targets = (1..num_cpu).map(|i| (curr_cpu + i) % num_cpu);

            for target_cpu in targets {
                let Some(target_percpu) = get_percpu_block(LogicalCpuId::new(target_cpu)) else {
                    continue;
                };

                if !target_percpu
                    .switch_internals
                    .stealable
                    .load(Ordering::Relaxed)
                {
                    continue;
                }

                let Some(mut target_queue) = target_percpu.switch_internals.run_queue.try_lock()
                else {
                    continue;
                };

                let target_len = target_queue.queue.len();

                let extra = target_len.saturating_sub(contexts_data.queue.len());
                if extra < 2 {
                    continue;
                }

                let want = (extra / 2).clamp(1, MAX_STEAL);

                let mut stolen = percpu.switch_internals.tmp_steal.borrow_mut();
                stolen.clear();

                for (
                    key,
                    ContextQueueValue {
                        vtime: _,
                        weight,
                        context_ref,
                    },
                ) in target_queue.queue.iter().step_by(2)
                {
                    if stolen.len() >= want {
                        break;
                    }

                    let Some(context_lock) = context_ref.upgrade() else {
                        continue;
                    };

                    let Some(guard) = (unsafe { context_lock.try_write_arc() }) else {
                        continue;
                    };

                    if !guard.sched_affinity.contains(cpu_id)
                        || !guard.status.is_runnable()
                        || guard.running
                        || guard.currently_scheduled
                    {
                        continue;
                    }

                    let mut best_addr_space = None;
                    if let Some(addr_space) = &guard.addr_space {
                        let mut t = unsafe { CleanLockToken::new() };
                        match addr_space.inner.try_read(t.token()) {
                            Some(addr) => {
                                best_addr_space =
                                    Some(unsafe { AddrSpaceSwitchReadGuard::new(addr) })
                            }
                            None => continue,
                        }
                    }

                    stolen.push(WorkStealingCandidate {
                        key: *key,
                        weight: *weight,
                        context_ref: context_ref.clone(),
                        guard,
                        addr_space: best_addr_space,
                    });
                }

                if stolen.is_empty() {
                    continue;
                }

                // Both locked queues observe the same migration instant. Read
                // it after locking: either CPU may have settled since this
                // scheduling pass originally sampled its owner's interval.
                let migration_time = crate::time::monotonic(token);
                target_queue.clock.settle(migration_time);
                contexts_data.clock.settle(migration_time);
                for WorkStealingCandidate {
                    key,
                    weight,
                    context_ref,
                    mut guard,
                    addr_space,
                } in stolen.drain(..)
                {
                    target_queue.queue.remove(&key);
                    let source_weight = target_queue.clock.total_weight().saturating_sub(weight);
                    target_queue.clock.set_weight(migration_time, source_weight);
                    guard.queue_key = None;

                    let current_weight = guard.scheduling_weight();
                    guard.fair.migrate(
                        target_queue.clock.time(),
                        contexts_data.clock.time(),
                        current_weight,
                    );

                    // The stolen owner is active on this CPU even when chosen
                    // immediately rather than inserted into its runnable tree.
                    let destination_weight =
                        contexts_data.clock.total_weight().saturating_add(weight);
                    contexts_data
                        .clock
                        .set_weight(migration_time, destination_weight);
                    if final_winner.is_none() && !prev_runnable {
                        final_winner = Some((guard, addr_space));
                    } else {
                        let new_key = ContextQueueKey {
                            vd: guard.fair.deadline(),
                            rem_slice: Reverse(guard.fair.remaining()),
                            ctxt_id: guard.debug_id,
                        };
                        guard.queue_key = Some(new_key);
                        contexts_data.queue_insert(
                            new_key,
                            ContextQueueValue {
                                vtime: guard.fair.runtime(),
                                weight,
                                context_ref,
                            },
                        );
                    }
                }

                percpu
                    .switch_internals
                    .total_weight
                    .store(contexts_data.clock.total_weight(), Ordering::Relaxed);
                percpu
                    .switch_internals
                    .queue_len
                    .store(contexts_data.queue.len(), Ordering::Relaxed);

                target_percpu
                    .switch_internals
                    .queue_len
                    .store(target_queue.queue.len(), Ordering::Relaxed);
                target_percpu
                    .switch_internals
                    .total_weight
                    .store(target_queue.clock.total_weight(), Ordering::Relaxed);
                target_percpu
                    .switch_internals
                    .stealable
                    .store(target_queue.is_stealable(), Ordering::Relaxed);

                break;
            }
        }
    }

    if final_winner.is_some() || prev_runnable {
        contexts_data
            .clock
            .set_activity(crate::time::monotonic(token), CpuActivity::Running);
        if let Some((chosen_guard, addr_space)) = final_winner {
            if prev_runnable {
                let (vd, rem_slice, ctxt_id, vtime) = (
                    prev_context_guard.fair.deadline(),
                    prev_context_guard.fair.remaining(),
                    prev_context_guard.debug_id,
                    prev_context_guard.fair.runtime(),
                );

                if let Some(old_key) = prev_context_guard.queue_key.take() {
                    contexts_data.queue.remove(&old_key);
                    percpu
                        .switch_internals
                        .queue_len
                        .store(contexts_data.queue.len(), Ordering::Relaxed);
                }

                prev_context_guard.queue_key = Some(ContextQueueKey {
                    vd,
                    rem_slice: Reverse(rem_slice),
                    ctxt_id,
                });

                let weight = prev_context_guard.scheduling_weight().get();
                contexts_data.queue_insert(
                    ContextQueueKey {
                        vd,
                        rem_slice: Reverse(rem_slice),
                        ctxt_id,
                    },
                    ContextQueueValue {
                        vtime,
                        weight,
                        context_ref: WeakContextRef(Arc::downgrade(&prev_context_lock)),
                    },
                );
                percpu
                    .switch_internals
                    .queue_len
                    .store(contexts_data.queue.len(), Ordering::Relaxed);
            }

            percpu
                .switch_internals
                .stealable
                .store(contexts_data.is_stealable(), Ordering::Relaxed);

            Some((chosen_guard, addr_space))
        } else {
            percpu
                .switch_internals
                .stealable
                .store(contexts_data.is_stealable(), Ordering::Relaxed);
            None
        }
    } else {
        contexts_data
            .clock
            .set_activity(crate::time::monotonic(token), CpuActivity::Idle);
        // Ferric Oxide: a context leaving for another CPU gives way to the idle context too.
        let prev_is_dead = !is_idle && (!prev_context_guard.status.is_runnable() || prev_elsewhere);

        percpu
            .switch_internals
            .stealable
            .store(contexts_data.is_stealable(), Ordering::Relaxed);

        if (!was_idle || prev_is_dead) && !is_idle {
            // Since the idle context is per-cpu, then assuming its context Arc will only be
            // accessed by a "leaf" that doesn't acquire the runqueue (such as the sys scheme), it
            // should be safe to use a blocking write acquire here.
            Some(unsafe { (idle_context.write_arc(), None) })
        } else {
            None
        }
    }
}

/// try to switch back from current_ctxt to sched_ctxt
fn try_direct_switch_back(
    percpu: &PercpuBlock,
    schedule_time: u128,
    token: &mut CleanLockToken,
) -> bool {
    let (prev_guard, mut next_guard) = {
        let current = Ref::map(percpu.switch_internals.current_ctxt.borrow(), |c| {
            c.as_ref().expect("no current context")
        });
        let sched = Ref::map(percpu.switch_internals.sched_ctxt.borrow(), |c| {
            c.as_ref().expect("no sched context")
        });

        // Not meaningful to switch back to itself.
        if Arc::ptr_eq(&current, &sched) {
            return false;
        }

        let next_lock = Arc::clone(&sched);
        let prev_lock = Arc::clone(&current);

        (unsafe { prev_lock.write_arc() }, unsafe {
            next_lock.write_arc()
        })
    };

    // True by definition, as we pick sched_ctxt specifically to switch back to.
    let next_is_current_sched = true;
    // False by the above ptr_eq check
    let next_is_current_context = false;

    // A directly switched handler need not be on any run queue. Track its timed wait
    // here even if its caller cannot resume, before the scheduler falls back to idle.
    if prev_guard.status.is_soft_blocked()
        && let Some(wake) = prev_guard.wake
    {
        percpu.switch_internals.run_queue.lock().timers.insert((
            wake,
            WeakContextRef(Arc::downgrade(ArcContextLockWriteGuard::rwlock(
                &prev_guard,
            ))),
        ));
    }

    if !matches!(
        update_runnable(
            &mut next_guard,
            percpu.cpu_id,
            schedule_time,
            next_is_current_sched,
            next_is_current_context,
        ),
        UpdateResult::CanSwitch
    ) {
        return false;
    }

    let was_idle = Arc::ptr_eq(
        ArcContextLockWriteGuard::rwlock(&prev_guard),
        percpu.switch_internals.idle_ctxt.borrow().as_ref().unwrap(),
    );

    unsafe {
        switch_to(
            percpu,
            prev_guard,
            next_guard,
            None,
            schedule_time,
            was_idle,
            #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
            crate::context::tickless::SwitchKind::Direct,
            token,
        );
    }

    true
}

pub fn direct_switch_to(
    next_context: Arc<ContextLock>,
    token: &mut CleanLockToken,
) -> SwitchResult {
    let schedule_time = crate::time::monotonic(token);

    let percpu = PercpuBlock::current();
    let (prev_context_guard, prev_context_ptr) = {
        let prev_context_ref = context::current();

        // TODO: should this panic?
        if Arc::ptr_eq(&*prev_context_ref, &next_context) {
            return SwitchResult::Switched;
        }

        assert!(!Arc::ptr_eq(
            &*prev_context_ref,
            &percpu.switch_internals.idle_context()
        ));

        (
            unsafe { prev_context_ref.write_arc() },
            Arc::as_ptr(&*prev_context_ref),
        )
    };
    // Always false by the above ptr_eq check.
    let next_is_current_ctxt = false;

    let was_idle = prev_context_ptr
        == Arc::as_ptr(percpu.switch_internals.idle_ctxt.borrow().as_ref().unwrap());

    let mut next_context_guard = unsafe { next_context.write_arc() };

    let next_is_current_sched = Arc::ptr_eq(
        percpu
            .switch_internals
            .sched_ctxt
            .borrow()
            .as_ref()
            .expect("no sched ctxt"),
        &next_context,
    );

    if !matches!(
        update_runnable(
            &mut next_context_guard,
            percpu.cpu_id,
            schedule_time,
            next_is_current_sched,
            next_is_current_ctxt,
        ),
        UpdateResult::CanSwitch
    ) {
        drop(prev_context_guard);
        drop(next_context_guard);
        return switch_inner(percpu, schedule_time, ScheduleReason::Block, token);
    }

    unsafe {
        switch_to(
            percpu,
            prev_context_guard,
            next_context_guard,
            None,
            schedule_time,
            was_idle,
            #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
            crate::context::tickless::SwitchKind::Direct,
            token,
        );
    }

    SwitchResult::Switched
}

/// Installs a selected context, acquiring its address space if not supplied.
///
/// The outer `None` requests acquisition; `Some(None)` is an already selected
/// kernel context without an address space.
///
/// # Safety
///
/// `percpu` must belong to this hardware thread. The distinct context guards
/// must lock the current and selected contexts, respectively. Any supplied
/// address-space guard must protect the selected context's address space.
/// The caller may hold only these guards; the switch releases them through
/// `switch_finish_hook` and retains the installed address-space read guard.
unsafe fn switch_to(
    percpu: &PercpuBlock,
    mut prev_context_guard: ArcRwLockWriteGuard<L4, Context>,
    mut next_context_guard: ArcRwLockWriteGuard<L4, Context>,
    selected_addr_space_guard: Option<Option<AddrSpaceSwitchReadGuard>>,
    switch_time: u128,
    was_idle: bool,
    #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
    switch_kind: crate::context::tickless::SwitchKind,
    token: &mut CleanLockToken,
) {
    let addr_space_guard = selected_addr_space_guard.unwrap_or_else(|| {
        next_context_guard.addr_space().ok().map(|addrsp| {
            // SAFETY: The selected context guard owns the address space and
            // stays locked until switch_finish_hook. The installed read guard
            // then protects the active space until the next context switch.
            unsafe { AddrSpaceSwitchReadGuard::new(addrsp.inner.read(token.token())) }
        })
    });

    // When direct-switching to contexts present on a different CPU's runqueue, the current context
    // can get removed from that runqueue (as it was already running) and hence *all* runqueues. We
    // thus check if it has been removed, and if so reinsert it to the fast wakeup queue.
    {
        let sched_ptr = percpu
            .switch_internals
            .sched_ctxt
            .borrow()
            .as_ref()
            .map_or_else(core::ptr::null, Arc::as_ptr);
        let current_ptr = Arc::as_ptr(ArcRwLockWriteGuard::rwlock(&prev_context_guard));

        if sched_ptr != current_ptr
            && prev_context_guard.queue_key.is_none()
            && matches!(prev_context_guard.status, context::Status::Runnable)
        {
            percpu
                .switch_internals
                .local_wakeup_list
                .borrow_mut()
                .push(WeakContextRef(Arc::downgrade(ArcRwLockWriteGuard::rwlock(
                    &prev_context_guard,
                ))));
        }
    }

    // Update context states and prepare for the switch.
    let prev_context = &mut *prev_context_guard;
    let next_context = &mut *next_context_guard;

    // Ferric Oxide: the sched.switch tracepoint (`kernel.trace`).
    crate::trace::trace_event!(
        ferric_trace::kernel::SCHED_SWITCH,
        prev_context.pid,
        next_context.pid,
        prev_context.debug_id,
        next_context.debug_id,
    );
    // Ferric Oxide: the sched.wake_run tracepoint: how long the next context waited between
    // `unblock_no_ipi` making it runnable and running here.
    #[cfg(feature = "trace_sched")]
    if next_context.woken_at != 0 {
        let wait = crate::trace::clock::now().saturating_sub(next_context.woken_at);
        next_context.woken_at = 0;
        crate::trace::trace_event!(
            ferric_trace::kernel::SCHED_WAKE_RUN,
            next_context.pid,
            next_context.debug_id,
            wait,
        );
    }

    // Set the previous context as "not running"
    prev_context.running = false;

    // Set the next context as "running"
    next_context.running = true;
    // Set the CPU ID for the next context
    next_context.cpu_id = Some(percpu.cpu_id);

    // Update times
    if !was_idle {
        prev_context.active_cpu_time += switch_time.saturating_sub(prev_context.switch_time);
    }
    next_context.switch_time = switch_time;
    if next_context.userspace {
        percpu.stats.set_state(cpu_stats::CpuState::User);
    } else {
        percpu.stats.set_state(cpu_stats::CpuState::Kernel);
    }
    unsafe {
        percpu
            .switch_internals
            .set_current_context(Arc::clone(ArcContextLockWriteGuard::rwlock(
                &next_context_guard,
            )));
    }

    // FIXME set the switch result in arch::switch_to instead
    let prev_context =
        unsafe { mem::transmute::<&'_ mut Context, &'_ mut Context>(&mut *prev_context_guard) };
    let next_context =
        unsafe { mem::transmute::<&'_ mut Context, &'_ mut Context>(&mut *next_context_guard) };

    percpu
        .switch_internals
        .switch_result
        .set(Some(SwitchResultInner {
            _prev_guard: prev_context_guard,
            _next_guard: next_context_guard,
            #[cfg(all(target_arch = "x86_64", feature = "time_tickless_idle"))]
            kind: switch_kind,
        }));

    /*let (ptrace_session, ptrace_flags) = if let Some((session, bp)) = ptrace::sessions()
        .get(&next_context.pid)
        .map(|s| (Arc::downgrade(s), s.data.lock().breakpoint))
    {
        (Some(session), bp.map_or(PtraceFlags::empty(), |f| f.flags))
    } else {
        (None, PtraceFlags::empty())
    };*/
    let ptrace_flags = PtraceFlags::empty();

    //*percpu.ptrace_session.borrow_mut() = ptrace_session;
    percpu.ptrace_flags.set(ptrace_flags);
    prev_context.inside_syscall = percpu.inside_syscall.replace(next_context.inside_syscall);

    #[cfg(feature = "profiling")]
    {
        percpu
            .switch_internals
            .current_dbg_id
            .store(next_context.debug_id, Ordering::Relaxed);
    }

    #[cfg(feature = "syscall_debug")]
    {
        let mut token = unsafe { CleanLockToken::new() }; // TODO
        let token = &mut token;
        prev_context.syscall_debug_info = percpu
            .syscall_debug_info
            .replace(next_context.syscall_debug_info);
        prev_context.syscall_debug_info.on_switch_from(token);
        next_context.syscall_debug_info.on_switch_to(token);
    }

    percpu
        .switch_internals
        .being_sigkilled
        .set(next_context.being_sigkilled);

    unsafe {
        percpu.new_addrsp_guard.set(addr_space_guard);
        arch::switch_to(prev_context, next_context);
    }
}

struct WorkStealingCandidate {
    key: ContextQueueKey,
    weight: u64,
    context_ref: WeakContextRef,
    guard: ArcRwLockWriteGuard<L4, Context>,
    addr_space: Option<AddrSpaceSwitchReadGuard>,
}

/// Holds per-CPU state necessary for context switching.
///
/// This struct contains information such as the idle context, current context, and PIT tick counts,
/// as well as fields required for managing ptrace sessions and signals.
pub struct ContextSwitchPercpu {
    switch_result: Cell<Option<SwitchResultInner>>,
    schedule_time: Cell<u128>,
    pit_ticks: Cell<usize>,

    current_ctxt: RefCell<Option<Arc<ContextLock>>>,
    sched_ctxt: RefCell<Option<Arc<ContextLock>>>,

    // TODO: just access current_ctxt directly?
    #[cfg(feature = "profiling")]
    pub(crate) current_dbg_id: core::sync::atomic::AtomicU32,

    /// The idle process.
    idle_ctxt: RefCell<Option<Arc<ContextLock>>>,
    pub(crate) being_sigkilled: Cell<bool>,

    // wakeups
    pub(crate) ipi_context_wakeup_list: Mutex<L4, Vec<WeakContextRef>>,
    pub(crate) local_wakeup_list: RefCell<Vec<WeakContextRef>>,
    tmp_wakeups: RefCell<Vec<(Option<u128>, WeakContextRef)>>,
    tmp_timers: RefCell<Vec<(u128, WeakContextRef)>>,

    /// Holds the data necessary for work-stealing
    /// (key, weight, context_ref, guard, addr_space)
    tmp_steal: RefCell<Vec<WorkStealingCandidate>>,

    /// Run Queue
    pub(crate) run_queue: SpinMutex<RunContextData>,

    pub(crate) stealable: AtomicBool,
    pub(crate) queue_len: AtomicUsize,
    pub(crate) total_weight: AtomicU64,
    /// Ferric Oxide: the current `schedule` call passed a runnable context over because a lock
    /// it needs was held elsewhere (see [`SwitchResult::Contended`]).
    passed_over: Cell<bool>,
}

impl ContextSwitchPercpu {
    pub const fn default() -> Self {
        Self {
            switch_result: Cell::new(None),
            schedule_time: Cell::new(0),
            pit_ticks: Cell::new(0),
            current_ctxt: RefCell::new(None),
            sched_ctxt: RefCell::new(None),
            idle_ctxt: RefCell::new(None),
            being_sigkilled: Cell::new(false),
            ipi_context_wakeup_list: Mutex::new(Vec::new()),
            local_wakeup_list: RefCell::new(Vec::new()),
            tmp_wakeups: RefCell::new(Vec::new()),
            tmp_timers: RefCell::new(Vec::new()),
            tmp_steal: RefCell::new(Vec::new()),
            run_queue: SpinMutex::new(RunContextData::new()),
            stealable: AtomicBool::new(false),
            queue_len: AtomicUsize::new(0),
            total_weight: AtomicU64::new(0),
            passed_over: Cell::new(false),

            #[cfg(feature = "profiling")]
            current_dbg_id: core::sync::atomic::AtomicU32::new(!0),
        }
    }

    /// Gets a reference to the raw current context slot.
    pub fn current_context_raw(&self) -> Ref<'_, Option<Arc<ContextLock>>> {
        self.current_ctxt.borrow()
    }

    /// Gets a reference to the current context, which will always be populated after the startup
    /// code (unless there are kernel bugs).
    pub fn current_context(&self) -> Ref<'_, Arc<ContextLock>> {
        Ref::map(self.current_ctxt.borrow(), |c| {
            c.as_ref().expect("no current context present")
        })
    }

    /// Gets a reference to the sched context, also always present after the startup code.
    pub fn sched_context(&self) -> Ref<'_, Arc<ContextLock>> {
        Ref::map(self.sched_ctxt.borrow(), |c| {
            c.as_ref().expect("no sched context present")
        })
    }

    /// Sets the current context.
    ///
    /// # Safety
    /// This function is unsafe as it modifies the context state directly.
    pub unsafe fn set_current_context(&self, new: Arc<ContextLock>) {
        *self.current_ctxt.borrow_mut() = Some(new);
    }

    pub unsafe fn set_sched_context(&self, new: Arc<ContextLock>) {
        *self.sched_ctxt.borrow_mut() = Some(new);
    }

    /// Sets the idle context to a new value.
    ///
    /// # Safety
    /// This function is unsafe as it modifies the idle context state directly.
    pub unsafe fn set_idle_context(&self, new: Arc<ContextLock>) {
        *self.idle_ctxt.borrow_mut() = Some(new);
    }

    /// Ferric Oxide: the idle context, or `None` on a CPU that never set up contexts (the
    /// `kernel.profiling` profiler CPU).
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    pub fn try_idle_context(&self) -> Option<Ref<'_, Arc<ContextLock>>> {
        super::idle::get(&self.idle_ctxt)
    }

    /// Retrieves the current idle context.
    pub fn idle_context(&self) -> Ref<'_, Arc<ContextLock>> {
        Ref::map(self.idle_ctxt.borrow(), |opt| {
            opt.as_ref().expect("no idle context present")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{context::Kstack, Context, ContextLock, Status, WeakContextRef};
    use alloc::sync::Arc;
    use core::{cmp::Reverse, sync::atomic::Ordering};

    fn test_context() -> ContextLock {
        ContextLock::new(
            Context::new(
                None,
                Kstack::new().expect("host test kernel stack cannot fail"),
            )
            .expect("host test context creation"),
        )
    }

    // FIXME: make this reusable to multiple tests
    #[cfg(test)]
    pub fn setup_cpus(count: u32) -> alloc::vec::Vec<&'static mut PercpuBlock> {
        let mut cpus = alloc::vec::Vec::new();

        for i in 0..count {
            let cpu = Box::leak(Box::new(PercpuBlock::init(LogicalCpuId::new(i))));

            unsafe {
                crate::percpu::init_tlb_shootdown(cpu.cpu_id, core::ptr::from_mut(cpu));

                let idle_context = Arc::new(test_context());
                cpu.switch_internals.set_idle_context(idle_context);
            }

            cpu.switch_internals
                .stealable
                .store(true, Ordering::Relaxed);

            if i > 0 {
                assert!(crate::publish_cpu(cpu.cpu_id));
            } else {
                PercpuBlock::set_mock_current(cpu as *const _);
            }

            cpus.push(cpu);
        }

        assert!(crate::cpu_count() == count);

        cpus
    }

    #[cfg(test)]
    pub fn new_context() -> Arc<ContextLock> {
        Arc::new(test_context())
    }

    #[cfg(test)]
    pub fn setup_contexts(count: usize) -> alloc::vec::Vec<Arc<ContextLock>> {
        let mut tasks = alloc::vec::Vec::new();
        for _ in 0..count {
            let task = new_context();
            unsafe {
                task.write_arc().status = crate::context::Status::Runnable;
            }
            tasks.push(task);
        }
        tasks
    }

    #[test]
    fn test_work_stealing() {
        let mut cpus = setup_cpus(2);
        let cpu1 = cpus.pop().unwrap();
        let cpu0 = cpus.pop().unwrap();

        let tasks = setup_contexts(4);
        let prev_context_0 = new_context();
        // for simplicity this is used for current context and not used in any queue
        // SAFETY: Mock CPU setup holds no ordered locks; the test keeps the
        // context and its guard alive while using the initial clean token.
        let (mut token, mut prev_guard_0) = unsafe {
            cpu0.switch_internals
                .set_current_context(Arc::clone(&prev_context_0));
            cpu1.switch_internals
                .set_current_context(Arc::clone(&prev_context_0));
            (CleanLockToken::new(), prev_context_0.write_arc())
        };
        // force switch to other context
        prev_guard_0.status = Status::Blocked;

        fn push_queue(
            task: &Arc<ContextLock>,
            id: u32,
            vtime: u64,
            queue: &mut spin::mutex::SpinMutexGuard<'_, RunContextData>,
        ) {
            queue.queue_insert(
                ContextQueueKey {
                    vd: VirtualTime::new(u128::from(vtime)),
                    rem_slice: Reverse(Duration::from_nanos(vtime)),
                    ctxt_id: id,
                },
                ContextQueueValue {
                    vtime: VirtualTime::new(u128::from(vtime)),
                    weight: 1024,
                    context_ref: WeakContextRef(Arc::downgrade(task)),
                },
            );
        }
        // q0 have empty queue
        {
            let mut q1 = cpu1.switch_internals.run_queue.lock();
            push_queue(&tasks[0], 0, 200, &mut q1);
            cpu1.switch_internals.queue_len.store(1, Ordering::Relaxed);
        }

        let chosen = select_next_context(
            cpu0,
            cpu0.cpu_id,
            1000,
            ScheduleReason::Reconsider,
            false,
            &mut prev_guard_0,
            &mut SmallVec::new(),
            &mut token,
        );

        // CPU 0 should be idling and NOT steal from CPU 1
        assert_eq!(cpu0.switch_internals.run_queue.lock().queue.len(), 0);
        assert_eq!(cpu1.switch_internals.run_queue.lock().queue.len(), 1);
        assert_eq!(cpu1.switch_internals.queue_len.load(Ordering::Relaxed), 1);

        assert!(chosen.is_some_and(|(g, _)| Arc::ptr_eq(
            &cpu0.switch_internals.idle_context(),
            ArcContextLockWriteGuard::rwlock(&g)
        )));

        // second test ---

        {
            let mut q1 = cpu1.switch_internals.run_queue.lock();
            push_queue(&tasks[1], 1, 300, &mut q1);
            push_queue(&tasks[2], 2, 400, &mut q1);
            push_queue(&tasks[3], 3, 500, &mut q1);
            cpu1.switch_internals.queue_len.store(4, Ordering::Relaxed);
        }

        let chosen = select_next_context(
            cpu0,
            cpu0.cpu_id,
            2000,
            ScheduleReason::Reconsider,
            false,
            &mut prev_guard_0,
            &mut SmallVec::new(),
            &mut token,
        );

        // CPU 0 should steal 2 tasks, 1 is pushed to its own queue
        assert_eq!(cpu0.switch_internals.run_queue.lock().queue.len(), 1);
        assert_eq!(cpu0.switch_internals.queue_len.load(Ordering::Relaxed), 1);
        assert_eq!(cpu1.switch_internals.run_queue.lock().queue.len(), 2);
        assert_eq!(cpu1.switch_internals.queue_len.load(Ordering::Relaxed), 2);
        assert!(chosen
            .is_some_and(|(g, _)| Arc::ptr_eq(&tasks[0], ArcContextLockWriteGuard::rwlock(&g))));

        // third test ---

        let chosen = select_next_context(
            cpu1,
            cpu1.cpu_id,
            2000,
            ScheduleReason::Reconsider,
            false,
            &mut prev_guard_0,
            &mut SmallVec::new(),
            &mut token,
        );

        // CPU 1 should not steal task yet, but it has something to do
        assert_eq!(cpu0.switch_internals.run_queue.lock().queue.len(), 1);
        assert_eq!(cpu0.switch_internals.queue_len.load(Ordering::Relaxed), 1);
        assert_eq!(cpu1.switch_internals.run_queue.lock().queue.len(), 2);
        assert_eq!(cpu1.switch_internals.queue_len.load(Ordering::Relaxed), 2);
        assert!(chosen
            .is_some_and(|(g, _)| Arc::ptr_eq(&tasks[1], ArcContextLockWriteGuard::rwlock(&g))));

        // fourth test ---

        let last_task = {
            cpu1.switch_internals.queue_len.store(0, Ordering::Relaxed);
            let mut q1 = cpu1.switch_internals.run_queue.lock();
            // move the extra task to cpu0
            q1.queue.pop_last().unwrap()
        };
        {
            let mut q0 = cpu0.switch_internals.run_queue.lock();
            q0.queue_insert(last_task.0, last_task.1);
            cpu0.switch_internals.queue_len.store(2, Ordering::Relaxed);
        };
        {
            let mut guard = unsafe { tasks[1].write_arc() };
            // make sure this will be skipped
            guard.status = Status::Blocked;
        }

        let chosen = select_next_context(
            cpu1,
            cpu1.cpu_id,
            2000,
            ScheduleReason::Reconsider,
            false,
            &mut prev_guard_0,
            &mut SmallVec::new(),
            &mut token,
        );

        // CPU 1 should steal 1 task from CPU 0 used as the chosen one
        assert_eq!(cpu0.switch_internals.run_queue.lock().queue.len(), 1);
        assert_eq!(cpu0.switch_internals.queue_len.load(Ordering::Relaxed), 1);
        assert_eq!(cpu1.switch_internals.run_queue.lock().queue.len(), 0);
        assert_eq!(cpu1.switch_internals.queue_len.load(Ordering::Relaxed), 0);
        assert!(chosen
            .is_some_and(|(g, _)| Arc::ptr_eq(&tasks[2], ArcContextLockWriteGuard::rwlock(&g))));
    }
}
