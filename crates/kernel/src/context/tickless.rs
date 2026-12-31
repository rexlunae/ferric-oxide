//! Pure per-CPU deadline selection for tickless-idle scheduling.
//!
//! This module is the host-testable half of the bounded Phase S tickless slice
//! (#186). It turns the deadlines a CPU has to serve into the one-shot timer
//! action from `ferric_sched_core::clock`: the earliest run-queue wake
//! deadline, active time-scheme/context timers, and the CPU's idle state.
//! The kernel adapter (`context/tickless_kernel.rs`) supplies the live clock,
//! reads those sources under the kernel's locks, applies the selected action to
//! the per-CPU local APIC one-shot timer, and tracks tick suppression.
//!
//! The rules are:
//!
//! - An **idle** CPU has no fairness preemption deadline. With no pending wake
//!   or timer deadline it disarms its one-shot timer and suppresses the periodic
//!   scheduler tick.
//! - A **busy** CPU keeps a fairness preemption deadline one interval ahead
//!   (the same cadence as the periodic path's three PIT ticks), unless a real
//!   deadline is sooner.
//! - The earliest pending deadline always wins, ordered by the wrapping
//!   `sched-core` comparison; a deadline at or before `now` fires immediately
//!   instead of arming a stale timer.
//! - A wake clears tick suppression and the next application re-arms the
//!   one-shot timer.

#![forbid(unsafe_code)]

use ferric_sched_core::{
    deadline_action, earliest_deadline, program_next_deadline, ClockEvent, ClockSource, TimerAction,
};

/// Fairness preemption interval for a busy CPU, in nanoseconds.
///
/// Mirrors the periodic path's three PIT intervals (`TICK_INTERVAL` in
/// `context/switch.rs` times the ~4.06 ms PIT period, about 12.19 ms), so a
/// busy CPU in tickless-idle mode keeps the same preemption cadence when its
/// next preemption is expressed as a one-shot deadline.
pub(crate) const PREEMPT_INTERVAL_NS: u64 = 12_186_741;

/// Deadline inputs for one CPU.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeadlineSources {
    /// Earliest pending wake deadline in the CPU's run queue, in monotonic
    /// nanoseconds.
    pub(crate) runqueue: Option<u64>,
    /// Earliest active time-scheme or context timer deadline, in monotonic
    /// nanoseconds.
    pub(crate) timer: Option<u64>,
    /// Whether the CPU is currently running its idle context.
    pub(crate) idle: bool,
}

impl DeadlineSources {
    fn deadlines(self) -> impl Iterator<Item = u64> {
        self.runqueue.into_iter().chain(self.timer)
    }
}

/// The selected timer plan for one scheduling decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TimerPlan {
    /// Absolute monotonic deadline to program, if any.
    pub(crate) deadline: Option<u64>,
    /// What to do with the per-CPU one-shot event.
    pub(crate) action: TimerAction,
    /// Whether the periodic scheduler tick should be suppressed on this CPU.
    pub(crate) suppress_tick: bool,
    /// Whether a due deadline must be served now instead of waiting for the
    /// timer interrupt (`action == TimerAction::FireNow`).
    pub(crate) fire_now: bool,
}

/// Selects the next absolute monotonic deadline for a CPU.
///
/// An idle CPU only has real deadlines; with none it returns `None` so the
/// one-shot timer is disarmed. A busy CPU also gets a preemption deadline one
/// [`PREEMPT_INTERVAL_NS`] ahead, unless a real deadline is earlier.
pub(crate) fn next_deadline(now: u64, sources: DeadlineSources) -> Option<u64> {
    let real = earliest_deadline(now, sources.deadlines());
    if sources.idle {
        return real;
    }
    let preempt = now.wrapping_add(PREEMPT_INTERVAL_NS);
    earliest_deadline(now, real.into_iter().chain(core::iter::once(preempt)))
}

/// Computes the timer plan for `sources` at monotonic time `now`.
pub(crate) fn plan(now: u64, sources: DeadlineSources) -> TimerPlan {
    let deadline = next_deadline(now, sources);
    let action = deadline_action(now, deadline);
    TimerPlan {
        deadline,
        action,
        suppress_tick: sources.idle,
        fire_now: matches!(action, TimerAction::FireNow),
    }
}

/// Applies the plan for `sources` to `event`, reading `clock`.
///
/// Uses `ferric_sched_core::program_next_deadline`, so redundant hardware
/// writes are skipped, an immediate deadline disarms the event for the caller
/// to serve, and an idle CPU with no deadlines leaves the event disarmed.
pub(crate) fn apply<C, E>(clock: &C, event: &mut E, sources: DeadlineSources) -> TimerPlan
where
    C: ClockSource + ?Sized,
    E: ClockEvent + ?Sized,
{
    let now = clock.now();
    let plan = plan(now, sources);
    let action = program_next_deadline(clock, event, plan.deadline);
    TimerPlan { action, ..plan }
}

/// Per-CPU tickless-idle state shared by the kernel adapter and host tests.
///
/// `apply` records whether the periodic scheduler tick is suppressed and marks
/// the path active (so timer interrupts can distinguish tickless arming from
/// the boot selftest). `on_wake` clears suppression immediately when a wake
/// arrives, before the next plan re-arms the one-shot timer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TicklessState {
    tick_suppressed: bool,
    active: bool,
}

impl TicklessState {
    /// A state before the scheduler has applied its first tickless plan.
    pub(crate) const fn new() -> Self {
        Self {
            tick_suppressed: false,
            active: false,
        }
    }

