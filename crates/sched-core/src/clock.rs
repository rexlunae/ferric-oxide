//! Portable monotonic clock and one-shot deadline core.
//!
//! This module holds the hardware-independent side of Phase S tickless
//! timekeeping. A [`ClockSource`] exposes a continuous monotonic nanosecond
//! counter, and a per-CPU [`ClockEvent`] programs one absolute one-shot
//! deadline. Neither trait depends on the kernel, interrupts or a specific
//! timer backend, so host tests and the kernel share the same arithmetic.
//!
//! [`deadline_action`] maps the scheduler's next pending deadline and the
//! current time to a [`TimerAction`]:
//!
//! - no pending deadline means [`TimerAction::Disarm`];
//! - a future deadline arms the event at that exact absolute value;
//! - a deadline that is due now or already passed means
//!   [`TimerAction::FireNow`], so the caller expires it without programming a
//!   stale timer.
//!
//! Deadline comparisons use the wrapping signed distance `deadline - now`.
//! Deadlines up to `i64::MAX` nanoseconds (about 292 years) ahead are armed
//! unchanged, including across the `u64` counter boundary. A deadline that
//! falls on or beyond the far half of the counter range is ambiguous after
//! wraparound; it is treated as already due instead of being armed as a
//! far-future or wrapped timer. No subtraction or addition can overflow or
//! panic.
//!
//! [`earliest_deadline`] selects the first of several pending deadlines with
//! the same wraparound-aware ordering, and [`program_next_deadline`] applies
//! [`deadline_action`] to a [`ClockEvent`] while skipping redundant writes.
//! The kernel will read its continuous monotonic clock, ask its shared
//! deadline service for the earliest pending deadline, and program each CPU's
//! one-shot event with these functions; the hardware backend and deadline
//! service are not implemented here.
//!
//! The [`test_support`] submodule provides allocation-free fake clock and
//! event types for host tests.
//!
//! # Examples
//!
//! ```
//! use ferric_sched_core::clock::test_support::{FakeClock, FakeClockEvent};
//! use ferric_sched_core::{ClockEvent, ClockSource, TimerAction, program_next_deadline};
//!
//! let clock = FakeClock::new(1_000);
//! let mut event = FakeClockEvent::new();
//!
//! assert_eq!(clock.now(), 1_000);
//! assert_eq!(
//!     program_next_deadline(&clock, &mut event, Some(5_000)),
//!     TimerAction::Arm { deadline: 5_000 }
//! );
//! assert_eq!(event.armed_deadline(), Some(5_000));
//!
//! // A deadline that is due now is never programmed as a future timer.
//! assert_eq!(
//!     program_next_deadline(&clock, &mut event, Some(1_000)),
//!     TimerAction::FireNow
//! );
//! assert_eq!(event.armed_deadline(), None);
//!
//! assert_eq!(
//!     program_next_deadline(&clock, &mut event, None),
//!     TimerAction::Disarm
//! );
//! assert_eq!(event.armed_deadline(), None);
//! ```

use core::cmp::Ordering;

/// A monotonic nanosecond clock shared by scheduling and timers.
///
/// Readings never move backward. The counter may wrap at `u64::MAX`; deadline
/// comparison in this module tolerates one wraparound within the half-range
/// described in the module documentation.
pub trait ClockSource {
    /// Returns the current monotonic time in nanoseconds.
    ///
    /// The origin is arbitrary and shared by every CPU that programs a
    /// [`ClockEvent`] from this source.
    fn now(&self) -> u64;
}

/// A per-CPU absolute one-shot timer event.
///
/// The event accepts an absolute deadline on the same timeline as its
/// [`ClockSource`]. Programming a new deadline replaces the previous one; a
/// one-shot event does not repeat. The caller keeps the portable deadline
/// planning in [`deadline_action`] and only supplies the hardware operation.
pub trait ClockEvent {
    /// Arms the event to fire at the absolute `deadline` in nanoseconds.
    ///
    /// The deadline must be an absolute [`ClockSource::now`] value, not a
    /// relative delta. It may already have passed if a caller arms directly;
    /// [`program_next_deadline`] clamps due deadlines to immediate firing
    /// instead.
    fn arm_absolute(&mut self, deadline: u64);

