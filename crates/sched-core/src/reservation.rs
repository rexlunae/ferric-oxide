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
//! Yield keeps `q` and `d`; block keeps `q` and `d` but is not eligible until
//! the next wake, including a block recorded after budget exhaustion. Work
//! done and queue empty becomes inactive while its period is still open: the
//! remaining `q` and `d` are preserved so a wake before `d` resumes the same
//! cycle, and only a cycle past `d` starts fresh with `q = Q` and
//! `d = release + D`. Budget arithmetic uses checked admission values and
//! saturating runtime arithmetic.
//!
//! [`CpuAdmissions`] enforces the per-CPU initial ceiling `sum(Q/P) <= 0.80`
//! exactly with rational arithmetic, rejects duplicate ownership, soft-only
//! claims, wrong CPUs, parameter overflow and table saturation with typed
//! [`ReservationError`] values, and selects the eligible reservation with the
//! earliest absolute deadline for EDF. [`ServiceClaim`] records the service
//! claim: `Soft` never admits a reservation, `Firm` is admitted under the
//! declared profile, and `Hard` is only kept when the profile carries
//! [`HardClaimSupport::Established`]; otherwise it is downgraded to `Firm`.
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
//! reservation.tick(1_000_000);
//! assert_eq!(reservation.remaining(), Duration::from_micros(200));
//! ```

