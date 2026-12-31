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
//!   scheduler tick, but only when a one-shot backend exists and actually armed
//!   the selected deadline; without one the periodic tick stays enabled.
//! - A **busy** CPU keeps a fairness preemption deadline one interval ahead
//!   (the same cadence as the periodic path's three PIT ticks), unless a real
//!   deadline is sooner.
//! - The earliest pending deadline always wins, ordered by the wrapping
//!   `sched-core` comparison; a deadline at or before `now` fires immediately
//!   instead of arming a stale timer.
//! - An already armed future deadline is kept when a later one is programmed,
//!   so a periodic refresh cannot slide the one-shot forward; a wake or a
//!   switch off the idle context clears tick suppression and the next
//!   application re-arms the one-shot timer.
//! - A CPU starts **disabled**: boot PIT and IPI ticks (`init_cpu`'s lateness
//!   series and the BSP selftest) run before the scheduler owns the timer, so
//!   [`TicklessState::apply`] does nothing until the scheduler loop calls
//!   [`TicklessState::enable`]. Boot ticks therefore leave the selftest
//!   deadline armed and its fired flag untouched.
//! - A tickless preemption fire **never delivers signals itself**. The local
//!   APIC timer vector is installed with `interrupt!`, whose partial frame
//!   saves the scratch registers and the `iret` frame but not the preserved
//!   registers that Linux signal delivery copies into the `rt_sigframe` and
//!   restores on `rt_sigreturn`. A one-shot fire therefore records a pending
//!   signal check on this CPU ([`TicklessState::request_signal_check`]);
//!   `switch::tick` consumes it on the next full-frame PIT tick
//!   (`interrupt_stack!`) and runs `signal_handler` there, so pending signals
//!   (including `SIGKILL`) are delivered promptly without corrupting saved
//!   registers.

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
    /// Whether this CPU has a one-shot timer backend. Without one the periodic
    /// tick must stay enabled as the fallback even while idle.
    pub(crate) one_shot_available: bool,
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
        suppress_tick: sources.idle && sources.one_shot_available,
        fire_now: matches!(action, TimerAction::FireNow),
    }
}

/// Whether an already armed deadline is stale at `now`: `now` has reached it,
/// so it may already have fired and may be replaced. A deadline still in the
/// future is kept, so programming a later deadline never slides an earlier
/// one-shot forward.
pub(crate) fn armed_reached(now: u64, armed: Option<u64>) -> bool {
    match armed {
        Some(armed) => now.wrapping_sub(armed) >> 63 == 0,
        None => false,
    }
}

/// Applies the plan for `sources` to `event`, reading `clock`.
///
/// Uses `ferric_sched_core::program_next_deadline`, so redundant hardware
/// writes are skipped, an immediate deadline disarms the event for the caller
/// to serve, and an idle CPU with no deadlines leaves the event disarmed. A
/// failed arm (the adapter's `ArmResult::Unsupported` leaves the event
/// unarmed) never suppresses the periodic fallback tick.
pub(crate) fn apply<C, E>(clock: &C, event: &mut E, sources: DeadlineSources) -> TimerPlan
where
    C: ClockSource + ?Sized,
    E: ClockEvent + ?Sized,
{
    let now = clock.now();
    let plan = plan(now, sources);
    let action = program_next_deadline(clock, event, plan.deadline);
    let armed = match action {
        TimerAction::Arm { .. } => event.armed_deadline().is_some(),
        _ => true,
    };
    TimerPlan {
        action,
        suppress_tick: plan.suppress_tick && armed,
        fire_now: matches!(action, TimerAction::FireNow),
        deadline: plan.deadline,
    }
}

/// Per-CPU tickless-idle state shared by the kernel adapter and host tests.
///
/// `apply` records whether the periodic scheduler tick is suppressed and marks
/// the path active (so timer interrupts can distinguish tickless arming from
/// the boot selftest), but only after [`Self::enable`] says the scheduler owns
/// the timer. `on_wake` clears suppression immediately when a wake arrives,
/// before the next plan re-arms the one-shot timer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TicklessState {
    tick_suppressed: bool,
    active: bool,
    enabled: bool,
    signal_check_pending: bool,
}

impl TicklessState {
    /// A disabled state before the scheduler has taken ownership of the timer.
    pub(crate) const fn new() -> Self {
        Self {
            tick_suppressed: false,
            active: false,
            enabled: false,
            signal_check_pending: false,
        }
    }

    /// Lets the scheduler's tickless path program the timer on this CPU.
    ///
    /// Called from the scheduler loop once the boot lateness series and
    /// selftest have finished, so boot PIT and IPI ticks cannot disarm the
    /// selftest deadline or consume its fired flag.
    pub(crate) fn enable(&mut self) {
        self.enabled = true;
    }

