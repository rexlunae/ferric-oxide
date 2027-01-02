//! Host-testable CBS reservation state machine and per-CPU admission.
//!
//! This module implements the Phase S partitioned EDF class with constant
//! bandwidth server (CBS) reservations from `docs/src/ferric-scheduler.md`.
//! It is an alloc-gated model for host tests; the kernel still owns pinning,
//! locks, timer programming and capability control.
//!
//! A [`ReservationParams`] carries a budget `Q`, relative deadline `D` and
//! period `P`, constrained initially to `0 < Q <= D = P`. A [`Reservation`]
//! moves through [`ReservationState`]: an inactive reservation starts a fresh
//! cycle on [`Reservation::wake`] (`q = Q`, `d = release + D`), dispatches to
//! running, turns throttled when `q` reaches zero with work pending, and
//! replenishes at `d` (`q = Q`, `d += P`) without carrying unused budget.
//! Resuming a preserved or blocked cycle applies the CBS density check: when
//! `q * P > Q * (d - now)` the cycle resets to `q = Q` and `d = now + P`.
//! Yield keeps `q` and `d`; block keeps `q` and `d` but is not eligible until
//! the next wake, including a block recorded after budget exhaustion. Work
//! done and queue empty becomes inactive while its period is still open: the
//! remaining `q` and `d` are preserved so a wake before `d` resumes the same
//! cycle, and only a cycle past `d` starts fresh with `q = Q` and
//! `d = release + D`.
//!
//! Measured execution is charged in the cycles where it actually ran, split at
//! every deadline boundary the interval crosses, so an execution ending at `d`
//! stays in the cycle ending at `d`. The crossed periods are settled in closed
//! form, so the accounting cost does not grow with the span. A `tick` or `wake`
//! that services boundaries while a running owner is still unaccounted keeps
//! the pre-service accounting state, so a later charge spanning those
//! boundaries settles them again in the cycles where execution ran, while the
//! latest service time preserves replenishment already applied. The running
//! owner is tracked separately from
//! eligibility, so execution after a budget-expiry interrupt is still charged
//! until the task yields, blocks or finishes. Overrun debt is carried as a
//! deficit and repaid from later cycles before budget is granted again; a
//! density reset that discards a cycle keeps the deficit that cycle repaid.
//! The original deadline of the unfinished job is tracked separately from the
//! server replenishment deadline, so dispatch delay, deadline misses and
//! maximum lateness survive replenishment and blocked-but-unfinished work
//! reports its miss after a late I/O wake. Budget arithmetic uses checked
//! admission values and saturating runtime arithmetic.
//!
//! [`CpuAdmissions`] enforces the per-CPU initial ceiling `sum(Q/P) <= 0.80`
//! exactly with arbitrary-precision integer arithmetic (so pairwise-coprime
//! periods never overflow an intermediate product), rejects duplicate
//! ownership, soft-only claims, wrong CPUs, parameter overflow and table
//! saturation with typed [`ReservationError`] values, and selects the eligible
//! reservation with the earliest absolute deadline for EDF. Mutable access
//! through [`CpuAdmissions::get_mut`] returns a restricted
//! [`ReservationHandle`] that exposes state-machine events and read accessors
//! only; replacing an admission requires remove and re-admit. [`ServiceClaim`]
//! records the service claim: `Soft` never admits a reservation, `Firm` is
//! admitted under the declared profile, and `Hard` is only kept when the
//! profile carries [`HardClaimSupport::Established`]; otherwise it is
//! downgraded to `Firm`.
//!
//! # Examples
//!
//! ```
//! use core::time::Duration;
//! use ferric_sched_core::{
//!     CoreClass, HardClaimSupport, LogicalCpuId, Reservation, ReservationParams,
//!     ReservationProfile, ReservationState, ServiceClaim, TopologyEpoch,
//! };
//!
//! let params = ReservationParams::new(
//!     Duration::from_micros(200),
//!     Duration::from_millis(1),
//!     Duration::from_millis(1),
//! )
//! .expect("valid firm reservation");
//! let profile = ReservationProfile::new(
//!     LogicalCpuId::new(0),
//!     CoreClass::Performance,
//!     TopologyEpoch::new(1),
//!     HardClaimSupport::NotEstablished,
//! );
//! let mut reservation =
//!     Reservation::new(params, ServiceClaim::Firm, profile).expect("firm claim is admitted");
//! reservation.wake(0);
//! reservation.dispatch(0).expect("active reservation dispatches");
//! reservation
//!     .account(100_000, Duration::from_micros(100))
//!     .expect("running reservation accounts");
//! assert_eq!(reservation.state(), ReservationState::Running);
//! reservation
//!     .account(1_000_000, Duration::from_micros(100))
//!     .expect("execution ending at the deadline charges the old cycle");
//! assert_eq!(reservation.remaining(), Duration::ZERO);
//! reservation.tick(1_000_000);
//! assert_eq!(reservation.remaining(), Duration::from_micros(200));
//! ```

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::{
    fmt,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

// Monotonic per-admission identity shared across all `CpuAdmissions` tables.
// Exhaustion is permanent so removed/re-admitted entries and separate tables
// can never collide.
static NEXT_ADMISSION_ID: AtomicU64 = AtomicU64::new(1);

fn next_admission_id() -> Result<NonZeroU64, ReservationError> {
    let raw = NEXT_ADMISSION_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .map_err(|_| ReservationError::ParameterOverflow)?;
    NonZeroU64::new(raw).ok_or(ReservationError::ParameterOverflow)
}

use crate::topology::{CoreClass, LogicalCpuId, TopologyEpoch};

/// Maximum number of reservations tracked for one CPU by [`CpuAdmissions`].
///
/// A full table returns [`ReservationError::TableFull`] instead of growing
/// without bound or panicking.
pub const MAX_RESERVATIONS_PER_CPU: usize = 64;

// Per-CPU initial ceiling: sum(Q/P) <= 0.80 (4/5). This is not a
// schedulability proof; blocking and interference tighten admission separately.
const UTILIZATION_NUMERATOR: u128 = 4;
const UTILIZATION_DENOMINATOR: u128 = 5;

/// Stable identifier for a reservation admitted on one CPU.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ReservationId(u64);

impl ReservationId {
    /// Wraps a caller-assigned reservation identifier.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the wrapped identifier.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Validated CBS reservation parameters: budget `Q`, relative deadline `D` and
/// period `P`, constrained initially to `0 < Q <= D = P`.
///
/// Values that do not fit in nanoseconds, constrained deadlines (`D != P`) and
/// invalid bounds are rejected by [`Self::new`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReservationParams {
    budget_nanos: u64,
    deadline_nanos: u64,
    period_nanos: u64,
}

impl ReservationParams {
    /// Creates validated reservation parameters.
    ///
    /// `budget` is `Q`, `deadline` is `D` and `period` is `P`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::ZeroBudget`], [`ReservationError::ZeroDeadline`]
    /// or [`ReservationError::ZeroPeriod`] for a zero value,
    /// [`ReservationError::ParameterOverflow`] when a value does not fit in
    /// `u64` nanoseconds, [`ReservationError::BudgetExceedsDeadline`] when
    /// `Q > D`, and [`ReservationError::UnsupportedDeadline`] when `D != P`.
    pub fn new(
        budget: Duration,
        deadline: Duration,
        period: Duration,
    ) -> Result<Self, ReservationError> {
        let budget_nanos = nanos_u64(budget)?;
        let deadline_nanos = nanos_u64(deadline)?;
        let period_nanos = nanos_u64(period)?;
        if budget_nanos == 0 {
            return Err(ReservationError::ZeroBudget);
        }
        if deadline_nanos == 0 {
            return Err(ReservationError::ZeroDeadline);
        }
        if period_nanos == 0 {
            return Err(ReservationError::ZeroPeriod);
        }
        if budget_nanos > deadline_nanos {
            return Err(ReservationError::BudgetExceedsDeadline);
        }
        if deadline_nanos != period_nanos {
            return Err(ReservationError::UnsupportedDeadline { deadline, period });
        }
        Ok(Self {
            budget_nanos,
            deadline_nanos,
            period_nanos,
        })
    }

    /// Returns the budget `Q`.
    pub const fn budget(self) -> Duration {
        Duration::from_nanos(self.budget_nanos)
    }

    /// Returns the relative deadline `D`.
    pub const fn deadline(self) -> Duration {
        Duration::from_nanos(self.deadline_nanos)
    }

    /// Returns the period `P`.
    pub const fn period(self) -> Duration {
        Duration::from_nanos(self.period_nanos)
    }
}

/// Whether a declared profile carries the separate hard-real-time evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HardClaimSupport {
    /// No separate schedulability argument, proven WCET or bounded platform
    /// interference is declared for this profile.
    NotEstablished,
    /// The caller declares the hard-real-time evidence required by the profile.
    Established,
}

/// Service contract claimed for an admitted reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ServiceClaim {
    /// Best-effort performance expectation only; never admits a reservation.
    Soft,
    /// Admitted under a declared profile; a late job may fail without a
    /// correctness violation.
    Firm,
    /// Requires a separate schedulability argument, proven WCET and bounded
    /// platform interference; unavailable profiles keep no hard claim.
    Hard,
}

impl ServiceClaim {
    /// Returns whether this claim may back a CBS reservation.
    ///
    /// [`Self::Soft`] is best-effort only and returns `false`; `Firm` and
    /// `Hard` return `true`.
    pub const fn admits_reservation(self) -> bool {
        !matches!(self, Self::Soft)
    }

    /// Returns the effective claim for a profile with `support`.
    ///
    /// `Hard` is downgraded to `Firm` when the profile does not establish the
    /// required hard-real-time evidence; `Soft` and `Firm` are unchanged.
    pub const fn effective(self, support: HardClaimSupport) -> Self {
        match (self, support) {
            (Self::Hard, HardClaimSupport::NotEstablished) => Self::Firm,
            (claim, _) => claim,
        }
    }
}

/// Declared profile a reservation was admitted under.
///
/// The full memory/cache/SMT and capacity context is identified by the
/// immutable snapshot at [`Self::topology_epoch`]; this record keeps the
/// pinned CPU, core class, epoch provenance and hard-claim support.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReservationProfile {
    cpu: LogicalCpuId,
    core_class: CoreClass,
    topology_epoch: TopologyEpoch,
    hard_claim_support: HardClaimSupport,
}

impl ReservationProfile {
    /// Creates a profile record pinned to `cpu`.
    pub const fn new(
        cpu: LogicalCpuId,
        core_class: CoreClass,
        topology_epoch: TopologyEpoch,
        hard_claim_support: HardClaimSupport,
    ) -> Self {
        Self {
            cpu,
            core_class,
            topology_epoch,
            hard_claim_support,
        }
    }

    /// Returns the pinned logical CPU.
    pub const fn cpu(self) -> LogicalCpuId {
        self.cpu
    }

    /// Returns the selected core class.
    pub const fn core_class(self) -> CoreClass {
        self.core_class
    }

    /// Returns the topology epoch the reservation was admitted under.
    pub const fn topology_epoch(self) -> TopologyEpoch {
        self.topology_epoch
    }

    /// Returns whether the profile establishes hard-real-time evidence.
    pub const fn hard_claim_support(self) -> HardClaimSupport {
        self.hard_claim_support
    }
}

/// Documented CBS reservation state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReservationState {
    /// No active cycle. A cycle that finished before its deadline keeps its
    /// remaining budget and deadline until `d`, so a wake before `d` resumes
    /// it; a wake at or after `d` starts a fresh budget and deadline.
    Inactive,
    /// Eligible with positive remaining budget and (when pending) a deadline.
    Active,
    /// Dispatched and executing against its remaining budget.
    Running,
    /// Budget exhausted with work pending; ineligible until replenishment.
    Throttled,
}

/// Counters reported for an admitted reservation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReservationStats {
    requested: Duration,
    consumed: Duration,
    deadline_misses: u64,
    missed_replenishments: u64,
    max_lateness: Duration,
    max_overrun: Duration,
    max_dispatch_delay: Duration,
}

impl ReservationStats {
    /// Returns cumulative budget granted over started cycles and replenishments.
    pub const fn requested(self) -> Duration {
        self.requested
    }

    /// Returns cumulative measured execution charged to the reservation.
    pub const fn consumed(self) -> Duration {
        self.consumed
    }

    /// Returns the number of deadline boundaries reached with work pending.
    pub const fn deadline_misses(self) -> u64 {
        self.deadline_misses
    }

    /// Returns the number of replenishment boundaries serviced past their time.
    pub const fn missed_replenishments(self) -> u64 {
        self.missed_replenishments
    }

    /// Returns the largest lateness sample observed at a deadline.
    pub const fn max_lateness(self) -> Duration {
        self.max_lateness
    }

    /// Returns the largest single charge beyond the available budget.
    pub const fn max_overrun(self) -> Duration {
        self.max_overrun
    }

    /// Returns the largest delay between becoming eligible and dispatch.
    pub const fn max_dispatch_delay(self) -> Duration {
        self.max_dispatch_delay
    }
}

