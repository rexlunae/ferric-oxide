//! Measured-time accounting for Ferric's best-effort EEVDF scheduler.
//!
//! The kernel owns runnable-context selection, switching and synchronization.
//! This crate owns real remaining slices and weighted virtual time without
//! hardware ticks or callbacks. Virtual deadlines express fairness, never
//! real-time reservations. The separation follows the published
//! [Fuchsia scheduler design](https://fuchsia.dev/fuchsia-src/concepts/kernel/kernel_scheduling)
//! and Ferric's [scheduler plan](https://github.com/rexlunae/ferric-oxide/issues/187);
//! it is not an implementation of Fuchsia's scheduling policy.
//!
//! The accounting primitives ([`FairState`] and [`FairClock`]) are
//! allocation-free. With the `alloc` feature, the `runqueue` module adds a
//! host-testable EEVDF entity and ordered run-queue model for live weight
//! changes; it uses `alloc` only for its ordered maps, matching the kernel's
//! existing run queue.
//!
//! Also behind the `alloc` feature, the `topology` module adds a validated,
//! vendor-neutral local CPU topology and capacity model: logical CPUs,
//! physical cores, packages, dies, clusters, caches, SMT sibling sets, core
//! classes, NUMA proximity domains with a distance matrix, and CPU/memory/device
//! affinity edges in an immutable epoch-stamped snapshot. It is host-tested and
//! not yet wired into the kernel scheduler.
//!
//! The same `alloc` feature enables the `placement` module, a stateless
//! capacity- and NUMA-aware policy over that snapshot. It applies hard affinity
//! and NUMA constraints, scores candidates with a deterministic score breakdown
//! and derives steal domains by NUMA node and shared last-level cache. It is
//! host-tested and kernel wiring remains follow-up work.
//!
//! The same `alloc` feature also enables the `reservation` module, a
//! host-testable partitioned EDF constant bandwidth server (CBS) reservation
//! state machine (`Reservation`) and per-CPU admission table (`CpuAdmissions`).
//! It validates `0 < Q <= D = P` budgets and `Soft`/`Firm`/`Hard` service
//! claims, applies CBS density checks on idle and blocked resume, settles
//! measured execution in the cycles where it ran, carries overrun deficits into
//! later replenishments, enforces the exact per-CPU `sum(Q/P) <= 0.80` ceiling
//! and selects the eligible reservation with the earliest absolute deadline. It
//! is host-tested; kernel pinning, timers, locks and capability control remain
//! follow-up work.
//!
//! Building on `reservation` behind the same `alloc` feature, the `propagation`
//! module models unforgeable request-scoped reservation authority, multi-hop
//! charge attribution across
//! `Caller -> KernelWorker -> Scheme -> DownstreamDriver`, exactly-once
//! settlement with late-reply rejection, serial same-owner nesting, a
//! fail-closed exclusive-lease policy preventing concurrent consumption, and
//! owner-only replenishment. It is host-tested; kernel IPC, async-worker and
//! lock-inheritance wiring remain follow-up work.
//!
//! Building on `reservation` and `propagation` behind the same `alloc`
//! feature, the `inherit` module models priority and bandwidth inheritance for
//! RT-accessed locks and scheme request queues via an explicit `OwnerId`-keyed
//! serving-owner registry with bounded donation depth/donor counts,
//! deterministic earliest-deadline multi-donor resolution, fail-closed
//! cross-CPU/fan-out rejection and exactly-once restoration. It is host-tested;
//! kernel IPC, async-worker and lock-inheritance wiring remain follow-up work.
//!
//! The [`wakeup`] module holds the pure cross-CPU wake-up routing, forwarding
//! and schedule drain decisions, so host tests cover them with fake CPUs while
//! the kernel keeps the locks, IPIs and run queues.
//!
//! The [`completion`] module holds the scheme request completion and
//! cancellation ownership state machine: the kernel keeps a request's resources
//! owned while a handler is blocked, cancellation after dispatch waits for the
//! handler to observe and acknowledge it, exactly one outcome wins, and
//! ownership is released once after a terminal outcome. It is allocation-free
//! and host-tested; the kernel's blocked scheme call path binds it in
//! `crates/kernel/src/scheme/completion.rs`, while future waiters and ring
//! teardown remain follow-up work.
//!
//! The [`clock`] module defines the portable monotonic [`ClockSource`] and
//! per-CPU one-shot [`ClockEvent`] traits plus the deadline arithmetic that
//! turns the next pending deadline into a disarm, an exact absolute arm or an
//! immediate firing, safely across `u64` wraparound. Its `test_support` fakes
//! cover host tests; hardware backends and the shared deadline service remain
//! kernel work.
//!
//! The host-testable kernel async executor core lives in the separate
//! `ferric-exec-core` crate, not here: scheduler policy and accounting stay
//! separate from executor state.
//!
//! # Examples
//!
//! ```
//! use core::time::Duration;
//! use ferric_sched_core::{FairState, ScheduleReason, VirtualTime, Weight};
//!
//! let weight = Weight::for_priority(20).expect("normal priority exists");
//! let mut task = FairState::new();
//! task.activate(VirtualTime::ZERO, weight);
//! let before = task.remaining();
//! task.account(Duration::from_millis(1), weight, ScheduleReason::Wake);
//! assert_eq!(task.remaining(), before - Duration::from_millis(1));
//! task.account(Duration::ZERO, weight, ScheduleReason::Yield);
//! assert!(task.deadline() > task.runtime());
//! ```

