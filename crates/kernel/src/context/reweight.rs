//! Live priority reweight decisions shared with the kernel run queue.
//!
//! A context's priority clamps to `0..=39` and maps to a
//! [`ferric_sched_core::Weight`] through `Weight::for_priority`. When a priority
//! changes, the kernel applies the
//! `ferric-sched-core` reweight event (`FairState::reweight`) under the owning
//! CPU's run-queue lock. This module holds the pure pieces—clamping, weight
//! lookup, placement classification, queue-key ordering and the reweight
//! outcome—so host tests exercise them directly. `context/switch.rs` applies
//! the result to the real per-CPU queue, clock and context atomics.
//!
//! Lag preservation and deadline recomputation follow
//! [`ferric_sched_core::FairState::reweight`]: weighted runtime and remaining
//! real service stay unchanged, and the virtual
//! deadline is recomputed from the new weight and remaining slice. A running
//! owner first charges its unaccounted execution at the old weight, so service
//! from before the change is never repriced at the new weight.

#![forbid(unsafe_code)]

use core::{cmp::Reverse, time::Duration};
use ferric_sched_core::{
    FairClock, FairState, ReweightOutcome, ScheduleReason, VirtualTime, Weight,
};

/// Highest priority value accepted from the proc scheme (0 is highest).
pub(crate) const MAX_PRIORITY: usize = 39;

/// Clamps a requested priority to the scheduler's `0..=39` range.
pub(crate) const fn clamp_priority(priority: usize) -> usize {
    if priority > MAX_PRIORITY {
        MAX_PRIORITY
    } else {
        priority
    }
}

/// Maps a clamped context priority to its EEVDF weight.
///
/// # Panics
///
/// Panics if `priority` is not in `0..40`. Process-control priority writes
/// clamp before storing or applying it.
pub(crate) fn weight_for_priority(priority: usize) -> Weight {
    Weight::for_priority(priority).expect("context priority is in 0..40")
}

/// Ordering key for one queued context in a kernel run queue.
///
/// Ordering is earliest virtual deadline first, then the longer remaining
/// slice, then context id, matching the scheduler's queue walk.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ContextQueueKey {
    pub(super) vd: VirtualTime,
    pub(super) rem_slice: Reverse<Duration>,
    pub(super) ctxt_id: u32,
}

impl ContextQueueKey {
    /// Builds the queue key for `ctxt_id` from its fair state.
    pub(crate) const fn new(ctxt_id: u32, fair: &FairState) -> Self {
        Self {
            vd: fair.deadline(),
            rem_slice: Reverse(fair.remaining()),
            ctxt_id,
        }
    }
}

/// Scheduler placement of a context when its priority changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Placement {
    /// Queued in one CPU's run queue under its queue key.
    Queued,
    /// Active as a CPU timeslice owner; not in a run queue.
    Running,
    /// Blocked or not yet admitted; outside the runnable population.
    Blocked,
}

impl Placement {
    /// Classifies a context from its active flag and whether it has a queue key.
    ///
    /// A not-yet-admitted context can carry an initial queue key, so the active
    /// flag decides first: an inactive context is blocked, not queued.
    pub(crate) const fn classify(is_active: bool, has_queue_key: bool) -> Self {
        if !is_active {
            Self::Blocked
        } else if has_queue_key {
            Self::Queued
        } else {
            Self::Running
        }
    }

    /// Whether a context in this placement contributes to the CPU's aggregate weight.
    pub(crate) const fn is_active(self) -> bool {
        !matches!(self, Self::Blocked)
    }
}

/// A priority change's effect on a context's fair state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PriorityChange {
    /// Whether the weight changed; a same-weight request is a no-op.
    pub(crate) outcome: ReweightOutcome,
    /// Placement the change applies to.
    pub(crate) placement: Placement,
    /// Weight before the change.
    pub(crate) old_weight: Weight,
    /// Weight after the change.
    pub(crate) new_weight: Weight,
}