/// Why a reservation parameter, admission or transition request failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReservationError {
    /// The budget `Q` was zero.
    ZeroBudget,
    /// The relative deadline `D` was zero.
    ZeroDeadline,
    /// The period `P` was zero.
    ZeroPeriod,
    /// The budget exceeded the relative deadline (`Q > D`).
    BudgetExceedsDeadline,
    /// The constrained-deadline form was not `D = P`.
    UnsupportedDeadline {
        /// Requested relative deadline `D`.
        deadline: Duration,
        /// Requested period `P`.
        period: Duration,
    },
    /// A parameter or admission calculation would overflow its bounds.
    ParameterOverflow,
    /// A [`ServiceClaim::Soft`] request cannot admit a reservation.
    SoftClaimNotAdmitted,
    /// A reservation with this id already exists on the CPU.
    DuplicateReservation(ReservationId),
    /// No reservation with this id exists on the CPU.
    UnknownReservation(ReservationId),
    /// The reservation profile names a different CPU than its admission table.
    WrongCpu {
        /// CPU owned by the admission table.
        expected: LogicalCpuId,
        /// CPU named by the reservation profile.
        found: LogicalCpuId,
    },
    /// The per-CPU `sum(Q/P) <= 0.80` admission ceiling would be exceeded.
    Oversubscribed,
    /// The per-CPU reservation table reached [`MAX_RESERVATIONS_PER_CPU`].
    TableFull,
    /// The reservation is not eligible for dispatch in its current state.
    NotEligible(ReservationState),
    /// The operation requires the reservation to be running.
    NotRunning(ReservationState),
}

impl fmt::Display for ReservationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroBudget => f.write_str("reservation budget is zero"),
            Self::ZeroDeadline => f.write_str("reservation deadline is zero"),
            Self::ZeroPeriod => f.write_str("reservation period is zero"),
            Self::BudgetExceedsDeadline => {
                f.write_str("reservation budget exceeds its relative deadline")
            }
            Self::UnsupportedDeadline { deadline, period } => write!(
                f,
                "unsupported constrained deadline {deadline:?} with period {period:?}"
            ),
            Self::ParameterOverflow => f.write_str("reservation parameter or admission overflow"),
            Self::SoftClaimNotAdmitted => {
                f.write_str("soft service claim cannot admit a reservation")
            }
            Self::DuplicateReservation(id) => {
                write!(f, "reservation {} already exists", id.get())
            }
            Self::UnknownReservation(id) => write!(f, "reservation {} does not exist", id.get()),
            Self::WrongCpu { expected, found } => write!(
                f,
                "reservation profile names CPU {}, expected CPU {}",
                found.get(),
                expected.get()
            ),
            Self::Oversubscribed => f.write_str("per-CPU reservation utilization exceeds 0.80"),
            Self::TableFull => f.write_str("per-CPU reservation table is full"),
            Self::NotEligible(state) => write!(f, "reservation is not eligible in state {state:?}"),
            Self::NotRunning(state) => write!(f, "reservation is not running in state {state:?}"),
        }
    }
}

impl core::error::Error for ReservationError {}

/// CBS reservation state machine for one pinned task or executor lane.
#[derive(Clone, Copy, Debug)]
pub struct Reservation {
    params: ReservationParams,
    profile: ReservationProfile,
    claim: ServiceClaim,
    state: ReservationState,
    remaining: u64,
    deadline: u128,
    pending: bool,
    /// True from dispatch until the executing task yields, blocks or finishes,
    /// independent of whether budget exhaustion changed the state to
    /// `Throttled`. Execution after a budget-expiry interrupt is still charged
    /// until the actual switch-out.
    running_owner: bool,
    /// True when `tick` reached a deadline boundary exactly at `now` while the
    /// reservation was `Running`. Replenishment stays deferred so a charge or
    /// completion ending at the boundary settles against the old cycle first.
    boundary_deferred: bool,
    eligible_since: Option<u128>,
    /// Original absolute deadline of the unfinished job, kept separate from the
    /// server replenishment deadline [`Self::deadline`]. Zero means no job is
    /// unfinished.
    job_deadline: u128,
    /// Whether the unfinished job's own deadline miss was already counted.
    job_missed: bool,
    /// Overrun debt in nanoseconds, repaid from later replenishments before
    /// budget is granted again.
    deficit: u64,
    /// Deficit repaid when the current cycle was granted. A density reset that
    /// discards this cycle adds it back to [`Self::deficit`].
    cycle_repaid: u64,
    /// Pre-service accounting state kept when `tick` serviced boundaries while
    /// a running owner still had an unaccounted interval, so a later charge
    /// spanning those boundaries is settled in the cycles where it ran.
    deferred_tick: Option<DeferredTick>,
    stats: ReservationStats,
}

/// Accounting checkpoint captured before `tick` services deadlines while the
/// reservation still owns the CPU.
#[derive(Clone, Copy, Debug)]
struct DeferredTick {
    state: ReservationState,
    remaining: u64,
    deadline: u128,
    eligible_since: Option<u128>,
    job_missed: bool,
    deficit: u64,
    cycle_repaid: u64,
    stats: ReservationStats,
    /// Latest tick or wake time whose boundary service must be applied again
    /// after replaying a charge through the serviced intervals.
    service_now: u128,
    /// Whether a boundary exactly at `service_now` is serviced inclusively.
    inclusive: bool,
}

/// Closed-form result of settling `cycles` whole periods after the latest
/// crossed replenishment.
#[derive(Clone, Copy, Debug)]
struct FullCycleSettlement {
    remaining: u128,
    deficit: u128,
    repaid: u128,
    max_overrun: u128,
}

// Charges `cycles` complete periods and replenishes after each one, in closed
// form. `remaining` and `deficit` are the post-replenishment state: either
// positive remaining budget with no deficit, or no budget with a carried
// deficit. Whole-period overruns grow the deficit without bound, so the
// transition is piecewise linear in the period-minus-budget excess.
fn settle_full_cycles(
    cycles: u128,
    remaining: u128,
    deficit: u128,
    budget: u128,
    period: u128,
) -> FullCycleSettlement {
    debug_assert!(cycles > 0);
    debug_assert!(budget <= period);
    let delta = period - budget;
    let (remaining, deficit, repaid, max_overrun) = if delta == 0 {
        if deficit == 0 && remaining > 0 {
            let repaid = budget - remaining;
            (remaining, 0, repaid, repaid)
        } else {
            (0, deficit, budget, budget)
        }
    } else if deficit > 0 {
        let deficit = deficit.saturating_add(cycles.saturating_mul(delta));
        (0, deficit, budget, period)
    } else if remaining == 0 {
        let deficit = cycles.saturating_mul(delta);
        (0, deficit, budget, period)
    } else {
        let to_zero = remaining.div_ceil(delta);
        if cycles < to_zero {
            let overrun = budget
                .saturating_sub(remaining)
                .saturating_add(cycles.saturating_mul(delta));
            (remaining - cycles * delta, 0, overrun, overrun)
        } else if cycles == to_zero {
            let overrun = budget
                .saturating_add(to_zero.saturating_mul(delta))
                .saturating_sub(remaining);
            let deficit = to_zero.saturating_mul(delta).saturating_sub(remaining);
            (0, deficit, budget, overrun)
        } else {
            let deficit = cycles.saturating_mul(delta).saturating_sub(remaining);
            (0, deficit, budget, period)
        }
    };
    FullCycleSettlement {
        remaining,
        deficit,
        repaid,
        max_overrun,
    }
}

impl Reservation {
    /// Creates an inactive reservation with validated `params`, `claim` and
    /// `profile`.
    ///
    /// The stored claim is `claim.effective(profile.hard_claim_support())`, so
    /// a `Hard` request on a profile without established evidence is recorded
    /// as `Firm`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::SoftClaimNotAdmitted`] for
    /// [`ServiceClaim::Soft`].
    pub fn new(
        params: ReservationParams,
        claim: ServiceClaim,
        profile: ReservationProfile,
    ) -> Result<Self, ReservationError> {
        if !claim.admits_reservation() {
            return Err(ReservationError::SoftClaimNotAdmitted);
        }
        Ok(Self {
            params,
            profile,
            claim: claim.effective(profile.hard_claim_support()),
            state: ReservationState::Inactive,
            remaining: 0,
            deadline: 0,
            pending: false,
            running_owner: false,
            boundary_deferred: false,
            eligible_since: None,
            job_deadline: 0,
            job_missed: false,
            deficit: 0,
            cycle_repaid: 0,
            deferred_tick: None,
            stats: ReservationStats::default(),
        })
    }

    /// Returns the reservation parameters.
    pub const fn params(&self) -> ReservationParams {
        self.params
    }

    /// Returns the declared profile.
    pub const fn profile(&self) -> ReservationProfile {
        self.profile
    }

    /// Returns the effective service claim after profile support is applied.
    pub const fn service_claim(&self) -> ServiceClaim {
        self.claim
    }

    /// Returns the current state.
    pub const fn state(&self) -> ReservationState {
        self.state
    }

    /// Returns the remaining budget `q` in the current cycle.
    ///
    /// While `Inactive`, this is the unused budget of a cycle that finished
    /// before its deadline and is preserved until a wake resumes it or `d`
    /// expires; it is zero once no cycle is suspended.
    pub const fn remaining(&self) -> Duration {
        Duration::from_nanos(self.remaining)
    }

    /// Returns the absolute replenishment deadline `d` while a cycle is active.
    ///
    /// This hook only exposes the cycle replenishment deadline `d`; it does
    /// not expose or enforce running-budget expiry. While `Active` or
    /// `Running`, a one-shot replenishment event belongs at `d`; while
    /// `Throttled`, the replenishment event remains armed at `d` even when
    /// this is the only runnable entity. To enforce running-budget expiry,
    /// callers must arm a separate budget-expiry timer using
    /// [`Self::remaining`] and charge measured execution with
    /// [`Self::account`] before handling the event. Returns `None` when
    /// `Inactive`; a finished cycle may still preserve its budget and deadline
    /// internally for a wake before `d`, but no timer event is armed.
    pub const fn deadline(&self) -> Option<u128> {
        match self.state {
            ReservationState::Inactive => None,
            _ => Some(self.deadline),
        }
    }

    /// Returns whether the reservation is eligible for EDF selection.
    ///
    /// Eligible means pending work with positive remaining budget in the
    /// `Active` or `Running` state. Blocked reservations and `Throttled`
    /// reservations are not eligible.
    pub const fn is_eligible(&self) -> bool {
        self.pending
            && self.remaining > 0
            && matches!(
                self.state,
                ReservationState::Active | ReservationState::Running
            )
    }

    /// Returns the reservation's accounting counters.
    pub const fn stats(&self) -> ReservationStats {
        self.stats
    }

    /// Wakes the reservation at monotonic time `now`.
    ///
    /// From `Inactive`, this resumes the preserved cycle when the previous
    /// cycle finished before its deadline and `now < d`, applying the CBS
    /// density check: when `q * P > Q * (d - now)` the preserved cycle is
    /// abandoned and a fresh cycle starts with `q = Q` and `d = now + D`.
    /// Otherwise the remaining budget and deadline are kept; a preserved cycle
    /// with no remaining budget resumes as `Throttled` until `d`. With no
    /// unexpired cycle, a fresh cycle starts (`q = Q`, `d = now + D`, less any
    /// carried overrun deficit). If the reservation is already active with
    /// backlog, or is running or throttled, the wake joins the current cycle
    /// without resetting budget or moving `d` earlier. A blocked reservation
    /// joins its preserved cycle with the same CBS density check; if its budget
    /// was already exhausted, an early wake before `d` becomes `Throttled` with
    /// pending work until replenishment rather than `Active`. If its deadline
    /// passed while blocked, replenishment made it inactive first, so this
    /// starts a new cycle while the unfinished job keeps its original deadline.
    /// A replenishment serviced by a tick checkpoint is advanced to this wake
    /// time so a later charge does not undo it.
    pub fn wake(&mut self, now: u128) {
        self.service_deadlines(now, true);
        if self.running_owner
            && let Some(deferred) = self.deferred_tick.as_mut()
            && now >= deferred.service_now
        {
            deferred.service_now = now;
            deferred.inclusive = true;
        }
        match self.state {
            ReservationState::Inactive => {
                if self.deadline != 0 && now < self.deadline {
                    self.resume_cycle(now);
                    self.pending = true;
                    if self.remaining > 0 {
                        self.state = ReservationState::Active;
                        self.eligible_since = Some(now);
                    } else {
                        self.state = ReservationState::Throttled;
                        self.eligible_since = None;
                    }
                } else {
                    self.pending = true;
                    self.start_fresh_cycle(now);
                    if self.remaining > 0 {
                        self.state = ReservationState::Active;
                        self.eligible_since = Some(now);
                    } else {
                        self.state = ReservationState::Throttled;
                        self.eligible_since = None;
                    }
                }
                self.note_job_wake(now);
            }
            ReservationState::Active => {
                if !self.pending {
                    // A blocked reservation resuming after I/O gets the same
                    // CBS density check as an idle-cycle resume.
                    self.resume_cycle(now);
                    self.pending = true;
                    self.eligible_since = Some(now);
                    self.note_job_wake(now);
                }
                // A wake before replenishment cannot make an exhausted cycle
                // eligible; keep reporting it as throttled until `d`.
                if self.remaining == 0 {
                    self.state = ReservationState::Throttled;
                    self.eligible_since = None;
                }
            }
            ReservationState::Running | ReservationState::Throttled => {
                self.pending = true;
            }
        }
    }