    /// Cancels any armed deadline so the event will not fire.
    fn disarm(&mut self);

    /// Returns the currently armed absolute deadline, if the event is armed.
    ///
    /// This reads the software-visible programmed value, not the hardware
    /// counter. A backend that cannot report its armed deadline can track the
    /// last successfully programmed value.
    fn armed_deadline(&self) -> Option<u64>;

    /// Whether the last [`Self::arm_absolute`] call found the deadline already
    /// due and fired it immediately instead of programming a future event.
    ///
    /// A backend that fires an already-due deadline clears
    /// [`Self::armed_deadline`] and returns `true` here, so callers do not
    /// mistake a fired but unprogrammed deadline for an armed hardware timer.
    fn arm_fired(&self) -> bool {
        false
    }
}

/// The action the scheduler should take for its next pending deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TimerAction {
    /// No deadline is pending; leave the per-CPU event disarmed.
    Disarm,
    /// Program the one-shot event for this exact absolute deadline.
    Arm {
        /// Absolute monotonic nanosecond deadline to program.
        deadline: u64,
    },
    /// A deadline is due now or already passed; expire it immediately.
    ///
    /// The caller runs its due-deadline path without waiting for the timer
    /// interrupt, then recomputes the next action.
    FireNow,
}

/// Computes the timer action for `next_deadline` at monotonic time `now`.
///
/// Returns [`TimerAction::Disarm`] when there is no pending deadline and
/// [`TimerAction::Arm`] with the exact value when `deadline` lies in the
/// future half-range `(now, now + i64::MAX]` on the wrapping `u64` timeline.
/// A deadline equal to `now`, in the past, or outside that half-range returns
/// [`TimerAction::FireNow`]. The comparison is the wrapping signed distance
/// `deadline.wrapping_sub(now)` reinterpreted as `i64`: `<= 0` is due and a
/// positive value is future. This never overflows, panics or wraps an already
/// due deadline into a far-future arm.
///
/// # Examples
///
/// ```
/// use ferric_sched_core::{TimerAction, deadline_action};
///
/// assert_eq!(deadline_action(10, None), TimerAction::Disarm);
/// assert_eq!(
///     deadline_action(10, Some(25)),
///     TimerAction::Arm { deadline: 25 }
/// );
/// assert_eq!(deadline_action(10, Some(10)), TimerAction::FireNow);
/// assert_eq!(deadline_action(10, Some(9)), TimerAction::FireNow);
/// // A wrapped deadline 16 ns ahead still arms at its exact absolute value.
/// assert_eq!(
///     deadline_action(u64::MAX - 10, Some(5)),
///     TimerAction::Arm { deadline: 5 }
/// );
/// ```
pub fn deadline_action(now: u64, next_deadline: Option<u64>) -> TimerAction {
    let Some(deadline) = next_deadline else {
        return TimerAction::Disarm;
    };
    match relative_order(now, deadline) {
        Ordering::Greater => TimerAction::Arm { deadline },
        Ordering::Equal | Ordering::Less => TimerAction::FireNow,
    }
}

/// Orders `deadline` against `now` on the wrapping `u64` timeline.
///
/// `Greater` means `deadline` is in the future half-range; `Equal` means due
/// now; `Less` means past or beyond the far half-range, which is treated as
/// already due.
fn relative_order(now: u64, deadline: u64) -> Ordering {
    let distance = deadline.wrapping_sub(now) as i64;
    distance.cmp(&0)
}