impl PriorityChange {
    /// Whether this change alters the context's active aggregate weight.
    pub(crate) fn adjusts_clock(&self) -> bool {
        self.placement.is_active() && self.outcome != ReweightOutcome::Unchanged
    }

    /// Returns the run queue's aggregate weight after this change.
    pub(crate) fn adjusted_total_weight(&self, total: u64) -> u64 {
        total
            .saturating_sub(self.old_weight.get())
            .saturating_add(self.new_weight.get())
    }
}

/// Applies a priority change to `fair` for `placement` through the
/// `ferric-sched-core` reweight event.
///
/// `requested_priority` is clamped to `0..=39` and mapped with
/// `Weight::for_priority`. If the resulting weight matches the current weight,
/// the fair state is unchanged and the outcome is `ReweightOutcome::Unchanged`.
///
/// For [`Placement::Running`], `elapsed` is the owner execution not yet charged
/// since its last accounting observation. It is charged at `old_weight` before
/// the deadline is recomputed, so past service is never repriced at the new
/// weight. Other placements have no unaccounted owner execution and treat
/// `elapsed` as zero.
pub(crate) fn reweight_fair(
    fair: &mut FairState,
    placement: Placement,
    old_priority: usize,
    requested_priority: usize,
    elapsed: Duration,
) -> PriorityChange {
    let old_weight = weight_for_priority(old_priority);
    let new_weight = weight_for_priority(clamp_priority(requested_priority));
    let outcome = if old_weight == new_weight {
        ReweightOutcome::Unchanged
    } else {
        if placement == Placement::Running {
            fair.account(elapsed, old_weight, ScheduleReason::Reconsider);
        }
        fair.reweight(new_weight);
        ReweightOutcome::Changed
    };
    PriorityChange {
        outcome,
        placement,
        old_weight,
        new_weight,
    }
}