#![no_std]
#![deny(missing_docs)]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod clock;
pub mod completion;
#[cfg(feature = "alloc")]
pub mod inherit;
#[cfg(feature = "alloc")]
pub mod placement;
#[cfg(feature = "alloc")]
pub mod propagation;
#[cfg(feature = "alloc")]
pub mod reservation;
#[cfg(feature = "alloc")]
pub mod runqueue;
#[cfg(feature = "alloc")]
pub mod topology;
pub mod wakeup;

pub use clock::{
    ClockEvent, ClockSource, TimerAction, deadline_action, earliest_deadline, program_next_deadline,
};
pub use completion::{CompletionError, RequestOutcome, RequestState, SchemeRequest};
#[cfg(feature = "alloc")]
pub use inherit::{
    ChargeReceipt, DonationId, DonationLifecycle, DonationToken, EffectiveContext,
    InheritanceError, InheritanceLimits, InheritanceRegistry, MAX_ACTIVE_DONATIONS,
    MAX_DONATION_DEPTH, MAX_DONORS_PER_OWNER, MAX_RESTORED_HISTORY, OwnerDeathReceipt, ResourceId,
    RestorationReceipt, RestoreReason, WaitTarget,
};
#[cfg(feature = "alloc")]
pub use placement::{
    CpuAffinity, CpuLoad, PlacementDecision, PlacementError, PlacementPolicy, PlacementRequest,
    PlacementScore, PlacementTaskId, SmtPolicy, StealDomain, core_class_capacity,
};
#[cfg(feature = "alloc")]
pub use propagation::{
    AmbientContext, HopAccounting, MAX_HOP_DEPTH, MAX_NESTING_DEPTH, MAX_SETTLED_HISTORY, OwnerId,
    PropagationError, PropagationHop, PropagationRequestId, PropagationTracker, ReplyToken,
    RequestLifecycle, ReservationContext, SettlementReason, SettlementReceipt,
};
#[cfg(feature = "alloc")]
pub use reservation::{
    CpuAdmissions, HardClaimSupport, MAX_RESERVATIONS_PER_CPU, Reservation, ReservationError,
    ReservationHandle, ReservationId, ReservationParams, ReservationProfile, ReservationState,
    ReservationStats, ServiceClaim,
};
#[cfg(feature = "alloc")]
pub use runqueue::{EntityId, FairEntity, FairRunQueue, ReweightOutcome, RunQueueError};
#[cfg(feature = "alloc")]
pub use topology::{
    AffinityEdge, AffinityEndpoint, CacheId, CacheKind, CacheLevel, CacheSpec, CacheTopology,
    ClusterId, CoreClass, CpuSpec, CpuTopology, DeviceId, DeviceSpec, DeviceTopology, DieId,
    LogicalCpuId, NumaDomain, NumaDomainSpec, NumaNodeId, PackageId, PhysicalCoreId,
    TopologyBuilder, TopologyEpoch, TopologyError, TopologySnapshot,
};

use core::{num::NonZeroU64, time::Duration};

/// Requested real execution time per best-effort slice.
///
/// Preserves the former scheduler's intended 20.25 ms slice independently of
/// the actual timer interrupt interval. This is not an IRQ/preemption bound.
pub const BASE_SLICE: Duration = Duration::from_nanos(20_250_000);