    /// Applies a plan and updates the suppression and active flags.
    pub(crate) fn apply<C, E>(
        &mut self,
        clock: &C,
        event: &mut E,
        sources: DeadlineSources,
    ) -> TimerPlan
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        let plan = apply(clock, event, sources);
        self.tick_suppressed = plan.suppress_tick;
        self.active = true;
        plan
    }

    /// Whether the periodic scheduler tick is currently suppressed.
    pub(crate) const fn tick_suppressed(&self) -> bool {
        self.tick_suppressed
    }

    /// Whether the scheduler has started arming the one-shot timer.
    pub(crate) const fn is_active(&self) -> bool {
        self.active
    }

    /// Records a wake: the idle suppression ends immediately and the next
    /// [`Self::apply`] re-arms the one-shot timer for the busy CPU.
    pub(crate) fn on_wake(&mut self) {
        self.tick_suppressed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferric_sched_core::clock::test_support::{FakeClock, FakeClockEvent};

    fn sources(runqueue: Option<u64>, timer: Option<u64>, idle: bool) -> DeadlineSources {
        DeadlineSources {
            runqueue,
            timer,
            idle,
        }
    }

    #[test]
    fn idle_with_no_deadlines_leaves_timer_disarmed() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        let mut state = TicklessState::new();

        let plan = state.apply(&clock, &mut event, sources(None, None, true));

        assert_eq!(plan.action, TimerAction::Disarm);
        assert_eq!(plan.deadline, None);
        assert!(plan.suppress_tick);
        assert!(!plan.fire_now);
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.arm_count(), 0);
        assert!(state.is_active());
        assert!(state.tick_suppressed());
    }

    #[test]
    fn earliest_deadline_wins() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();

        let plan = apply(&clock, &mut event, sources(Some(2_900), Some(2_500), false));
        assert_eq!(plan.deadline, Some(2_500));
        assert_eq!(plan.action, TimerAction::Arm { deadline: 2_500 });
        assert_eq!(event.armed_deadline(), Some(2_500));

        // A run-queue deadline earlier than the active timer wins too.
        let plan = apply(&clock, &mut event, sources(Some(2_300), Some(2_500), true));
        assert_eq!(plan.deadline, Some(2_300));
        assert_eq!(event.armed_deadline(), Some(2_300));

        // A busy CPU does not push a real deadline past its preemption timer.
        let plan = apply(&clock, &mut event, sources(None, None, false));
        assert_eq!(
            plan.deadline,
            Some(1_000u64.wrapping_add(PREEMPT_INTERVAL_NS))
        );
        let later = 1_000 + PREEMPT_INTERVAL_NS + 5_000;
        let plan = apply(&clock, &mut event, sources(None, Some(later), false));
        assert_eq!(
            plan.deadline,
            Some(1_000u64.wrapping_add(PREEMPT_INTERVAL_NS))
        );
    }

    #[test]
    fn deadline_in_the_past_fires_immediately() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        event.arm_absolute(1_000);

        let plan = apply(&clock, &mut event, sources(Some(999), None, true));
        assert_eq!(plan.deadline, Some(999));
        assert_eq!(plan.action, TimerAction::FireNow);
        assert!(plan.fire_now);
        assert_eq!(event.armed_deadline(), None);

        // A deadline equal to now is also due immediately.
        let plan = super::plan(1_000, sources(None, Some(1_000), true));
        assert_eq!(plan.action, TimerAction::FireNow);
        assert!(plan.fire_now);

        // An overdue deadline beats a future preemption deadline on a busy CPU.
        let plan = super::plan(1_000, sources(None, Some(500), false));
        assert_eq!(plan.deadline, Some(500));
        assert_eq!(plan.action, TimerAction::FireNow);
    }

    #[test]
    fn idle_suppresses_tick_and_wake_rearms() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        let mut state = TicklessState::new();

        // Idle with no deadlines: tick suppressed and timer disarmed.
        let plan = state.apply(&clock, &mut event, sources(None, None, true));
        assert!(state.tick_suppressed());
        assert_eq!(plan.action, TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);

        // A wake ends suppression at once; the busy plan re-arms the one-shot.
        state.on_wake();
        assert!(!state.tick_suppressed());
        let plan = state.apply(&clock, &mut event, sources(None, None, false));
        assert!(!state.tick_suppressed());
        assert!(!plan.suppress_tick);
        assert_eq!(
            plan.action,
            TimerAction::Arm {
                deadline: 1_000u64.wrapping_add(PREEMPT_INTERVAL_NS)
            }
        );
        assert_eq!(
            event.armed_deadline(),
            Some(1_000u64.wrapping_add(PREEMPT_INTERVAL_NS))
        );

        // An idle CPU with a wake deadline arms that deadline, still suppressing
        // the periodic tick; when the deadline arrives the busy plan re-arms.
        let waking = 5_000;
        let plan = state.apply(&clock, &mut event, sources(Some(waking), None, true));
        assert!(state.tick_suppressed());
        assert_eq!(plan.action, TimerAction::Arm { deadline: waking });
        assert_eq!(event.armed_deadline(), Some(waking));

        clock.set(waking);
        state.on_wake();
        let plan = state.apply(&clock, &mut event, sources(None, None, false));
        assert!(!state.tick_suppressed());
        assert_eq!(
            plan.action,
            TimerAction::Arm {
                deadline: waking.wrapping_add(PREEMPT_INTERVAL_NS)
            }
        );
        assert_eq!(
            event.armed_deadline(),
            Some(waking.wrapping_add(PREEMPT_INTERVAL_NS))
        );
    }
}