/// Selects the earliest of several pending deadlines at monotonic time `now`.
///
/// Deadlines are ordered by their wrapping signed distance from `now`:
/// overdue deadlines come before deadlines due now, which come before future
/// deadlines, and among future deadlines the nearest one wins. Values beyond
/// the far half-range are treated as already due, matching
/// [`deadline_action`]. Returns `None` when no deadline is pending.
///
/// # Examples
///
/// ```
/// use ferric_sched_core::earliest_deadline;
///
/// assert_eq!(earliest_deadline(10, core::iter::empty()), None);
/// assert_eq!(earliest_deadline(10, [400, 200, 300]), Some(200));
/// // An overdue deadline wins over future work.
/// assert_eq!(earliest_deadline(10, [5, 200]), Some(5));
/// // Ordering survives a wraparound.
/// assert_eq!(
///     earliest_deadline(u64::MAX - 10, [5, u64::MAX - 5]),
///     Some(u64::MAX - 5)
/// );
/// ```
pub fn earliest_deadline(now: u64, deadlines: impl IntoIterator<Item = u64>) -> Option<u64> {
    deadlines
        .into_iter()
        .min_by_key(|&deadline| relative_rank(now, deadline))
}

/// Maps a deadline to its signed wrapping distance so past and future values
/// sort in chronological order relative to `now`.
fn relative_rank(now: u64, deadline: u64) -> i64 {
    deadline.wrapping_sub(now) as i64
}

/// Applies the deadline action for `next_deadline` to `event`, reading `clock`.
///
/// Computes [`deadline_action`] from `clock.now()` and `next_deadline`, then:
///
/// - disarms the event when the action is [`TimerAction::Disarm`] and it is
///   armed;
/// - arms the event with the exact absolute deadline when the action is
///   [`TimerAction::Arm`] and the event is not already armed there;
/// - disarms any previously armed event when the action is
///   [`TimerAction::FireNow`], leaving the due expiry for the caller to run
///   synchronously before calling again.
///
/// Redundant writes are skipped, so repeated calls for the same deadline do
/// not re-arm the hardware. The computed action is returned for the caller's
/// dispatch loop.
///
/// # Examples
///
/// ```
/// use ferric_sched_core::clock::test_support::{FakeClock, FakeClockEvent};
/// use ferric_sched_core::{ClockEvent, TimerAction, program_next_deadline};
///
/// let clock = FakeClock::new(0);
/// let mut event = FakeClockEvent::new();
/// assert_eq!(
///     program_next_deadline(&clock, &mut event, Some(100)),
///     TimerAction::Arm { deadline: 100 }
/// );
/// // Programming the same deadline again does not rewrite the event.
/// program_next_deadline(&clock, &mut event, Some(100));
/// assert_eq!(event.armed_deadline(), Some(100));
/// assert_eq!(event.arm_count(), 1);
/// // Once the clock reaches the deadline, it fires now and clears the event.
/// clock.set(100);
/// assert_eq!(
///     program_next_deadline(&clock, &mut event, Some(100)),
///     TimerAction::FireNow
/// );
/// assert_eq!(event.armed_deadline(), None);
/// ```
pub fn program_next_deadline<C, E>(
    clock: &C,
    event: &mut E,
    next_deadline: Option<u64>,
) -> TimerAction
where
    C: ClockSource + ?Sized,
    E: ClockEvent + ?Sized,
{
    let action = deadline_action(clock.now(), next_deadline);
    match action {
        TimerAction::Disarm => {
            if event.armed_deadline().is_some() {
                event.disarm();
            }
        }
        TimerAction::Arm { deadline } => {
            if event.armed_deadline() != Some(deadline) {
                event.arm_absolute(deadline);
            }
        }
        TimerAction::FireNow => {
            if event.armed_deadline().is_some() {
                event.disarm();
            }
        }
    }
    action
}

/// Fakes for host-testing clock and one-shot event consumers.
///
/// These types use interior mutability and require no allocator, so they work
/// in `no_std` test harnesses as well as ordinary `cargo test` runs.
pub mod test_support {
    use super::{ClockEvent, ClockSource};
    use core::cell::Cell;

    /// A manually controlled monotonic nanosecond clock.
    #[derive(Debug, Default)]
    pub struct FakeClock {
        now: Cell<u64>,
    }

    impl FakeClock {
        /// Creates a clock reading `now` nanoseconds.
        pub const fn new(now: u64) -> Self {
            Self {
                now: Cell::new(now),
            }
        }