const NORMAL_WEIGHT: u128 = 1024;
const PRIORITY_WEIGHTS: [u64; 40] = [
    88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100, 4904,
    3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172, 137, 110, 87,
    70, 56, 45, 36, 29, 23, 18, 15,
];

/// Why the scheduler is reconsidering its current timeslice owner.
///
/// Only an explicit [`Self::Yield`] forfeits unconsumed service. A short wake,
/// timer interval or blocked operation is never inferred to be a yield.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ScheduleReason {
    /// Periodic tick or a future one-shot preemption event.
    Preempt,
    /// Readiness changed, including a targeted wake IPI.
    Wake,
    /// The running context explicitly requested `sched_yield`.
    Yield,
    /// The running context blocked or terminated.
    Block,
    /// Idle selection, contention or another internal reconsideration.
    Reconsider,
}

/// Nonzero best-effort scheduling weight, separate from physical CPU capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Weight(NonZeroU64);

impl Weight {
    /// Returns the inherited weight for a priority in `0..40`.
    ///
    /// Priority 20 is normal. Out-of-range priorities return `None`.
    pub fn for_priority(priority: usize) -> Option<Self> {
        PRIORITY_WEIGHTS
            .get(priority)
            .and_then(|&weight| NonZeroU64::new(weight))
            .map(Self)
    }

    /// Returns this weight for aggregate runnable-weight accounting.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// Weighted virtual nanoseconds, with a wider range than real clock readings.
///
/// One real nanosecond at normal weight advances one virtual nanosecond.
/// Arithmetic saturates rather than wrapping scheduling order.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct VirtualTime(u128);

impl VirtualTime {
    /// The origin of a virtual timeline.
    pub const ZERO: Self = Self(0);
    /// The largest representable virtual time, useful as a selection sentinel.
    pub const MAX: Self = Self(u128::MAX);

    /// Constructs a virtual time from weighted nanoseconds.
    pub const fn new(nanos: u128) -> Self {
        Self(nanos)
    }

    /// Returns weighted virtual nanoseconds (not a wall-clock deadline).
    pub const fn get(self) -> u128 {
        self.0
    }
}

/// Signed virtual-time lag of an entity relative to a CPU clock.
///
/// Positive lag means the entity's weighted runtime is ahead of the clock
/// (ineligible until the clock catches up); negative lag means it is behind the
/// clock (eligible). Values saturate at the `i128` bounds when the underlying
/// `u128` difference is too wide to represent.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct VirtualLag(i128);

impl VirtualLag {
    /// Returns the signed lag in weighted virtual nanoseconds.
    pub const fn get(self) -> i128 {
        self.0
    }

    fn between(runtime: VirtualTime, clock: VirtualTime) -> Self {
        if runtime >= clock {
            Self(i128::try_from(runtime.get() - clock.get()).unwrap_or(i128::MAX))
        } else {
            Self(i128::try_from(clock.get() - runtime.get()).map_or(i128::MIN, |lag| -lag))
        }
    }
}

// Carries division residue across observations with unchanged weight. Changing
// the denominator discards less than one virtual ns, never a whole delta.
#[derive(Clone, Copy, Debug)]
struct Divider {
    denominator: NonZeroU64,
    remainder: u128,
}

impl Divider {
    const fn new() -> Self {
        Self {
            denominator: NonZeroU64::MIN,
            remainder: 0,
        }
    }

    fn charge(&mut self, elapsed: Duration, denominator: NonZeroU64) -> u128 {
        if self.denominator != denominator {
            self.denominator = denominator;
            self.remainder = 0;
        }
        // Duration's maximum fits in 94 bits; multiplication by 1024 and an
        // at-most-u64 remainder cannot overflow u128.
        let numerator = elapsed.as_nanos() * NORMAL_WEIGHT + self.remainder;
        let denominator = u128::from(denominator.get());
        self.remainder = numerator % denominator;
        numerator / denominator
    }

