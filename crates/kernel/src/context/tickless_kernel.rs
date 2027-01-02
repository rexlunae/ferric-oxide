//! Kernel adapter for the pure tickless-idle deadline selection.
//!
//! Compiled only with `kernel.time.tickless_idle` on x86_64 (`time_tickless_idle`
//! implies `time_one_shot`). The pure selection lives in `context/tickless.rs`
//! and uses the `ferric_sched_core::clock` deadline API. This module supplies
//! the live monotonic clock as a `ClockSource`, the per-CPU local APIC
//! one-shot timer as a `ClockEvent`, and reads the three deadline sources:
//!
//! - the earliest pending wake deadline in this CPU's run queue (`timers`),
//! - the earliest active time-scheme timeout deadline (on the BSP, where
//!   `timeout::trigger` delivers events today),
//! - whether this CPU is running its idle context.
//!
//! It programs the one-shot timer for the selected deadline, records tick
//! suppression per CPU, and re-arms on wake. The periodic PIT path remains the
//! default and fallback: with a one-shot backend the one-shot fairness
//! deadline is the single busy-preemption owner (the PIT tick only refreshes
//! the selected deadline), while the PIT still delivers time-scheme events and
//! schedules CPUs without a one-shot backend.

use core::cell::RefCell;

use ferric_sched_core::{ClockEvent, ClockSource};
use ferric_timed::Nanos;

use crate::{
    arch,
    context::{
        self,
        tickless::{
            busy_preemption, BusyPreemption, RawDeadlines, SwitchKind, TicklessClockEvent,
            TicklessState, TimerPlan,
        },
        timeout, ScheduleReason,
    },
    cpu_set::LogicalCpuId,
    percpu::PercpuBlock,
    sync::CleanLockToken,
    time,
};

/// The kernel's continuous monotonic clock as a `ferric_sched_core` clock source.
///
/// Samples the live monotonic clock on each read through the caller's token
/// (with no ordered locks held), so planning and hardware programming never
/// reuse a timestamp captured before queue collection.
struct KernelClock<'a, 't> {
    token: &'a RefCell<&'t mut CleanLockToken>,
}

impl ClockSource for KernelClock<'_, '_> {
    fn now(&self) -> u64 {
        let mut token = self.token.borrow_mut();
        u64::try_from(time::monotonic(*token)).unwrap_or(u64::MAX)
    }
}

/// This CPU's one-shot local APIC timer as a `ferric_sched_core` clock event.
struct KernelClockEvent<'a, 't> {
    token: &'a RefCell<&'t mut CleanLockToken>,
    fired: bool,
}

impl<'a, 't> KernelClockEvent<'a, 't> {
    const fn new(token: &'a RefCell<&'t mut CleanLockToken>) -> Self {
        Self {
            token,
            fired: false,
        }
    }

    fn live_now(&self) -> u64 {
        let mut token = self.token.borrow_mut();
        u64::try_from(time::monotonic(*token)).unwrap_or(u64::MAX)
    }

    fn arm_at(&mut self, now: u64, deadline: u64) {
        // `ArmResult::Unsupported` leaves the event disarmed; `arm_fired` stays
        // false and `apply` keeps the periodic tick enabled. A deadline that
        // expired during the rearm returns `Fired` with nothing armed, which
        // `arm_fired` exposes so `apply` serves it immediately.
        self.fired = matches!(
            arch::timer::arm_next(Nanos::new(now), Nanos::new(deadline)),
            arch::timer::ArmResult::Fired
        );
    }
}

impl ClockEvent for KernelClockEvent<'_, '_> {
    fn arm_absolute(&mut self, deadline: u64) {
        // Sample the live monotonic clock immediately before programming so
        // the due check and relative TSC interval cannot use a stale snapshot
        // from before queue collection.
        let now = self.live_now();
        self.arm_at(now, deadline);
    }

    fn disarm(&mut self) {
        self.fired = false;
        arch::timer::disarm();
    }

    fn armed_deadline(&self) -> Option<u64> {
        arch::timer::armed_deadline().map(Nanos::get)
    }

    fn arm_fired(&self) -> bool {
        self.fired
    }
}

impl TicklessClockEvent for KernelClockEvent<'_, '_> {
    fn arm_relative(&mut self, _clock: &dyn ClockSource, lead_ns: u64) {
        // Derive the retry deadline from the same live monotonic sample passed
        // to `arm_next`, so a vCPU pause or VM-exit between reading the clock
        // and programming hardware cannot expire a short relative lead.
        let now = self.live_now();
        let mut deadline = now.wrapping_add(lead_ns);
        // `ferric_timed::ArmedDeadline` treats 0 as disarmed; keep a wrapped
        // non-zero relative lead non-zero so the hardware event stays tracked.
        if lead_ns > 0 && deadline == 0 {
            deadline = 1;
        }
        self.arm_at(now, deadline);
    }
}