use alloc::collections::BTreeMap;
use core::{fmt, time::Duration};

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
    eligible_since: Option<u128>,
    stats: ReservationStats,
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
            eligible_since: None,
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

    /// Returns the absolute deadline `d` while a cycle is active.
    ///
    /// While `Active` or `Running`, a one-shot replenishment event belongs at
    /// `d`; while `Throttled`, the budget-expiry event remains armed at `d`
    /// even when this is the only runnable entity. Returns `None` when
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
    /// cycle finished before its deadline and `now < d`, keeping its remaining
    /// budget and deadline; a preserved cycle with no remaining budget resumes
    /// as `Throttled` until `d`. Otherwise it starts a fresh cycle: `q = Q`
    /// and `d = now + D`. If the reservation is already active with backlog,
    /// or is running or throttled, the wake joins the current cycle without
    /// resetting budget or moving `d` earlier. A blocked reservation joins its
    /// preserved cycle; if its budget was already exhausted, an early wake
    /// before `d` becomes `Throttled` with pending work until replenishment
    /// rather than `Active`. If its deadline passed while blocked,
    /// replenishment made it inactive first, so this starts a new cycle.
    pub fn wake(&mut self, now: u128) {
        self.service_deadlines(now, true);
        match self.state {
            ReservationState::Inactive => {
                if self.deadline != 0 && now < self.deadline {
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
                    self.state = ReservationState::Active;
                    self.remaining = self.params.budget_nanos;
                    self.deadline = now.saturating_add(u128::from(self.params.deadline_nanos));
                    self.eligible_since = Some(now);
                    self.add_requested(1);
                }
            }
            ReservationState::Active => {
                if !self.pending {
                    self.pending = true;
                    self.eligible_since = Some(now);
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
        Ok(())
    }

    /// Charges `elapsed` measured execution at `now`.
    ///
    /// Due replenishment at or before `now` is serviced before charging, so a
    /// nonpreemptible poll that crosses `d` is charged against the renewed
    /// cycle and then throttled. The whole elapsed interval is charged;
    /// execution beyond the remaining budget is recorded as overrun. When the
    /// remaining budget reaches zero with pending work, the reservation is
    /// throttled until replenishment at `d`.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] unless the reservation is
    /// `Running`.
    pub fn account(&mut self, now: u128, elapsed: Duration) -> Result<(), ReservationError> {
        if self.state != ReservationState::Running {
            return Err(ReservationError::NotRunning(self.state));
        }
        self.service_deadlines(now, true);
        self.stats.consumed = self.stats.consumed.saturating_add(elapsed);
        let elapsed_nanos = elapsed.as_nanos();
        let available = u128::from(self.remaining);
        if elapsed_nanos >= available {
            let overrun = duration_from_nanos(elapsed_nanos - available);
            self.remaining = 0;
            if overrun > self.stats.max_overrun {
                self.stats.max_overrun = overrun;
            }
        } else {
            self.remaining -= elapsed_nanos as u64;
        }
        if self.remaining == 0 {
            self.eligible_since = None;
            if self.pending {
                self.state = ReservationState::Throttled;
            } else {
                self.state = ReservationState::Inactive;
                self.deadline = 0;
            }
        }
        Ok(())
    }

    /// Ends a running slice with an explicit yield at `now`.
    ///
    /// Yield consumes no extra budget, does not reset `q` and does not move
    /// `d`; the reservation becomes `Active` again with the same deadline.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] unless the reservation is
    /// `Running`.
    pub fn yield_now(&mut self, now: u128) -> Result<(), ReservationError> {
        if self.state != ReservationState::Running {
            return Err(ReservationError::NotRunning(self.state));
        }
        self.service_deadlines(now, true);
        self.state = ReservationState::Active;
        self.eligible_since = Some(now);
        Ok(())
    }

    /// Ends a running slice by blocking or waiting on I/O at `now`.
    ///
    /// A block recorded while already `Throttled` is accepted so an I/O wait
    /// that consumed the last of the budget is not lost: the reservation stops
    /// being pending and cannot become runnable at replenishment until an
    /// explicit wake. The remaining budget `q` and deadline `d` are preserved,
    /// but the reservation is no longer eligible until it wakes. If
    /// replenishment at `d` finds no pending work, the reservation becomes
    /// `Inactive` so a later release starts a fresh cycle.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::NotRunning`] unless the reservation is
    /// `Running` or `Throttled`.
    pub fn block(&mut self, now: u128) -> Result<(), ReservationError> {
        if !matches!(
            self.state,
            ReservationState::Running | ReservationState::Throttled
        ) {
            return Err(ReservationError::NotRunning(self.state));
        }
        self.service_deadlines(now, true);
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
    /// inactive; completion exactly at `d` is on time.
    pub fn finish(&mut self, now: u128) {
        self.service_deadlines(now, false);
        if self.state == ReservationState::Inactive {
            return;
        }
        self.state = ReservationState::Inactive;
        self.pending = false;
        self.eligible_since = None;
        if self.deadline <= now {
            self.remaining = 0;
            self.deadline = 0;
        }
    }

    /// Services deadline replenishment or budget expiry through `now`.
    ///
    /// This is the single one-shot event hook for the reservation. Missed
    /// replenishments are counted and healed to the last boundary at or before
    /// `now` rather than queued; the next deadline is the first boundary after
    /// `now`.
    pub fn tick(&mut self, now: u128) {
        self.service_deadlines(now, true);
    }

    fn add_requested(&mut self, cycles: u128) {
        let total = u128::from(self.params.budget_nanos).saturating_mul(cycles);
        self.stats.requested = self
            .stats
            .requested
            .saturating_add(duration_from_nanos(total));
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
            return;
        }
        let due = if inclusive {
            now >= self.deadline
        } else {
            now > self.deadline
        };
        if !due {
            return;
        }
        if !self.pending {
            self.state = ReservationState::Inactive;
            self.remaining = 0;
            self.eligible_since = None;
            self.deadline = 0;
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
        let lateness = duration_from_nanos(now.saturating_sub(first_deadline));
        if lateness > self.stats.max_lateness {
            self.stats.max_lateness = lateness;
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
        self.remaining = self.params.budget_nanos;
        self.deadline = next_deadline;
        if self.state != ReservationState::Running {
            self.state = ReservationState::Active;
            self.eligible_since = Some(last_boundary);
        }
    }
}

/// Per-CPU admission table and EDF selection over pinned reservations.
#[derive(Debug)]
pub struct CpuAdmissions {
    cpu: LogicalCpuId,
    reservations: BTreeMap<ReservationId, Reservation>,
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
    /// reservation id, a soft service claim, a full table, overflowing
    /// admission arithmetic and any request that would make `sum(Q/P) > 0.80`
    /// for this CPU. The ceiling leaves explicit room for kernel/IRQ work and
    /// best-effort progress.
    ///
    /// # Errors
    ///
    /// Returns [`ReservationError::WrongCpu`],
    /// [`ReservationError::DuplicateReservation`],
    /// [`ReservationError::TableFull`],
    /// [`ReservationError::SoftClaimNotAdmitted`],
    /// [`ReservationError::ParameterOverflow`] or
    /// [`ReservationError::Oversubscribed`].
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
        let mut total = Fraction::ZERO;
        for existing in self.reservations.values() {
            let ratio = Fraction::new(
                u128::from(existing.params.budget_nanos),
                u128::from(existing.params.period_nanos),
            );
            total = total
                .checked_add(ratio)
                .ok_or(ReservationError::ParameterOverflow)?;
        }
        let candidate = Fraction::new(
            u128::from(params.budget_nanos),
            u128::from(params.period_nanos),
        );
        total = total
            .checked_add(candidate)
            .ok_or(ReservationError::ParameterOverflow)?;
        if !total
            .le_ratio(UTILIZATION_NUMERATOR, UTILIZATION_DENOMINATOR)
            .ok_or(ReservationError::ParameterOverflow)?
        {
            return Err(ReservationError::Oversubscribed);
        }
        self.reservations.insert(id, reservation);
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
            .ok_or(ReservationError::UnknownReservation(id))
    }

    /// Returns the admitted reservation with `id`.
    pub fn get(&self, id: ReservationId) -> Option<&Reservation> {
        self.reservations.get(&id)
    }

    /// Returns the admitted reservation with `id` for state-machine events.
    pub fn get_mut(&mut self, id: ReservationId) -> Option<&mut Reservation> {
        self.reservations.get_mut(&id)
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
            .filter(|(_, reservation)| reservation.is_eligible())
            .min_by_key(|(id, reservation)| (reservation.deadline().unwrap_or(u128::MAX), id.get()))
            .map(|(id, _)| *id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Fraction {
    numerator: u128,
    denominator: u128,
}

impl Fraction {
    const ZERO: Self = Self {
        numerator: 0,
        denominator: 1,
    };

    fn new(numerator: u128, denominator: u128) -> Self {
        let divisor = gcd(numerator, denominator);
        Self {
            numerator: numerator / divisor,
            denominator: denominator / divisor,
        }
    }

    fn checked_add(self, other: Self) -> Option<Self> {
        let common = gcd(self.denominator, other.denominator);
        let left = other.denominator / common;
        let right = self.denominator / common;
        let numerator = self
            .numerator
            .checked_mul(left)?
            .checked_add(other.numerator.checked_mul(right)?)?;
        let denominator = self.denominator.checked_mul(left)?;
        Some(Self::new(numerator, denominator))
    }

    fn le_ratio(self, numerator: u128, denominator: u128) -> Option<bool> {
        let lhs = self.numerator.checked_mul(denominator)?;
        let rhs = self.denominator.checked_mul(numerator)?;
        Some(lhs <= rhs)
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    if a == 0 { 1 } else { a }
}

fn nanos_u64(value: Duration) -> Result<u64, ReservationError> {
    u64::try_from(value.as_nanos()).map_err(|_| ReservationError::ParameterOverflow)
}

fn duration_from_nanos(nanos: u128) -> Duration {
    Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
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
        assert_eq!(
            reservation.account(4, Duration::from_nanos(1)),
            Err(ReservationError::NotRunning(ReservationState::Throttled))
        );

        reservation.tick(9);
        assert_eq!(reservation.state(), ReservationState::Throttled);
        assert_eq!(reservation.remaining(), Duration::ZERO);

        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(20));
        assert!(reservation.is_eligible());
        assert_eq!(reservation.stats().deadline_misses(), 1);
        assert_eq!(reservation.stats().missed_replenishments(), 0);

        reservation.dispatch(10).unwrap();
        reservation.account(11, Duration::from_nanos(1)).unwrap();
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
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
        assert_eq!(reservation.stats().max_overrun(), Duration::from_nanos(9));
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

        reservation.wake(6);
        assert!(reservation.is_eligible());
        assert_eq!(reservation.remaining(), Duration::from_nanos(2));
        assert_eq!(reservation.deadline(), Some(10));
        reservation.dispatch(6).unwrap();
        reservation.block(7).unwrap();

        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        assert_eq!(reservation.remaining(), Duration::ZERO);
        assert_eq!(reservation.deadline(), None);

        // A release after the blocked cycle becomes inactive starts fresh with
        // Q and a new deadline instead of amplifying budget.
        reservation.wake(12);
        assert_eq!(reservation.state(), ReservationState::Active);
        assert_eq!(reservation.remaining(), Duration::from_nanos(3));
        assert_eq!(reservation.deadline(), Some(22));
    }

    #[test]
    fn repeated_block_wake_io_cannot_amplify_budget() {
        let mut reservation = reservation(4, 10);
        reservation.wake(0);
        reservation.dispatch(0).unwrap();
        reservation.account(1, Duration::from_nanos(1)).unwrap();
        reservation.block(1).unwrap();
        for now in [2, 3, 4] {
            reservation.wake(now);
            assert!(reservation.remaining() <= Duration::from_nanos(4));
            assert_eq!(reservation.remaining(), Duration::from_nanos(3));
            assert_eq!(reservation.deadline(), Some(10));
            reservation.dispatch(now).unwrap();
            reservation.block(now).unwrap();
        }
        reservation.tick(10);
        assert_eq!(reservation.state(), ReservationState::Inactive);
        reservation.wake(11);
        assert_eq!(reservation.remaining(), Duration::from_nanos(4));
        assert_eq!(reservation.deadline(), Some(21));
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
}
