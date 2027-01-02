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
//! - An already armed future deadline is kept when a later one is programmed
//!   on a busy CPU, so a periodic refresh cannot slide the one-shot forward; a
//!   wake or a switch off the idle context clears tick suppression and the next
//!   application re-arms the one-shot timer. On an idle CPU an armed deadline
//!   earlier than the selected wake deadline is obsolete (the busy preemption
//!   deadline) and is replaced by the wake deadline, and an event whose
//!   hardware interrupt already fired is replaced even when the monotonic
//!   clock still reads slightly before the recorded deadline.
//! - A CPU starts **disabled**: boot PIT and IPI ticks (`init_cpu`'s lateness
//!   series and the BSP selftest) run before the scheduler owns the timer, so
//!   `TicklessState::apply` does nothing until the scheduler loop calls
//!   `TicklessState::enable`. Boot ticks therefore leave the selftest
//!   deadline armed and its fired flag untouched.
//! - A tickless preemption fire delivers signals on the preempted context's
//!   own full interrupt frame. The local APIC timer vector is installed with
//!   `interrupt_stack!`, so its frame holds the complete `InterruptStack` that
//!   Linux signal delivery copies into the `rt_sigframe` and restores on
//!   `rt_sigreturn`. `context::switch` returns to the outgoing context only
//!   when it is selected again, so the signal pass after the switch belongs to
//!   that context and runs before it can return to user space; a later PIT
//!   tick on another context cannot consume it.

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

/// Short retry lead used when a busy context handoff sees a deadline is
/// already due and cannot re-enter the scheduler from the switch-completion
/// hook. Matches `MIN_LEAD_NS` in `arch/x86_shared/timer.rs` (5 µs).
pub(crate) const HANDOFF_DUE_RETRY_NS: u64 = 5_000;

/// Maximum attempts to arm [`HANDOFF_DUE_RETRY_NS`] on a due busy handoff.
///
/// Single-sample backends (`KernelClockEvent::arm_relative`) derive the retry
/// deadline from the same live clock reading passed to hardware programming
/// and succeed on the first attempt. A fallback two-read backend whose clock
/// stalls by at least [`HANDOFF_DUE_RETRY_NS`] between reading the clock and
/// arming reports `arm_fired() == true`; retrying bounds the work while
/// interrupts are disabled and re-arms from the post-arm clock sample.
const MAX_HANDOFF_RETRY_ARMS: usize = 4;

/// Per-CPU one-shot timer event with single-sample relative arming.
///
/// Extends [`ClockEvent`] for `TicklessState::on_switch_finish`: a short busy
/// handoff retry lead ([`HANDOFF_DUE_RETRY_NS`]) must be derived from the same
/// live clock sample that hardware programming compares against so a stall
/// between reading the clock and arming cannot expire the retry.
pub(crate) trait TicklessClockEvent: ClockEvent {
    /// Arms the event to fire `lead_ns` nanoseconds after the clock reading
    /// used to program the hardware.
    ///
    /// Backends that read a live clock inside [`ClockEvent::arm_absolute`]
    /// override this to derive the deadline from that same reading,
    /// eliminating the two-live-read race. The default implementation computes
    /// `clock.now().wrapping_add(lead_ns)` and delegates to
    /// [`ClockEvent::arm_absolute`].
    fn arm_relative(&mut self, clock: &dyn ClockSource, lead_ns: u64) {
        self.arm_absolute(clock.now().wrapping_add(lead_ns));
    }
}

/// Whether a context switch came from `schedule()` or from a direct handoff
/// (`direct_switch_to` / `try_direct_switch_back`) that bypassed scheduling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SwitchKind {
    /// `schedule()` ran and selected the incoming timeslice owner.
    Scheduled,
    /// Direct handoff borrowing or returning the current timeslice without
    /// running `schedule()`.
    Direct,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ArmedDeadlinePolicy {
    /// `schedule()` already served any reached or fired fairness deadline.
    Ignore,
    /// Periodic/refresh path: a reached unfired fairness deadline is due now,
    /// while a fired event is already being served by the interrupt path.
    IncludeReachedUnfired,
    /// Direct handoff that bypassed `schedule()`: both a reached armed
    /// fairness deadline and an already-fired one-shot event remain
    /// unscheduled and are due now.
    IncludeReachedOrFired,
}

/// Largest offset from `now` that `sched-core` treats as a future deadline.
///
/// `deadline_action` interprets `deadline - now` as a signed `i64`; a larger
/// offset is treated as already due. Deadlines beyond it are projected to this
/// bounded checkpoint (`now + FAR_CHECKPOINT_OFFSET_NS`) without changing the
/// queue's original expiry timestamp.
pub(crate) const FAR_CHECKPOINT_OFFSET_NS: u64 = 0x7fff_ffff_ffff_ffff;

/// The next busy-preemption deadline relative to `now`.
pub(crate) fn preempt_deadline(now: u64) -> u64 {
    now.wrapping_add(PREEMPT_INTERVAL_NS)
}

/// Projects a queue expiry (`u128` monotonic nanoseconds) to a deadline the
/// one-shot clockevent and `sched-core`'s future half-range can represent.
///
/// A deadline at or before `now` keeps its exact value so it fires now; a
/// deadline within the future half-range keeps its exact value; a deadline
/// beyond it (including above `u64::MAX`) becomes the bounded checkpoint
/// `now + FAR_CHECKPOINT_OFFSET_NS`, which is re-evaluated when it fires. The
/// queue retains its original expiry timestamp.
pub(crate) fn project_deadline(now: u64, deadline: u128) -> u64 {
    let now_ns = u128::from(now);
    if deadline <= now_ns {
        return u64::try_from(deadline).unwrap_or(now);
    }
    let delta = deadline.saturating_sub(now_ns);
    if delta <= u128::from(FAR_CHECKPOINT_OFFSET_NS) {
        now.wrapping_add(u64::try_from(delta).unwrap_or(FAR_CHECKPOINT_OFFSET_NS))
    } else {
        now.wrapping_add(FAR_CHECKPOINT_OFFSET_NS)
    }
}

/// Which mechanism owns busy preemption on a CPU.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BusyPreemption {
    /// The periodic PIT tick runs the three-tick scheduling and signal pass.
    PeriodicPit,
    /// The one-shot clockevent owns busy preemption; the periodic PIT tick
    /// skips its scheduling and signal pass.
    OneShot,
}

/// Selects the single busy-preemption owner for a CPU.
pub(crate) fn busy_preemption(active: bool, one_shot_available: bool) -> BusyPreemption {
    if active && one_shot_available {
        BusyPreemption::OneShot
    } else {
        BusyPreemption::PeriodicPit
    }
}

