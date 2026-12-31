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
//! default and fallback: it still drives busy preemption and time-scheme
//! delivery; this slice suppresses its scheduler tick on idle CPUs.

use ferric_sched_core::{ClockEvent, ClockSource, TimerAction};
use ferric_timed::Nanos;

use crate::{
    arch,
    context::{
        self,
        tickless::{
            DeadlineSources, TicklessState, TimerPlan, PREEMPT_INTERVAL_NS,
        },
        timeout, ScheduleReason,
    },
    cpu_set::LogicalCpuId,
    percpu::PercpuBlock,
    sync::CleanLockToken,
    time,
};

/// The kernel's continuous monotonic clock as a `ferric_sched_core` clock source.
struct KernelClock;

impl ClockSource for KernelClock {
    fn now(&self) -> u64 {
        let now = time::monotonic_now();
        u64::try_from(now).unwrap_or(u64::MAX)
    }
}

/// This CPU's one-shot local APIC timer as a `ferric_sched_core` clock event.
struct KernelClockEvent {
    fired: bool,
}

impl KernelClockEvent {
    const fn new() -> Self {
        Self { fired: false }
    }
}

impl ClockEvent for KernelClockEvent {
    fn arm_absolute(&mut self, deadline: u64) {
        // `ArmResult::Unsupported` leaves the event disarmed; `arm_fired` stays
        // false and `apply` keeps the periodic tick enabled. A deadline that
        // expired during the rearm returns `Fired` with nothing armed, which
        // `arm_fired` exposes so `apply` serves it immediately.
        self.fired = matches!(
            arch::timer::rearm(Nanos::new(deadline)),
            arch::timer::ArmResult::Fired
        );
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

fn current_is_idle(percpu: &PercpuBlock) -> bool {
    percpu
        .switch_internals
        .try_idle_context()
        .is_some_and(|idle| context::is_current(&idle))
}

fn collect_sources(
    percpu: &PercpuBlock,
    idle: bool,
    token: &mut CleanLockToken,
    event_fired: bool,
) -> DeadlineSources {
    let runqueue = {
        let run_queue = percpu.switch_internals.run_queue.lock();
        run_queue.timers.first().map(|(wake, _)| *wake)
    };
    let timer = if percpu.cpu_id == LogicalCpuId::BSP {
        timeout::stats(token).next_monotonic_ns
    } else {
        None
    };
    DeadlineSources {
        runqueue: runqueue.and_then(|deadline| u64::try_from(deadline).ok()),
        timer: timer.and_then(|deadline| u64::try_from(deadline).ok()),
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
    let sources = collect_sources(percpu, idle, token, event_fired);
    let mut event = KernelClockEvent::new();
    let plan = state.apply(&KernelClock, &mut event, sources)?;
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

/// Records a wake on this CPU: ends idle tick suppression immediately and arms
/// the one-shot timer for the next busy preemption if no earlier deadline is
/// pending.
pub(crate) fn on_wake() {
    leave_idle(TicklessState::on_wake);
}

/// Ends idle tick suppression and arms the busy preemption one-shot when this
/// CPU leaves its idle context for a busy one.
///
/// A switch off the idle context need not come from a wake (a due run-queue
/// deadline serviced by `before_halt`, or work stolen from another CPU), so
/// the cached idle suppression must not survive the handoff and make
/// `switch::tick` skip the busy CPU's tick and re-arm.
pub(crate) fn on_idle_exit() {
    leave_idle(TicklessState::on_idle_exit);
}

fn leave_idle(update: impl FnOnce(&mut TicklessState)) {
    let percpu = PercpuBlock::current();
    let mut state = percpu.one_shot.tickless.get();
    update(&mut state);
    update_state(percpu, state);
    if !state.is_enabled() || !state.is_active() {
        return;
    }
    let now = KernelClock.now();
    let deadline = now.wrapping_add(PREEMPT_INTERVAL_NS);
    let _ = arch::timer::arm_next(Nanos::new(now), Nanos::new(deadline));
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
    // Keep the fired flag set until the refresh below consumes it: if
    // `preempt_with_signals` switches away, the other context's refresh must
    // see that the armed event already fired (its monotonic clock may still
    // read slightly before the recorded deadline) instead of leaving the
    // stale deadline covering the next event.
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

/// Re-arms after a periodic fallback tick on a busy CPU.
pub(crate) fn on_tick(token: &mut CleanLockToken) {
    let Some(plan) = refresh(token, false) else {
        return;
    };
    if matches!(plan.action, TimerAction::FireNow) {
        timeout::trigger(token);
        let _ = refresh(token, false);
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
        return true;
    }
    false
}