fn current_is_idle(percpu: &PercpuBlock) -> bool {
    percpu
        .switch_internals
        .try_idle_context()
        .is_some_and(|idle| context::is_current(&idle))
}

fn collect_raw_deadlines(
    percpu: &PercpuBlock,
    idle: bool,
    token: &mut CleanLockToken,
    event_fired: bool,
) -> RawDeadlines {
    let runqueue = {
        let run_queue = percpu.switch_internals.run_queue.lock();
        run_queue.timers.first().map(|(wake, _)| *wake)
    };
    let timer = if percpu.cpu_id == LogicalCpuId::BSP {
        timeout::next_deadline(token)
    } else {
        None
    };
    RawDeadlines {
        runqueue,
        timer,
        idle,
        one_shot_available: arch::timer::backend().is_some(),
        event_fired,
    }
}

fn update_state(percpu: &PercpuBlock, state: TicklessState) {
    percpu.one_shot.tickless.set(state);
}

/// Lets this CPU's tickless path program the one-shot timer.
///
/// Called from the scheduler loop (`startup::run_userspace`) once the boot
/// lateness series and selftest have finished. Boot PIT and IPI ticks before
/// this point leave the selftest deadline and its fired flag to the selftest.
pub(crate) fn enable() {
    let percpu = PercpuBlock::current();
    let mut state = percpu.one_shot.tickless.get();
    state.enable();
    update_state(percpu, state);
}

/// Whether the scheduler has enabled tickless operation on this CPU.
fn enabled() -> bool {
    PercpuBlock::current().one_shot.tickless.get().is_enabled()
}

/// Recomputes this CPU's next timer deadline and programs the one-shot timer.
///
/// Call with interrupts disabled and no ordered lock held. `event_fired` says
/// the armed one-shot event's hardware interrupt has already fired, so its
/// recorded deadline is stale even if the monotonic clock still reads slightly
/// before it. Updates the per-CPU tick-suppression state and returns the
/// selected plan, or `None` while the scheduler has not yet enabled tickless
/// operation (`enable`), leaving the timer and fired flag to the boot selftest.
pub(crate) fn refresh(token: &mut CleanLockToken, event_fired: bool) -> Option<TimerPlan> {
    let percpu = PercpuBlock::current();
    let mut state = percpu.one_shot.tickless.get();
    if !state.is_enabled() {
        return None;
    }
    let idle = current_is_idle(percpu);
    let event_fired = event_fired || arch::timer::fired();
    let token = RefCell::new(token);
    let clock = KernelClock { token: &token };
    let mut event = KernelClockEvent::new(&token);
    let plan = state.refresh(
        || {
            let mut token = token.borrow_mut();
            collect_raw_deadlines(percpu, idle, *token, event_fired)
        },
        &clock,
        &mut event,
    )?;
    update_state(percpu, state);
    Some(plan)
}

/// Whether this CPU's periodic scheduler tick is currently suppressed.
pub(crate) fn tick_suppressed() -> bool {
    PercpuBlock::current()
        .one_shot
        .tickless
        .get()
        .tick_suppressed()
}

/// Whether the scheduler has started using the tickless path on this CPU.
pub(crate) fn active() -> bool {
    PercpuBlock::current().one_shot.tickless.get().is_active()
}

/// Records a wake on this CPU: ends idle tick suppression immediately.
///
/// Callers hold ordered guards or can be on the wake path of another context,
/// so this does not read the clock or rearm the one-shot timer here. The
/// scheduler's next refresh (or leaving the idle context) arms the busy
/// preemption deadline with a timestamp read outside those guards.
pub(crate) fn on_wake() {
    clear_tick_suppression(TicklessState::on_wake);
}

/// Programs this CPU's one-shot timer on the incoming context at switch
/// completion, after all context and address-space locks have been released.
///
/// Called from `context::switch::switch_finish_hook` with interrupts disabled
/// and a clean lock token. `switch_kind` distinguishes a scheduled switch
/// (from `schedule()`) from a direct handoff (`direct_switch_to` or
/// `try_direct_switch_back`), so a reached or already-fired fairness deadline
/// on a direct handoff arms the short retry lead instead of starting a fresh
/// preemption interval. Handles both busy-to-busy handoffs (without leaving
/// rearming on the outgoing thread's stack) and idle-to-busy exits (clearing
/// cached suppression and arming from a post-collection clock reading).
pub(crate) fn on_switch_finish(token: &mut CleanLockToken, switch_kind: SwitchKind) {
    let percpu = PercpuBlock::current();
    let mut state = percpu.one_shot.tickless.get();
    if !state.is_enabled() {
        return;
    }
    let idle = current_is_idle(percpu);
    let event_fired = arch::timer::fired();
    let token = RefCell::new(token);
    let clock = KernelClock { token: &token };
    let mut event = KernelClockEvent::new(&token);
    if state
        .on_switch_finish(
            || {
                let mut token = token.borrow_mut();
                collect_raw_deadlines(percpu, idle, *token, event_fired)
            },
            &clock,
            &mut event,
            switch_kind,
        )
        .is_some()
    {
        update_state(percpu, state);
        // Any due busy handoff has already programmed its hardware retry via
        // single-sample `arm_relative` (which cleared `fired`), so consuming
        // any prior fired flag cannot drop a pending preemption retry.
        arch::timer::take_fired();
    }
}