/// Raw monotonic deadlines (`u128` nanoseconds) collected from kernel queues
/// before sampling the clock for planning and hardware programming.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RawDeadlines {
    /// Earliest pending wake deadline in the CPU's run queue, in monotonic
    /// nanoseconds.
    pub(crate) runqueue: Option<u128>,
    /// Earliest active time-scheme or context timer deadline, in monotonic
    /// nanoseconds.
    pub(crate) timer: Option<u128>,
    /// Whether the CPU is currently running its idle context.
    pub(crate) idle: bool,
    /// Whether this CPU has a one-shot timer backend.
    pub(crate) one_shot_available: bool,
    /// Whether the armed one-shot event already fired since it was programmed.
    pub(crate) event_fired: bool,
}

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
    /// Whether the armed one-shot event already fired since it was programmed,
    /// so its recorded deadline is stale even if `now` has not reached it yet.
    pub(crate) event_fired: bool,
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
    let preempt = preempt_deadline(now);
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

/// Whether `arm_next` must leave the armed event untouched because it is
/// already due. Its pending interrupt or scheduling pass consumes it; replacing
/// it with a later deadline would postpone that work until periodic preemption.
pub(crate) fn arm_next_keeps_due(now: u64, armed: Option<u64>) -> bool {
    armed_reached(now, armed)
}

fn mark_due_now(now: u64, mut sources: DeadlineSources) -> DeadlineSources {
    sources.runqueue = earliest_deadline(now, sources.deadlines().chain(core::iter::once(now)));
    sources
}

/// Treats a reached armed deadline on a busy CPU as a due source.
///
/// A busy CPU's fairness deadline is not one of the queue sources. If a
/// periodic tick observes it reached before the timer interrupt handler runs,
/// its preemption pass is due now instead of a fresh interval later. A fired
/// event is already being served by the interrupt path, and an idle CPU may
/// replace an obsolete reached busy deadline with its later wake deadline.
pub(crate) fn include_due_armed(
    now: u64,
    armed: Option<u64>,
    idle: bool,
    event_fired: bool,
    sources: DeadlineSources,
) -> DeadlineSources {
    if !idle && !event_fired && armed_reached(now, armed) {
        mark_due_now(now, sources)
    } else {
        sources
    }
}

fn include_due_direct_handoff(
    now: u64,
    armed: Option<u64>,
    idle: bool,
    event_fired: bool,
    sources: DeadlineSources,
) -> DeadlineSources {
    if !idle && (event_fired || armed_reached(now, armed)) {
        mark_due_now(now, sources)
    } else {
        sources
    }
}

/// Whether `armed` is strictly earlier than `deadline` on the wrapping
/// timeline.
fn armed_before(armed: u64, deadline: u64) -> bool {
    let distance = deadline.wrapping_sub(armed);
    distance != 0 && distance >> 63 == 0
}

/// Whether the currently armed deadline must be disarmed before programming
/// the plan's `deadline`.
///
/// An armed deadline is stale when the hardware event already fired
/// (`event_fired`, even if the monotonic clock still reads slightly before the
/// recorded deadline) or when `now` has reached it. On an idle CPU a still
/// future deadline earlier than the selected wake deadline is the obsolete
/// busy preemption deadline, which must not cover the later wake.
pub(crate) fn armed_stale(
    now: u64,
    armed: Option<u64>,
    deadline: Option<u64>,
    idle: bool,
    event_fired: bool,
) -> bool {
    let Some(armed) = armed else {
        return false;
    };
    if event_fired || armed_reached(now, Some(armed)) {
        return true;
    }
    let Some(deadline) = deadline else {
        return false;
    };
    idle && armed_before(armed, deadline)
}

/// A single monotonic clock sample reused across planning, staleness checks,
/// and `program_next_deadline` so an advancing live clock cannot disagree
/// between `include_due_armed` and `armed_stale`.
struct FixedClock(u64);

impl ClockSource for FixedClock {
    fn now(&self) -> u64 {
        self.0
    }
}

/// Adapter letting a `C: ClockSource + ?Sized` reference coerce to
/// `&dyn ClockSource` for `TicklessClockEvent::arm_relative`.
struct ClockRef<'a, C: ?Sized>(&'a C);

impl<C: ClockSource + ?Sized> ClockSource for ClockRef<'_, C> {
    fn now(&self) -> u64 {
        self.0.now()
    }
}

/// Applies the plan for `sources` to `event`, sampling `clock` once.
///
/// Uses `ferric_sched_core::program_next_deadline` with that same snapshot, so
/// redundant hardware writes are skipped, an immediate deadline disarms the
/// event for the caller to serve, and an idle CPU with no deadlines leaves the
/// event disarmed. A stale armed deadline (one already reached, already fired,
/// or an obsolete earlier busy preemption deadline on an idle CPU) is disarmed
/// first so a later or re-fired deadline reprograms the hardware instead of
/// being treated as covered. An arm that finds its deadline already due fires
/// it immediately (`ClockEvent::arm_fired`), so it becomes an immediate fire
/// instead of an armed hardware timer. A failed arm (the adapter's
/// `ArmResult::Unsupported` leaves the event unarmed) never suppresses the
/// periodic fallback tick.
pub(crate) fn apply<C, E>(clock: &C, event: &mut E, sources: DeadlineSources) -> TimerPlan
where
    C: ClockSource + ?Sized,
    E: ClockEvent + ?Sized,
{
    let now = clock.now();
    let snapshot = FixedClock(now);
    let plan = plan(now, sources);
    let armed = event.armed_deadline();
    if armed_stale(now, armed, plan.deadline, sources.idle, sources.event_fired) {
        event.disarm();
    }
    let mut action = program_next_deadline(&snapshot, event, plan.deadline);
    let fired_arm = matches!(action, TimerAction::Arm { .. }) && event.arm_fired();
    let armed = match action {
        TimerAction::Arm { .. } => event.armed_deadline().is_some() && !fired_arm,
        _ => true,
    };
    if fired_arm {
        action = TimerAction::FireNow;
    }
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
}