    /// Whether the scheduler owns the timer on this CPU.
    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Applies a plan and updates the suppression and active flags, once the
    /// scheduler has enabled tickless operation on this CPU.
    ///
    /// Returns `None` without touching `event` or this state while disabled,
    /// so boot ticks leave the selftest timer alone.
    pub(crate) fn apply<C, E>(
        &mut self,
        clock: &C,
        event: &mut E,
        sources: DeadlineSources,
    ) -> Option<TimerPlan>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        if !self.enabled {
            return None;
        }
        let plan = apply(clock, event, sources);
        self.tick_suppressed = plan.suppress_tick;
        self.active = true;
        Some(plan)
    }

    /// Whether the periodic scheduler tick is currently suppressed.
    pub(crate) const fn tick_suppressed(&self) -> bool {
        self.tick_suppressed
    }

    /// Whether the scheduler has started arming the one-shot timer.
    pub(crate) const fn is_active(&self) -> bool {
        self.active
    }

    /// Records that this CPU owes a pending signal check on the next full-frame
    /// scheduler tick.
    ///
    /// The tickless one-shot handler runs on the partial `interrupt!` LAPIC
    /// frame, which does not save the preserved registers Linux signal
    /// delivery reads and restores, so it defers `signal_handler` instead of
    /// running it there.
    pub(crate) fn request_signal_check(&mut self) {
        self.signal_check_pending = true;
    }

    /// Takes the pending signal check, clearing it for the next tick.
    pub(crate) fn take_signal_check(&mut self) -> bool {
        core::mem::replace(&mut self.signal_check_pending, false)
    }

    /// Records that this CPU left its idle context for a busy one: cached idle
    /// tick suppression ends immediately, even before the next plan runs, so
    /// the periodic fallback tick cannot keep returning early on the busy CPU.
    pub(crate) fn on_idle_exit(&mut self) {
        self.tick_suppressed = false;
    }

    /// Records a wake: the idle suppression ends immediately and the next
    /// [`Self::apply`] re-arms the one-shot timer for the busy CPU.
    pub(crate) fn on_wake(&mut self) {
        self.on_idle_exit();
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
            one_shot_available: true,
        }
    }

    /// A state whose scheduler has taken ownership of the timer.
    fn enabled_state() -> TicklessState {
        let mut state = TicklessState::new();
        state.enable();
        state
    }

    /// A one-shot event with the kernel adapter's `rearm` rule: an already
    /// armed future deadline is kept, and a reached deadline is replaced.
    struct RefreshEvent<'a> {
        clock: &'a FakeClock,
        armed: core::cell::Cell<Option<u64>>,
    }

    impl<'a> RefreshEvent<'a> {
        fn new(clock: &'a FakeClock) -> Self {
            Self {
                clock,
                armed: core::cell::Cell::new(None),
            }
        }
    }

    impl ClockEvent for RefreshEvent<'_> {
        fn arm_absolute(&mut self, deadline: u64) {
            if armed_reached(self.clock.now(), self.armed.get()) {
                self.armed.set(None);
            }
            let keep_existing = self.armed.get().is_some_and(|armed| {
                matches!(
                    deadline_action(armed, Some(deadline)),
                    TimerAction::Arm { .. }
                )
            });
            if !keep_existing {
                self.armed.set(Some(deadline));
            }
        }

        fn disarm(&mut self) {
            self.armed.set(None);
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.armed.get()
        }
    }

    /// A backend with no one-shot capability: arming leaves the event unarmed
    /// (`ArmResult::Unsupported` in the kernel adapter).
    struct UnsupportedEvent;

    impl ClockEvent for UnsupportedEvent {
        fn arm_absolute(&mut self, _deadline: u64) {}

        fn disarm(&mut self) {}

        fn armed_deadline(&self) -> Option<u64> {
            None
        }
    }

    #[test]
    fn idle_with_no_deadlines_leaves_timer_disarmed() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        let mut state = enabled_state();

        let plan = state
            .apply(&clock, &mut event, sources(None, None, true))
            .expect("enabled tickless plan");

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
        let mut state = enabled_state();

        // Idle with no deadlines: tick suppressed and timer disarmed.
        let plan = state
            .apply(&clock, &mut event, sources(None, None, true))
            .expect("enabled tickless plan");
        assert!(state.tick_suppressed());
        assert_eq!(plan.action, TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);

        // A wake ends suppression at once; the busy plan re-arms the one-shot.
        state.on_wake();
        assert!(!state.tick_suppressed());
        let plan = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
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
        let plan = state
            .apply(&clock, &mut event, sources(Some(waking), None, true))
            .expect("enabled tickless plan");
        assert!(state.tick_suppressed());
        assert_eq!(plan.action, TimerAction::Arm { deadline: waking });
        assert_eq!(event.armed_deadline(), Some(waking));

        clock.set(waking);
        state.on_wake();
        let plan = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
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

    #[test]
    fn refresh_keeps_earlier_future_preemption_deadline() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        let first_plan = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
        let first = first_plan
            .deadline
            .expect("a busy plan has a preemption deadline");
        assert_eq!(first, 1_000_000u64.wrapping_add(PREEMPT_INTERVAL_NS));
        assert_eq!(event.armed_deadline(), Some(first));

        // Every ~4 ms PIT tick refreshes the busy plan with a later deadline.
        // The earlier future deadline must stay armed instead of sliding.
        for _ in 0..3 {
            clock.advance(4_060_000);
            let plan = state
                .apply(&clock, &mut event, sources(None, None, false))
                .expect("enabled tickless plan");
            let later = plan
                .deadline
                .expect("a busy plan has a preemption deadline");
            assert!(later > first);
            assert!(!armed_reached(clock.now(), Some(first)));
            assert_eq!(event.armed_deadline(), Some(first));
        }

        // Once the clock reaches the deadline it is stale and may be replaced.
        clock.set(first);
        assert!(armed_reached(clock.now(), event.armed_deadline()));
        assert!(!armed_reached(clock.now(), None));
    }

    #[test]
    fn idle_without_one_shot_backend_does_not_suppress_tick() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        let mut state = enabled_state();
        let no_backend = DeadlineSources {
            one_shot_available: false,
            ..sources(None, None, true)
        };

        let plan = state
            .apply(&clock, &mut event, no_backend)
            .expect("enabled tickless plan");
        assert_eq!(plan.action, TimerAction::Disarm);
        assert!(!plan.suppress_tick);
        assert!(!state.tick_suppressed());

        // An idle CPU with a pending deadline still cannot suppress when the
        // one-shot backend is missing.
        let plan = state
            .apply(
                &clock,
                &mut event,
                DeadlineSources {
                    one_shot_available: false,
                    ..sources(Some(5_000), None, true)
                },
            )
            .expect("enabled tickless plan");
        assert_eq!(plan.action, TimerAction::Arm { deadline: 5_000 });
        assert!(!plan.suppress_tick);
        assert!(!state.tick_suppressed());
    }

    #[test]
    fn unsupported_arm_does_not_suppress_tick() {
        let clock = FakeClock::new(1_000);
        let mut event = UnsupportedEvent;
        let mut state = enabled_state();

        let plan = state
            .apply(&clock, &mut event, sources(Some(5_000), None, true))
            .expect("enabled tickless plan");
        assert_eq!(plan.action, TimerAction::Arm { deadline: 5_000 });
        assert!(!plan.suppress_tick);
        assert!(!state.tick_suppressed());
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn leaving_idle_clears_cached_suppression_before_next_plan() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        let mut state = enabled_state();

        // `before_halt`: an idle CPU with a due run-queue deadline suppresses
        // the tick and disarms its event for the caller to service.
        let plan = state
            .apply(&clock, &mut event, sources(Some(1_000), None, true))
            .expect("enabled tickless plan");
        assert_eq!(plan.action, TimerAction::FireNow);
        assert!(plan.fire_now);
        assert!(state.tick_suppressed());
        assert_eq!(event.armed_deadline(), None);

        // Leaving idle for a busy context clears the cached suppression even
        // before the next plan runs, so `switch::tick` cannot skip the busy CPU.
        state.on_idle_exit();
        assert!(!state.tick_suppressed());

        clock.advance(100);
        let plan = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
        assert!(!plan.suppress_tick);
        assert!(!state.tick_suppressed());
        let armed = clock.now().wrapping_add(PREEMPT_INTERVAL_NS);
        assert_eq!(plan.action, TimerAction::Arm { deadline: armed });
        assert_eq!(event.armed_deadline(), Some(armed));
    }

    #[test]
    fn boot_tick_before_scheduler_enable_leaves_selftest_timer_alone() {
        let clock = FakeClock::new(1_000);
        let mut event = RefreshEvent::new(&clock);
        // The boot selftest owns the one-shot timer until the scheduler does.
        let selftest_deadline = 500_000;
        event.arm_absolute(selftest_deadline);
        let mut state = TicklessState::new();
        assert!(!state.is_enabled());

        // A boot PIT tick while kmain is idle and the run queue is empty must
        // not disarm the selftest deadline, activate the path or consume the
        // fired flag.
        let plan = state.apply(&clock, &mut event, sources(None, None, true));
        assert_eq!(plan, None);
        assert_eq!(event.armed_deadline(), Some(selftest_deadline));
        assert!(!state.is_active());
        assert!(!state.tick_suppressed());

        // Once the scheduler loop enables tickless operation, the same idle
        // refresh applies the plan normally.
        state.enable();
        assert!(state.is_enabled());
        let plan = state
            .apply(&clock, &mut event, sources(None, None, true))
            .expect("enabled tickless plan");
        assert_eq!(plan.action, TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
        assert!(state.is_active());
        assert!(state.tick_suppressed());
    }

    /// Periodic PIT ticks in one preemption interval, mirroring `TICK_INTERVAL`
    /// in `context/switch.rs`.
    const PIT_TICKS: usize = 3;

    /// One CPU's scheduling cadence across the periodic PIT tick path
    /// (`switch::tick`) and the tickless one-shot fire path (`on_timer_fire`).
    ///
    /// The real LAPIC interrupt frame cannot be exercised on the host: it is
    /// produced by the kernel's x86-64 assembly entry stub (`interrupt!` versus
    /// `interrupt_stack!`). This model encodes the decision each path makes:
    /// a tickless one-shot fire only records a pending check, and the next
    /// full-frame PIT tick consumes it and runs the signal pass.
    struct SignalCadenceModel {
        pit_ticks: usize,
        signal_passes: usize,
        pending_signal_check: bool,
        sigkill_pending: bool,
        sigkill_delivered: bool,
    }

    impl SignalCadenceModel {
        fn new() -> Self {
            Self {
                pit_ticks: 0,
                signal_passes: 0,
                pending_signal_check: false,
                sigkill_pending: false,
                sigkill_delivered: false,
            }
        }

        /// Mirrors `switch::tick`: every third PIT tick switches and runs
        /// `signal_handler`, and `schedule` resets the PIT tick count. A
        /// pending check from a tickless fire is consumed on the very next
        /// full-frame PIT tick instead, so a pending `SIGKILL` is not delayed.
        fn pit_tick(&mut self) {
            self.pit_ticks += 1;
            let deferred = core::mem::replace(&mut self.pending_signal_check, false);
            if deferred || self.pit_ticks >= PIT_TICKS {
                self.pit_ticks = 0;
                self.deliver_signal_pass();
            }
        }

        /// Mirrors `on_timer_fire` on the partial LAPIC frame: the switch
        /// resets the PIT count, but signal delivery is deferred, never run on
        /// that frame.
        fn one_shot_fire(&mut self) {
            self.pit_ticks = 0;
            self.pending_signal_check = true;
        }

        fn deliver_signal_pass(&mut self) {
            self.signal_passes += 1;
            if self.sigkill_pending {
                self.sigkill_pending = false;
                self.sigkill_delivered = true;
            }
        }
    }

    #[test]
    fn periodic_pit_signal_cadence_is_unchanged() {
        let mut periodic = SignalCadenceModel::new();
        for _ in 0..2 * PIT_TICKS {
            periodic.pit_tick();
        }
        assert_eq!(periodic.signal_passes, 2);
    }

    #[test]
    fn tickless_fire_defers_signal_check_to_a_full_frame() {
        let mut tickless = SignalCadenceModel::new();
        assert!(!tickless.sigkill_delivered);

        // A tickless one-shot fire never runs the signal pass on the partial
        // LAPIC frame: it records a pending check only.
        tickless.sigkill_pending = true;
        tickless.one_shot_fire();
        assert_eq!(tickless.signal_passes, 0);
        assert!(tickless.pending_signal_check);
        assert!(!tickless.sigkill_delivered);

        // The next full-frame PIT tick consumes the check immediately rather
        // than waiting for the three-tick cadence, so pending signals
        // (including SIGKILL) are delivered promptly.
        tickless.pit_tick();
        assert_eq!(tickless.signal_passes, 1);
        assert!(!tickless.pending_signal_check);
        assert!(tickless.sigkill_delivered);
        assert_eq!(tickless.pit_ticks, 0);

        // Repeated one-shot fires keep deferring and keep being consumed by
        // the following PIT tick, so signals never starve.
        for round in 2..=4 {
            tickless.one_shot_fire();
            assert_eq!(tickless.signal_passes, round - 1);
            tickless.pit_tick();
            assert_eq!(tickless.signal_passes, round);
        }
    }

    #[test]
    fn pending_signal_check_survives_refresh_and_wake_state_updates() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        let mut state = enabled_state();

        state.request_signal_check();
        assert!(state.signal_check_pending);
        // Refresh and wake updates must not clear a pending check.
        state
            .apply(&clock, &mut event, sources(None, None, true))
            .expect("enabled tickless plan");
        assert!(state.signal_check_pending);
        state.on_wake();
        assert!(state.signal_check_pending);
        // Taking the check clears it exactly once.
        assert!(state.take_signal_check());
        assert!(!state.signal_check_pending);
        assert!(!state.take_signal_check());
    }
}