fn clear_tick_suppression(update: impl FnOnce(&mut TicklessState)) {
    let percpu = PercpuBlock::current();
    let mut state = percpu.one_shot.tickless.get();
    update(&mut state);
    update_state(percpu, state);
}

/// Whether the periodic PIT tick should run the busy scheduling and signal
/// pass on this CPU.
///
/// Once tickless operation is active with a one-shot backend, the one-shot
/// timer is the single busy-preemption owner; the periodic tick only refreshes
/// the timer state and does not run a second scheduling pass.
pub(crate) fn periodic_schedule_pass() -> bool {
    let state = PercpuBlock::current().one_shot.tickless.get();
    matches!(
        busy_preemption(state.is_active(), arch::timer::backend().is_some()),
        BusyPreemption::PeriodicPit
    )
}

/// Handles a local APIC timer interrupt when the tickless path is active.
///
/// The boot selftest consumes its own fired flag, so a fire before the
/// scheduler enables tickless operation is left to it. Otherwise a due fire
/// delivers time-scheme timeouts, reconsiders scheduling and re-arms; the
/// preemption's signal pass runs when the preempted context resumes (see
/// [`preempt_with_signals`]).
pub(crate) fn on_timer_fire() {
    if !enabled() || !active() || !arch::timer::fired() {
        return;
    }
    // Keep the fired flag set until either the switch-completion hook on the
    // incoming context or the refresh below (when this context continues)
    // consumes it, so the next refresh sees that the armed event already
    // fired even if the monotonic clock still reads slightly before the
    // recorded deadline.
    // SAFETY: the timer interrupt handler runs with interrupts disabled on
    // this CPU and holds no ordered lock when it enters the scheduling path.
    let mut token = unsafe { CleanLockToken::new() };
    timeout::trigger(&mut token);
    preempt_with_signals(&mut token);
    let Some(plan) = refresh(&mut token, arch::timer::fired()) else {
        arch::timer::take_fired();
        return;
    };
    if plan.fire_now {
        timeout::trigger(&mut token);
        preempt_with_signals(&mut token);
        let _ = refresh(&mut token, arch::timer::fired());
    }
    arch::timer::take_fired();
}

/// Preempts and runs the signal pass on the outgoing context's resume path.
///
/// The LAPIC timer vector is installed with `interrupt_stack!`, so its frame
/// holds the complete `InterruptStack` that Linux signal delivery copies into
/// the `rt_sigframe` and restores on `rt_sigreturn`. `context::switch` saves
/// the outgoing context's kernel stack and returns there only when that
/// context is selected again, so the `signal_handler` call after it belongs to
/// the preempted context and runs before that context can return to user
/// space. `schedule` resets the PIT tick counter on every switch, so this pass
/// keeps pending signals (including `SIGKILL`) prompt without relying on a
/// later PIT tick on some other context.
fn preempt_with_signals(token: &mut CleanLockToken) {
    let _ = context::switch(ScheduleReason::Preempt, token);
    crate::context::signal::signal_handler(token);
}

/// Refreshes the one-shot timer after a periodic PIT tick.
///
/// A due deadline first runs the time-scheme and scheduling/signal passes so a
/// run-queue wake that expired during the refresh cannot stay blocked until
/// periodic preemption, then the plan is refreshed again.
pub(crate) fn on_tick(token: &mut CleanLockToken) {
    let Some(plan) = refresh(token, false) else {
        return;
    };
    if plan.fire_now {
        timeout::trigger(token);
        preempt_with_signals(token);
        let _ = refresh(token, false);
        arch::timer::take_fired();
    }
}

/// Applies the tickless plan before an idle CPU halts; returns whether a due
/// deadline was serviced synchronously (`true` means retry the idle loop
/// instead of halting).
pub(crate) fn before_halt(token: &mut CleanLockToken) -> bool {
    let Some(plan) = refresh(token, false) else {
        return false;
    };
    if plan.fire_now {
        timeout::trigger(token);
        arch::timer::take_fired();
        return true;
    }
    false
}