impl TicklessState {
    /// A disabled state before the scheduler has taken ownership of the timer.
    pub(crate) const fn new() -> Self {
        Self {
            tick_suppressed: false,
            active: false,
            enabled: false,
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

    /// Collects raw deadlines first, then samples `clock` after collection has
    /// released its queue locks so short wakeups that expire during collection
    /// are served immediately instead of being armed from a stale timestamp.
    pub(crate) fn refresh<C, E>(
        &mut self,
        collect: impl FnOnce() -> RawDeadlines,
        clock: &C,
        event: &mut E,
    ) -> Option<TimerPlan>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        if !self.enabled {
            return None;
        }
        let raw = collect();
        self.apply_raw(
            raw,
            clock,
            event,
            ArmedDeadlinePolicy::IncludeReachedUnfired,
        )
    }

    /// Programs the CPU-owned one-shot timer on the incoming context at switch
    /// completion, after all context and address-space locks have been
    /// released.
    ///
    /// On a [`SwitchKind::Scheduled`] switch (`schedule()` ran), any
    /// previously reached or fired fairness deadline belonged to the outgoing
    /// context and has already been served, so it is replaced by the incoming
    /// context's deadline rather than treated as a synthetic due source. On a
    /// [`SwitchKind::Direct`] handoff (`direct_switch_to` or
    /// `try_direct_switch_back`, which bypass `schedule()` while interrupts
    /// are off), a reached armed fairness deadline or an already-fired
    /// one-shot event has not been scheduled yet and is treated as due on a
    /// busy incoming context.
    ///
    /// Whenever a deadline is already due on an incoming busy context (where
    /// the switch hook cannot re-enter the scheduler), a short retry lead
    /// ([`HANDOFF_DUE_RETRY_NS`]) is armed so the due work fires as soon as
    /// interrupts re-enable instead of waiting for a periodic PIT tick.
    pub(crate) fn on_switch_finish<C, E>(
        &mut self,
        collect: impl FnOnce() -> RawDeadlines,
        clock: &C,
        event: &mut E,
        switch_kind: SwitchKind,
    ) -> Option<TimerPlan>
    where
        C: ClockSource + ?Sized,
        E: TicklessClockEvent + ?Sized,
    {
        if !self.enabled {
            return None;
        }
        let raw = collect();
        let armed_policy = match switch_kind {
            SwitchKind::Scheduled => ArmedDeadlinePolicy::Ignore,
            SwitchKind::Direct => ArmedDeadlinePolicy::IncludeReachedOrFired,
        };
        let plan = self.apply_raw(raw, clock, event, armed_policy)?;
        if plan.fire_now && !raw.idle && raw.one_shot_available {
            // Invariant: a due busy handoff cannot re-enter `schedule()` from
            // `switch_finish_hook`, and `tickless_kernel::on_switch_finish`
            // consumes the software fired flag on return. The one-shot timer
            // must therefore stay armed in hardware
            // (`armed_deadline().is_some()` and `!event.arm_fired()`) so the
            // preemption interrupt fires as soon as interrupts re-enable.
            //
            // `arm_relative` eliminates the two-live-read race in
            // `KernelClockEvent` by deriving `now + HANDOFF_DUE_RETRY_NS` from
            // the same live monotonic sample that `arm_next` checks. If a
            // fallback backend without single-sample relative arming still
            // reports `arm_fired()` because a >= 5 us stall expired the retry
            // before programming, re-arm from the post-arm clock sample up to
            // `MAX_HANDOFF_RETRY_ARMS` times so the retry is not silently
            // dropped.
            let clock_ref = ClockRef(clock);
            for _ in 0..MAX_HANDOFF_RETRY_ARMS {
                event.arm_relative(&clock_ref, HANDOFF_DUE_RETRY_NS);
                if !event.arm_fired() {
                    break;
                }
            }
        }
        Some(plan)
    }

    fn apply_raw<C, E>(
        &mut self,
        raw: RawDeadlines,
        clock: &C,
        event: &mut E,
        armed_policy: ArmedDeadlinePolicy,
    ) -> Option<TimerPlan>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        let now = clock.now();
        let snapshot = FixedClock(now);
        let sources = DeadlineSources {
            runqueue: raw.runqueue.map(|deadline| project_deadline(now, deadline)),
            timer: raw.timer.map(|deadline| project_deadline(now, deadline)),
            idle: raw.idle,
            one_shot_available: raw.one_shot_available,
            event_fired: raw.event_fired,
        };
        let sources = match armed_policy {
            ArmedDeadlinePolicy::Ignore => sources,
            ArmedDeadlinePolicy::IncludeReachedUnfired => include_due_armed(
                now,
                event.armed_deadline(),
                raw.idle,
                raw.event_fired,
                sources,
            ),
            ArmedDeadlinePolicy::IncludeReachedOrFired => include_due_direct_handoff(
                now,
                event.armed_deadline(),
                raw.idle,
                raw.event_fired,
                sources,
            ),
        };
        self.apply(&snapshot, event, sources)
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
            event_fired: false,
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
        arms: core::cell::Cell<u32>,
        disarms: core::cell::Cell<u32>,
    }

    impl<'a> RefreshEvent<'a> {
        fn new(clock: &'a FakeClock) -> Self {
            Self {
                clock,
                armed: core::cell::Cell::new(None),
                arms: core::cell::Cell::new(0),
                disarms: core::cell::Cell::new(0),
            }
        }

        fn arm_count(&self) -> u32 {
            self.arms.get()
        }

        fn disarm_count(&self) -> u32 {
            self.disarms.get()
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
                self.arms.set(self.arms.get() + 1);
            }
        }