        /// Advances the clock by `nanos`, wrapping modulo `u64`.
        ///
        /// Wrapping models a real counter crossing its `u64` boundary, which
        /// the deadline arithmetic handles. Returns the new reading.
        pub fn advance(&self, nanos: u64) -> u64 {
            let next = self.now.get().wrapping_add(nanos);
            self.now.set(next);
            next
        }

        /// Sets the clock to an absolute reading without moving it backward.
        ///
        /// An earlier value is ignored so tests cannot accidentally rewind a
        /// monotonic source. Returns the reading after the call.
        pub fn set(&self, now: u64) -> u64 {
            let current = self.now.get();
            if now > current {
                self.now.set(now);
                now
            } else {
                current
            }
        }
    }

    impl ClockSource for FakeClock {
        fn now(&self) -> u64 {
            self.now.get()
        }
    }

    /// A recording one-shot event for tests.
    #[derive(Debug, Default)]
    pub struct FakeClockEvent {
        armed: Cell<Option<u64>>,
        arms: Cell<u32>,
        disarms: Cell<u32>,
    }

    impl FakeClockEvent {
        /// Creates a disarmed event with zero programming counts.
        pub const fn new() -> Self {
            Self {
                armed: Cell::new(None),
                arms: Cell::new(0),
                disarms: Cell::new(0),
            }
        }

        /// Returns how many times [`ClockEvent::arm_absolute`] was called.
        pub fn arm_count(&self) -> u32 {
            self.arms.get()
        }

        /// Returns how many times [`ClockEvent::disarm`] was called.
        pub fn disarm_count(&self) -> u32 {
            self.disarms.get()
        }
    }

    impl ClockEvent for FakeClockEvent {
        fn arm_absolute(&mut self, deadline: u64) {
            self.armed.set(Some(deadline));
            self.arms.set(self.arms.get().wrapping_add(1));
        }

        fn disarm(&mut self) {
            self.armed.set(None);
            self.disarms.set(self.disarms.get().wrapping_add(1));
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.armed.get()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeClock, FakeClockEvent};
    use super::*;

    #[test]
    fn no_pending_deadline_disarms() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        event.arm_absolute(9_000);

        assert_eq!(
            program_next_deadline(&clock, &mut event, None),
            TimerAction::Disarm
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.disarm_count(), 1);

        // Already disarmed: no redundant hardware write.
        assert_eq!(
            program_next_deadline(&clock, &mut event, None),
            TimerAction::Disarm
        );
        assert_eq!(event.disarm_count(), 1);
    }