    /// Dispatches the reservation from `Active` to `Running` at `now`.
    ///
    /// Any due replenishment is serviced first. The dispatch delay since the
    /// reservation became eligible is recorded in [`ReservationStats`].
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotEligible`] unless the reservation is
    /// `Active` with pending work and positive remaining budget.
    pub fn dispatch(&mut self, now: u128) -> Result<(), ReservationError> {
        self.service_deadlines(now, true);
        if self.state != ReservationState::Active || !self.pending || self.remaining == 0 {
            return Err(ReservationError::NotEligible(self.state));
        }
        let eligible_since = self.eligible_since.unwrap_or(now);
        let delay = duration_from_nanos(now.saturating_sub(eligible_since));
        if delay > self.stats.max_dispatch_delay {
            self.stats.max_dispatch_delay = delay;
        }
        self.eligible_since = None;
        self.state = ReservationState::Running;
        self.running_owner = true;
        Ok(())
    }

    /// Charges `elapsed` measured execution at `now`.
    ///
    /// The execution is settled in the cycles where it actually ran: the
    /// measured interval ending at `now` is split at every cycle deadline it
    /// crosses, each portion is charged to its own cycle, and an execution
    /// ending exactly at `d` stays in the cycle ending at `d` instead of being
    /// moved into the renewed cycle. Crossed whole periods are settled in
    /// closed form, so accounting does not loop once per period. A boundary
    /// strictly before `now` that the interval crosses is replenished after
    /// charging the earlier portion, and its replenishment is reported as
    /// missed because it was serviced past its time. Execution beyond the
    /// available budget is recorded as overrun and
    /// added to the deficit repaid from later replenishments. While this
    /// reservation is still the running owner (even after budget exhaustion
    /// turned the state to `Throttled`), subsequent charges are accepted until
    /// it yields, blocks or finishes.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] unless this reservation is
    /// still the running owner.
    pub fn account(&mut self, now: u128, elapsed: Duration) -> Result<(), ReservationError> {
        if !self.running_owner {
            return Err(ReservationError::NotRunning(self.state));
        }
        let elapsed_nanos = elapsed.as_nanos();
        let start = now.saturating_sub(elapsed_nanos);
        let replay = self.take_deferred_tick(start);
        let extra = elapsed_nanos.saturating_sub(now);
        let outstanding = elapsed_nanos;

        // Deadlines strictly before the measured interval are healed before
        // charging; execution beginning at or after `d` belongs to the new
        // cycle.
        if self.deadline != 0 && start >= self.deadline {
            self.service_deadlines(start, true);
        }
        if self.deadline == 0 {
            // Defensive: without a cycle deadline, charge the remainder to
            // the current budget.
            if outstanding > 0 {
                self.charge_budget(outstanding);
            }
        } else if self.deadline >= now {
            // The whole measured interval lies in the current cycle (or ends
            // exactly at its deadline).
            if outstanding > 0 {
                self.charge_budget(outstanding);
            }
        } else {
            self.charge_across_deadlines(now, start, extra);
        }
        if let Some((service_now, inclusive)) = replay {
            // Re-apply the latest tick or wake service that was deferred while
            // the charge interval spanned the boundaries it had serviced.
            self.service_deadlines(service_now, inclusive);
        }
        if self.boundary_deferred && self.deadline != 0 && now >= self.deadline {
            // A boundary at `now` deferred by `tick` is settled after the
            // charge ending at it has been applied to the old cycle.
            self.service_deadlines(now, true);
        }
        self.sample_job_lateness(now, true);
        Ok(())
    }

    // Settles a charge whose interval ends at `now` after one or more cycle
    // deadlines. Every crossed boundary strictly before `now` is applied in
    // closed form: the first and last partial cycles are charged directly and
    // the whole periods between them are folded into one arithmetic step, so
    // accounting is constant time in the number of crossed periods.
    fn charge_across_deadlines(&mut self, now: u128, start: u128, extra: u128) {
        let period = u128::from(self.params.period_nanos);
        let budget = u128::from(self.params.budget_nanos);
        let first_deadline = self.deadline;
        let boundaries = ((now - 1) - first_deadline) / period + 1;
        let last_boundary = first_deadline.saturating_add((boundaries - 1).saturating_mul(period));
        let first_segment = first_deadline.saturating_sub(start).saturating_add(extra);
        let final_segment = now.saturating_sub(last_boundary);
        self.charge_budget(first_segment);

        // All crossed boundaries are strictly before `now`, so each one missed
        // its deadline, missed its replenishment event and samples the same
        // job lateness.
        let boundaries_u64 = u64::try_from(boundaries).unwrap_or(u64::MAX);
        self.stats.deadline_misses = self.stats.deadline_misses.saturating_add(boundaries_u64);
        self.stats.missed_replenishments = self
            .stats
            .missed_replenishments
            .saturating_add(boundaries_u64);
        if self.job_deadline != 0 {
            self.job_missed = true;
            let lateness = duration_from_nanos(now.saturating_sub(self.job_deadline));
            if lateness > self.stats.max_lateness {
                self.stats.max_lateness = lateness;
            }
        }
        self.add_requested(boundaries);

        let repaid = budget.min(u128::from(self.deficit));
        let mut remaining = budget - repaid;
        let mut deficit = u128::from(self.deficit) - repaid;
        let mut cycle_repaid = repaid;
        let cycles = boundaries - 1;
        if cycles > 0 {
            self.stats.consumed = self
                .stats
                .consumed
                .saturating_add(duration_from_wide_nanos(cycles.saturating_mul(period)));
            let settled = settle_full_cycles(cycles, remaining, deficit, budget, period);
            remaining = settled.remaining;
            deficit = settled.deficit;
            cycle_repaid = settled.repaid;
            let overrun = duration_from_nanos(settled.max_overrun);
            if overrun > self.stats.max_overrun {
                self.stats.max_overrun = overrun;
            }
            self.eligible_since = None;
        }
        self.remaining = u64::try_from(remaining).unwrap_or(u64::MAX);
        self.deficit = u64::try_from(deficit).unwrap_or(u64::MAX);
        self.cycle_repaid = u64::try_from(cycle_repaid).unwrap_or(u64::MAX);
        self.boundary_deferred = false;
        self.deadline = first_deadline.saturating_add(boundaries.saturating_mul(period));
        self.state = if self.remaining > 0 {
            ReservationState::Running
        } else {
            ReservationState::Throttled
        };
        self.charge_budget(final_segment);
    }

    // Restores the pre-tick accounting state when a charge interval starts
    // before the last boundary `tick` serviced while the owner was running.
    // Returns the tick service to apply after replaying the charge; any other
    // interval keeps the already serviced state.
    fn take_deferred_tick(&mut self, start: u128) -> Option<(u128, bool)> {
        let deferred = self.deferred_tick.take()?;
        let period = u128::from(self.params.period_nanos);
        let last_serviced = self.deadline.saturating_sub(period);
        if self.deadline == 0 || start >= last_serviced {
            return None;
        }
        let dispatch_delay = self.stats.max_dispatch_delay;
        self.state = deferred.state;
        self.remaining = deferred.remaining;
        self.deadline = deferred.deadline;
        self.boundary_deferred = false;
        self.eligible_since = deferred.eligible_since;
        self.job_missed = deferred.job_missed;
        self.deficit = deferred.deficit;
        self.cycle_repaid = deferred.cycle_repaid;
        self.stats = deferred.stats;
        if dispatch_delay > self.stats.max_dispatch_delay {
            self.stats.max_dispatch_delay = dispatch_delay;
        }
        Some((deferred.service_now, deferred.inclusive))
    }

    /// Ends a running slice with an explicit yield at `now`.
    ///
    /// Yield consumes no extra budget, does not reset `q` and does not move
    /// `d`; the reservation becomes `Active` again with the same deadline when
    /// budget remains, or stays `Throttled` if budget was exhausted before the
    /// switch-out. Yield is the actual switch-out, so it ends the running
    /// owner even after budget exhaustion.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] unless the reservation is the
    /// running owner.
    pub fn yield_now(&mut self, now: u128) -> Result<(), ReservationError> {
        if !self.running_owner {
            return Err(ReservationError::NotRunning(self.state));
        }
        self.service_deadlines(now, true);
        self.running_owner = false;
        self.deferred_tick = None;
        if self.remaining == 0 {
            self.eligible_since = None;
            self.state = if self.pending {
                ReservationState::Throttled
            } else {
                ReservationState::Inactive
            };
        } else {
            self.state = ReservationState::Active;
            self.eligible_since = Some(now);
        }
        Ok(())
    }

    /// Ends a running slice by blocking or waiting on I/O at `now`.
    ///
    /// A block recorded while already `Throttled` is accepted so an I/O wait
    /// that consumed the last of the budget is not lost: the reservation stops
    /// being pending and cannot become runnable at replenishment until an
    /// explicit wake. The unfinished job keeps its own deadline while blocked.
    /// The remaining budget `q` and deadline `d` are preserved, but the
    /// reservation is no longer eligible until it wakes. If replenishment at
    /// `d` finds no pending work, the reservation becomes `Inactive` so a later
    /// release starts a fresh cycle.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] unless the reservation is
    /// `Running`, `Throttled`, or still the running owner after a deferred
    /// replenishment returned it to `Active`.
    pub fn block(&mut self, now: u128) -> Result<(), ReservationError> {
        if !self.running_owner
            && !matches!(
                self.state,
                ReservationState::Running | ReservationState::Throttled
            )
        {
            return Err(ReservationError::NotRunning(self.state));
        }
        self.service_deadlines(now, true);
        self.running_owner = false;
        self.deferred_tick = None;
        self.state = ReservationState::Active;
        self.pending = false;
        self.eligible_since = None;
        Ok(())
    }

    /// Marks work done and the queue empty at `now`, becoming `Inactive`.
    ///
    /// When `now < d`, the remaining budget `q` and deadline `d` are preserved
    /// in the inactive reservation so a wake before `d` resumes the same cycle
    /// instead of granting a fresh budget; once `d` is reached the suspended
    /// cycle expires and a later wake starts fresh with no budget carried.
    ///
    /// Deadline boundaries strictly before `now` with pending work are
    /// reported and healed as missed deadlines before the reservation becomes
    /// inactive; completion exactly at `d` is on time. The completed job's own
    /// deadline is checked separately from the server replenishment deadline
    /// so a late completion still reports the lateness of its original job.
    pub fn finish(&mut self, now: u128) {
        self.service_deadlines(now, false);
        self.close_job(now);
        self.running_owner = false;
        self.pending = false;
        self.boundary_deferred = false;
        self.deferred_tick = None;
        self.eligible_since = None;
        if self.state != ReservationState::Inactive {
            self.state = ReservationState::Inactive;
            if self.deadline <= now {
                self.remaining = 0;
                self.deadline = 0;
            }
        } else if self.deadline != 0 && now >= self.deadline {
            self.remaining = 0;
            self.deadline = 0;
        }
    }

    /// Services deadline replenishment through `now`.
    ///
    /// This is the one-shot replenishment hook for the reservation: it only
    /// services cycle replenishment deadlines at `d` and does not enforce
    /// running-budget expiry. Calling `tick()` before `d` while `Running`
    /// leaves the reservation running without deducting budget; callers must
    /// arm running-budget expiry separately using [`Self::remaining`] and
    /// charge measured execution with [`Self::account`] before handling the
    /// event. Missed replenishments are counted and healed to the last
    /// boundary at or before `now` rather than queued; the next deadline is
    /// the first boundary after `now`. While the reservation is `Running`, a
    /// boundary exactly at `now` stays pending until a charge or completion
    /// ending at that boundary is settled against the old cycle, so
    /// replenishment does not discard unused budget before that execution is
    /// accounted. Boundaries serviced while a running owner is still
    /// unaccounted keep the pre-service accounting checkpoint so a later
    /// charge spanning them is settled in the cycles where the execution ran.
    pub fn tick(&mut self, now: u128) {
        let deadline_before = self.deadline;
        let running_boundary = self.state == ReservationState::Running
            && deadline_before != 0
            && now >= deadline_before;
        if running_boundary {
            let serviced = now > deadline_before;
            if serviced && self.running_owner && self.deferred_tick.is_none() {
                self.deferred_tick = Some(self.deferred_tick_snapshot(now, false));
            }
            self.service_deadlines(now, false);
            self.boundary_deferred = self.deadline != 0 && now == self.deadline;
            if self.running_owner
                && (serviced || self.boundary_deferred)
                && let Some(deferred) = self.deferred_tick.as_mut()
            {
                deferred.service_now = now;
                deferred.inclusive = self.boundary_deferred;
            }
        } else {
            let serviced = self.state != ReservationState::Inactive
                && deadline_before != 0
                && now >= deadline_before;
            if serviced && self.running_owner && self.deferred_tick.is_none() {
                self.deferred_tick = Some(self.deferred_tick_snapshot(now, true));
            }
            self.service_deadlines(now, true);
            if serviced
                && self.running_owner
                && let Some(deferred) = self.deferred_tick.as_mut()
            {
                deferred.service_now = now;
                deferred.inclusive = true;
            }
        }
    }

    fn deferred_tick_snapshot(&self, now: u128, inclusive: bool) -> DeferredTick {
        DeferredTick {
            state: self.state,
            remaining: self.remaining,
            deadline: self.deadline,
            eligible_since: self.eligible_since,
            job_missed: self.job_missed,
            deficit: self.deficit,
            cycle_repaid: self.cycle_repaid,
            stats: self.stats,
            service_now: now,
            inclusive,
        }
    }

    fn add_requested(&mut self, cycles: u128) {
        let total = u128::from(self.params.budget_nanos).saturating_mul(cycles);
        self.stats.requested = self
            .stats
            .requested
            .saturating_add(duration_from_wide_nanos(total));
    }

    // CBS density rule on resume: a preserved or blocked cycle may not keep
    // more budget than its reservation density allows over the remaining time
    // to `d`. When `q * P > Q * (d - now)` the cycle is abandoned and a fresh
    // cycle starts at `now` with `q = Q` and `d = now + P`.
    fn resume_cycle(&mut self, now: u128) {
        let budget = u128::from(self.params.budget_nanos);
        let period = u128::from(self.params.period_nanos);
        let horizon = self.deadline.saturating_sub(now);
        let density = u128::from(self.remaining).saturating_mul(period);
        let allowed = budget.checked_mul(horizon);
        if allowed.is_some_and(|allowed| density > allowed) {
            // The discarded cycle's grant repaid this deficit, so the fresh
            // cycle must pay it again instead of spending it on unused budget.
            self.deficit = self.deficit.saturating_add(self.cycle_repaid);
            self.start_fresh_cycle(now);
        }
    }

    fn start_fresh_cycle(&mut self, now: u128) {
        self.boundary_deferred = false;
        self.replenish_budget(1);
        self.deadline = now.saturating_add(u128::from(self.params.deadline_nanos));
        self.add_requested(1);
    }

    // Grants the nominal budget for `cycles` consecutive replenishments,
    // repaying carried overrun debt once per cycle before budget is granted.
    // Only the final cycle's remaining budget is kept; unused budget from
    // earlier cycles is discarded.
    fn replenish_budget(&mut self, cycles: u128) {
        let budget = u128::from(self.params.budget_nanos);
        let debt_before_last = u128::from(self.deficit)
            .saturating_sub(cycles.saturating_sub(1).saturating_mul(budget));
        let repaid = budget.min(debt_before_last);
        self.deficit = u64::try_from(debt_before_last - repaid).unwrap_or(u64::MAX);
        self.remaining = u64::try_from(budget - repaid).unwrap_or(u64::MAX);
        self.cycle_repaid = u64::try_from(repaid).unwrap_or(u64::MAX);
    }

    fn note_job_wake(&mut self, now: u128) {
        if self.job_deadline == 0 {
            self.job_deadline = self.deadline;
            self.job_missed = false;
        } else {
            self.sample_job_lateness(now, true);
        }
    }

    // Lateness is sampled against the unfinished job's own deadline, which is
    // tracked separately from the server replenishment deadline.
    fn sample_job_lateness(&mut self, now: u128, count_miss: bool) {
        if self.job_deadline == 0 || now <= self.job_deadline {
            return;
        }
        let lateness = duration_from_nanos(now - self.job_deadline);
        if lateness > self.stats.max_lateness {
            self.stats.max_lateness = lateness;
        }
        if count_miss && !self.job_missed {
            self.stats.deadline_misses = self.stats.deadline_misses.saturating_add(1);
            self.job_missed = true;
        }
    }

    fn close_job(&mut self, now: u128) {
        if self.job_deadline == 0 {
            return;
        }
        self.sample_job_lateness(now, true);
        self.job_deadline = 0;
        self.job_missed = false;
    }

    fn charge_budget(&mut self, amount: u128) {
        if amount == 0 {
            return;
        }
        self.stats.consumed = self
            .stats
            .consumed
            .saturating_add(duration_from_nanos(amount));
        let available = u128::from(self.remaining);
        if amount >= available {
            let overrun = amount - available;
            self.remaining = 0;
            self.deficit = self
                .deficit
                .saturating_add(u64::try_from(overrun).unwrap_or(u64::MAX));
            let overrun_duration = duration_from_nanos(overrun);
            if overrun_duration > self.stats.max_overrun {
                self.stats.max_overrun = overrun_duration;
            }
        } else {
            self.remaining -= amount as u64;
        }
        if self.remaining == 0 {
            self.eligible_since = None;
            if self.pending || self.running_owner {
                self.state = ReservationState::Throttled;
            } else {
                self.state = ReservationState::Inactive;
                self.deadline = 0;
            }
        }
    }

    // Heals every deadline boundary due by `now` in one arithmetic step.
    // Inclusive services a boundary exactly at `now`; strict leaves a
    // completion exactly at its deadline on time.
    fn service_deadlines(&mut self, now: u128, inclusive: bool) {
        if self.state == ReservationState::Inactive {
            if self.deadline != 0 && now >= self.deadline {
                self.remaining = 0;
                self.deadline = 0;
            }
            self.boundary_deferred = false;
            self.record_blocked_job_deadline(now, inclusive);
            return;
        }
        let due = if inclusive {
            now >= self.deadline
        } else {
            now > self.deadline
        };
        if !due {
            self.sample_job_lateness(now, true);
            return;
        }
        if !self.pending {
            self.state = ReservationState::Inactive;
            self.remaining = 0;
            self.eligible_since = None;
            self.deadline = 0;
            self.boundary_deferred = false;
            self.record_blocked_job_deadline(now, inclusive);
            return;
        }

        let period = u128::from(self.params.period_nanos);
        let count = if inclusive {
            (now - self.deadline) / period + 1
        } else {
            ((now - 1) - self.deadline) / period + 1
        };
        let first_deadline = self.deadline;
        let last_boundary = first_deadline.saturating_add((count - 1).saturating_mul(period));
        let next_deadline = first_deadline.saturating_add(count.saturating_mul(period));
        let count_u64 = u64::try_from(count).unwrap_or(u64::MAX);
        self.stats.deadline_misses = self.stats.deadline_misses.saturating_add(count_u64);
        if self.job_deadline != 0 {
            self.job_missed = true;
            self.sample_job_lateness(now, false);
        }
        let missed = if inclusive && last_boundary == now {
            count.saturating_sub(1)
        } else {
            count
        };
        let missed_u64 = u64::try_from(missed).unwrap_or(u64::MAX);
        self.stats.missed_replenishments =
            self.stats.missed_replenishments.saturating_add(missed_u64);
        self.add_requested(count);
        let was_running = self.state == ReservationState::Running;
        let previously_eligible = self.remaining > 0 && self.state != ReservationState::Throttled;
        let deficit_before = u128::from(self.deficit);
        self.replenish_budget(count);
        self.boundary_deferred = false;
        self.deadline = next_deadline;
        if was_running {
            self.running_owner = true;
            self.state = if self.remaining > 0 {
                ReservationState::Running
            } else {
                ReservationState::Throttled
            };
        } else {
            // A throttled reservation that has not actually been switched out
            // keeps its running owner across replenishment, so execution
            // charged after the boundary is still accepted; its ownership ends
            // only at yield, block or finish.
            if self.remaining == 0 {
                self.state = ReservationState::Throttled;
                self.eligible_since = None;
            } else {
                self.state = ReservationState::Active;
                // Preserve a continuously eligible reservation's timestamp;
                // a throttled reservation's eligibility starts at the first
                // boundary with remaining > 0 after deficit repayment, not an
                // earlier throttled boundary or the last skipped one.
                if !previously_eligible || self.eligible_since.is_none() {
                    let budget = u128::from(self.params.budget_nanos);
                    let eligible_offset = deficit_before / budget;
                    let first_eligible =
                        first_deadline.saturating_add(eligible_offset.saturating_mul(period));
                    self.eligible_since = Some(first_eligible);
                }
            }
        }
    }

    // Records the original job deadline miss for blocked-but-unfinished work
    // whose server cycle is inactive, and keeps lateness current.
    fn record_blocked_job_deadline(&mut self, now: u128, inclusive: bool) {
        self.sample_job_lateness(now, true);
        let reached = if self.job_deadline == 0 {
            false
        } else if inclusive {
            now >= self.job_deadline
        } else {
            now > self.job_deadline
        };
        if reached && !self.job_missed {
            self.stats.deadline_misses = self.stats.deadline_misses.saturating_add(1);
            self.job_missed = true;
        }
    }
}

#[derive(Debug)]
struct AdmittedReservation {
    admission_id: NonZeroU64,
    reservation: Reservation,
}

/// Per-CPU admission table and EDF selection over pinned reservations.
#[derive(Debug)]
pub struct CpuAdmissions {
    cpu: LogicalCpuId,
    reservations: BTreeMap<ReservationId, AdmittedReservation>,
}

impl CpuAdmissions {
    /// Creates an empty admission table for `cpu`.
    pub const fn new(cpu: LogicalCpuId) -> Self {
        Self {
            cpu,
            reservations: BTreeMap::new(),
        }
    }

    /// Returns the logical CPU this table belongs to.
    pub const fn cpu(&self) -> LogicalCpuId {
        self.cpu
    }

    /// Admits a reservation on this CPU after checking ownership and capacity.
    ///
    /// Admission rejects a profile pinned to another CPU, a duplicate
    /// reservation id, a soft service claim, a full table and any request that
    /// would make `sum(Q/P) > 0.80` for this CPU. The ceiling is checked
    /// exactly with arbitrary-precision integer arithmetic, so ordinary
    /// pairwise-coprime periods do not overflow an intermediate denominator.
    /// The ceiling leaves explicit room for kernel/IRQ work and best-effort
    /// progress. Each successful admission allocates a fresh monotonic instance
    /// identifier that is never reused across removal and re-admission or
    /// across separate admission tables.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::WrongCpu`],
    /// [`ReservationError::DuplicateReservation`],
    /// [`ReservationError::TableFull`],
    /// [`ReservationError::SoftClaimNotAdmitted`],
    /// [`ReservationError::Oversubscribed`] or
    /// [`ReservationError::ParameterOverflow`].
    pub fn admit(
        &mut self,
        id: ReservationId,
        params: ReservationParams,
        claim: ServiceClaim,
        profile: ReservationProfile,
    ) -> Result<(), ReservationError> {
        if profile.cpu() != self.cpu {
            return Err(ReservationError::WrongCpu {
                expected: self.cpu,
                found: profile.cpu(),
            });
        }
        if self.reservations.contains_key(&id) {
            return Err(ReservationError::DuplicateReservation(id));
        }
        if self.reservations.len() >= MAX_RESERVATIONS_PER_CPU {
            return Err(ReservationError::TableFull);
        }
        let reservation = Reservation::new(params, claim, profile)?;
        let mut ratios: Vec<(u64, u64)> = self
            .reservations
            .values()
            .map(|existing| {
                (
                    existing.reservation.params.budget_nanos,
                    existing.reservation.params.period_nanos,
                )
            })
            .collect();
        ratios.push((params.budget_nanos, params.period_nanos));
        if !utilization_within_ceiling(&ratios) {
            return Err(ReservationError::Oversubscribed);
        }
        let admission_id = next_admission_id()?;
        self.reservations.insert(
            id,
            AdmittedReservation {
                admission_id,
                reservation,
            },
        );
        Ok(())
    }

    /// Removes and returns a reservation for teardown or revocation.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::UnknownReservation`] when `id` is absent.
    pub fn remove(&mut self, id: ReservationId) -> Result<Reservation, ReservationError> {
        self.reservations
            .remove(&id)
            .map(|entry| entry.reservation)
            .ok_or(ReservationError::UnknownReservation(id))
    }

    /// Returns the admitted reservation with `id`.
    pub fn get(&self, id: ReservationId) -> Option<&Reservation> {
        self.reservations.get(&id).map(|entry| &entry.reservation)
    }

    /// Returns the monotonic admission instance identifier and reservation for `id`.
    pub(crate) fn get_admitted(&self, id: ReservationId) -> Option<(NonZeroU64, &Reservation)> {
        self.reservations
            .get(&id)
            .map(|entry| (entry.admission_id, &entry.reservation))
    }

    /// Returns a restricted handle to the admitted reservation with `id` for
    /// state-machine events.
    ///
    /// The handle exposes only the event methods and read accessors of
    /// [`Reservation`]; it cannot replace the admitted reservation, change its
    /// parameters or profile, or reset its accounting. Replacement requires
    /// removing and re-admitting the reservation so the per-CPU ceiling is
    /// checked again.
    pub fn get_mut(&mut self, id: ReservationId) -> Option<ReservationHandle<'_>> {
        self.reservations
            .get_mut(&id)
            .map(|entry| ReservationHandle {
                reservation: &mut entry.reservation,
            })
    }

    /// Returns the number of admitted reservations.
    pub fn len(&self) -> usize {
        self.reservations.len()
    }

    /// Returns whether the table has no admitted reservations.
    pub fn is_empty(&self) -> bool {
        self.reservations.is_empty()
    }

    /// Returns the eligible reservation with the earliest absolute deadline.
    ///
    /// Eligible reservations are `Active` or `Running` with pending work and
    /// positive remaining budget. Ties are broken by [`ReservationId`] for a
    /// deterministic order.
    pub fn select(&self) -> Option<ReservationId> {
        self.reservations
            .iter()
            .filter(|(_, entry)| entry.reservation.is_eligible())
            .min_by_key(|(id, entry)| (entry.reservation.deadline().unwrap_or(u128::MAX), id.get()))
            .map(|(id, _)| *id)
    }
}