    fn charge_nanos(&mut self, elapsed: u128, denominator: NonZeroU64) -> u128 {
        if let Ok(nanos) = u64::try_from(elapsed) {
            return self.charge(Duration::from_nanos(nanos), denominator);
        }
        let divisor = u128::from(denominator.get());
        let whole = elapsed / divisor;
        // The remainder is below a u64 divisor. Scale only that remainder so
        // even a full-width timestamp delta never overflows before division.
        let remainder = (elapsed % divisor) as u64;
        whole
            .saturating_mul(NORMAL_WEIGHT)
            .saturating_add(self.charge(Duration::from_nanos(remainder), denominator))
    }
}

/// Whether a CPU is executing a timeslice owner or its idle context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuActivity {
    /// User, kernel or borrowed scheme execution consumes CPU service.
    Running,
    /// Idle time does not advance the virtual clock, even with queued work.
    Idle,
}

/// Per-CPU virtual clock with serialized population-change observations.
///
/// Keep this clock under the run-queue lock, including remote steals. Every
/// weight/activity change first settles the old population at its monotonic
/// timestamp. This observation timeline is independent of the running task's
/// elapsed execution interval; settling it must not reset that task's charge.
///
/// # Examples
///
/// ```
/// use ferric_sched_core::{CpuActivity, FairClock, VirtualTime};
///
/// let mut clock = FairClock::new();
/// clock.set_weight(0, 2048);
/// clock.set_activity(0, CpuActivity::Running);
/// clock.set_weight(6_000_000, 1024); // a remote steal settles the first interval
/// clock.settle(12_000_000);
/// assert_eq!(clock.time(), VirtualTime::new(9_000_000));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct FairClock {
    time: VirtualTime,
    divider: Divider,
    observed_at: u128,
    total_weight: u64,
    activity: CpuActivity,
}

impl Default for FairClock {
    fn default() -> Self {
        Self::new()
    }
}

impl FairClock {
    /// Creates an idle, empty virtual clock at monotonic nanosecond zero.
    pub const fn new() -> Self {
        Self {
            time: VirtualTime::ZERO,
            divider: Divider::new(),
            observed_at: 0,
            total_weight: 0,
            activity: CpuActivity::Idle,
        }
    }

    /// Returns the current virtual time.
    pub const fn time(&self) -> VirtualTime {
        self.time
    }

    /// Returns the current aggregate runnable weight.
    pub const fn total_weight(&self) -> u64 {
        self.total_weight
    }

    /// Settles execution through monotonic timestamp `now_nanos`.
    ///
    /// Read the timestamp while holding the run-queue lock. An older observation
    /// never rewinds the timeline or charges the same interval twice. Idle or
    /// zero-weight intervals advance only the observation timestamp.
    pub fn settle(&mut self, now_nanos: u128) {
        let elapsed = now_nanos.saturating_sub(self.observed_at);
        self.observed_at = self.observed_at.max(now_nanos);
        if self.activity == CpuActivity::Running
            && let Some(weight) = NonZeroU64::new(self.total_weight)
        {
            self.time.0 = self
                .time
                .0
                .saturating_add(self.divider.charge_nanos(elapsed, weight));
        }
    }

    /// Settles the preceding population, then replaces its aggregate weight.
    ///
    /// Use for local admission/removal and remote work stealing under the same
    /// lock as [`Self::settle`]. `now_nanos` is monotonic time in nanoseconds.
    pub fn set_weight(&mut self, now_nanos: u128, total_weight: u64) {
        self.settle(now_nanos);
        self.total_weight = total_weight;
    }

    /// Settles the preceding interval, then records an idle/owner transition.
    ///
    /// A nonempty but contended idle queue still uses [`CpuActivity::Idle`].
    pub fn set_activity(&mut self, now_nanos: u128, activity: CpuActivity) {
        self.settle(now_nanos);
        self.activity = activity;
    }

    /// Advances to the first eligible virtual time when no task is eligible.
    ///
    /// Settles through `now_nanos` first and never moves backward. Fractional
    /// virtual time from before a jump is discarded.
    pub fn advance_to(&mut self, now_nanos: u128, time: VirtualTime) {
        self.settle(now_nanos);
        if time > self.time {
            self.time = time;
            self.divider.remainder = 0;
        }
    }
}

/// Per-timeslice-owner fair accounting, including borrowed scheme execution.
///
/// Account every non-idle interval, even when its owner has just blocked. The
/// caller deactivates a blocked owner after charging it. A wakeup activates a
/// fresh slice; ordinary timer/readiness events preserve the unconsumed slice.
#[derive(Clone, Copy, Debug)]
pub struct FairState {
    runtime: VirtualTime,
    deadline: VirtualTime,
    remaining: Duration,
    divider: Divider,
}