        fn disarm(&mut self) {
            if self.armed.replace(None).is_some() {
                self.disarms.set(self.disarms.get() + 1);
            }
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.armed.get()
        }
    }

    impl TicklessClockEvent for RefreshEvent<'_> {}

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

    /// A one-shot event whose arm rechecks the clock like `timer::arm`: a
    /// deadline that expires between `program_next_deadline`'s clock read and
    /// this second read clears the armed deadline and reports an immediate
    /// fire (`ArmResult::Fired` in the kernel adapter).
    struct ExpiringEvent<'a> {
        clock: &'a FakeClock,
        armed: core::cell::Cell<Option<u64>>,
        fired: core::cell::Cell<bool>,
        arms: core::cell::Cell<usize>,
    }

    impl<'a> ExpiringEvent<'a> {
        fn new(clock: &'a FakeClock) -> Self {
            Self {
                clock,
                armed: core::cell::Cell::new(None),
                fired: core::cell::Cell::new(false),
                arms: core::cell::Cell::new(0),
            }
        }

        fn arm_count(&self) -> usize {
            self.arms.get()
        }
    }

    impl ClockEvent for ExpiringEvent<'_> {
        fn arm_absolute(&mut self, deadline: u64) {
            // The second clock read in `timer::arm` sees the deadline reached,
            // so no hardware event is programmed and nothing stays armed.
            self.arms.set(self.arms.get() + 1);
            self.clock.set(deadline);
            self.armed.set(None);
            self.fired.set(true);
        }

        fn disarm(&mut self) {
            self.armed.set(None);
            self.fired.set(false);
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.armed.get()
        }

        fn arm_fired(&self) -> bool {
            self.fired.get()
        }
    }

    impl TicklessClockEvent for ExpiringEvent<'_> {}

    /// A monotonic clock returning a scripted sequence of readings (holding
    /// the final value once exhausted) to model a live `KernelClock`
    /// advancing between reads.
    struct AdvancingClock<'a> {
        readings: &'a [u64],
        reads: core::cell::Cell<usize>,
    }

    impl<'a> AdvancingClock<'a> {
        fn new(readings: &'a [u64]) -> Self {
            Self {
                readings,
                reads: core::cell::Cell::new(0),
            }
        }

        fn read_count(&self) -> usize {
            self.reads.get()
        }
    }

    impl ClockSource for AdvancingClock<'_> {
        fn now(&self) -> u64 {
            let idx = self.reads.get();
            self.reads.set(idx + 1);
            self.readings
                .get(idx)
                .or_else(|| self.readings.last())
                .copied()
                .unwrap_or(0)
        }
    }

    /// Models `KernelClockEvent` + `arch::timer::arm_next`: samples the live
    /// clock on arm and keeps an already-due or earlier deadline.
    struct ArmNextEvent<'a, C: ClockSource> {
        clock: &'a C,
        armed: core::cell::Cell<Option<u64>>,
        disarms: core::cell::Cell<u32>,
        fired: core::cell::Cell<bool>,
        fired_arms: core::cell::Cell<u32>,
    }

    impl<'a, C: ClockSource> ArmNextEvent<'a, C> {
        fn with_armed(clock: &'a C, deadline: u64) -> Self {
            Self {
                clock,
                armed: core::cell::Cell::new(Some(deadline)),
                disarms: core::cell::Cell::new(0),
                fired: core::cell::Cell::new(false),
                fired_arms: core::cell::Cell::new(0),
            }
        }

        fn disarm_count(&self) -> u32 {
            self.disarms.get()
        }

        fn fired_arm_count(&self) -> u32 {
            self.fired_arms.get()
        }

        fn arm_with_now(&mut self, now: u64, deadline: u64) {
            if arm_next_keeps_due(now, self.armed.get()) {
                return;
            }
            let keep_existing = self.armed.get().is_some_and(|armed| {
                matches!(
                    deadline_action(armed, Some(deadline)),
                    TimerAction::Arm { .. }
                )
            });
            if !keep_existing {
                if armed_reached(now, Some(deadline)) {
                    self.armed.set(None);
                    self.fired.set(true);
                    self.fired_arms.set(self.fired_arms.get() + 1);
                } else {
                    self.armed.set(Some(deadline));
                    self.fired.set(false);
                }
            }
        }
    }

    impl<C: ClockSource> ClockEvent for ArmNextEvent<'_, C> {
        fn arm_absolute(&mut self, deadline: u64) {
            let now = self.clock.now();
            self.arm_with_now(now, deadline);
        }

        fn disarm(&mut self) {
            if self.armed.replace(None).is_some() {
                self.disarms.set(self.disarms.get() + 1);
            }
            self.fired.set(false);
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.armed.get()
        }

        fn arm_fired(&self) -> bool {
            self.fired.get()
        }
    }

    impl<C: ClockSource> TicklessClockEvent for ArmNextEvent<'_, C> {}

    /// Models `KernelClockEvent::arm_relative`: derives the relative retry
    /// deadline from the same live clock sample checked by `arm_next`.
    struct SingleSampleArmNextEvent<'a, C: ClockSource> {
        inner: ArmNextEvent<'a, C>,
    }

    impl<'a, C: ClockSource> SingleSampleArmNextEvent<'a, C> {
        fn with_armed(clock: &'a C, deadline: u64) -> Self {
            Self {
                inner: ArmNextEvent::with_armed(clock, deadline),
            }
        }

        fn fired_arm_count(&self) -> u32 {
            self.inner.fired_arm_count()
        }
    }

    impl<C: ClockSource> ClockEvent for SingleSampleArmNextEvent<'_, C> {
        fn arm_absolute(&mut self, deadline: u64) {
            self.inner.arm_absolute(deadline);
        }

        fn disarm(&mut self) {
            self.inner.disarm();
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.inner.armed_deadline()
        }

        fn arm_fired(&self) -> bool {
            self.inner.arm_fired()
        }
    }

    impl<C: ClockSource> TicklessClockEvent for SingleSampleArmNextEvent<'_, C> {
        fn arm_relative(&mut self, _clock: &dyn ClockSource, lead_ns: u64) {
            let now = self.inner.clock.now();
            self.inner.arm_with_now(now, now.wrapping_add(lead_ns));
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
    fn far_future_deadlines_project_to_a_representable_checkpoint() {
        let now: u64 = 1_000;
        let far = 10_000_000_000u128 * 1_000_000_000u128;
        assert!(
            u64::try_from(far).is_ok(),
            "the monotonic timer value fits u64 but exceeds sched-core's half-range"
        );
        let checkpoint = now.wrapping_add(FAR_CHECKPOINT_OFFSET_NS);
        assert_eq!(project_deadline(now, far), checkpoint);

        // Projected to the checkpoint, the plan arms the timer instead of
        // reporting FireNow and spinning the halting CPU.
        let clock = FakeClock::new(now);
        let mut event = FakeClockEvent::new();
        let plan = apply(
            &clock,
            &mut event,
            sources(None, Some(project_deadline(now, far)), true),
        );
        assert_eq!(
            plan.action,
            TimerAction::Arm {
                deadline: checkpoint
            }
        );
        assert!(!plan.fire_now);
        assert_eq!(event.armed_deadline(), Some(checkpoint));

        // Deadlines beyond u64 are projected too instead of being dropped.
        assert_eq!(project_deadline(now, u128::from(u64::MAX) + 1), checkpoint);
        // Future deadlines inside the half-range keep their exact value, and
        // due deadlines stay due.
        let near = now.wrapping_add(PREEMPT_INTERVAL_NS);
        assert_eq!(project_deadline(now, u128::from(near)), near);
        assert_eq!(project_deadline(now, 999), 999);
        assert_eq!(project_deadline(now, u128::from(now)), now);
        assert!(super::plan(now, sources(None, Some(now), true)).fire_now);
    }

    #[test]
    fn due_armed_event_is_preserved_until_its_scheduling_pass() {
        let now = 10_000;
        let due = 9_500;
        assert!(arm_next_keeps_due(now, Some(due)));
        assert!(!arm_next_keeps_due(now, Some(now.wrapping_add(1))));
        assert!(!arm_next_keeps_due(now, None));

        // A local wake after the run-queue deadline passed must keep that due
        // event rather than cancel it for a later fairness deadline.
        let clock = FakeClock::new(now);
        let mut event = RefreshEvent::new(&clock);
        event.arm_absolute(due);
        let fairness = preempt_deadline(now);
        if !arm_next_keeps_due(now, event.armed_deadline()) {
            event.disarm();
            event.arm_absolute(fairness);
        }
        assert_eq!(event.armed_deadline(), Some(due));
        assert_eq!(event.disarm_count(), 0);
    }

    #[test]
    fn busy_tick_serves_a_reached_fairness_deadline() {
        let now = 12_200;
        let armed = 12_186;
        let busy = include_due_armed(now, Some(armed), false, false, sources(None, None, false));
        let plan = super::plan(now, busy);
        assert!(plan.fire_now, "a reached fairness deadline is due now");

        // A fired event is already served by the interrupt path; the refresh
        // arms the next deadline instead of firing again.
        let fired = include_due_armed(now, Some(armed), false, true, sources(None, None, false));
        assert!(!super::plan(now, fired).fire_now);

        // An idle CPU may replace an obsolete reached busy deadline with its
        // later wake deadline.
        let idle = include_due_armed(
            now,
            Some(armed),
            true,
            false,
            sources(Some(20_000), None, true),
        );
        let plan = super::plan(now, idle);
        assert!(!plan.fire_now);
        assert_eq!(plan.deadline, Some(20_000));
    }

    #[test]
    fn busy_preemption_has_one_owner() {
        assert_eq!(busy_preemption(false, true), BusyPreemption::PeriodicPit);
        assert_eq!(busy_preemption(true, false), BusyPreemption::PeriodicPit);
        assert_eq!(busy_preemption(true, true), BusyPreemption::OneShot);
    }

    #[test]
    fn periodic_tick_fire_now_runs_schedule_pass_before_refresh() {
        let clock = FakeClock::new(5_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();
        let wake = 6_000;
        state
            .apply(&clock, &mut event, sources(Some(wake), None, true))
            .expect("enabled tickless plan");
        clock.set(wake);

        let plan = state
            .apply(&clock, &mut event, sources(Some(wake), None, true))
            .expect("enabled tickless plan");
        assert!(plan.fire_now);
        assert_eq!(event.armed_deadline(), None);

        // The scheduling and signal pass removes the expired run-queue wake;
        // the following refresh then arms the busy preemption deadline.
        let after = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
        assert!(!after.fire_now);
        assert_eq!(
            after.action,
            TimerAction::Arm {
                deadline: preempt_deadline(wake)
            }
        );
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
    fn idle_plan_replaces_obsolete_busy_preemption_deadline() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        // The busy CPU arms its fairness preemption deadline P.
        let busy_plan = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
        let preempt = busy_plan
            .deadline
            .expect("a busy plan has a preemption deadline");
        assert_eq!(event.armed_deadline(), Some(preempt));

        // Its last thread sleeps until a wake deadline W later than P. The
        // idle plan selects W; the obsolete P must be replaced, not kept.
        clock.advance(4_060_000);
        assert!(!armed_reached(clock.now(), Some(preempt)));
        let wake = preempt.wrapping_add(5_000_000);
        let idle_plan = state
            .apply(&clock, &mut event, sources(Some(wake), None, true))
            .expect("enabled tickless plan");
        assert_eq!(idle_plan.deadline, Some(wake));
        assert_eq!(idle_plan.action, TimerAction::Arm { deadline: wake });
        assert_eq!(event.armed_deadline(), Some(wake));
        assert_ne!(event.armed_deadline(), Some(preempt));
        assert_eq!(event.disarm_count(), 1);
    }

    #[test]
    fn fired_event_before_clock_reaches_deadline_is_rearmed() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        let busy_plan = state
            .apply(&clock, &mut event, sources(None, None, false))
            .expect("enabled tickless plan");
        let fired_deadline = busy_plan
            .deadline
            .expect("a busy plan has a preemption deadline");
        let arms_before = event.arm_count();

        // The hardware event fired, but the monotonic clock (KVM/HPET
        // conversion) still reads slightly before the recorded deadline.
        clock.set(fired_deadline.wrapping_sub(1));
        assert!(!armed_reached(clock.now(), Some(fired_deadline)));
        let fired_sources = DeadlineSources {
            event_fired: true,
            ..sources(None, None, false)
        };
        let plan = state
            .apply(&clock, &mut event, fired_sources)
            .expect("enabled tickless plan");
        let next = plan
            .deadline
            .expect("a busy plan has a preemption deadline");
        assert_eq!(
            next,
            fired_deadline
                .wrapping_sub(1)
                .wrapping_add(PREEMPT_INTERVAL_NS)
        );
        assert_eq!(event.armed_deadline(), Some(next));
        assert_ne!(event.armed_deadline(), Some(fired_deadline));
        assert_eq!(event.arm_count(), arms_before + 1);
    }

    #[test]
    fn fired_event_is_rearmed_even_when_same_deadline_is_next() {
        let clock = FakeClock::new(5_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();
        let wake = 15_000;

        event.arm_absolute(wake);
        assert_eq!(event.armed_deadline(), Some(wake));
        let arms_before = event.arm_count();

        // The wake deadline's hardware event fired while the monotonic clock
        // still reads just before it and the same wake is still pending. The
        // event must be reprogrammed, not treated as already covering `wake`.
        clock.set(wake - 1);
        let fired_sources = DeadlineSources {
            event_fired: true,
            ..sources(Some(wake), None, true)
        };
        let plan = state
            .apply(&clock, &mut event, fired_sources)
            .expect("enabled tickless plan");
        assert_eq!(plan.deadline, Some(wake));
        assert_eq!(plan.action, TimerAction::Arm { deadline: wake });
        assert_eq!(event.armed_deadline(), Some(wake));
        assert_eq!(event.arm_count(), arms_before + 1);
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
    fn deadline_expiring_between_plan_and_arm_fires_now_without_suppressing_tick() {
        let clock = FakeClock::new(1_000);
        let mut event = ExpiringEvent::new(&clock);
        let mut state = enabled_state();
        let wake = 5_000;

        // `program_next_deadline` reads 1_000 and selects Arm{wake}; the
        // event's arm reads a clock that has reached `wake` before programming
        // hardware, as `timer::arm` does when the deadline expires during
        // replacement.
        let plan = state
            .apply(&clock, &mut event, sources(Some(wake), None, true))
            .expect("enabled tickless plan");

        assert_eq!(clock.now(), wake);
        assert_eq!(plan.deadline, Some(wake));
        assert_eq!(plan.action, TimerAction::FireNow);
        assert!(plan.fire_now, "an expired arm must be served immediately");
        assert!(!plan.suppress_tick);
        assert!(!state.tick_suppressed());
        assert_eq!(event.armed_deadline(), None);
        assert!(!matches!(
            (plan.action, plan.fire_now, plan.suppress_tick),
            (TimerAction::Arm { .. }, false, true)
        ));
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

    #[test]
    fn periodic_pit_signal_cadence_is_unchanged() {
        let mut pit_ticks = 0;
        let mut signal_passes = 0;
        for _ in 0..2 * PIT_TICKS {
            pit_ticks += 1;
            if pit_ticks >= PIT_TICKS {
                pit_ticks = 0;
                signal_passes += 1;
            }
        }
        assert_eq!(signal_passes, 2);
    }

    /// One CPU's tickless one-shot preemption and the resume of the preempted
    /// context.
    ///
    /// The real LAPIC interrupt frame is produced by the x86-64 assembly entry
    /// stub, so the host models the decisions around it. `one_shot_preempt`
    /// mirrors `on_timer_fire` -> `preempt_with_signals`: `context::switch`
    /// saves the outgoing context's kernel stack and switches to the other
    /// context, returning into the outgoing context only when that context is
    /// selected again. The full-frame `interrupt_stack!` handler means the
    /// `signal_handler` call after the switch runs on that context's own
    /// resume path, before it can return to user space.
    struct PreemptResumeModel {
        current: usize,
        switched_out_in_one_shot: [bool; 2],
        fatal_pending: [bool; 2],
        fatal_delivered: [bool; 2],
        returned_to_user_before_signal_pass: [bool; 2],
        resume_signal_passes: [usize; 2],
        signal_passes: usize,
    }

    impl PreemptResumeModel {
        const VICTIM: usize = 0;
        const OTHER: usize = 1;

        fn new() -> Self {
            let mut model = Self {
                current: Self::VICTIM,
                switched_out_in_one_shot: [false; 2],
                fatal_pending: [false; 2],
                fatal_delivered: [false; 2],
                returned_to_user_before_signal_pass: [false; 2],
                resume_signal_passes: [0; 2],
                signal_passes: 0,
            };
            model.fatal_pending[Self::VICTIM] = true;
            model
        }

        /// A tickless one-shot fire preempts the current context. The switch
        /// selects the other context; the outgoing context has not yet run the
        /// statement after `context::switch`.
        fn one_shot_preempt(&mut self) {
            let outgoing = self.current;
            self.switched_out_in_one_shot[outgoing] = true;
            self.current = if outgoing == Self::VICTIM {
                Self::OTHER
            } else {
                Self::VICTIM
            };
        }

        /// A PIT tick runs the signal pass for the context current on this CPU
        /// (`switch::tick` calls `signal_handler` after its switch). It must
        /// never consume a switched-out context's pending check.
        fn pit_tick(&mut self) {
            let ctx = self.current;
            assert!(!self.switched_out_in_one_shot[ctx]);
            self.signal_pass(ctx);
        }

        /// The scheduler selects `ctx` again: its saved kernel stack resumes
        /// inside `context::switch`, returns to the handler, and the handler
        /// finishes before `ctx` returns to user space.
        fn resume(&mut self, ctx: usize) {
            self.current = ctx;
            if self.switched_out_in_one_shot[ctx] {
                self.switched_out_in_one_shot[ctx] = false;
                self.resume_signal_passes[ctx] += 1;
                self.signal_pass(ctx);
            }
            if self.fatal_pending[ctx] {
                self.returned_to_user_before_signal_pass[ctx] = true;
            }
        }

        fn signal_pass(&mut self, ctx: usize) {
            self.signal_passes += 1;
            if self.fatal_pending[ctx] {
                self.fatal_pending[ctx] = false;
                self.fatal_delivered[ctx] = true;
            }
        }
    }

    #[test]
    fn one_shot_preemption_delivers_pending_signal_on_its_own_resume_path() {
        let mut model = PreemptResumeModel::new();

        // The victim has SIGKILL pending when the tickless one-shot preempts
        // it and switches to the other context.
        model.one_shot_preempt();
        assert_eq!(model.current, PreemptResumeModel::OTHER);
        assert!(model.switched_out_in_one_shot[PreemptResumeModel::VICTIM]);
        assert!(!model.fatal_delivered[PreemptResumeModel::VICTIM]);

        // PIT ticks on the other context cannot consume or deliver the
        // victim's pending signal.
        for _ in 0..PIT_TICKS {
            model.pit_tick();
        }
        assert!(model.switched_out_in_one_shot[PreemptResumeModel::VICTIM]);
        assert!(!model.fatal_delivered[PreemptResumeModel::VICTIM]);
        assert!(!model.returned_to_user_before_signal_pass[PreemptResumeModel::VICTIM]);
        assert_eq!(model.signal_passes, PIT_TICKS);

        // Resuming the victim returns into its saved `context::switch`, and the
        // signal pass runs before it can return to user space.
        model.resume(PreemptResumeModel::VICTIM);
        assert_eq!(model.resume_signal_passes[PreemptResumeModel::VICTIM], 1);
        assert_eq!(model.signal_passes, PIT_TICKS + 1);
        assert!(model.fatal_delivered[PreemptResumeModel::VICTIM]);
        assert!(!model.fatal_pending[PreemptResumeModel::VICTIM]);
        assert!(!model.returned_to_user_before_signal_pass[PreemptResumeModel::VICTIM]);
    }

    fn raw_deadlines(
        runqueue: Option<u128>,
        timer: Option<u128>,
        idle: bool,
        event_fired: bool,
    ) -> RawDeadlines {
        RawDeadlines {
            runqueue,
            timer,
            idle,
            one_shot_available: true,
            event_fired,
        }
    }

    #[test]
    fn busy_handoff_after_timer_fire_arms_incoming_preemption_immediately() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        // Thread A is running and has its fairness preemption deadline armed.
        let plan_a = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        let deadline_a = plan_a.deadline.expect("busy preemption deadline");
        assert_eq!(event.armed_deadline(), Some(deadline_a));

        // The one-shot timer fires for A and preempts A -> B. A's post-switch
        // refresh stays on A's stack while B resumes directly into user space.
        clock.set(deadline_a);
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, true),
                &clock,
                &mut event,
                SwitchKind::Scheduled,
            )
            .expect("enabled handoff plan");
        let expected_b = preempt_deadline(deadline_a);
        assert_eq!(
            handoff.action,
            TimerAction::Arm {
                deadline: expected_b
            }
        );
        assert_eq!(event.armed_deadline(), Some(expected_b));
        assert!(!state.tick_suppressed());

        // A PIT tick 4 ms later must keep B's handoff deadline instead of
        // starting a delayed interval 4 ms late.
        clock.advance(4_060_000);
        let pit = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        assert!(!pit.fire_now);
        assert_eq!(event.armed_deadline(), Some(expected_b));
    }

    #[test]
    fn busy_handoff_after_pit_fire_now_arms_incoming_preemption_immediately() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        let plan_a = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        let deadline_a = plan_a.deadline.expect("busy preemption deadline");

        // A PIT tick observes A's fairness deadline reached before the LAPIC
        // handler runs: `refresh` returns FireNow and disarms the timer.
        clock.set(deadline_a);
        let pit_due = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        assert!(pit_due.fire_now);
        assert_eq!(event.armed_deadline(), None);

        // `on_tick` switches A -> B; switch completion arms B's preemption
        // deadline immediately instead of leaving the timer disarmed until the
        // next PIT tick.
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
                SwitchKind::Scheduled,
            )
            .expect("enabled handoff plan");
        let expected_b = preempt_deadline(deadline_a);
        assert_eq!(
            handoff.action,
            TimerAction::Arm {
                deadline: expected_b
            }
        );
        assert_eq!(event.armed_deadline(), Some(expected_b));
        assert!(!state.tick_suppressed());
    }

    #[test]
    fn busy_handoff_preserves_earlier_future_deadline_and_handles_due_work() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        // Direct switch borrowing timeslice: A's future fairness deadline must
        // stay armed rather than sliding forward.
        let plan_a = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        let deadline_a = plan_a.deadline.expect("busy preemption deadline");
        clock.advance(4_000_000);
        let _ = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
                SwitchKind::Direct,
            )
            .expect("enabled handoff plan");
        assert_eq!(event.armed_deadline(), Some(deadline_a));

        // A reached unfired deadline from A is already served by a scheduled
        // switch to B, so B gets a fresh fairness interval rather than
        // synthetic FireNow.
        clock.set(deadline_a);
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
                SwitchKind::Scheduled,
            )
            .expect("enabled handoff plan");
        assert!(!handoff.fire_now);
        assert_eq!(event.armed_deadline(), Some(preempt_deadline(deadline_a)));

        // If a real queue deadline is already due during a busy handoff, arm a
        // short retry lead so B is not left without an interrupt until a PIT tick.
        let due_wake = u128::from(clock.now());
        let due_handoff = state
            .on_switch_finish(
                || raw_deadlines(Some(due_wake), None, false, false),
                &clock,
                &mut event,
                SwitchKind::Scheduled,
            )
            .expect("enabled handoff plan");
        assert!(due_handoff.fire_now);
        assert_eq!(
            event.armed_deadline(),
            Some(clock.now().wrapping_add(HANDOFF_DUE_RETRY_NS))
        );

        // On an idle handoff, a due real deadline stays disarmed because the
        // idle loop retries synchronously before halting.
        let idle_due = state
            .on_switch_finish(
                || raw_deadlines(Some(due_wake), None, true, false),
                &clock,
                &mut event,
                SwitchKind::Scheduled,
            )
            .expect("enabled handoff plan");
        assert!(idle_due.fire_now);
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn refresh_samples_clock_after_collection_so_expired_short_wakeup_fires_now() {
        let clock = FakeClock::new(100_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        // At 100 us a sleep due at 110 us is queued; acquiring queue locks
        // advances monotonic time to 115 us before collection finishes.
        let plan = state
            .refresh(
                || {
                    clock.set(115_000);
                    raw_deadlines(Some(110_000), None, true, false)
                },
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");

        assert_eq!(plan.action, TimerAction::FireNow);
        assert!(
            plan.fire_now,
            "wakeup expired during collection must fire now"
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.arm_count(), 0);
    }

    #[test]
    fn refresh_programs_remaining_interval_from_post_collection_clock() {
        /// Models `KernelClockEvent` + `arch::timer::arm`: computes the
        /// programmed relative interval against the live clock at arm time.
        struct LiveRelativeEvent<'a> {
            clock: &'a FakeClock,
            armed: core::cell::Cell<Option<u64>>,
            last_delta_ns: core::cell::Cell<Option<u64>>,
            fired: core::cell::Cell<bool>,
        }

        impl<'a> LiveRelativeEvent<'a> {
            fn new(clock: &'a FakeClock) -> Self {
                Self {
                    clock,
                    armed: core::cell::Cell::new(None),
                    last_delta_ns: core::cell::Cell::new(None),
                    fired: core::cell::Cell::new(false),
                }
            }
        }

        impl ClockEvent for LiveRelativeEvent<'_> {
            fn arm_absolute(&mut self, deadline: u64) {
                let now = self.clock.now();
                if now.wrapping_sub(deadline) >> 63 == 0 {
                    self.armed.set(None);
                    self.fired.set(true);
                } else {
                    self.fired.set(false);
                    self.armed.set(Some(deadline));
                    self.last_delta_ns.set(Some(deadline.wrapping_sub(now)));
                }
            }

            fn disarm(&mut self) {
                self.armed.set(None);
                self.fired.set(false);
            }

            fn armed_deadline(&self) -> Option<u64> {
                self.armed.get()
            }

            fn arm_fired(&self) -> bool {
                self.fired.get()
            }
        }

        let clock = FakeClock::new(100_000);
        let mut event = LiveRelativeEvent::new(&clock);
        let mut state = enabled_state();

        // Collection reads a sleep due at 110 us and finishes at 108 us: the
        // remaining interval is 2 us, not the stale 10 us from 100 us.
        let plan = state
            .refresh(
                || {
                    clock.set(108_000);
                    raw_deadlines(Some(110_000), None, true, false)
                },
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");

        assert_eq!(plan.action, TimerAction::Arm { deadline: 110_000 });
        assert_eq!(event.armed_deadline(), Some(110_000));
        assert_eq!(event.last_delta_ns.get(), Some(2_000));

        // On a busy CPU, the preemption deadline also starts from the
        // post-collection clock (108 us), not the pre-collection clock (100 us).
        let clock = FakeClock::new(100_000);
        let mut event = LiveRelativeEvent::new(&clock);
        let busy = state
            .refresh(
                || {
                    clock.set(108_000);
                    raw_deadlines(None, None, false, false)
                },
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        assert_eq!(
            busy.action,
            TimerAction::Arm {
                deadline: preempt_deadline(108_000)
            }
        );
        assert_eq!(event.last_delta_ns.get(), Some(PREEMPT_INTERVAL_NS));
    }

    #[test]
    fn idle_exit_handoff_clears_suppression_and_arms_from_post_collection_clock() {
        let clock = FakeClock::new(100_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        // CPU enters idle with tick suppressed.
        let idle = state
            .refresh(
                || raw_deadlines(None, None, true, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        assert!(idle.suppress_tick);
        assert!(state.tick_suppressed());

        // Switching off idle completes at 150 us; suppression must clear and
        // the busy preemption deadline must be relative to 150 us, not 100 us.
        let handoff = state
            .on_switch_finish(
                || {
                    clock.set(150_000);
                    raw_deadlines(None, None, false, false)
                },
                &clock,
                &mut event,
                SwitchKind::Scheduled,
            )
            .expect("enabled handoff plan");
        let expected = preempt_deadline(150_000);
        assert!(!state.tick_suppressed());
        assert!(!handoff.suppress_tick);
        assert_eq!(handoff.action, TimerAction::Arm { deadline: expected });
        assert_eq!(event.armed_deadline(), Some(expected));
    }

    #[test]
    fn direct_handoff_crossing_armed_fairness_deadline_arms_retry_lead() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        // Thread A has its fairness preemption deadline armed.
        let plan_a = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        let deadline_a = plan_a.deadline.expect("busy preemption deadline");
        assert_eq!(event.armed_deadline(), Some(deadline_a));

        // While IF=0 during a direct handoff (`direct_switch_to` /
        // `try_direct_switch_back`), monotonic time crosses `deadline_a`
        // without `schedule()` running. Switch completion must treat the
        // reached fairness deadline as due and arm HANDOFF_DUE_RETRY_NS
        // instead of disarming it for a fresh PREEMPT_INTERVAL_NS.
        clock.set(deadline_a.wrapping_add(100));
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
                SwitchKind::Direct,
            )
            .expect("enabled handoff plan");
        assert!(
            handoff.fire_now,
            "crossing an armed fairness deadline on a direct handoff must be due"
        );
        assert_eq!(
            event.armed_deadline(),
            Some(clock.now().wrapping_add(HANDOFF_DUE_RETRY_NS))
        );
    }

    #[test]
    fn direct_handoff_with_fired_event_arms_retry_lead() {
        let clock = FakeClock::new(1_000_000);
        let mut event = RefreshEvent::new(&clock);
        let mut state = enabled_state();

        let plan_a = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        let deadline_a = plan_a.deadline.expect("busy preemption deadline");

        // Preempt + `try_direct_switch_back` while `event_fired` is still true
        // (even if the monotonic clock reads 1 ns before the recorded deadline)
        // bypassed `schedule()`; consuming the fired flag without arming the
        // retry lead would drop the preemption.
        clock.set(deadline_a.wrapping_sub(1));
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, true),
                &clock,
                &mut event,
                SwitchKind::Direct,
            )
            .expect("enabled handoff plan");
        assert!(
            handoff.fire_now,
            "an already-fired event on a direct handoff must remain due"
        );
        assert_eq!(
            event.armed_deadline(),
            Some(clock.now().wrapping_add(HANDOFF_DUE_RETRY_NS))
        );
    }

    #[test]
    fn busy_refresh_straddling_armed_deadline_reuses_single_clock_sample() {
        let armed = 10_000_000;
        let t1 = armed - 10;
        let t2 = armed + 10;
        let readings = [t1, t2];
        let clock = AdvancingClock::new(&readings);
        let mut event = ArmNextEvent::with_armed(&clock, armed);
        let mut state = enabled_state();

        // Busy PIT refresh straddling T1 < armed <= T2: `apply_raw`/`apply`
        // must reuse the single post-collection sample T1 across
        // `project_deadline`, `include_due_armed`, `plan`, and `armed_stale`.
        // It must not skip `include_due_armed` at T1 only to disarm `armed` at
        // T2 and arm a fresh PREEMPT_INTERVAL_NS with `fire_now = false`.
        let plan = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        assert!(!plan.fire_now);
        assert_eq!(
            event.disarm_count(),
            0,
            "armed deadline must not be disarmed when include_due_armed saw T1 < armed"
        );
        assert_eq!(
            event.armed_deadline(),
            Some(armed),
            "armed fairness deadline must stay intact instead of sliding to a fresh interval"
        );
        // One read for planning/stale-check in `apply_raw`, plus one live read
        // inside `ArmNextEvent::arm_absolute`.
        assert_eq!(clock.read_count(), 2);

        // Once a subsequent refresh samples T2 >= armed, both
        // `include_due_armed` and `armed_stale` see the same due timestamp and
        // serve it immediately.
        let due = state
            .refresh(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
            )
            .expect("enabled tickless plan");
        assert!(due.fire_now);
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn direct_handoff_due_retry_survives_stall_between_clock_reads() {
        let armed = 10_000_000;
        let t1 = armed + 100;
        let t2 = t1 + 100;
        let t3 = t2 + HANDOFF_DUE_RETRY_NS + 1_000;
        let readings = [t1, t2, t3];
        let clock = AdvancingClock::new(&readings);
        let mut event = ArmNextEvent::with_armed(&clock, armed);
        let mut state = enabled_state();

        // Direct handoff after the armed fairness deadline passed: if a >=5 us
        // stall occurs between computing the retry deadline and arming
        // hardware, switch completion must still leave a hardware retry
        // interrupt armed rather than disarming with `arm_fired() == true`.
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
                SwitchKind::Direct,
            )
            .expect("enabled handoff plan");

        assert!(handoff.fire_now);
        assert!(
            !event.arm_fired(),
            "due busy handoff must not leave the retry in an unprogrammed fired state"
        );
        assert!(
            event.armed_deadline().is_some(),
            "due busy handoff must leave a hardware retry interrupt armed"
        );
        assert_eq!(event.fired_arm_count(), 1);
        assert_eq!(
            event.armed_deadline(),
            Some(t3.wrapping_add(HANDOFF_DUE_RETRY_NS))
        );
    }

    #[test]
    fn direct_handoff_due_retry_uses_single_clock_sample_via_arm_relative() {
        let armed = 10_000_000;
        let t1 = armed + 100;
        let t2 = t1 + 100;
        let t3 = t2 + HANDOFF_DUE_RETRY_NS + 1_000;
        let readings = [t1, t2, t3];
        let clock = AdvancingClock::new(&readings);
        let mut event = SingleSampleArmNextEvent::with_armed(&clock, armed);
        let mut state = enabled_state();

        // Single-sample `arm_relative` (modeling `KernelClockEvent`) reads the
        // clock once for `apply_raw` (t1) and once for the retry arm (t2),
        // deriving `t2 + HANDOFF_DUE_RETRY_NS` from the same sample compared by
        // `arm_next` so no two-read stall can expire the retry before arming.
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, false),
                &clock,
                &mut event,
                SwitchKind::Direct,
            )
            .expect("enabled handoff plan");

        assert!(handoff.fire_now);
        assert!(!event.arm_fired());
        assert_eq!(event.fired_arm_count(), 0);
        assert_eq!(
            event.armed_deadline(),
            Some(t2.wrapping_add(HANDOFF_DUE_RETRY_NS))
        );
        assert_eq!(clock.read_count(), 2);
    }

    #[test]
    fn direct_handoff_due_retry_bounds_repeated_arm_fired() {
        let clock = FakeClock::new(10_000_000);
        let mut event = ExpiringEvent::new(&clock);
        let mut state = enabled_state();

        // Even if a pathological backend reports `arm_fired()` on every retry
        // attempt, `on_switch_finish` terminates after `MAX_HANDOFF_RETRY_ARMS`
        // attempts instead of spinning indefinitely with interrupts disabled.
        let handoff = state
            .on_switch_finish(
                || raw_deadlines(None, None, false, true),
                &clock,
                &mut event,
                SwitchKind::Direct,
            )
            .expect("enabled handoff plan");

        assert!(handoff.fire_now);
        assert_eq!(event.arm_count(), MAX_HANDOFF_RETRY_ARMS);
    }
}