/// Restricted mutable handle to an admitted reservation.
///
/// This proxy exposes only the state-machine events and read accessors, so a
/// caller cannot replace the admitted reservation, alter its parameters or
/// pinned profile, or reset its spent budget without re-admission.
///
/// # Examples
///
/// A handle cannot replace the admission through assignment:
///
/// ```compile_fail
/// use core::time::Duration;
/// use ferric_sched_core::{
///     CoreClass, CpuAdmissions, HardClaimSupport, LogicalCpuId, Reservation, ReservationId,
///     ReservationParams, ReservationProfile, ServiceClaim, TopologyEpoch,
/// };
///
/// let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
/// let profile = ReservationProfile::new(
///     LogicalCpuId::new(0),
///     CoreClass::Performance,
///     TopologyEpoch::new(1),
///     HardClaimSupport::NotEstablished,
/// );
/// let params = ReservationParams::new(
///     Duration::from_nanos(4),
///     Duration::from_nanos(10),
///     Duration::from_nanos(10),
/// )
/// .unwrap();
/// admissions
///     .admit(ReservationId::new(1), params, ServiceClaim::Firm, profile)
///     .unwrap();
/// let wider = ReservationParams::new(
///     Duration::from_nanos(8),
///     Duration::from_nanos(10),
///     Duration::from_nanos(10),
/// )
/// .unwrap();
/// let replacement = Reservation::new(wider, ServiceClaim::Firm, profile).unwrap();
/// *admissions.get_mut(ReservationId::new(1)).unwrap() = replacement;
/// ```
#[derive(Debug)]
pub struct ReservationHandle<'a> {
    reservation: &'a mut Reservation,
}