/// Settles the owning run-queue clock through `now` at its old aggregate
/// weight, then installs the total weight adjusted for `change`.
///
/// `now` must be sampled while the caller holds the run-queue lock, so an
/// intervening clock observation cannot backdate the weight change.
pub(crate) fn settle_clock(clock: &mut FairClock, change: &PriorityChange, now: u128) -> u64 {
    let total_weight = change.adjusted_total_weight(clock.total_weight());
    clock.set_weight(now, total_weight);
    total_weight
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use core::time::Duration;
    use ferric_sched_core::{CpuActivity, ScheduleReason, Weight, BASE_SLICE};

    const NORMAL_WEIGHT: u128 = 1024;

    fn deadline_for(runtime: VirtualTime, remaining: Duration, weight: Weight) -> VirtualTime {
        let virtual_slice = remaining.as_nanos() * NORMAL_WEIGHT / u128::from(weight.get());
        VirtualTime::new(runtime.get().saturating_add(virtual_slice))
    }

    fn activated(priority: usize) -> FairState {
        let mut fair = FairState::new();
        fair.activate(VirtualTime::ZERO, weight_for_priority(priority));
        fair
    }

    #[test]
    fn priority_clamps_to_39_and_same_weight_is_a_no_op() {
        assert_eq!(clamp_priority(0), 0);
        assert_eq!(clamp_priority(20), 20);
        assert_eq!(clamp_priority(39), 39);
        assert_eq!(clamp_priority(40), 39);
        assert_eq!(clamp_priority(usize::MAX), 39);
        assert_eq!(
            weight_for_priority(clamp_priority(40)),
            weight_for_priority(39)
        );

        let normal = weight_for_priority(20);
        let mut fair = activated(20);
        let deadline = fair.deadline();
        let unchanged = reweight_fair(
            &mut fair,
            Placement::Running,
            20,
            20,
            Duration::from_millis(4),
        );
        assert_eq!(unchanged.outcome, ReweightOutcome::Unchanged);
        assert!(!unchanged.adjusts_clock());
        assert_eq!(fair.deadline(), deadline);
        assert_eq!(fair.runtime(), VirtualTime::ZERO);

        let clamped = reweight_fair(&mut fair, Placement::Running, 20, 40, Duration::ZERO);
        assert_eq!(clamped.outcome, ReweightOutcome::Changed);
        assert_eq!(clamped.new_weight, weight_for_priority(39));
        assert_ne!(clamped.new_weight, normal);
        assert_eq!(
            fair.deadline(),
            deadline_for(fair.runtime(), fair.remaining(), clamped.new_weight)
        );
    }

    #[test]
    fn queued_context_reweight_changes_its_queue_key_and_order() {
        let normal = weight_for_priority(20);
        let high = weight_for_priority(10);
        let mut first = activated(20);
        first.account(Duration::from_millis(4), normal, ScheduleReason::Preempt);
        let second = activated(20);

        let before = ContextQueueKey::new(1, &first);
        let second_key = ContextQueueKey::new(2, &second);
        let mut queue = BTreeMap::new();
        queue.insert(before, 1u32);
        queue.insert(second_key, 2u32);
        assert_eq!(queue.keys().next().copied(), Some(second_key));

        let change = reweight_fair(
            &mut first,
            Placement::Queued,
            20,
            10,
            Duration::from_millis(9),
        );
        assert_eq!(change.outcome, ReweightOutcome::Changed);
        assert_eq!(change.old_weight, normal);
        assert_eq!(change.new_weight, high);
        assert!(change.adjusts_clock());
        assert_eq!(
            change.adjusted_total_weight(normal.get().saturating_mul(2)),
            normal.get().saturating_add(high.get())
        );

        let after = ContextQueueKey::new(1, &first);
        assert_ne!(before, after);
        assert!(after < second_key);
        queue.remove(&before);
        queue.insert(after, 1u32);
        assert_eq!(queue.keys().next().copied(), Some(after));
        assert_eq!(first.runtime(), VirtualTime::new(4_000_000));
        assert_eq!(first.remaining(), Duration::from_nanos(16_250_000));
        assert_eq!(
            first.deadline(),
            deadline_for(first.runtime(), first.remaining(), high)
        );
        assert_eq!(Placement::classify(true, true), Placement::Queued);
    }

    #[test]
    fn running_context_reweight_updates_weight_deadline_and_clock_total() {
        let normal = weight_for_priority(20);
        let low = weight_for_priority(30);
        let mut fair = activated(20);
        fair.account(Duration::from_millis(3), normal, ScheduleReason::Preempt);
        let runtime = fair.runtime();
        let remaining = fair.remaining();

        let change = reweight_fair(
            &mut fair,
            Placement::classify(true, false),
            20,
            30,
            Duration::ZERO,
        );
        assert_eq!(change.placement, Placement::Running);
        assert_eq!(change.outcome, ReweightOutcome::Changed);
        assert!(change.adjusts_clock());
        assert_eq!(fair.runtime(), runtime);
        assert_eq!(fair.remaining(), remaining);
        assert_eq!(fair.deadline(), deadline_for(runtime, remaining, low));
        assert_eq!(
            change.adjusted_total_weight(normal.get().saturating_mul(2)),
            normal.get().saturating_add(low.get())
        );
    }

    #[test]
    fn running_reweight_charges_elapsed_service_at_the_old_weight() {
        let high = weight_for_priority(10);
        let mut fair = activated(20);
        let elapsed = Duration::from_millis(8);
        let new_elapsed = Duration::from_millis(4);

        let change = reweight_fair(&mut fair, Placement::Running, 20, 10, elapsed);
        assert_eq!(change.outcome, ReweightOutcome::Changed);
        assert_eq!(fair.runtime(), VirtualTime::new(elapsed.as_nanos()));
        assert_eq!(fair.remaining(), BASE_SLICE - elapsed);
        assert_eq!(
            fair.deadline(),
            deadline_for(fair.runtime(), fair.remaining(), high)
        );

        fair.account(new_elapsed, high, ScheduleReason::Preempt);
        let expected =
            elapsed.as_nanos() + new_elapsed.as_nanos() * NORMAL_WEIGHT / u128::from(high.get());
        assert_eq!(fair.runtime(), VirtualTime::new(expected));
        assert_eq!(fair.remaining(), BASE_SLICE - elapsed - new_elapsed);

        // Repricing the whole interval at the new weight would charge only
        // ~1.3 ms of virtual runtime instead of the 8 ms earned at normal weight.
        let mut all_at_high = activated(20);
        reweight_fair(&mut all_at_high, Placement::Running, 20, 10, Duration::ZERO);
        all_at_high.account(elapsed + new_elapsed, high, ScheduleReason::Preempt);
        assert_eq!(
            all_at_high.runtime(),
            VirtualTime::new(
                (elapsed + new_elapsed).as_nanos() * NORMAL_WEIGHT / u128::from(high.get())
            )
        );
        assert_ne!(all_at_high.runtime(), fair.runtime());
    }

    #[test]
    fn running_reweight_renews_a_completed_slice_at_the_new_weight() {
        let high = weight_for_priority(10);
        let mut fair = activated(20);
        let elapsed = Duration::from_millis(25);

        let change = reweight_fair(&mut fair, Placement::Running, 20, 10, elapsed);
        assert_eq!(change.outcome, ReweightOutcome::Changed);
        assert_eq!(fair.runtime(), VirtualTime::new(elapsed.as_nanos()));
        assert_eq!(fair.remaining(), BASE_SLICE);
        assert_eq!(
            fair.deadline(),
            deadline_for(fair.runtime(), BASE_SLICE, high)
        );
    }

    #[test]
    fn delayed_queued_reweight_settles_old_weight_through_the_write() {
        let normal = weight_for_priority(20);
        let high = weight_for_priority(10);
        let mut fair = activated(20);
        let change = reweight_fair(&mut fair, Placement::Queued, 20, 10, Duration::ZERO);
        let mut clock = FairClock::new();
        clock.set_weight(0, normal.get());
        clock.set_activity(0, CpuActivity::Running);
        // An intervening scheduler observation settles at 110 us.
        clock.settle(110_000);
        assert_eq!(clock.time(), VirtualTime::new(110_000));

        // The write timestamp is sampled inside the locked queue at 130 us.
        assert_eq!(settle_clock(&mut clock, &change, 130_000), high.get());
        assert_eq!(clock.time(), VirtualTime::new(130_000));

        clock.settle(140_000);
        assert_eq!(
            clock.time(),
            VirtualTime::new(130_000 + 10_000 * NORMAL_WEIGHT / u128::from(high.get()))
        );
    }

    #[test]
    fn blocked_context_keeps_new_weight_for_activation_without_clock_change() {
        let normal = weight_for_priority(20);
        let low = weight_for_priority(30);
        let mut fair = activated(20);
        fair.account(Duration::from_millis(2), normal, ScheduleReason::Block);
        fair.deactivate();
        assert_eq!(Placement::classify(false, false), Placement::Blocked);
        assert_eq!(Placement::classify(false, true), Placement::Blocked);

        let change = reweight_fair(
            &mut fair,
            Placement::Blocked,
            20,
            30,
            Duration::from_millis(6),
        );
        assert_eq!(change.outcome, ReweightOutcome::Changed);
        assert!(!change.adjusts_clock());

        fair.activate(VirtualTime::new(5_000_000), change.new_weight);
        assert_eq!(fair.runtime(), VirtualTime::new(5_000_000));
        assert_eq!(fair.remaining(), BASE_SLICE);
        assert_eq!(
            fair.deadline(),
            deadline_for(VirtualTime::new(5_000_000), BASE_SLICE, low)
        );
    }
}