impl Default for FairState {
    fn default() -> Self {
        Self::new()
    }
}

impl FairState {
    /// Creates inactive accounting at the virtual origin.
    pub const fn new() -> Self {
        Self {
            runtime: VirtualTime::ZERO,
            deadline: VirtualTime::ZERO,
            remaining: Duration::ZERO,
            divider: Divider::new(),
        }
    }

    /// Returns the owner's weighted execution time.
    pub const fn runtime(&self) -> VirtualTime {
        self.runtime
    }

    /// Returns its fairness deadline on the CPU's virtual timeline.
    pub const fn deadline(&self) -> VirtualTime {
        self.deadline
    }

    /// Returns unconsumed real execution time in this slice.
    pub const fn remaining(&self) -> Duration {
        self.remaining
    }

    /// Returns the signed virtual lag `runtime - clock_time`.
    ///
    /// Positive values are ahead of the CPU clock (ineligible until the clock
    /// catches up); negative values are behind it (eligible). Migration
    /// preserves this difference across CPU clocks, and [`Self::reweight`]
    /// preserves it across a weight change.
    pub fn lag(&self, clock_time: VirtualTime) -> VirtualLag {
        VirtualLag::between(self.runtime, clock_time)
    }

    /// Starts a full slice, clamping a waking owner's runtime to the CPU clock.
    pub fn activate(&mut self, floor: VirtualTime, weight: Weight) {
        self.runtime = self.runtime.max(floor);
        self.renew(weight);
    }

    /// Charges measured execution, renewing a completed or yielded slice.
    ///
    /// Overruns charge the entire interval. Only `Yield` additionally charges
    /// unused service; no inference depends on interval length. This method
    /// also charges a blocked owner; call [`Self::deactivate`] afterward.
    pub fn account(&mut self, elapsed: Duration, weight: Weight, reason: ScheduleReason) {
        self.runtime.0 = self
            .runtime
            .0
            .saturating_add(self.divider.charge(elapsed, weight.0));
        self.remaining = self.remaining.saturating_sub(elapsed);
        if reason == ScheduleReason::Yield {
            self.runtime.0 = self
                .runtime
                .0
                .saturating_add(self.divider.charge(self.remaining, weight.0));
            self.remaining = Duration::ZERO;
        }
        if self.remaining.is_zero() {
            self.renew(weight);
        }
    }

    /// Ends a blocked owner's slice after its last execution is accounted.
    pub fn deactivate(&mut self) {
        self.remaining = Duration::ZERO;
    }

    /// Moves accounting between CPU clocks while preserving signed virtual lag.
    ///
    /// Remaining real service is unchanged. A negative translated runtime is
    /// clamped to the origin; large positive values saturate instead of wrap.
    pub fn migrate(&mut self, source: VirtualTime, destination: VirtualTime, weight: Weight) {
        self.runtime = VirtualTime(if self.runtime >= source {
            destination.0.saturating_add(self.runtime.0 - source.0)
        } else {
            destination.0.saturating_sub(source.0 - self.runtime.0)
        });
        self.set_deadline(weight);
    }

    /// Recomputes the virtual deadline for `weight`, preserving lag and service.
    ///
    /// The exact lag-preservation rule is that weighted [`Self::runtime`] and
    /// unconsumed [`Self::remaining`] real service are left untouched, so the
    /// signed virtual lag `runtime - clock.time()` is identical before and after
    /// the weight change at a fixed clock observation. Past virtual runtime is
    /// not rescaled retroactively; future accounting advances at the new weight.
    /// The deadline is recomputed from the new weight and remaining slice as
    /// `runtime + remaining * NORMAL_WEIGHT / weight`. The next [`Self::account`]
    /// call uses the new weight and discards only the sub-nanosecond division
    /// remainder carried from the old weight.
    pub fn reweight(&mut self, weight: Weight) {
        self.set_deadline(weight);
    }

    fn renew(&mut self, weight: Weight) {
        self.remaining = BASE_SLICE;
        self.set_deadline(weight);
    }

    fn set_deadline(&mut self, weight: Weight) {
        let virtual_slice = self.remaining.as_nanos() * NORMAL_WEIGHT / u128::from(weight.get());
        self.deadline = VirtualTime(self.runtime.0.saturating_add(virtual_slice));
    }
}

#[cfg(test)]
mod tests;