impl ReservationHandle<'_> {
    /// Returns the reservation parameters.
    pub const fn params(&self) -> ReservationParams {
        self.reservation.params()
    }

    /// Returns the declared profile.
    pub const fn profile(&self) -> ReservationProfile {
        self.reservation.profile()
    }

    /// Returns the effective service claim.
    pub const fn service_claim(&self) -> ServiceClaim {
        self.reservation.service_claim()
    }

    /// Returns the current state.
    pub const fn state(&self) -> ReservationState {
        self.reservation.state()
    }

    /// Returns the remaining budget `q` in the current cycle.
    pub const fn remaining(&self) -> Duration {
        self.reservation.remaining()
    }

    /// Returns the absolute deadline `d` while a cycle is active.
    pub const fn deadline(&self) -> Option<u128> {
        self.reservation.deadline()
    }

    /// Returns whether the reservation is eligible for EDF selection.
    pub const fn is_eligible(&self) -> bool {
        self.reservation.is_eligible()
    }

    /// Returns the reservation's accounting counters.
    pub const fn stats(&self) -> ReservationStats {
        self.reservation.stats()
    }

    /// Wakes the reservation at monotonic time `now`.
    pub fn wake(&mut self, now: u128) {
        self.reservation.wake(now);
    }

    /// Dispatches the reservation from `Active` to `Running` at `now`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotEligible`] under the same conditions as
    /// [`Reservation::dispatch`].
    pub fn dispatch(&mut self, now: u128) -> Result<(), ReservationError> {
        self.reservation.dispatch(now)
    }

    /// Charges `elapsed` measured execution at `now`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] under the same conditions as
    /// [`Reservation::account`].
    pub fn account(&mut self, now: u128, elapsed: Duration) -> Result<(), ReservationError> {
        self.reservation.account(now, elapsed)
    }

    /// Ends a running slice with an explicit yield at `now`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] under the same conditions as
    /// [`Reservation::yield_now`].
    pub fn yield_now(&mut self, now: u128) -> Result<(), ReservationError> {
        self.reservation.yield_now(now)
    }

    /// Ends a running slice by blocking at `now`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] under the same conditions as
    /// [`Reservation::block`].
    pub fn block(&mut self, now: u128) -> Result<(), ReservationError> {
        self.reservation.block(now)
    }

    /// Marks work done and the queue empty at `now`, becoming `Inactive`.
    pub fn finish(&mut self, now: u128) {
        self.reservation.finish(now);
    }

    /// Services deadline replenishment through `now`.
    pub fn tick(&mut self, now: u128) {
        self.reservation.tick(now);
    }
}

// Exact check of `sum(budget_i / period_i) <= 4/5` with arbitrary-precision
// integers, so pairwise-coprime periods whose product exceeds `u128` are
// admitted without an intermediate-product overflow.
fn utilization_within_ceiling(ratios: &[(u64, u64)]) -> bool {
    let mut denominator = BigUint::one();
    for &(_, period) in ratios {
        denominator.mul_u64(period);
    }
    let mut numerator = BigUint::zero();
    for (index, &(budget, _)) in ratios.iter().enumerate() {
        let mut term = BigUint::one();
        for (other_index, &(_, period)) in ratios.iter().enumerate() {
            if other_index != index {
                term.mul_u64(period);
            }
        }
        term.mul_u64(budget);
        numerator.add_assign(&term);
    }
    // sum <= UTILIZATION_NUMERATOR / UTILIZATION_DENOMINATOR
    let mut left = numerator;
    left.mul_u64(u64::try_from(UTILIZATION_DENOMINATOR).unwrap_or(u64::MAX));
    let mut right = denominator;
    right.mul_u64(u64::try_from(UTILIZATION_NUMERATOR).unwrap_or(u64::MAX));
    left.le(&right)
}

// Little-endian limb vector for exact admission arithmetic. `alloc` is
// already required by this module, and the limb count is bounded by the
// reservation table size times the period width.
#[derive(Clone, Debug, Eq, PartialEq)]
struct BigUint {
    limbs: Vec<u64>,
}

impl BigUint {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn one() -> Self {
        Self {
            limbs: alloc::vec![1],
        }
    }

    fn mul_u64(&mut self, factor: u64) {
        let factor = u128::from(factor);
        let mut carry = 0u128;
        for limb in &mut self.limbs {
            let product = u128::from(*limb) * factor + carry;
            *limb = product as u64;
            carry = product >> 64;
        }
        if carry != 0 {
            self.limbs.push(carry as u64);
        }
        self.trim();
    }

    fn add_assign(&mut self, other: &Self) {
        if self.limbs.len() < other.limbs.len() {
            self.limbs.resize(other.limbs.len(), 0);
        }
        let mut carry = 0u128;
        for (index, other_limb) in other.limbs.iter().enumerate() {
            let sum = u128::from(self.limbs[index]) + u128::from(*other_limb) + carry;
            self.limbs[index] = sum as u64;
            carry = sum >> 64;
        }
        let mut index = other.limbs.len();
        while carry != 0 {
            if index == self.limbs.len() {
                self.limbs.push(carry as u64);
                break;
            }
            let sum = u128::from(self.limbs[index]) + carry;
            self.limbs[index] = sum as u64;
            carry = sum >> 64;
            index += 1;
        }
        self.trim();
    }

    fn le(&self, other: &Self) -> bool {
        match self.limbs.len().cmp(&other.limbs.len()) {
            core::cmp::Ordering::Less => true,
            core::cmp::Ordering::Greater => false,
            core::cmp::Ordering::Equal => self
                .limbs
                .iter()
                .rev()
                .cmp(other.limbs.iter().rev())
                .is_le(),
        }
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }
}

fn nanos_u64(value: Duration) -> Result<u64, ReservationError> {
    u64::try_from(value.as_nanos()).map_err(|_| ReservationError::ParameterOverflow)
}

fn duration_from_nanos(nanos: u128) -> Duration {
    Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
}