    #[test]
    fn future_deadline_arms_at_exact_value() {
        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();

        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(4_200)),
            TimerAction::Arm { deadline: 4_200 }
        );
        assert_eq!(event.armed_deadline(), Some(4_200));
        assert_eq!(event.arm_count(), 1);
        assert_eq!(event.disarm_count(), 0);

        // Same deadline again is idempotent.
        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(4_200)),
            TimerAction::Arm { deadline: 4_200 }
        );
        assert_eq!(event.arm_count(), 1);
    }

    #[test]
    fn deadline_now_or_past_fires_now() {
        assert_eq!(deadline_action(1_000, Some(1_000)), TimerAction::FireNow);
        assert_eq!(deadline_action(1_000, Some(999)), TimerAction::FireNow);
        assert_eq!(deadline_action(1_000, Some(0)), TimerAction::FireNow);

        let clock = FakeClock::new(1_000);
        let mut event = FakeClockEvent::new();
        event.arm_absolute(1_000);

        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(1_000)),
            TimerAction::FireNow
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.disarm_count(), 1);

        clock.advance(10);
        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(1_000)),
            TimerAction::FireNow
        );
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn multiple_deadlines_earliest_wins() {
        assert_eq!(earliest_deadline(100, core::iter::empty()), None);
        assert_eq!(earliest_deadline(100, [500, 300, 400]), Some(300));
        assert_eq!(earliest_deadline(100, [100, 300, 400]), Some(100));

        let clock = FakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut pending = [500, 300, 400];
        let next = earliest_deadline(clock.now(), pending);
        assert_eq!(
            program_next_deadline(&clock, &mut event, next),
            TimerAction::Arm { deadline: 300 }
        );
        assert_eq!(event.armed_deadline(), Some(300));

        // Removing the earliest deadline advances the arm to the next one.
        pending[1] = 700;
        let next = earliest_deadline(clock.now(), pending);
        assert_eq!(
            program_next_deadline(&clock, &mut event, next),
            TimerAction::Arm { deadline: 400 }
        );
        assert_eq!(event.armed_deadline(), Some(400));
    }

    #[test]
    fn earlier_deadline_rearms_event() {
        let clock = FakeClock::new(100);
        let mut event = FakeClockEvent::new();

        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(1_000)),
            TimerAction::Arm { deadline: 1_000 }
        );
        assert_eq!(event.armed_deadline(), Some(1_000));
        assert_eq!(event.arm_count(), 1);

        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(200)),
            TimerAction::Arm { deadline: 200 }
        );
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), 2);
    }

    #[test]
    fn queue_emptying_disarms() {
        let clock = FakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let pending = [400, 200];
        let next = earliest_deadline(clock.now(), pending);
        program_next_deadline(&clock, &mut event, next);
        assert_eq!(event.armed_deadline(), Some(200));

        let next = earliest_deadline(clock.now(), core::iter::empty());
        assert_eq!(
            program_next_deadline(&clock, &mut event, next),
            TimerAction::Disarm
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.disarm_count(), 1);
    }

    #[test]
    fn wraparound_future_deadline_arms_exact_value() {
        let now = u64::MAX - 10;
        let deadline = 5;
        assert_eq!(
            deadline_action(now, Some(deadline)),
            TimerAction::Arm { deadline }
        );

        let clock = FakeClock::new(now);
        let mut event = FakeClockEvent::new();
        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(deadline)),
            TimerAction::Arm { deadline }
        );
        assert_eq!(event.armed_deadline(), Some(deadline));

        // Crossing the counter boundary makes the same deadline due.
        assert_eq!(clock.advance(16), deadline);
        assert_eq!(
            program_next_deadline(&clock, &mut event, Some(deadline)),
            TimerAction::FireNow
        );
    }

    #[test]
    fn distant_and_ambiguous_deadlines_fire_now_without_wrapping() {
        let now = u64::MAX - 10;
        // One nanosecond before now is already past.
        assert_eq!(
            deadline_action(now, Some(now.wrapping_sub(1))),
            TimerAction::FireNow
        );
        // Exactly the half-range boundary remains armable.
        let half = i64::MAX as u64;
        assert_eq!(
            deadline_action(0, Some(half)),
            TimerAction::Arm { deadline: half }
        );
        // Beyond the half-range is treated as due, never as a wrapped arm.
        assert_eq!(deadline_action(0, Some(half + 1)), TimerAction::FireNow);
        assert_eq!(deadline_action(0, Some(u64::MAX)), TimerAction::FireNow);
        assert_eq!(
            deadline_action(now, Some(now.wrapping_add(half + 1))),
            TimerAction::FireNow
        );
    }

    #[test]
    fn earliest_deadline_orders_across_counter_wrap() {
        let now = u64::MAX - 10;
        assert_eq!(
            earliest_deadline(now, [5, u64::MAX - 5]),
            Some(u64::MAX - 5)
        );
        // An overdue deadline sorts before future work.
        assert_eq!(earliest_deadline(100, [500, 50]), Some(50));
        // Deadlines at the half-range boundary are future, beyond it due.
        assert_eq!(earliest_deadline(0, [i64::MAX as u64, 5]), Some(5));
        assert_eq!(
            earliest_deadline(0, [(i64::MAX as u64) + 1, 5]),
            Some((i64::MAX as u64) + 1)
        );
    }

    #[test]
    fn fake_clock_is_monotonic_and_wraps() {
        let clock = FakeClock::new(10);
        assert_eq!(clock.now(), 10);
        assert_eq!(clock.advance(5), 15);
        assert_eq!(clock.set(12), 15);
        assert_eq!(clock.set(20), 20);

        let wrapping = FakeClock::new(u64::MAX - 10);
        assert_eq!(wrapping.advance(16), 5);
        assert_eq!(wrapping.now(), 5);
    }
}