// Converts accumulated nanosecond counts without the per-value `u64`
// nanosecond clamp, saturating only at `Duration::MAX`.
fn duration_from_wide_nanos(nanos: u128) -> Duration {
    const NANOS_PER_SECOND: u128 = 1_000_000_000;
    let seconds = nanos / NANOS_PER_SECOND;
    if seconds > u128::from(u64::MAX) {
        Duration::MAX
    } else {
        Duration::new(seconds as u64, (nanos % NANOS_PER_SECOND) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nanos(budget: u64, period: u64) -> ReservationParams {
        ReservationParams::new(
            Duration::from_nanos(budget),
            Duration::from_nanos(period),
            Duration::from_nanos(period),
        )
        .unwrap()
    }

    fn profile(cpu: u32) -> ReservationProfile {
        ReservationProfile::new(
            LogicalCpuId::new(cpu),
            CoreClass::Performance,
            TopologyEpoch::new(1),
            HardClaimSupport::NotEstablished,
        )
    }

    fn hard_profile(cpu: u32) -> ReservationProfile {
        ReservationProfile::new(
            LogicalCpuId::new(cpu),
            CoreClass::Performance,
            TopologyEpoch::new(1),
            HardClaimSupport::Established,
        )
    }

    fn reservation(budget: u64, period: u64) -> Reservation {
        Reservation::new(nanos(budget, period), ServiceClaim::Firm, profile(0)).unwrap()
    }

    fn id(raw: u64) -> ReservationId {
        ReservationId::new(raw)
    }

    #[test]
    fn params_validate_shape_bounds_and_overflow() {
        let valid = nanos(2, 10);
        assert_eq!(valid.budget(), Duration::from_nanos(2));
        assert_eq!(valid.deadline(), Duration::from_nanos(10));
        assert_eq!(valid.period(), Duration::from_nanos(10));
        assert!(
            ReservationParams::new(
                Duration::from_nanos(10),
                Duration::from_nanos(10),
                Duration::from_nanos(10)
            )
            .is_ok()
        );

        assert_eq!(
            ReservationParams::new(
                Duration::ZERO,
                Duration::from_nanos(10),
                Duration::from_nanos(10)
            ),
            Err(ReservationError::ZeroBudget)
        );
        assert_eq!(
            ReservationParams::new(
                Duration::from_nanos(1),
                Duration::ZERO,
                Duration::from_nanos(10)
            ),
            Err(ReservationError::ZeroDeadline)
        );
        assert_eq!(
            ReservationParams::new(
                Duration::from_nanos(1),
                Duration::from_nanos(10),
                Duration::ZERO
            ),
            Err(ReservationError::ZeroPeriod)
        );
        assert_eq!(
            ReservationParams::new(
                Duration::from_nanos(11),
                Duration::from_nanos(10),
                Duration::from_nanos(10)
            ),
            Err(ReservationError::BudgetExceedsDeadline)
        );
        assert_eq!(
            ReservationParams::new(
                Duration::from_nanos(2),
                Duration::from_nanos(10),
                Duration::from_nanos(11)
            ),
            Err(ReservationError::UnsupportedDeadline {
                deadline: Duration::from_nanos(10),
                period: Duration::from_nanos(11),
            })
        );
        let huge = Duration::from_secs(u64::MAX);
        assert_eq!(
            ReservationParams::new(huge, huge, huge),
            Err(ReservationError::ParameterOverflow)
        );
    }

    #[test]
    fn budget_consumption_expires_to_throttled_and_tick_replenishes() {
        let mut reservation = reservation(3, 10);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert_eq!(reservation.deadline(), None);
        assert_eq!(reservation.remaining(), Duration::ZERO);

        reservation.wake(0);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(10));
        assert!(reservation.is_eligible());
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(3));

        reservation.dispatch(0).unwrap();
        assert_eq!(reservation.state(), ReservationState::Running);
        reservation.account(2, Duration::from_nanos(2)).unwrap();
        assert_eq!(reservation.remaining(), Duration::from_nanos(1));
        assert_eq!(reservation.state(), ReservationState::Running);
        reservation.account(3, Duration::from_nanos(1)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), Some(10));
        assert!(!reservation.is_eligible());
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(3));
        assert_eq!(
            reservation.dispatch(4),
            Err(ReservationError::NotEligible(ReservationState::Throttled))
        );
        // Execution still in the nonpreemptible section is charged after the
        // budget-expiry interrupt throttled the reservation.
        assert_eq!(reservation.account(4, Duration::from_nanos(1)), Ok(()));
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(4));
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(1));

        reservation.tick(9);
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.remaining(), Duration::ZERO);

        // The overrun deficit is repaid from the next replenishment before
        // budget is granted again.
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.deadline(), Some(20));
        assert!(reservation.is_eligible());
        assert_eq!(reservation.stats().deadline_misses(), 1);
        assert_eq!(reservation.stats().missed_replenishments(), 0);

        reservation.dispatch(10).unwrap();
        reservation.account(11, Duration::from_nanos(1)).unwrap();
        assert_eq!(reservation.remaining(), Duration::from_nanos(1));
    }

    #[test]
    fn replenishment_drops_unused_budget_and_advances_period() {
        let mut reservation = reservation(4, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(2, Duration::from_nanos(2)).unwrap();
        reservation.yield_now(2).unwrap();
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.deadline(), Some(10));

        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(4));
        assert_eq!(reservation.deadline(), Some(20));

        reservation.finish(15);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        // The finished cycle keeps its unused budget until its deadline.
        assert_eq!(reservation.remaining(), Duration::from_nanos(4));
        assert_eq!(reservation.deadline(), None);
        reservation.tick(20);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), None);
    }

    #[test]
    fn repeated_finish_wake_within_period_never_exceeds_budget() {
        let mut reservation = reservation(4, 10);
        reservation.wake(0);
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(4));

        // Drain the full budget through four short finish/wake jobs inside
        // period [0, 10). Each wake must resume the preserved cycle rather
        // than mint a fresh Q.
        for slot in 0..4u128 {
            let start = slot * 2;
            if slot > 0 {
                reservation.wake(start);
            }
            reservation.dispatch(start).unwrap();
            reservation.account(start, Duration::from_nanos(1)).unwrap();
            reservation.finish(start + 1);
            assert_eq!(reservation.state(), ReservationState::Inactive);
            assert_eq!(
                reservation.remaining(),
                Duration::from_nanos(4 - (slot as u64 + 1))
            );
            assert_eq!(reservation.deadline(), None);
            assert!(!reservation.is_eligible());
        }
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(4));
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(4));

        // A fifth wake before the period ends must not obtain budget.
        reservation.wake(8);
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), Some(10));
        assert!(!reservation.is_eligible());
        assert_eq!(
            reservation.dispatch(8),
            Err(ReservationError::NotEligible(ReservationState::Throttled))
        );

        // The next period starts with exactly Q again.
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(4));
        assert_eq!(reservation.deadline(), Some(20));
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(8));

        let before = reservation.stats().consumed();
        reservation.dispatch(10).unwrap();
        reservation.account(11, Duration::from_nanos(1)).unwrap();
        reservation.finish(11);
        reservation.wake(12);
        reservation.dispatch(12).unwrap();
        reservation.account(13, Duration::from_nanos(1)).unwrap();
        reservation.finish(13);
        let charged = reservation.stats().consumed() - before;
        assert!(charged <= Duration::from_nanos(4));
    }

    #[test]
    fn block_after_budget_exhaustion_stays_blocked_through_replenishment() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(3, Duration::from_nanos(3)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.deadline(), Some(10));

        // The thread used its last budget and then blocked on I/O.
        reservation.block(3).unwrap();
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), Some(10));
        assert!(!reservation.is_eligible());
        assert_eq!(
            reservation.dispatch(3),
            Err(ReservationError::NotEligible(ReservationState::Active))
        );

        // Replenishment must not make the blocked reservation runnable.
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), None);
        assert!(!reservation.is_eligible());
        assert_eq!(
            reservation.dispatch(10),
            Err(ReservationError::NotEligible(ReservationState::Inactive))
        );
        reservation.tick(20);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert!(!reservation.is_eligible());

        // Only an explicit wake makes it runnable again.
        reservation.wake(21);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(31));
        assert!(reservation.is_eligible());
    }

    #[test]
    fn early_wake_after_exhausted_block_is_throttled_until_replenishment() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(3, Duration::from_nanos(3)).unwrap();
        reservation.block(3).unwrap();
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::ZERO);

        // The I/O completes before replenishment; the reservation has pending
        // work but no budget, so it must report Throttled, not Active.
        reservation.wake(5);
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), Some(10));
        assert!(!reservation.is_eligible());
        assert_eq!(
            reservation.dispatch(5),
            Err(ReservationError::NotEligible(ReservationState::Throttled))
        );

        // Replenishment at the deadline restores budget and eligibility.
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(20));
        assert!(reservation.is_eligible());
        reservation.dispatch(10).unwrap();
        assert_eq!(reservation.state(), ReservationState::Running);
    }

    #[test]
    fn throttled_reservation_arms_expiry_at_deadline_and_requeues_on_replenish() {
        let mut reservation = reservation(2, 8);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(2, Duration::from_nanos(2)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        // The one-shot expiry stays armed at d even if this is the sole
        // runnable reservation.
        assert_eq!(reservation.deadline(), Some(8));
        reservation.tick(7);
        assert_eq!(reservation.state(), ReservationState::Throttled);
        reservation.tick(8);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.deadline(), Some(16));
        assert!(reservation.is_eligible());
    }

    #[test]
    fn finish_at_deadline_is_on_time_and_late_finish_reports_miss() {
        let mut on_time = reservation(4, 10);
        on_time.wake(0);
        on_time.dispatch(0).unwrap();
        on_time.finish(10);
        assert_eq!(on_time.state(), ReservationState::Inactive);
        assert_eq!(on_time.stats().deadline_misses(), 0);
        assert_eq!(on_time.stats().max_lateness(), Duration::ZERO);

        let mut late = reservation(4, 10);
        late.wake(0);
        late.dispatch(0).unwrap();
        late.finish(13);
        assert_eq!(late.state(), ReservationState::Inactive);
        assert_eq!(late.stats().deadline_misses(), 1);
        assert_eq!(late.stats().missed_replenishments(), 1);
        assert_eq!(late.stats().max_lateness(), Duration::from_nanos(3));
        assert_eq!(late.deadline(), None);
    }

    #[test]
    fn overrun_charges_whole_interval_and_throttles() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(5, Duration::from_nanos(7)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), Some(10));
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(7));
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(4));
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(3));
    }

    #[test]
    fn nonpreemptible_poll_across_deadline_heals_replenishment_and_throttles() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(12, Duration::from_nanos(12)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.deadline(), Some(20));
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.stats().deadline_misses(), 1);
        assert_eq!(reservation.stats().missed_replenishments(), 1);
        assert_eq!(reservation.stats().max_lateness(), Duration::from_nanos(2));
        // Execution is settled in its actual cycles: 10ns in the cycle ending
        // at 10 with 3ns available overruns by 7ns, and the 2ns after the
        // boundary are charged to the renewed cycle (0ns available after the
        // deficit repayment).
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(7));
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(12));
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(6));
    }

    #[test]
    fn wake_does_not_mint_budget_and_yield_preserves_cycle() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.wake(5);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(10));
        reservation.dispatch(5).unwrap();
        assert_eq!(
            reservation.stats().max_dispatch_delay(),
            Duration::from_nanos(5)
        );
        reservation.account(6, Duration::from_nanos(1)).unwrap();

        reservation.yield_now(6).unwrap();
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.deadline(), Some(10));
        for now in [7, 8, 9] {
            reservation.wake(now);
            reservation.dispatch(now).unwrap();
            reservation.yield_now(now).unwrap();
            assert_eq!(reservation.remaining(), Duration::from_nanos(2));
            assert_eq!(reservation.deadline(), Some(10));
        }
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(3));
    }

    #[test]
    fn block_preserves_budget_within_cycle_and_becomes_inactive_at_replenish() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(1, Duration::from_nanos(1)).unwrap();
        reservation.block(1).unwrap();
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.deadline(), Some(10));
        assert!(!reservation.is_eligible());
        assert_eq!(
            reservation.dispatch(2),
            Err(ReservationError::NotEligible(ReservationState::Active))
        );

        // Resuming the blocked cycle applies the CBS density check:
        // q=2, P=10, d-now=4 gives 20 > 3*4, so the cycle resets to q=Q and
        // d=now+P.
        reservation.wake(6);
        assert!(reservation.is_eligible());
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(16));
        reservation.dispatch(6).unwrap();
        reservation.block(7).unwrap();

        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        reservation.tick(16);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), None);

        // A release after the blocked cycle becomes inactive starts fresh with
        // Q and a new deadline instead of amplifying budget.
        reservation.wake(18);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(28));
    }

    #[test]
    fn repeated_block_wake_io_cannot_amplify_budget() {
        let mut reservation = reservation(4, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(1, Duration::from_nanos(1)).unwrap();
        reservation.block(1).unwrap();
        // Resuming from a block applies the CBS density check: at now=2 the
        // preserved q=3 over d-now=8 passes, at now=3 q=3 over 7 fails and
        // resets to q=4, d=13, and at now=4 resets to q=4, d=14.
        for (now, remaining, deadline) in [(2, 3, 10), (3, 4, 13), (4, 4, 14)] {
            reservation.wake(now);
            assert!(reservation.remaining() <= Duration::from_nanos(4));
            assert_eq!(reservation.remaining(), Duration::from_nanos(remaining));
            assert_eq!(reservation.deadline(), Some(deadline));
            reservation.dispatch(now).unwrap();
            reservation.block(now).unwrap();
        }
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        reservation.tick(14);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        reservation.wake(15);
        assert_eq!(reservation.remaining(), Duration::from_nanos(4));
        assert_eq!(reservation.deadline(), Some(25));
    }

    #[test]
    fn admission_enforces_per_cpu_ceiling_boundaries() {
        let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
        let p = profile(0);

        // Exactly 0.80 is admitted; any positive addition exceeds the ceiling.
        admissions
            .admit(id(1), nanos(8, 10), ServiceClaim::Firm, p)
            .unwrap();
        assert_eq!(
            admissions.admit(id(2), nanos(1, 1000), ServiceClaim::Firm, p),
            Err(ReservationError::Oversubscribed)
        );

        admissions.remove(id(1)).unwrap();
        admissions
            .admit(id(1), nanos(4, 10), ServiceClaim::Firm, p)
            .unwrap();
        admissions
            .admit(id(2), nanos(4, 10), ServiceClaim::Firm, p)
            .unwrap();
        assert_eq!(
            admissions.admit(id(3), nanos(1, 1000), ServiceClaim::Firm, p),
            Err(ReservationError::Oversubscribed)
        );

        admissions.remove(id(2)).unwrap();
        admissions
            .admit(id(3), nanos(1, 1000), ServiceClaim::Firm, p)
            .unwrap();
        admissions
            .admit(id(4), nanos(399, 1000), ServiceClaim::Firm, p)
            .unwrap();
        assert_eq!(admissions.len(), 3);
        assert_eq!(
            admissions.admit(id(5), nanos(1, 1001), ServiceClaim::Firm, p),
            Err(ReservationError::Oversubscribed)
        );
        assert_eq!(admissions.len(), 3);
    }

    #[test]
    fn admission_rejects_wrong_cpu_duplicates_soft_claims_and_table_saturation() {
        let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
        let p0 = profile(0);
        assert_eq!(
            admissions.admit(id(1), nanos(1, 10), ServiceClaim::Firm, profile(1)),
            Err(ReservationError::WrongCpu {
                expected: LogicalCpuId::new(0),
                found: LogicalCpuId::new(1),
            })
        );
        assert_eq!(
            admissions.admit(id(1), nanos(1, 10), ServiceClaim::Soft, p0),
            Err(ReservationError::SoftClaimNotAdmitted)
        );
        admissions
            .admit(id(1), nanos(1, 10), ServiceClaim::Firm, p0)
            .unwrap();
        assert_eq!(
            admissions.admit(id(1), nanos(1, 10), ServiceClaim::Firm, p0),
            Err(ReservationError::DuplicateReservation(id(1)))
        );
        assert_eq!(
            admissions.remove(id(99)).unwrap_err(),
            ReservationError::UnknownReservation(id(99))
        );
        assert!(!admissions.is_empty());
        assert_eq!(admissions.cpu(), LogicalCpuId::new(0));

        let mut full = CpuAdmissions::new(LogicalCpuId::new(2));
        let p2 = profile(2);
        let wide = ReservationParams::new(
            Duration::from_nanos(1),
            Duration::from_nanos(u64::MAX),
            Duration::from_nanos(u64::MAX),
        )
        .unwrap();
        for index in 0..MAX_RESERVATIONS_PER_CPU as u64 {
            full.admit(id(index), wide, ServiceClaim::Firm, p2).unwrap();
        }
        assert_eq!(full.len(), MAX_RESERVATIONS_PER_CPU);
        assert_eq!(
            full.admit(id(1000), wide, ServiceClaim::Firm, p2),
            Err(ReservationError::TableFull)
        );
    }

    #[test]
    fn selection_orders_eligible_reservations_by_earliest_deadline() {
        let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
        let p = profile(0);
        for raw in 1..=4u64 {
            admissions
                .admit(id(raw), nanos(1, 10), ServiceClaim::Firm, p)
                .unwrap();
        }
        admissions.get_mut(id(1)).unwrap().wake(0); // d = 10
        admissions.get_mut(id(2)).unwrap().wake(3); // d = 13
        admissions.get_mut(id(3)).unwrap().wake(1); // d = 11, tie id 3
        admissions.get_mut(id(4)).unwrap().wake(1); // d = 11, tie id 4

        assert_eq!(admissions.select(), Some(id(1)));
        admissions.get_mut(id(1)).unwrap().dispatch(0).unwrap();
        assert_eq!(admissions.select(), Some(id(1)));
        admissions.get_mut(id(1)).unwrap().finish(2);
        assert_eq!(admissions.select(), Some(id(3)));
        admissions.get_mut(id(3)).unwrap().finish(2);
        assert_eq!(admissions.select(), Some(id(4)));
        admissions.get_mut(id(4)).unwrap().finish(2);
        assert_eq!(admissions.select(), Some(id(2)));
        admissions.get_mut(id(2)).unwrap().finish(4);
        assert_eq!(admissions.select(), None);

        // Throttled reservations are removed from the eligible set.
        admissions
            .admit(id(5), nanos(1, 10), ServiceClaim::Firm, p)
            .unwrap();
        admissions.get_mut(id(5)).unwrap().wake(0);
        admissions.get_mut(id(5)).unwrap().dispatch(0).unwrap();
        admissions
            .get_mut(id(5))
            .unwrap()
            .account(1, Duration::from_nanos(1))
            .unwrap();
        assert_eq!(
            admissions.get(id(5)).unwrap().state(),
            ReservationState::Throttled
        );
        assert_eq!(admissions.select(), None);
        admissions.get_mut(id(5)).unwrap().tick(10);
        assert_eq!(admissions.select(), Some(id(5)));
    }

    #[test]
    fn service_claims_soft_is_rejected_and_hard_needs_established_support() {
        let p_not = profile(0);
        let p_hard = hard_profile(0);
        assert_eq!(
            Reservation::new(nanos(1, 10), ServiceClaim::Soft, p_not).unwrap_err(),
            ReservationError::SoftClaimNotAdmitted
        );

        let downgraded = Reservation::new(nanos(1, 10), ServiceClaim::Hard, p_not).unwrap();
        assert_eq!(downgraded.service_claim(), ServiceClaim::Firm);
        assert_eq!(downgraded.profile(), p_not);

        let hard = Reservation::new(nanos(1, 10), ServiceClaim::Hard, p_hard).unwrap();
        assert_eq!(hard.service_claim(), ServiceClaim::Hard);
        let firm = Reservation::new(nanos(1, 10), ServiceClaim::Firm, p_hard).unwrap();
        assert_eq!(firm.service_claim(), ServiceClaim::Firm);

        assert!(!ServiceClaim::Soft.admits_reservation());
        assert!(ServiceClaim::Firm.admits_reservation());
        assert!(ServiceClaim::Hard.admits_reservation());
        assert_eq!(
            ServiceClaim::Hard.effective(HardClaimSupport::NotEstablished),
            ServiceClaim::Firm
        );
        assert_eq!(
            ServiceClaim::Hard.effective(HardClaimSupport::Established),
            ServiceClaim::Hard
        );
        assert_eq!(p_hard.cpu(), LogicalCpuId::new(0));
        assert_eq!(p_hard.core_class(), CoreClass::Performance);
        assert_eq!(p_hard.topology_epoch(), TopologyEpoch::new(1));
        assert_eq!(p_hard.hard_claim_support(), HardClaimSupport::Established);
    }

    #[test]
    fn table_driven_tick_sequence_heals_missed_replenishments_without_queueing() {
        let mut reservation = reservation(4, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(4, Duration::from_nanos(4)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);

        struct TickExpect {
            now: u128,
            state: ReservationState,
            remaining: u64,
            deadline: Option<u128>,
            misses: u64,
            missed_replenishments: u64,
        }
        let cases = [
            TickExpect {
                now: 9,
                state: ReservationState::Throttled,
                remaining: 0,
                deadline: Some(10),
                misses: 0,
                missed_replenishments: 0,
            },
            TickExpect {
                now: 10,
                state: ReservationState::Active,
                remaining: 4,
                deadline: Some(20),
                misses: 1,
                missed_replenishments: 0,
            },
            TickExpect {
                now: 20,
                state: ReservationState::Active,
                remaining: 4,
                deadline: Some(30),
                misses: 2,
                missed_replenishments: 0,
            },
            TickExpect {
                now: 45,
                state: ReservationState::Active,
                remaining: 4,
                deadline: Some(50),
                misses: 4,
                missed_replenishments: 2,
            },
            TickExpect {
                now: 60,
                state: ReservationState::Active,
                remaining: 4,
                deadline: Some(70),
                misses: 6,
                missed_replenishments: 3,
            },
        ];
        for case in cases {
            reservation.tick(case.now);
            assert_eq!(reservation.state(), case.state, "state at {}", case.now);
            assert_eq!(
                reservation.remaining(),
                Duration::from_nanos(case.remaining),
                "remaining at {}",
                case.now
            );
            assert_eq!(
                reservation.deadline(),
                case.deadline,
                "deadline at {}",
                case.now
            );
            assert_eq!(
                reservation.stats().deadline_misses(),
                case.misses,
                "misses at {}",
                case.now
            );
            assert_eq!(
                reservation.stats().missed_replenishments(),
                case.missed_replenishments,
                "missed replenishments at {}",
                case.now
            );
        }
    }

    #[test]
    fn large_missed_gap_heals_arithmetically_and_saturating_charge_does_not_panic() {
        let params = ReservationParams::new(
            Duration::from_nanos(1),
            Duration::from_nanos(2),
            Duration::from_nanos(2),
        )
        .unwrap();
        let mut gap = Reservation::new(params, ServiceClaim::Firm, profile(0)).unwrap();
        gap.wake(0);
        gap.dispatch(0).unwrap();
        gap.account(1, Duration::from_nanos(1)).unwrap();
        assert_eq!(gap.state(), ReservationState::Throttled);

        let now = 1_000_000_001u128;
        gap.tick(now);
        assert_eq!(gap.state(), ReservationState::Active);
        assert_eq!(gap.remaining(), Duration::from_nanos(1));
        assert!(gap.deadline().unwrap() > now);
        assert!(gap.stats().deadline_misses() >= 500_000_000);
        assert!(gap.stats().missed_replenishments() >= 500_000_000);

        let mut saturated = reservation(1, 10);
        saturated.wake(0);
        saturated.dispatch(0).unwrap();
        saturated.account(1, Duration::from_secs(u64::MAX)).unwrap();
        assert_eq!(saturated.state(), ReservationState::Throttled);
        assert_eq!(saturated.remaining(), Duration::ZERO);
        assert_eq!(
            saturated.stats().max_overrun(),
            Duration::from_nanos(u64::MAX)
        );
    }

    #[test]
    fn deadline_arithmetic_saturates_without_panicking() {
        let mut reservation = reservation(1, 10);
        reservation.wake(u128::MAX - 4);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.deadline(), Some(u128::MAX));
        reservation.tick(u128::MAX);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(1));
        assert_eq!(reservation.deadline(), Some(u128::MAX));
    }

    #[test]
    fn idle_and_blocked_resume_apply_cbs_density_check() {
        let mut a = reservation(4, 20);
        a.wake(0);
        a.dispatch(0).unwrap();
        a.account(1, Duration::from_nanos(1)).unwrap();
        a.finish(1);
        assert_eq!(a.remaining(), Duration::from_nanos(3));
        // Resuming the idle cycle at 17 with q=3 and d=20 violates the CBS
        // density: 3*20 > 4*(20-17), so A resets to q=Q and d=17+20=37.
        a.wake(17);
        assert_eq!(a.state(), ReservationState::Active);
        assert_eq!(a.remaining(), Duration::from_nanos(4));
        assert_eq!(a.deadline(), Some(37));

        // B=(Q=3,P=5) has d=22; with A reset, EDF selects B and B completes
        // on time despite total utilization 0.80.
        let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
        let p = profile(0);
        admissions
            .admit(id(1), nanos(4, 20), ServiceClaim::Firm, p)
            .unwrap();
        admissions
            .admit(id(2), nanos(3, 5), ServiceClaim::Firm, p)
            .unwrap();
        admissions.get_mut(id(1)).unwrap().wake(0);
        admissions.get_mut(id(1)).unwrap().dispatch(0).unwrap();
        admissions
            .get_mut(id(1))
            .unwrap()
            .account(1, Duration::from_nanos(1))
            .unwrap();
        admissions.get_mut(id(1)).unwrap().finish(1);
        admissions.get_mut(id(1)).unwrap().wake(17);
        admissions.get_mut(id(2)).unwrap().wake(17);
        assert_eq!(admissions.get(id(1)).unwrap().deadline(), Some(37));
        assert_eq!(admissions.get(id(2)).unwrap().deadline(), Some(22));
        assert_eq!(admissions.select(), Some(id(2)));
        admissions.get_mut(id(2)).unwrap().dispatch(17).unwrap();
        admissions
            .get_mut(id(2))
            .unwrap()
            .account(20, Duration::from_nanos(3))
            .unwrap();
        admissions.get_mut(id(2)).unwrap().finish(20);
        assert_eq!(admissions.get(id(2)).unwrap().stats().deadline_misses(), 0);

        // The blocked wake path applies the same density check.
        let mut blocked = reservation(4, 20);
        blocked.wake(0);
        blocked.dispatch(0).unwrap();
        blocked.account(3, Duration::from_nanos(3)).unwrap();
        blocked.block(3).unwrap();
        assert_eq!(blocked.remaining(), Duration::from_nanos(1));
        blocked.wake(17);
        assert_eq!(blocked.remaining(), Duration::from_nanos(4));
        assert_eq!(blocked.deadline(), Some(37));
    }

    #[test]
    fn execution_after_budget_expiry_is_charged_until_switch_out() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(3, Duration::from_nanos(3)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        // The running owner is retained separately from eligibility: a second
        // charge for the nonpreemptible section is accepted and overruns.
        assert_eq!(reservation.account(4, Duration::from_nanos(1)), Ok(()));
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(4));
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(1));
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.deadline(), Some(10));
        // The actual switch-out ends ownership; later charges are rejected.
        reservation.block(4).unwrap();
        assert_eq!(
            reservation.account(5, Duration::from_nanos(1)),
            Err(ReservationError::NotRunning(ReservationState::Active))
        );
    }

    #[test]
    fn charge_ending_at_deadline_stays_in_its_cycle_and_on_time_finish_is_not_a_miss() {
        let mut reservation = reservation(4, 10);
        reservation.wake(0);
        reservation.dispatch(6).unwrap();
        reservation.account(10, Duration::from_nanos(4)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.deadline(), Some(10));
        assert_eq!(reservation.stats().deadline_misses(), 0);
        assert_eq!(reservation.stats().missed_replenishments(), 0);
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(4));
        reservation.finish(10);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert_eq!(reservation.stats().deadline_misses(), 0);
        assert_eq!(reservation.stats().missed_replenishments(), 0);
        assert_eq!(reservation.stats().max_lateness(), Duration::ZERO);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), None);
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(4));
    }

    #[test]
    fn overrun_deficit_is_carried_into_later_replenishments() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        // A 7-unit nonpreemptible slice in a 3/10 reservation overruns by 4.
        reservation.account(7, Duration::from_nanos(7)).unwrap();
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(4));
        assert_eq!(reservation.state(), ReservationState::Throttled);
        reservation.tick(10);
        // Replenishment repays the deficit instead of granting a full Q.
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.deadline(), Some(20));
        // The 3ns budget repaid 3ns of the 4ns debt; the next replenishment
        // pays the last 1ns and grants 2ns.
        reservation.tick(20);
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.state(), ReservationState::Active);
        reservation.dispatch(20).unwrap();
        reservation.account(27, Duration::from_nanos(7)).unwrap();
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(5));
        reservation.tick(30);
        assert_eq!(reservation.remaining(), Duration::ZERO);
    }

    #[test]
    fn admission_requires_revalidation_to_replace_a_reservation() {
        let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
        let p = profile(0);
        admissions
            .admit(id(1), nanos(4, 10), ServiceClaim::Firm, p)
            .unwrap();
        admissions
            .admit(id(2), nanos(4, 10), ServiceClaim::Firm, p)
            .unwrap();
        {
            let mut first = admissions.get_mut(id(1)).unwrap();
            assert_eq!(first.params(), nanos(4, 10));
            assert_eq!(first.profile(), p);
            first.wake(0);
            first.dispatch(0).unwrap();
            first.account(1, Duration::from_nanos(1)).unwrap();
            assert_eq!(first.remaining(), Duration::from_nanos(3));
        }
        // Replacing the admitted reservation requires remove + admit, which
        // rechecks the ceiling and rejects a newly constructed 8/10 one.
        admissions.remove(id(1)).unwrap();
        assert_eq!(
            admissions.admit(id(1), nanos(8, 10), ServiceClaim::Firm, p),
            Err(ReservationError::Oversubscribed)
        );
    }

    #[test]
    fn unfinished_job_deadline_keeps_lateness_and_blocked_late_wake_reports_miss() {
        let mut ticked = reservation(4, 10);
        ticked.wake(0);
        ticked.tick(10);
        ticked.finish(13);
        assert_eq!(ticked.stats().max_lateness(), Duration::from_nanos(3));
        assert_eq!(ticked.stats().deadline_misses(), 1);

        let mut direct = reservation(4, 10);
        direct.wake(0);
        direct.finish(13);
        assert_eq!(direct.stats().max_lateness(), Duration::from_nanos(3));
        assert_eq!(direct.stats().deadline_misses(), 1);
        assert_eq!(direct.stats().missed_replenishments(), 1);

        // Blocked-but-unfinished work keeps its original deadline across the
        // inactive replenishment; a late I/O wake reports the miss.
        let mut blocked = reservation(3, 10);
        blocked.wake(0);
        blocked.dispatch(0).unwrap();
        blocked.account(1, Duration::from_nanos(1)).unwrap();
        blocked.block(1).unwrap();
        blocked.tick(10);
        assert_eq!(blocked.state(), ReservationState::Inactive);
        blocked.wake(12);
        assert_eq!(blocked.state(), ReservationState::Active);
        assert_eq!(blocked.deadline(), Some(22));
        assert_eq!(blocked.stats().deadline_misses(), 1);
        assert_eq!(blocked.stats().max_lateness(), Duration::from_nanos(2));
        blocked.finish(15);
        assert_eq!(blocked.stats().max_lateness(), Duration::from_nanos(5));
    }

    #[test]
    fn replenishment_preserves_eligibility_start_and_throttled_uses_first_boundary() {
        // Continuous eligibility: wake(0), dispatch(25) reports 25ns delay.
        let mut continuous = reservation(3, 10);
        continuous.wake(0);
        continuous.dispatch(25).unwrap();
        assert_eq!(
            continuous.stats().max_dispatch_delay(),
            Duration::from_nanos(25)
        );

        // A throttled reservation whose replenish event is delayed until 25:
        // eligibility starts at the first due boundary (10), not the last (20).
        let mut throttled = reservation(3, 10);
        throttled.wake(0);
        throttled.dispatch(0).unwrap();
        throttled.account(3, Duration::from_nanos(3)).unwrap();
        assert_eq!(throttled.state(), ReservationState::Throttled);
        throttled.tick(25);
        throttled.dispatch(25).unwrap();
        assert_eq!(
            throttled.stats().max_dispatch_delay(),
            Duration::from_nanos(15)
        );
    }

    #[test]
    fn throttled_multi_boundary_replenishment_with_deficit_sets_eligible_since_to_first_positive_boundary()
     {
        // Budget 3, period 10, 7ns charge => 4ns overrun deficit.
        // Boundary 10 repays 3ns (remaining 0, still throttled); boundary 20
        // repays the final 1ns (remaining 2, first eligible boundary).
        let mut multi = reservation(3, 10);
        multi.wake(0);
        multi.dispatch(0).unwrap();
        multi.account(7, Duration::from_nanos(7)).unwrap();
        multi.yield_now(7).unwrap();
        assert_eq!(multi.state(), ReservationState::Throttled);
        multi.tick(25);
        assert_eq!(multi.state(), ReservationState::Active);
        assert_eq!(multi.remaining(), Duration::from_nanos(2));
        multi.dispatch(25).unwrap();
        assert_eq!(multi.stats().max_dispatch_delay(), Duration::from_nanos(5));

        // Step-by-step ticks across the same boundaries match the dispatch delay.
        let mut step = reservation(3, 10);
        step.wake(0);
        step.dispatch(0).unwrap();
        step.account(7, Duration::from_nanos(7)).unwrap();
        step.yield_now(7).unwrap();
        step.tick(10);
        assert_eq!(step.state(), ReservationState::Throttled);
        step.tick(20);
        assert_eq!(step.state(), ReservationState::Active);
        step.dispatch(25).unwrap();
        assert_eq!(
            multi.stats().max_dispatch_delay(),
            step.stats().max_dispatch_delay()
        );

        // Skipping past additional boundaries after eligibility starts keeps
        // the first remaining > 0 boundary (20), neither 10 nor 30.
        let mut later = reservation(3, 10);
        later.wake(0);
        later.dispatch(0).unwrap();
        later.account(7, Duration::from_nanos(7)).unwrap();
        later.yield_now(7).unwrap();
        later.tick(35);
        assert_eq!(later.state(), ReservationState::Active);
        assert_eq!(later.remaining(), Duration::from_nanos(3));
        later.dispatch(35).unwrap();
        assert_eq!(later.stats().max_dispatch_delay(), Duration::from_nanos(15));

        // Exact-multiple deficit (3ns == Q): boundary 10 repays all 3ns and
        // leaves remaining 0 (still throttled); boundary 20 is the first
        // boundary with remaining > 0.
        let mut exact_multiple = reservation(3, 10);
        exact_multiple.wake(0);
        exact_multiple.dispatch(0).unwrap();
        exact_multiple.account(6, Duration::from_nanos(6)).unwrap();
        exact_multiple.yield_now(6).unwrap();
        exact_multiple.tick(25);
        assert_eq!(exact_multiple.state(), ReservationState::Active);
        assert_eq!(exact_multiple.remaining(), Duration::from_nanos(3));
        exact_multiple.dispatch(25).unwrap();
        assert_eq!(
            exact_multiple.stats().max_dispatch_delay(),
            Duration::from_nanos(5)
        );
    }

    #[test]
    fn running_owner_is_retained_across_replenishment() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(3, Duration::from_nanos(3)).unwrap();
        assert_eq!(reservation.state(), ReservationState::Throttled);
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(20));
        // The task was never switched out, so execution after the boundary is
        // still charged against the replenished budget.
        assert_eq!(reservation.account(11, Duration::from_nanos(1)), Ok(()));
        assert_eq!(reservation.stats().consumed(), Duration::from_nanos(4));
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
    }

    #[test]
    fn multi_boundary_replenishment_repays_deficit_per_serviced_cycle() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(7, Duration::from_nanos(7)).unwrap();
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(4));
        assert_eq!(reservation.state(), ReservationState::Throttled);

        reservation.tick(25);
        // Two cycles were serviced: the first repays 3ns of the 4ns deficit and
        // the second repays the last 1ns, leaving 2ns of the new budget.
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.deadline(), Some(30));
        assert_eq!(reservation.stats().requested(), Duration::from_nanos(9));
    }

    #[test]
    fn tick_at_deadline_settles_old_cycle_before_replenishing() {
        let mut charged = reservation(4, 10);
        charged.wake(0);
        charged.dispatch(0).unwrap();
        charged.tick(10);
        // The boundary stays pending until execution ending at 10 is settled.
        assert_eq!(charged.state(), ReservationState::Running);
        assert_eq!(charged.deadline(), Some(10));
        charged.account(10, Duration::from_nanos(4)).unwrap();
        assert_eq!(charged.stats().consumed(), Duration::from_nanos(4));
        assert_eq!(charged.remaining(), Duration::from_nanos(4));
        assert_eq!(charged.deadline(), Some(20));
        assert_eq!(charged.state(), ReservationState::Active);

        // Completion exactly at the deadline is on time whether or not tick
        // was called at the same time, matching account-then-finish.
        let mut baseline = reservation(4, 10);
        baseline.wake(0);
        baseline.dispatch(0).unwrap();
        baseline.account(10, Duration::from_nanos(4)).unwrap();
        baseline.finish(10);
        assert_eq!(baseline.stats().deadline_misses(), 0);

        let mut ticked = reservation(4, 10);
        ticked.wake(0);
        ticked.dispatch(0).unwrap();
        ticked.tick(10);
        ticked.finish(10);
        assert_eq!(ticked.state(), ReservationState::Inactive);
        assert_eq!(ticked.stats().deadline_misses(), 0);
        assert_eq!(ticked.stats().missed_replenishments(), 0);
        assert_eq!(ticked.stats().max_lateness(), Duration::ZERO);
        assert_eq!(ticked.remaining(), Duration::ZERO);
        assert_eq!(ticked.deadline(), None);
    }

    #[test]
    fn block_accepts_running_owner_after_deferred_replenishment() {
        let mut reservation = reservation(3, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.tick(10);
        reservation.account(10, Duration::from_nanos(3)).unwrap();
        // Deferred replenishment leaves the owner running in the Active state.
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(20));
        assert!(reservation.running_owner);
        reservation
            .block(10)
            .expect("running owner blocks after deferred replenishment");
        assert!(!reservation.running_owner);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(20));
        assert!(!reservation.is_eligible());
        assert_eq!(
            reservation.dispatch(11),
            Err(ReservationError::NotEligible(ReservationState::Active))
        );
    }

    #[test]
    fn density_reset_keeps_deficit_repaid_by_discarded_cycle() {
        let mut ticked = reservation(3, 10);
        ticked.wake(0);
        ticked.dispatch(0).unwrap();
        ticked.tick(10);
        ticked.account(10, Duration::from_nanos(4)).unwrap();
        // The deferred replenishment repaid the 1ns overrun out of the cycle
        // ending at 20, leaving 2ns of that cycle's budget.
        assert_eq!(ticked.remaining(), Duration::from_nanos(2));
        assert_eq!(ticked.deficit, 0);
        ticked.finish(10);
        ticked.wake(19);
        // The density reset discards that cycle, so its 1ns deficit repayment
        // carries into the fresh cycle: Q - 1ns = 2ns, as in the baseline.
        assert_eq!(ticked.state(), ReservationState::Active);
        assert_eq!(ticked.remaining(), Duration::from_nanos(2));
        assert_eq!(ticked.deadline(), Some(29));
        assert_eq!(ticked.deficit, 0);

        let mut baseline = reservation(3, 10);
        baseline.wake(0);
        baseline.dispatch(0).unwrap();
        baseline.account(10, Duration::from_nanos(4)).unwrap();
        baseline.finish(10);
        baseline.wake(19);
        assert_eq!(baseline.state(), ReservationState::Active);
        assert_eq!(baseline.remaining(), Duration::from_nanos(2));
        assert_eq!(baseline.deadline(), Some(29));
    }

    #[test]
    fn account_after_tick_settles_serviced_boundaries() {
        let mut ticked = reservation(3, 10);
        ticked.wake(0);
        ticked.dispatch(0).unwrap();
        ticked.account(3, Duration::from_nanos(3)).unwrap();
        ticked.tick(25);
        ticked.account(25, Duration::from_nanos(22)).unwrap();
        // [3,10) overruns 7ns, [10,20) overruns 10ns after repaying 3ns of
        // debt, and [20,25) overruns 5ns after repaying another 3ns: 16ns
        // total, matching the baseline with no intervening tick.
        assert_eq!(ticked.deficit, 16);
        assert_eq!(ticked.remaining(), Duration::ZERO);
        assert_eq!(ticked.state(), ReservationState::Throttled);
        assert_eq!(ticked.deadline(), Some(30));

        let mut baseline = reservation(3, 10);
        baseline.wake(0);
        baseline.dispatch(0).unwrap();
        baseline.account(3, Duration::from_nanos(3)).unwrap();
        baseline.account(25, Duration::from_nanos(22)).unwrap();
        assert_eq!(baseline.deficit, 16);
        assert_eq!(ticked.stats(), baseline.stats());
        assert_eq!(ticked.remaining(), baseline.remaining());
        assert_eq!(ticked.deadline(), baseline.deadline());

        // 16ns of debt is repaid 3ns per period and becomes active at 80; a
        // 19ns deficit would stay throttled through 80 for one extra period.
        for now in [30, 40, 50, 60, 70] {
            ticked.tick(now);
            assert_eq!(ticked.state(), ReservationState::Throttled);
        }
        ticked.tick(80);
        assert_eq!(ticked.state(), ReservationState::Active);
        assert_eq!(ticked.remaining(), Duration::from_nanos(2));
    }

    #[test]
    fn charge_spanning_half_a_billion_serviced_periods_settles_in_closed_form() {
        let params = ReservationParams::new(
            Duration::from_nanos(1),
            Duration::from_nanos(2),
            Duration::from_nanos(2),
        )
        .unwrap();
        let mut reservation = Reservation::new(params, ServiceClaim::Firm, profile(0)).unwrap();
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        let now = 1_000_000_000u128;
        reservation.tick(now);
        reservation.account(now, Duration::from_secs(1)).unwrap();

        assert_eq!(reservation.stats().consumed(), Duration::from_secs(1));
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), Some(now + 2));
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.stats().deadline_misses(), 500_000_000);
        assert_eq!(reservation.stats().missed_replenishments(), 499_999_999);
        assert_eq!(
            reservation.stats().requested(),
            Duration::from_nanos(500_000_001)
        );
        assert_eq!(
            reservation.stats().max_lateness(),
            Duration::from_nanos(999_999_998)
        );
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(2));
        assert_eq!(reservation.deficit, 499_999_999);
    }

    #[test]
    fn accounting_after_tick_and_wake_preserves_wake_replenishment() {
        let mut ticked = reservation(3, 10);
        ticked.wake(0);
        ticked.dispatch(0).unwrap();
        ticked.account(3, Duration::from_nanos(3)).unwrap();
        ticked.tick(10);
        ticked.wake(20);
        ticked.account(20, Duration::from_nanos(17)).unwrap();
        ticked.finish(20);
        ticked.wake(21);

        let mut baseline = reservation(3, 10);
        baseline.wake(0);
        baseline.dispatch(0).unwrap();
        baseline.account(3, Duration::from_nanos(3)).unwrap();
        baseline.wake(20);
        baseline.account(20, Duration::from_nanos(17)).unwrap();
        baseline.finish(20);
        baseline.wake(21);

        assert_eq!(ticked.deadline(), Some(30));
        assert_eq!(ticked.deadline(), baseline.deadline());
    }

    #[test]
    fn admission_handles_pairwise_coprime_periods_without_overflow() {
        let mut admissions = CpuAdmissions::new(LogicalCpuId::new(0));
        let p = profile(0);
        let periods = [
            1_000_000_007u64,
            1_000_000_009,
            1_000_000_021,
            1_000_000_033,
            1_000_000_087,
        ];
        for (index, period) in periods.into_iter().enumerate() {
            let params = ReservationParams::new(
                Duration::from_millis(1),
                Duration::from_nanos(period),
                Duration::from_nanos(period),
            )
            .unwrap();
            admissions
                .admit(id(index as u64), params, ServiceClaim::Firm, p)
                .unwrap();
        }
        assert_eq!(admissions.len(), 5);
        // The exact check still rejects going over the ceiling.
        assert_eq!(
            admissions.admit(id(99), nanos(8, 10), ServiceClaim::Firm, p),
            Err(ReservationError::Oversubscribed)
        );
    }

    #[test]
    fn admission_instance_ids_are_monotonic_across_readmit_and_tables() {
        let p = profile(0);
        let params = nanos(2, 10);
        let mut admissions_a = CpuAdmissions::new(LogicalCpuId::new(0));
        assert!(admissions_a.get_admitted(id(1)).is_none());

        admissions_a
            .admit(id(1), params, ServiceClaim::Firm, p)
            .unwrap();
        let (first_id, _) = admissions_a.get_admitted(id(1)).unwrap();

        // Failed admissions leave the existing instance identifier intact.
        assert_eq!(
            admissions_a.admit(id(1), params, ServiceClaim::Firm, p),
            Err(ReservationError::DuplicateReservation(id(1)))
        );
        assert_eq!(
            admissions_a.admit(id(2), params, ServiceClaim::Soft, p),
            Err(ReservationError::SoftClaimNotAdmitted)
        );
        assert_eq!(admissions_a.get_admitted(id(1)).unwrap().0, first_id);

        // Removal clears the entry; identical re-admission gets a fresh ID.
        admissions_a.remove(id(1)).unwrap();
        assert!(admissions_a.get_admitted(id(1)).is_none());
        admissions_a
            .admit(id(1), params, ServiceClaim::Firm, p)
            .unwrap();
        let (second_id, _) = admissions_a.get_admitted(id(1)).unwrap();
        assert!(second_id > first_id);

        // A separate table with identical settings gets another distinct ID.
        let mut admissions_b = CpuAdmissions::new(LogicalCpuId::new(0));
        admissions_b
            .admit(id(1), params, ServiceClaim::Firm, p)
            .unwrap();
        let (third_id, _) = admissions_b.get_admitted(id(1)).unwrap();
        assert!(third_id > second_id);
    }
}
