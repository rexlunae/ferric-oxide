//! Host-testable priority and bandwidth inheritance protocol for RT-accessed
//! locks and scheme request queues.
//!
//! This module implements the next host-testable slice of Phase S S8
//! ([#190](https://github.com/rexlunae/ferric-oxide/issues/190)), building on
//! [`crate::reservation`] (partitioned EDF/CBS reservations) and reusing
//! [`OwnerId`] and [`AmbientContext`] from [`crate::propagation`].
//!
//! ## Model overview
//!
//! An [`InheritanceRegistry`] tracks explicit serving-thread principals keyed
//! by [`OwnerId`], each pinned to a [`LogicalCpuId`] with a declared
//! pre-donation [`AmbientContext`]. When a waiter holding an effective admitted
//! reservation blocks on a [`WaitTarget`] (an RT-accessed lock or a scheme
//! request queue) owned by a specific `serving_owner: OwnerId`,
//! [`InheritanceRegistry::donate`] boosts that exact serving thread rather than
//! an unrelated server pool.
//!
//! ## Deterministic multi-donor resolution rule
//!
//! For any registered owner `u`, [`InheritanceRegistry::effective_context`]
//! considers `u`'s own [`AmbientContext::Reservation`] (if any) together with
//! every reservation reachable through `u`'s active incoming donation subtree.
//! Candidates are ordered by the strict total key
//! `(eligibility_tier, absolute_deadline, relative_deadline, reservation_id)`
//! where smaller values win:
//!
//! 1. **Eligibility tier:**
//!    - `0`: eligible (`Active` or `Running` with pending work and `remaining > 0`),
//!    - `1`: `Active` or `Running` with `remaining > 0` but not currently pending
//!      (blocked with budget),
//!    - `2`: budget exhausted (`Throttled`, or `Active`/`Running` with
//!      `remaining == 0`, waiting for replenishment),
//!    - `3`: `Inactive` (no active cycle).
//! 2. **Earliest absolute replenishment deadline `d`** (`u128::MAX` when `Inactive`).
//! 3. **Shorter relative deadline `D` (period `P`)** on equal absolute deadlines.
//! 4. **Lowest [`ReservationId`]** for deterministic tie-breaking matching
//!    [`CpuAdmissions::select`].
//!
//! Any admitted reservation outranks [`AmbientContext::BestEffort`]. A lower-
//! urgency waiter never demotes a serving owner whose own ambient reservation
//! outranks the waiter; if the serving owner's ambient reservation throttles,
//! bandwidth inheritance falls back to the highest-priority eligible donor.
//!
//! ## Bounds, restoration and fail-closed concurrency
//!
//! - **Explicit bounds:** [`InheritanceLimits`] caps transitive chain depth at
//!   most [`MAX_DONATION_DEPTH`] and direct concurrent donors per serving owner
//!   at most [`MAX_DONORS_PER_OWNER`], while total simultaneous active
//!   donations are bounded by [`MAX_ACTIVE_DONATIONS`]. Because every owner has
//!   at most one outgoing wait edge and cycles are rejected, the wait-for graph
//!   is a forest of in-trees of bounded height and size.
//! - **Exactly-once restoration:** [`InheritanceRegistry::restore`],
//!   [`InheritanceRegistry::release_target`] and
//!   [`InheritanceRegistry::owner_died`] restore every donation exactly once on
//!   unlock/release, cancellation, timeout or owner death, returning the
//!   serving owner to its next donor or pre-donation [`AmbientContext`].
//!   Restored donation identifiers are tracked in a bounded history of
//!   [`MAX_RESTORED_HISTORY`] entries plus monotonic [`DonationId`] bounds so
//!   double-restores are permanently rejected with
//!   [`InheritanceError::AlreadyRestored`] without corrupting owner state.
//! - **Fail-closed concurrency and charge conservation:** Every reservation
//!   belongs to at most one registered owner and is pinned to one
//!   [`LogicalCpuId`]; every owner can block on at most one outgoing wait edge
//!   at a time; blocked owners cannot charge execution. Cross-CPU operations
//!   return [`InheritanceError::CrossCpuNotAllowed`], concurrent fan-out
//!   donations return [`InheritanceError::WaiterAlreadyBlocked`], and duplicate
//!   reservation ownership returns
//!   [`InheritanceError::ReservationAlreadyOwned`]. Execution charged through
//!   [`InheritanceRegistry::charge_owner`] debits the single winning
//!   reservation once via [`ReservationHandle::account`] and records the slice
//!   only on the direct incoming donation edge delivering the boost.
//!
//! ## Scope and limits
//!
//! This module is `no_std`, `#![forbid(unsafe_code)]`, and sits behind the
//! crate's optional `alloc` feature alongside [`crate::reservation`] and
//! [`crate::propagation`]. It is host-tested and not yet wired into kernel
//! locks, scheme queues, context switching or user-scheme ABIs.
//!
//! # Examples
//!
//! ```
//! use core::time::Duration;
//! use ferric_sched_core::{
//!     CoreClass, CpuAdmissions, EffectiveContext, HardClaimSupport, InheritanceRegistry,
//!     LogicalCpuId, OwnerId, ReservationId, ReservationParams, ReservationProfile, ResourceId,
//!     RestoreReason, ServiceClaim, TopologyEpoch, WaitTarget,
//! };
//!
//! let cpu0 = LogicalCpuId::new(0);
//! let res_id = ReservationId::new(1);
//! let waiter = OwnerId::new(10);
//! let server = OwnerId::new(20);
//! let lock = WaitTarget::Lock(ResourceId::new(1));
//!
//! let params = ReservationParams::new(
//!     Duration::from_micros(200),
//!     Duration::from_millis(1),
//!     Duration::from_millis(1),
//! )
//! .expect("valid CBS parameters");
//! let profile = ReservationProfile::new(
//!     cpu0,
//!     CoreClass::Performance,
//!     TopologyEpoch::new(1),
//!     HardClaimSupport::NotEstablished,
//! );
//!
//! let mut admissions = CpuAdmissions::new(cpu0);
//! admissions
//!     .admit(res_id, params, ServiceClaim::Firm, profile)
//!     .expect("firm reservation admits");
//! {
//!     let mut handle = admissions.get_mut(res_id).expect("admitted reservation");
//!     handle.wake(0);
//!     handle.dispatch(0).expect("reservation dispatches");
//! }
//!
//! let mut registry = InheritanceRegistry::new();
//! registry
//!     .register_reservation_owner(&admissions, waiter, cpu0, res_id)
//!     .expect("waiter registers");
//! registry
//!     .register_best_effort(server, cpu0)
//!     .expect("server registers");
//!
//! let token = registry
//!     .donate(&admissions, waiter, server, lock, cpu0)
//!     .expect("waiter donates reservation to explicit serving owner");
//! assert_eq!(
//!     registry.effective_context(&admissions, server),
//!     Ok(EffectiveContext::Donated {
//!         reservation: res_id,
//!         origin_owner: waiter,
//!         direct_donor: waiter,
//!         via_donation: token.id(),
//!         depth: 1,
//!     })
//! );
//!
//! let charge = registry
//!     .charge_owner(&mut admissions, server, cpu0, 50_000, Duration::from_micros(50))
//!     .expect("server charges donated reservation");
//! assert_eq!(charge.reservation(), res_id);
//!
//! let receipt = registry
//!     .restore(&token, RestoreReason::Released)
//!     .expect("unlock restores donation once");
//! assert_eq!(receipt.charged(), Duration::from_micros(50));
//! assert_eq!(
//!     registry.effective_context(&admissions, server),
//!     Ok(EffectiveContext::BestEffort)
//! );
//! ```

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::{
    fmt,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

// Monotonic per-instance registry identity shared across all
// InheritanceRegistry instances. Exhaustion is permanent so live or stale
// tokens can never collide across registries.
static NEXT_REGISTRY_ID: AtomicU64 = AtomicU64::new(1);

use crate::propagation::{AmbientContext, OwnerId};
use crate::reservation::{
    CpuAdmissions, Reservation, ReservationError, ReservationHandle, ReservationId,
    ReservationParams, ReservationProfile, ReservationState, ServiceClaim,
};
use crate::topology::LogicalCpuId;

/// Hard maximum transitive donation chain depth (waiter hops to terminal owner).
pub const MAX_DONATION_DEPTH: usize = 8;

/// Hard maximum direct concurrent donors targeting any single serving owner.
pub const MAX_DONORS_PER_OWNER: usize = 16;

/// Hard maximum total simultaneous active donations in one [`InheritanceRegistry`].
pub const MAX_ACTIVE_DONATIONS: usize = 256;

/// Maximum recently restored donations retained with their [`RestoreReason`].
///
/// Evicted restored donations remain permanently rejected via monotonic
/// [`DonationId`] bounds so double-restores never succeed even after eviction.
pub const MAX_RESTORED_HISTORY: usize = 256;

/// Configured bounds on donation chain depth and concurrent donors per owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InheritanceLimits {
    max_depth: usize,
    max_donors_per_owner: usize,
}

impl InheritanceLimits {
    /// Default limits matching [`MAX_DONATION_DEPTH`] and [`MAX_DONORS_PER_OWNER`].
    pub const DEFAULT: Self = Self {
        max_depth: MAX_DONATION_DEPTH,
        max_donors_per_owner: MAX_DONORS_PER_OWNER,
    };

    /// Creates validated limits within `1..=MAX_DONATION_DEPTH` and
    /// `1..=MAX_DONORS_PER_OWNER`.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::InvalidLimits`] if either bound is zero or
    /// exceeds its hard ceiling.
    pub fn new(max_depth: usize, max_donors_per_owner: usize) -> Result<Self, InheritanceError> {
        if max_depth == 0
            || max_depth > MAX_DONATION_DEPTH
            || max_donors_per_owner == 0
            || max_donors_per_owner > MAX_DONORS_PER_OWNER
        {
            return Err(InheritanceError::InvalidLimits {
                max_depth,
                max_donors_per_owner,
            });
        }
        Ok(Self {
            max_depth,
            max_donors_per_owner,
        })
    }

    /// Returns the configured maximum transitive donation chain depth.
    #[must_use]
    pub const fn max_depth(self) -> usize {
        self.max_depth
    }

    /// Returns the configured maximum direct concurrent donors per serving owner.
    #[must_use]
    pub const fn max_donors_per_owner(self) -> usize {
        self.max_donors_per_owner
    }
}

impl Default for InheritanceLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Stable identifier of an RT-accessed lock or scheme request queue.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ResourceId(u64);

impl ResourceId {
    /// Wraps a caller-assigned resource identifier.
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the wrapped numeric identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Synchronization primitive or queue a waiter blocks on when donating authority.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum WaitTarget {
    /// An RT-accessed lock held by the named serving owner.
    Lock(ResourceId),
    /// A scheme request queue actively served by the named serving owner.
    SchemeQueue(ResourceId),
}

impl WaitTarget {
    /// Returns the underlying [`ResourceId`] of this target.
    #[must_use]
    pub const fn resource_id(self) -> ResourceId {
        match self {
            Self::Lock(id) | Self::SchemeQueue(id) => id,
        }
    }
}

/// Monotonic identifier assigned to an accepted reservation donation.
///
/// Callers cannot construct this type directly; it is minted only by
/// [`InheritanceRegistry::donate`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DonationId {
    registry_id: NonZeroU64,
    id: u64,
}

impl DonationId {
    /// Returns the numeric donation identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.id
    }
}

/// Move-only capability representing one active waiter-to-owner donation edge.
///
/// This token has no public constructor and is deliberately neither `Clone`
/// nor `Copy`, preventing forged or duplicated donation capabilities.
///
/// # Examples
///
/// Callers cannot fabricate a `DonationToken` without donating through
/// [`InheritanceRegistry::donate`]:
///
/// ```compile_fail
/// use ferric_sched_core::{DonationToken, LogicalCpuId, OwnerId, ResourceId, WaitTarget};
///
/// let _forged = DonationToken::new(
///     OwnerId::new(1),
///     OwnerId::new(2),
///     WaitTarget::Lock(ResourceId::new(1)),
///     LogicalCpuId::new(0),
/// );
/// ```
///
/// A `DonationToken` cannot be cloned to duplicate restoration authority:
///
/// ```compile_fail
/// use ferric_sched_core::DonationToken;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<DonationToken>();
/// ```
#[derive(Debug, Eq, PartialEq)]
#[must_use]
pub struct DonationToken {
    registry_id: NonZeroU64,
    id: DonationId,
    waiter: OwnerId,
    serving_owner: OwnerId,
    target: WaitTarget,
    cpu: LogicalCpuId,
}

impl DonationToken {
    /// Returns the monotonic identifier of this donation.
    #[must_use]
    pub const fn id(&self) -> DonationId {
        self.id
    }

    /// Returns the waiting principal that created this donation.
    #[must_use]
    pub const fn waiter(&self) -> OwnerId {
        self.waiter
    }

    /// Returns the explicit serving principal boosted by this donation.
    #[must_use]
    pub const fn serving_owner(&self) -> OwnerId {
        self.serving_owner
    }

    /// Returns the lock or scheme queue targeted by this donation.
    #[must_use]
    pub const fn target(&self) -> WaitTarget {
        self.target
    }

    /// Returns the pinned logical CPU on which this donation executes.
    #[must_use]
    pub const fn cpu(&self) -> LogicalCpuId {
        self.cpu
    }
}

/// Terminal reason an active donation was restored.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum RestoreReason {
    /// The serving owner unlocked the lock or released/completed the request.
    Released,
    /// The waiting principal was cancelled before acquiring the resource.
    Cancelled,
    /// The wait timed out before acquiring the resource.
    TimedOut,
    /// Either the serving owner or the waiting principal died.
    OwnerDied,
}

/// Observed lifecycle state of a [`DonationId`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DonationLifecycle {
    /// The donation is currently active.
    Active,
    /// The donation was restored exactly once; `None` indicates the detailed
    /// reason was evicted from the bounded recent-restoration cache.
    Restored(Option<RestoreReason>),
}

/// Effective scheduling context resolved for a registered serving owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EffectiveContext {
    /// Best-effort EEVDF execution with no ambient or donated reservation.
    BestEffort,
    /// Running under the owner's own ambient admitted reservation.
    Ambient(ReservationId),
    /// Boosted by an active direct (`depth == 1`) or transitive (`depth >= 2`) donation.
    Donated {
        /// Winning admitted reservation backing this boost.
        reservation: ReservationId,
        /// Original owner of `reservation`.
        origin_owner: OwnerId,
        /// Immediate waiter blocked directly on this serving owner.
        direct_donor: OwnerId,
        /// Direct incoming donation edge carrying this boost into the owner.
        via_donation: DonationId,
        /// Number of donation hops traversed from `origin_owner` to this owner.
        depth: usize,
    },
}

impl EffectiveContext {
    /// Returns the effective admitted reservation identifier, if any.
    #[must_use]
    pub const fn reservation(self) -> Option<ReservationId> {
        match self {
            Self::BestEffort => None,
            Self::Ambient(id)
            | Self::Donated {
                reservation: id, ..
            } => Some(id),
        }
    }

    /// Returns whether this effective context comes from a donation.
    #[must_use]
    pub const fn is_donated(self) -> bool {
        matches!(self, Self::Donated { .. })
    }
}

/// Summary returned exactly once when a donation is restored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RestorationReceipt {
    donation: DonationId,
    waiter: OwnerId,
    serving_owner: OwnerId,
    target: WaitTarget,
    reason: RestoreReason,
    charged: Duration,
}

impl RestorationReceipt {
    /// Returns the restored donation identifier.
    #[must_use]
    pub const fn donation(self) -> DonationId {
        self.donation
    }

    /// Returns the waiter principal of the restored donation.
    #[must_use]
    pub const fn waiter(self) -> OwnerId {
        self.waiter
    }

    /// Returns the serving principal of the restored donation.
    #[must_use]
    pub const fn serving_owner(self) -> OwnerId {
        self.serving_owner
    }

    /// Returns the wait target of the restored donation.
    #[must_use]
    pub const fn target(self) -> WaitTarget {
        self.target
    }

    /// Returns the terminal restoration reason.
    #[must_use]
    pub const fn reason(self) -> RestoreReason {
        self.reason
    }

    /// Returns measured execution charged directly through this donation edge.
    #[must_use]
    pub const fn charged(self) -> Duration {
        self.charged
    }
}

/// Summary of every donation restored when an owner dies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnerDeathReceipt {
    owner: OwnerId,
    restored_incoming: Vec<RestorationReceipt>,
    restored_outgoing: Option<RestorationReceipt>,
}

impl OwnerDeathReceipt {
    /// Returns the owner that died.
    #[must_use]
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns receipts for every incoming donation into the dead serving owner.
    #[must_use]
    pub fn restored_incoming(&self) -> &[RestorationReceipt] {
        &self.restored_incoming
    }

    /// Returns the receipt for the dead owner's outgoing wait donation, if any.
    #[must_use]
    pub const fn restored_outgoing(&self) -> Option<RestorationReceipt> {
        self.restored_outgoing
    }

    /// Returns the total number of donations restored by this owner death.
    #[must_use]
    pub fn total_restored(&self) -> usize {
        self.restored_incoming.len() + usize::from(self.restored_outgoing.is_some())
    }
}

/// Summary of one execution charge attributed through [`InheritanceRegistry::charge_owner`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChargeReceipt {
    serving_owner: OwnerId,
    reservation: ReservationId,
    via_donation: Option<DonationId>,
    elapsed: Duration,
}

impl ChargeReceipt {
    /// Returns the serving owner whose execution was charged.
    #[must_use]
    pub const fn serving_owner(self) -> OwnerId {
        self.serving_owner
    }

    /// Returns the single admitted reservation that was charged.
    #[must_use]
    pub const fn reservation(self) -> ReservationId {
        self.reservation
    }

    /// Returns the direct incoming donation credited, or `None` for an ambient charge.
    #[must_use]
    pub const fn via_donation(self) -> Option<DonationId> {
        self.via_donation
    }

    /// Returns the elapsed duration charged.
    #[must_use]
    pub const fn elapsed(self) -> Duration {
        self.elapsed
    }
}

/// Why a priority/bandwidth-inheritance operation was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum InheritanceError {
    /// Configured depth or donor-count limits were zero or exceeded hard caps.
    InvalidLimits {
        /// Requested maximum chain depth.
        max_depth: usize,
        /// Requested maximum direct donors per serving owner.
        max_donors_per_owner: usize,
    },
    /// An owner with this identifier is already registered.
    OwnerAlreadyRegistered(OwnerId),
    /// No owner with this identifier is registered.
    UnknownOwner(OwnerId),
    /// The referenced owner has died and cannot participate in further operations.
    OwnerDead(OwnerId),
    /// The owner still participates in active donations and cannot be unregistered yet.
    OwnerHasActiveDonations {
        /// Owner that still has active donations.
        owner: OwnerId,
        /// Active incoming donations into `owner`.
        incoming: usize,
        /// Whether `owner` has an active outgoing donation.
        outgoing: bool,
    },
    /// The reservation is not admitted in the supplied [`CpuAdmissions`].
    NotAdmitted(ReservationId),
    /// The admitted reservation instance, profile, parameters or claim changed since registration.
    AdmissionChanged(ReservationId),
    /// Another registered owner already holds ambient ownership of this reservation.
    ReservationAlreadyOwned {
        /// Reservation already claimed.
        reservation: ReservationId,
        /// Existing registered owner.
        owner: OwnerId,
    },
    /// The operation crossed CPUs or mismatched the reservation/owner's pinned CPU.
    CrossCpuNotAllowed {
        /// Involved reservation, if applicable.
        reservation: Option<ReservationId>,
        /// Pinned logical CPU.
        pinned_cpu: LogicalCpuId,
        /// Conflicting logical CPU supplied by the caller or target owner.
        requested_cpu: LogicalCpuId,
    },
    /// An owner attempted to donate to itself.
    SelfDonation(OwnerId),
    /// The waiter has neither an ambient reservation nor an inherited reservation to donate.
    NoReservationToDonate(OwnerId),
    /// The waiter is already blocked on an active donation (fan-out rejected fail-closed).
    WaiterAlreadyBlocked {
        /// Waiter attempting a concurrent donation.
        waiter: OwnerId,
        /// Existing active outgoing donation.
        active_donation: DonationId,
        /// Serving owner the waiter is already blocked on.
        serving_owner: OwnerId,
    },
    /// The owner is currently blocked waiting on another owner and cannot charge execution.
    OwnerBlocked {
        /// Blocked owner that attempted to charge execution.
        owner: OwnerId,
        /// Active outgoing donation keeping `owner` blocked.
        active_donation: DonationId,
        /// Serving owner currently holding authority on `owner`'s behalf.
        serving_owner: OwnerId,
    },
    /// Accepting the donation would introduce a deadlock cycle in the wait-for graph.
    CycleDetected {
        /// Waiter attempting to block.
        waiter: OwnerId,
        /// Serving owner whose chain leads back to `waiter`.
        serving_owner: OwnerId,
    },
    /// Transitive chain depth would exceed the configured maximum depth.
    MaxDepthExceeded {
        /// Configured maximum chain depth.
        max: usize,
    },
    /// The serving owner already reached the configured direct-donor limit.
    MaxDonorsPerOwnerExceeded {
        /// Saturated serving owner.
        serving_owner: OwnerId,
        /// Configured maximum direct donors per owner.
        max: usize,
    },
    /// Total simultaneous active donations reached [`MAX_ACTIVE_DONATIONS`].
    MaxActiveDonationsExceeded {
        /// Hard cap on simultaneous active donations.
        max: usize,
    },
    /// The donation was already restored and cannot be restored again.
    AlreadyRestored {
        /// Donation identifier that was already restored.
        donation: DonationId,
        /// Original restoration reason, if retained in recent history.
        restored_by: Option<RestoreReason>,
    },
    /// The donation token was never issued by this registry or did not match.
    UnknownDonation(DonationId),
    /// The monotonic donation identifier space was exhausted.
    DonationIdExhausted,
    /// The serving owner currently has no ambient or donated reservation to charge.
    NoEffectiveReservation(OwnerId),
    /// The underlying CBS [`ReservationHandle`] rejected the accounting charge.
    Reservation(ReservationError),
}

impl fmt::Display for InheritanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLimits {
                max_depth,
                max_donors_per_owner,
            } => write!(
                f,
                "invalid inheritance limits (depth={max_depth}, donors={max_donors_per_owner})"
            ),
            Self::OwnerAlreadyRegistered(id) => {
                write!(f, "owner {} is already registered", id.get())
            }
            Self::UnknownOwner(id) => write!(f, "unknown owner {}", id.get()),
            Self::OwnerDead(id) => write!(f, "owner {} is dead", id.get()),
            Self::OwnerHasActiveDonations {
                owner,
                incoming,
                outgoing,
            } => write!(
                f,
                "owner {} still has active donations (incoming={incoming}, outgoing={outgoing})",
                owner.get()
            ),
            Self::NotAdmitted(id) => write!(f, "reservation {} is not admitted", id.get()),
            Self::AdmissionChanged(id) => {
                write!(f, "admission changed for reservation {}", id.get())
            }
            Self::ReservationAlreadyOwned { reservation, owner } => write!(
                f,
                "reservation {} is already owned by owner {}",
                reservation.get(),
                owner.get()
            ),
            Self::CrossCpuNotAllowed {
                reservation,
                pinned_cpu,
                requested_cpu,
            } => match reservation {
                Some(id) => write!(
                    f,
                    "reservation {} is pinned to CPU {} and cannot cross to CPU {}",
                    id.get(),
                    pinned_cpu.get(),
                    requested_cpu.get()
                ),
                None => write!(
                    f,
                    "cross-CPU operation rejected: pinned CPU {}, requested CPU {}",
                    pinned_cpu.get(),
                    requested_cpu.get()
                ),
            },
            Self::SelfDonation(owner) => {
                write!(f, "owner {} cannot donate to itself", owner.get())
            }
            Self::NoReservationToDonate(owner) => {
                write!(f, "owner {} holds no reservation to donate", owner.get())
            }
            Self::WaiterAlreadyBlocked {
                waiter,
                active_donation,
                serving_owner,
            } => write!(
                f,
                "waiter {} is already blocked on serving owner {} via donation {}",
                waiter.get(),
                serving_owner.get(),
                active_donation.get()
            ),
            Self::OwnerBlocked {
                owner,
                active_donation,
                serving_owner,
            } => write!(
                f,
                "owner {} is blocked on serving owner {} via donation {}",
                owner.get(),
                serving_owner.get(),
                active_donation.get()
            ),
            Self::CycleDetected {
                waiter,
                serving_owner,
            } => write!(
                f,
                "donation from waiter {} to serving owner {} would create a cycle",
                waiter.get(),
                serving_owner.get()
            ),
            Self::MaxDepthExceeded { max } => {
                write!(f, "donation chain depth exceeded maximum of {max}")
            }
            Self::MaxDonorsPerOwnerExceeded { serving_owner, max } => write!(
                f,
                "serving owner {} exceeded maximum concurrent donor count of {max}",
                serving_owner.get()
            ),
            Self::MaxActiveDonationsExceeded { max } => {
                write!(f, "active donation count exceeded maximum of {max}")
            }
            Self::AlreadyRestored {
                donation,
                restored_by,
            } => write!(
                f,
                "donation {} was already restored ({restored_by:?})",
                donation.get()
            ),
            Self::UnknownDonation(id) => write!(f, "unknown donation {}", id.get()),
            Self::DonationIdExhausted => f.write_str("donation identifier space exhausted"),
            Self::NoEffectiveReservation(owner) => {
                write!(f, "owner {} has no effective reservation", owner.get())
            }
            Self::Reservation(err) => write!(f, "reservation accounting failed: {err}"),
        }
    }
}

impl core::error::Error for InheritanceError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Reservation(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct AdmittedSnapshot {
    admission_id: NonZeroU64,
    profile: ReservationProfile,
    params: ReservationParams,
    service_claim: ServiceClaim,
}

#[derive(Debug)]
struct OwnerRecord {
    cpu: LogicalCpuId,
    ambient: AmbientContext,
    ambient_snapshot: Option<AdmittedSnapshot>,
    alive: bool,
    incoming: Vec<DonationId>,
    blocked_on: Option<DonationId>,
}

#[derive(Clone, Copy, Debug)]
struct ActiveDonation {
    id: DonationId,
    waiter: OwnerId,
    serving_owner: OwnerId,
    target: WaitTarget,
    cpu: LogicalCpuId,
    charged: Duration,
}

impl ActiveDonation {
    fn matches_token(&self, token: &DonationToken) -> bool {
        self.id == token.id
            && token.id.registry_id == token.registry_id
            && self.waiter == token.waiter
            && self.serving_owner == token.serving_owner
            && self.target == token.target
            && self.cpu == token.cpu
    }
}

#[derive(Clone, Copy, Debug)]
struct RestoredRecord {
    receipt: RestorationReceipt,
    cpu: LogicalCpuId,
}

impl RestoredRecord {
    fn matches_token(&self, token: &DonationToken) -> bool {
        self.receipt.donation == token.id
            && token.id.registry_id == token.registry_id
            && self.receipt.waiter == token.waiter
            && self.receipt.serving_owner == token.serving_owner
            && self.receipt.target == token.target
            && self.cpu == token.cpu
    }
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    rank: (u8, u128, u64, u64),
    reservation: ReservationId,
    origin_owner: OwnerId,
    direct_donor: Option<OwnerId>,
    via_donation: Option<DonationId>,
    depth: usize,
}

// Strict total order: smaller tuple wins.
fn reservation_rank(id: ReservationId, reservation: &Reservation) -> (u8, u128, u64, u64) {
    let tier = if reservation.is_eligible() {
        0
    } else {
        match reservation.state() {
            ReservationState::Active | ReservationState::Running
                if !reservation.remaining().is_zero() =>
            {
                1
            }
            ReservationState::Active | ReservationState::Running | ReservationState::Throttled => 2,
            ReservationState::Inactive => 3,
        }
    };
    let abs_deadline = reservation.deadline().unwrap_or(u128::MAX);
    let rel_deadline_nanos =
        u64::try_from(reservation.params().deadline().as_nanos()).unwrap_or(u64::MAX);
    (tier, abs_deadline, rel_deadline_nanos, id.get())
}

/// Explicit serving-owner registry enforcing priority/bandwidth inheritance.
///
/// Keyed by [`OwnerId`], this registry binds each serving thread to its pinned
/// CPU and pre-donation [`AmbientContext`], mediates bounded waiter-to-owner
/// donations for locks and scheme request queues, resolves competing donors
/// deterministically, attributes execution charges through
/// [`ReservationHandle::account`], and guarantees exactly-once restoration.
#[derive(Debug)]
pub struct InheritanceRegistry {
    registry_id: Option<NonZeroU64>,
    limits: InheritanceLimits,
    owners: BTreeMap<OwnerId, OwnerRecord>,
    reservation_owners: BTreeMap<(LogicalCpuId, ReservationId), OwnerId>,
    active_donations: BTreeMap<DonationId, ActiveDonation>,
    restored_history: BTreeMap<DonationId, RestoredRecord>,
    next_donation_id: u64,
}

impl Default for InheritanceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl InheritanceRegistry {
    /// Creates an empty registry using [`InheritanceLimits::DEFAULT`].
    #[must_use]
    pub const fn new() -> Self {
        Self::with_limits(InheritanceLimits::DEFAULT)
    }

    /// Creates an empty registry with validated `limits`.
    #[must_use]
    pub const fn with_limits(limits: InheritanceLimits) -> Self {
        Self {
            registry_id: None,
            limits,
            owners: BTreeMap::new(),
            reservation_owners: BTreeMap::new(),
            active_donations: BTreeMap::new(),
            restored_history: BTreeMap::new(),
            next_donation_id: 1,
        }
    }

    /// Returns the active limits enforced by this registry.
    #[must_use]
    pub const fn limits(&self) -> InheritanceLimits {
        self.limits
    }

    /// Registers a best-effort serving owner pinned to `cpu`.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::OwnerAlreadyRegistered`] if `owner` already exists.
    pub fn register_best_effort(
        &mut self,
        owner: OwnerId,
        cpu: LogicalCpuId,
    ) -> Result<(), InheritanceError> {
        if self.owners.contains_key(&owner) {
            return Err(InheritanceError::OwnerAlreadyRegistered(owner));
        }
        self.owners.insert(
            owner,
            OwnerRecord {
                cpu,
                ambient: AmbientContext::BestEffort,
                ambient_snapshot: None,
                alive: true,
                incoming: Vec::new(),
                blocked_on: None,
            },
        );
        Ok(())
    }

    /// Registers an owner with its own admitted ambient reservation on `cpu`.
    ///
    /// # Errors
    ///
    /// Returns typed [`InheritanceError`] values for duplicate registration,
    /// cross-CPU mismatch, unadmitted reservation or duplicate ownership.
    pub fn register_reservation_owner(
        &mut self,
        admissions: &CpuAdmissions,
        owner: OwnerId,
        cpu: LogicalCpuId,
        reservation: ReservationId,
    ) -> Result<(), InheritanceError> {
        if self.owners.contains_key(&owner) {
            return Err(InheritanceError::OwnerAlreadyRegistered(owner));
        }
        let (admission_id, admitted) = admissions
            .get_admitted(reservation)
            .ok_or(InheritanceError::NotAdmitted(reservation))?;
        let pinned_cpu = admitted.profile().cpu();
        if admissions.cpu() != pinned_cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(reservation),
                pinned_cpu,
                requested_cpu: admissions.cpu(),
            });
        }
        if cpu != pinned_cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(reservation),
                pinned_cpu,
                requested_cpu: cpu,
            });
        }
        if let Some(&existing_owner) = self.reservation_owners.get(&(cpu, reservation)) {
            return Err(InheritanceError::ReservationAlreadyOwned {
                reservation,
                owner: existing_owner,
            });
        }
        let snapshot = AdmittedSnapshot {
            admission_id,
            profile: admitted.profile(),
            params: admitted.params(),
            service_claim: admitted.service_claim(),
        };
        self.reservation_owners.insert((cpu, reservation), owner);
        self.owners.insert(
            owner,
            OwnerRecord {
                cpu,
                ambient: AmbientContext::Reservation(reservation),
                ambient_snapshot: Some(snapshot),
                alive: true,
                incoming: Vec::new(),
                blocked_on: None,
            },
        );
        Ok(())
    }

    /// Removes a registered owner that has no active incoming or outgoing donations.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::UnknownOwner`] or
    /// [`InheritanceError::OwnerHasActiveDonations`].
    pub fn unregister_owner(&mut self, owner: OwnerId) -> Result<(), InheritanceError> {
        let entry = self
            .owners
            .get(&owner)
            .ok_or(InheritanceError::UnknownOwner(owner))?;
        if !entry.incoming.is_empty() || entry.blocked_on.is_some() {
            return Err(InheritanceError::OwnerHasActiveDonations {
                owner,
                incoming: entry.incoming.len(),
                outgoing: entry.blocked_on.is_some(),
            });
        }
        let removed = self
            .owners
            .remove(&owner)
            .ok_or(InheritanceError::UnknownOwner(owner))?;
        if let AmbientContext::Reservation(reservation) = removed.ambient
            && self.reservation_owners.get(&(removed.cpu, reservation)) == Some(&owner)
        {
            self.reservation_owners.remove(&(removed.cpu, reservation));
        }
        Ok(())
    }

    /// Returns the pre-donation [`AmbientContext`] of a living registered owner.
    #[must_use]
    pub fn ambient_context(&self, owner: OwnerId) -> Option<AmbientContext> {
        self.owners
            .get(&owner)
            .filter(|entry| entry.alive)
            .map(|entry| entry.ambient)
    }

    /// Returns the pinned [`LogicalCpuId`] of a registered owner.
    #[must_use]
    pub fn owner_cpu(&self, owner: OwnerId) -> Option<LogicalCpuId> {
        self.owners.get(&owner).map(|entry| entry.cpu)
    }

    /// Returns whether `owner` is registered and alive.
    #[must_use]
    pub fn is_owner_alive(&self, owner: OwnerId) -> bool {
        self.owners.get(&owner).is_some_and(|entry| entry.alive)
    }

    /// Returns the number of active direct donors targeting `serving_owner`.
    #[must_use]
    pub fn donor_count(&self, serving_owner: OwnerId) -> usize {
        self.owners
            .get(&serving_owner)
            .map_or(0, |entry| entry.incoming.len())
    }

    /// Returns total simultaneous active donations across the registry.
    #[must_use]
    pub fn active_donation_count(&self) -> usize {
        self.active_donations.len()
    }

    /// Returns the observed lifecycle state of `donation`, if known.
    #[must_use]
    pub fn donation_lifecycle(&self, donation: DonationId) -> Option<DonationLifecycle> {
        if !self.owns_registry_id(donation.registry_id) {
            return None;
        }
        if self.active_donations.contains_key(&donation) {
            Some(DonationLifecycle::Active)
        } else if let Some(record) = self.restored_history.get(&donation) {
            Some(DonationLifecycle::Restored(Some(record.receipt.reason)))
        } else if donation.id > 0 && donation.id < self.next_donation_id {
            Some(DonationLifecycle::Restored(None))
        } else {
            None
        }
    }

    /// Donates `waiter`'s effective reservation context to an explicit `serving_owner`.
    ///
    /// # Errors
    ///
    /// Returns a typed [`InheritanceError`] if either owner is unknown or dead,
    /// `waiter == serving_owner`, `waiter` holds no reservation or is already
    /// blocked, the operation crosses CPUs, the admission is missing or
    /// changed, a cycle would form, or depth/donor/total limits are exceeded.
    pub fn donate(
        &mut self,
        admissions: &CpuAdmissions,
        waiter: OwnerId,
        serving_owner: OwnerId,
        target: WaitTarget,
        cpu: LogicalCpuId,
    ) -> Result<DonationToken, InheritanceError> {
        let waiter_entry = self.living_owner(waiter)?;
        let waiter_cpu = waiter_entry.cpu;
        let waiter_ambient_res = waiter_entry.ambient.reservation();
        let waiter_blocked_on = waiter_entry.blocked_on;

        let server_entry = self.living_owner(serving_owner)?;
        let server_cpu = server_entry.cpu;
        let server_donor_count = server_entry.incoming.len();

        if waiter == serving_owner {
            return Err(InheritanceError::SelfDonation(waiter));
        }

        if let Some(active_donation) = waiter_blocked_on {
            let existing_server = self
                .active_donations
                .get(&active_donation)
                .map_or(serving_owner, |active| active.serving_owner);
            return Err(InheritanceError::WaiterAlreadyBlocked {
                waiter,
                active_donation,
                serving_owner: existing_server,
            });
        }

        if admissions.cpu() != waiter_cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: waiter_ambient_res,
                pinned_cpu: waiter_cpu,
                requested_cpu: admissions.cpu(),
            });
        }

        // Resolve waiter's effective reservation on its pinned CPU first so
        // non-RT waiters fail closed with `NoReservationToDonate` and cross-CPU
        // errors name the exact reservation being propagated.
        let effective = self.effective_context(admissions, waiter)?;
        let donated_reservation = effective
            .reservation()
            .ok_or(InheritanceError::NoReservationToDonate(waiter))?;

        if cpu != waiter_cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(donated_reservation),
                pinned_cpu: waiter_cpu,
                requested_cpu: cpu,
            });
        }
        if server_cpu != waiter_cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(donated_reservation),
                pinned_cpu: waiter_cpu,
                requested_cpu: server_cpu,
            });
        }

        // Walk downstream from `serving_owner` to detect cycles and compute
        // downstream chain distance to the terminal runnable owner.
        let mut downstream_depth = 0usize;
        let mut cursor = serving_owner;
        while let Some(donation_id) = self.owners.get(&cursor).and_then(|entry| entry.blocked_on) {
            let Some(active) = self.active_donations.get(&donation_id) else {
                break;
            };
            downstream_depth = downstream_depth.saturating_add(1);
            if active.serving_owner == waiter {
                return Err(InheritanceError::CycleDetected {
                    waiter,
                    serving_owner,
                });
            }
            cursor = active.serving_owner;
        }

        let incoming_depth = self.max_incoming_depth(waiter);
        let resulting_depth = incoming_depth
            .saturating_add(1)
            .saturating_add(downstream_depth);
        if resulting_depth > self.limits.max_depth {
            return Err(InheritanceError::MaxDepthExceeded {
                max: self.limits.max_depth,
            });
        }
        if server_donor_count >= self.limits.max_donors_per_owner {
            return Err(InheritanceError::MaxDonorsPerOwnerExceeded {
                serving_owner,
                max: self.limits.max_donors_per_owner,
            });
        }
        if self.active_donations.len() >= MAX_ACTIVE_DONATIONS {
            return Err(InheritanceError::MaxActiveDonationsExceeded {
                max: MAX_ACTIVE_DONATIONS,
            });
        }

        let id = self.allocate_donation_id()?;
        self.active_donations.insert(
            id,
            ActiveDonation {
                id,
                waiter,
                serving_owner,
                target,
                cpu: waiter_cpu,
                charged: Duration::ZERO,
            },
        );
        if let Some(entry) = self.owners.get_mut(&waiter) {
            entry.blocked_on = Some(id);
        }
        if let Some(entry) = self.owners.get_mut(&serving_owner) {
            entry.incoming.push(id);
        }

        Ok(DonationToken {
            registry_id: id.registry_id,
            id,
            waiter,
            serving_owner,
            target,
            cpu: waiter_cpu,
        })
    }

    /// Restores an active donation exactly once with `reason`.
    ///
    /// On a duplicate call for an already-restored token, returns
    /// [`InheritanceError::AlreadyRestored`] without modifying the serving
    /// owner's ambient context or other active donors.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::AlreadyRestored`] on double restore or
    /// [`InheritanceError::UnknownDonation`] if `token` does not belong to this
    /// registry.
    pub fn restore(
        &mut self,
        token: &DonationToken,
        reason: RestoreReason,
    ) -> Result<RestorationReceipt, InheritanceError> {
        if !self.owns_registry_id(token.registry_id) || token.id.registry_id != token.registry_id {
            return Err(InheritanceError::UnknownDonation(token.id));
        }
        if let Some(active) = self.active_donations.get(&token.id) {
            if !active.matches_token(token) {
                return Err(InheritanceError::UnknownDonation(token.id));
            }
            return self.restore_active_by_id(token.id, reason);
        }
        Err(self.classify_inactive_token(token))
    }

    /// Releases every active donation targeting `(serving_owner, target)` with
    /// [`RestoreReason::Released`].
    ///
    /// Donations targeting other locks or scheme queues owned by
    /// `serving_owner` remain untouched.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::UnknownOwner`] or [`InheritanceError::OwnerDead`].
    pub fn release_target(
        &mut self,
        serving_owner: OwnerId,
        target: WaitTarget,
    ) -> Result<Vec<RestorationReceipt>, InheritanceError> {
        let matching_ids: Vec<DonationId> = self
            .living_owner(serving_owner)?
            .incoming
            .iter()
            .copied()
            .filter(|id| {
                self.active_donations
                    .get(id)
                    .is_some_and(|active| active.target == target)
            })
            .collect();

        let mut receipts = Vec::with_capacity(matching_ids.len());
        for donation_id in matching_ids {
            receipts.push(self.restore_active_by_id(donation_id, RestoreReason::Released)?);
        }
        Ok(receipts)
    }

    /// Records abnormal termination of `owner`, restoring every incoming and
    /// outgoing donation involving `owner` exactly once with
    /// [`RestoreReason::OwnerDied`].
    ///
    /// Surviving waiters regain their donated reservations, surviving
    /// downstream serving owners return to their next donor or pre-donation
    /// ambient context, and `owner` is permanently marked dead.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::UnknownOwner`] or [`InheritanceError::OwnerDead`].
    pub fn owner_died(&mut self, owner: OwnerId) -> Result<OwnerDeathReceipt, InheritanceError> {
        let (owner_cpu, incoming_ids, outgoing_id, ambient_reservation) = {
            let entry = self.living_owner(owner)?;
            (
                entry.cpu,
                entry.incoming.clone(),
                entry.blocked_on,
                entry.ambient.reservation(),
            )
        };

        let mut restored_incoming = Vec::with_capacity(incoming_ids.len());
        for donation_id in incoming_ids {
            restored_incoming
                .push(self.restore_active_by_id(donation_id, RestoreReason::OwnerDied)?);
        }

        let restored_outgoing = match outgoing_id {
            Some(donation_id) => {
                Some(self.restore_active_by_id(donation_id, RestoreReason::OwnerDied)?)
            }
            None => None,
        };

        if let Some(entry) = self.owners.get_mut(&owner) {
            entry.alive = false;
            entry.ambient = AmbientContext::BestEffort;
            entry.ambient_snapshot = None;
        }
        if let Some(reservation) = ambient_reservation
            && self.reservation_owners.get(&(owner_cpu, reservation)) == Some(&owner)
        {
            self.reservation_owners.remove(&(owner_cpu, reservation));
        }

        Ok(OwnerDeathReceipt {
            owner,
            restored_incoming,
            restored_outgoing,
        })
    }

    /// Resolves the deterministic effective scheduling context of `owner`.
    ///
    /// See the [module documentation](self) for the exact multi-donor
    /// priority/deadline resolution rule.
    ///
    /// # Errors
    ///
    /// Returns [`InheritanceError::UnknownOwner`], [`InheritanceError::OwnerDead`],
    /// [`InheritanceError::CrossCpuNotAllowed`], [`InheritanceError::NotAdmitted`]
    /// or [`InheritanceError::AdmissionChanged`].
    pub fn effective_context(
        &self,
        admissions: &CpuAdmissions,
        owner: OwnerId,
    ) -> Result<EffectiveContext, InheritanceError> {
        let root = self.living_owner(owner)?;
        if admissions.cpu() != root.cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: root.ambient.reservation(),
                pinned_cpu: root.cpu,
                requested_cpu: admissions.cpu(),
            });
        }

        let mut best: Option<Candidate> = None;
        if let AmbientContext::Reservation(reservation) = root.ambient {
            let admitted = Self::verify_admission(admissions, reservation, root.ambient_snapshot)?;
            best = Some(Candidate {
                rank: reservation_rank(reservation, admitted),
                reservation,
                origin_owner: owner,
                direct_donor: None,
                via_donation: None,
                depth: 0,
            });
        }

        let mut stack: Vec<(OwnerId, OwnerId, DonationId, usize)> =
            Vec::with_capacity(root.incoming.len());
        for &donation_id in &root.incoming {
            if let Some(active) = self.active_donations.get(&donation_id) {
                stack.push((active.waiter, active.waiter, active.id, 1));
            }
        }

        while let Some((node_id, direct_donor, via_donation, depth)) = stack.pop() {
            let Some(node) = self.owners.get(&node_id) else {
                continue;
            };
            if let AmbientContext::Reservation(reservation) = node.ambient {
                let admitted =
                    Self::verify_admission(admissions, reservation, node.ambient_snapshot)?;
                let rank = reservation_rank(reservation, admitted);
                if best.is_none_or(|current| rank < current.rank) {
                    best = Some(Candidate {
                        rank,
                        reservation,
                        origin_owner: node_id,
                        direct_donor: Some(direct_donor),
                        via_donation: Some(via_donation),
                        depth,
                    });
                }
            }
            for &upstream_id in &node.incoming {
                if let Some(upstream) = self.active_donations.get(&upstream_id) {
                    stack.push((
                        upstream.waiter,
                        direct_donor,
                        via_donation,
                        depth.saturating_add(1),
                    ));
                }
            }
        }

        match best {
            None => Ok(EffectiveContext::BestEffort),
            Some(candidate) => match (candidate.direct_donor, candidate.via_donation) {
                (Some(direct_donor), Some(via_donation)) => Ok(EffectiveContext::Donated {
                    reservation: candidate.reservation,
                    origin_owner: candidate.origin_owner,
                    direct_donor,
                    via_donation,
                    depth: candidate.depth,
                }),
                _ => Ok(EffectiveContext::Ambient(candidate.reservation)),
            },
        }
    }

    /// Charges `elapsed` execution at `now` for an unblocked `serving_owner`
    /// through the winning reservation's [`ReservationHandle`].
    ///
    /// Blocked owners cannot charge execution because their effective
    /// reservation is currently held by a downstream serving owner. Charging
    /// debits the single winning reservation once and attributes the elapsed
    /// slice only to the direct incoming donation edge (if boosted) so no
    /// reservation is ever double-charged.
    ///
    /// # Errors
    ///
    /// Returns typed [`InheritanceError`] values when `serving_owner` is
    /// unknown, dead, blocked on another owner, executing on the wrong CPU, has
    /// no effective reservation, or when [`ReservationHandle::account`] fails.
    pub fn charge_owner(
        &mut self,
        admissions: &mut CpuAdmissions,
        serving_owner: OwnerId,
        cpu: LogicalCpuId,
        now: u128,
        elapsed: Duration,
    ) -> Result<ChargeReceipt, InheritanceError> {
        let (owner_cpu, owner_ambient_res, blocked_on) = {
            let entry = self.living_owner(serving_owner)?;
            (entry.cpu, entry.ambient.reservation(), entry.blocked_on)
        };
        if let Some(active_donation) = blocked_on {
            let downstream = self
                .active_donations
                .get(&active_donation)
                .map_or(serving_owner, |active| active.serving_owner);
            return Err(InheritanceError::OwnerBlocked {
                owner: serving_owner,
                active_donation,
                serving_owner: downstream,
            });
        }
        if cpu != owner_cpu {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: owner_ambient_res,
                pinned_cpu: owner_cpu,
                requested_cpu: cpu,
            });
        }

        let effective = self.effective_context(admissions, serving_owner)?;
        let (reservation, via_donation) = match effective {
            EffectiveContext::BestEffort => {
                return Err(InheritanceError::NoEffectiveReservation(serving_owner));
            }
            EffectiveContext::Ambient(reservation) => (reservation, None),
            EffectiveContext::Donated {
                reservation,
                via_donation,
                ..
            } => (reservation, Some(via_donation)),
        };

        let mut handle: ReservationHandle<'_> = admissions
            .get_mut(reservation)
            .ok_or(InheritanceError::NotAdmitted(reservation))?;
        handle
            .account(now, elapsed)
            .map_err(InheritanceError::Reservation)?;

        if let Some(donation_id) = via_donation
            && let Some(active) = self.active_donations.get_mut(&donation_id)
        {
            active.charged = active.charged.saturating_add(elapsed);
        }

        Ok(ChargeReceipt {
            serving_owner,
            reservation,
            via_donation,
            elapsed,
        })
    }

    fn living_owner(&self, owner: OwnerId) -> Result<&OwnerRecord, InheritanceError> {
        let entry = self
            .owners
            .get(&owner)
            .ok_or(InheritanceError::UnknownOwner(owner))?;
        if !entry.alive {
            return Err(InheritanceError::OwnerDead(owner));
        }
        Ok(entry)
    }

    fn verify_admission(
        admissions: &CpuAdmissions,
        reservation: ReservationId,
        snapshot: Option<AdmittedSnapshot>,
    ) -> Result<&Reservation, InheritanceError> {
        let snapshot = snapshot.ok_or(InheritanceError::NotAdmitted(reservation))?;
        if admissions.cpu() != snapshot.profile.cpu() {
            return Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(reservation),
                pinned_cpu: snapshot.profile.cpu(),
                requested_cpu: admissions.cpu(),
            });
        }
        let (admission_id, admitted) = admissions
            .get_admitted(reservation)
            .ok_or(InheritanceError::NotAdmitted(reservation))?;
        if admission_id != snapshot.admission_id
            || admitted.profile() != snapshot.profile
            || admitted.params() != snapshot.params
            || admitted.service_claim() != snapshot.service_claim
        {
            return Err(InheritanceError::AdmissionChanged(reservation));
        }
        Ok(admitted)
    }

    fn ensure_registry_id(&mut self) -> Result<NonZeroU64, InheritanceError> {
        if let Some(id) = self.registry_id {
            return Ok(id);
        }
        let raw = NEXT_REGISTRY_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| InheritanceError::DonationIdExhausted)?;
        let id = NonZeroU64::new(raw).ok_or(InheritanceError::DonationIdExhausted)?;
        self.registry_id = Some(id);
        Ok(id)
    }

    fn owns_registry_id(&self, registry_id: NonZeroU64) -> bool {
        self.registry_id == Some(registry_id)
    }

    fn allocate_donation_id(&mut self) -> Result<DonationId, InheritanceError> {
        let id = self.next_donation_id;
        let next = id
            .checked_add(1)
            .ok_or(InheritanceError::DonationIdExhausted)?;
        let registry_id = self.ensure_registry_id()?;
        self.next_donation_id = next;
        Ok(DonationId { registry_id, id })
    }

    fn max_incoming_depth(&self, root: OwnerId) -> usize {
        let mut max_depth = 0usize;
        let mut stack = Vec::new();
        stack.push((root, 0usize));
        while let Some((node_id, depth)) = stack.pop() {
            if depth > max_depth {
                max_depth = depth;
            }
            if let Some(node) = self.owners.get(&node_id) {
                for &donation_id in &node.incoming {
                    if let Some(active) = self.active_donations.get(&donation_id) {
                        stack.push((active.waiter, depth.saturating_add(1)));
                    }
                }
            }
        }
        max_depth
    }

    fn restore_active_by_id(
        &mut self,
        donation_id: DonationId,
        reason: RestoreReason,
    ) -> Result<RestorationReceipt, InheritanceError> {
        let active = self
            .active_donations
            .remove(&donation_id)
            .ok_or_else(|| self.classify_inactive_id(donation_id))?;

        if let Some(waiter_entry) = self.owners.get_mut(&active.waiter)
            && waiter_entry.blocked_on == Some(donation_id)
        {
            waiter_entry.blocked_on = None;
        }
        if let Some(server_entry) = self.owners.get_mut(&active.serving_owner) {
            server_entry.incoming.retain(|&id| id != donation_id);
        }

        let receipt = RestorationReceipt {
            donation: active.id,
            waiter: active.waiter,
            serving_owner: active.serving_owner,
            target: active.target,
            reason,
            charged: active.charged,
        };

        if self.restored_history.len() >= MAX_RESTORED_HISTORY {
            self.restored_history.pop_first();
        }
        self.restored_history.insert(
            donation_id,
            RestoredRecord {
                receipt,
                cpu: active.cpu,
            },
        );
        Ok(receipt)
    }

    fn classify_inactive_id(&self, donation: DonationId) -> InheritanceError {
        if !self.owns_registry_id(donation.registry_id) {
            return InheritanceError::UnknownDonation(donation);
        }
        if let Some(record) = self.restored_history.get(&donation) {
            InheritanceError::AlreadyRestored {
                donation,
                restored_by: Some(record.receipt.reason),
            }
        } else if donation.id > 0 && donation.id < self.next_donation_id {
            InheritanceError::AlreadyRestored {
                donation,
                restored_by: None,
            }
        } else {
            InheritanceError::UnknownDonation(donation)
        }
    }

    fn classify_inactive_token(&self, token: &DonationToken) -> InheritanceError {
        if !self.owns_registry_id(token.registry_id) || token.id.registry_id != token.registry_id {
            return InheritanceError::UnknownDonation(token.id);
        }
        if let Some(record) = self.restored_history.get(&token.id) {
            if !record.matches_token(token) {
                return InheritanceError::UnknownDonation(token.id);
            }
            InheritanceError::AlreadyRestored {
                donation: token.id,
                restored_by: Some(record.receipt.reason),
            }
        } else {
            self.classify_inactive_id(token.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reservation::{
        HardClaimSupport, ReservationParams, ReservationProfile, ServiceClaim,
    };
    use crate::topology::{CoreClass, TopologyEpoch};
    use alloc::format;
    use core::error::Error as _;

    fn profile(cpu: LogicalCpuId) -> ReservationProfile {
        ReservationProfile::new(
            cpu,
            CoreClass::Performance,
            TopologyEpoch::new(1),
            HardClaimSupport::NotEstablished,
        )
    }

    fn admit_active(
        admissions: &mut CpuAdmissions,
        id: ReservationId,
        budget_us: u64,
        period_us: u64,
        wake_at: u128,
        dispatch: bool,
    ) {
        let params = ReservationParams::new(
            Duration::from_micros(budget_us),
            Duration::from_micros(period_us),
            Duration::from_micros(period_us),
        )
        .expect("valid params");
        admissions
            .admit(id, params, ServiceClaim::Firm, profile(admissions.cpu()))
            .expect("reservation admits");
        let mut handle = admissions.get_mut(id).expect("admitted handle");
        handle.wake(wake_at);
        if dispatch {
            handle.dispatch(wake_at).expect("reservation dispatches");
        }
    }

    #[test]
    fn single_donation_boosts_serving_owner_and_restores_ambient() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let waiter = OwnerId::new(10);
        let server = OwnerId::new(20);
        let lock = WaitTarget::Lock(ResourceId::new(100));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 200, 1_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        assert_eq!(registry.limits(), InheritanceLimits::DEFAULT);
        registry
            .register_reservation_owner(&admissions, waiter, cpu0, r1)
            .expect("waiter registers");
        registry
            .register_best_effort(server, cpu0)
            .expect("server registers");
        assert_eq!(registry.owner_cpu(server), Some(cpu0));
        assert!(registry.is_owner_alive(server));
        assert_eq!(
            registry.ambient_context(server),
            Some(AmbientContext::BestEffort)
        );
        assert_eq!(
            registry.ambient_context(waiter),
            Some(AmbientContext::Reservation(r1))
        );

        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(
            registry.effective_context(&admissions, waiter),
            Ok(EffectiveContext::Ambient(r1))
        );

        let token = registry
            .donate(&admissions, waiter, server, lock, cpu0)
            .expect("donation succeeds");
        assert_eq!(token.waiter(), waiter);
        assert_eq!(token.serving_owner(), server);
        assert_eq!(token.target(), lock);
        assert_eq!(token.cpu(), cpu0);
        assert_eq!(registry.donor_count(server), 1);
        assert_eq!(registry.active_donation_count(), 1);
        assert_eq!(
            registry.donation_lifecycle(token.id()),
            Some(DonationLifecycle::Active)
        );
        let effective = registry
            .effective_context(&admissions, server)
            .expect("effective context");
        assert!(effective.is_donated());
        assert_eq!(effective.reservation(), Some(r1));
        assert_eq!(
            effective,
            EffectiveContext::Donated {
                reservation: r1,
                origin_owner: waiter,
                direct_donor: waiter,
                via_donation: token.id(),
                depth: 1,
            }
        );

        // Waiter cannot charge while blocked on the server.
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                waiter,
                cpu0,
                50_000,
                Duration::from_micros(50),
            ),
            Err(InheritanceError::OwnerBlocked {
                owner: waiter,
                active_donation: token.id(),
                serving_owner: server,
            })
        );

        // Unregistering while participating in an active donation is rejected.
        assert_eq!(
            registry.unregister_owner(server),
            Err(InheritanceError::OwnerHasActiveDonations {
                owner: server,
                incoming: 1,
                outgoing: false,
            })
        );
        assert_eq!(
            registry.unregister_owner(waiter),
            Err(InheritanceError::OwnerHasActiveDonations {
                owner: waiter,
                incoming: 0,
                outgoing: true,
            })
        );

        // Server charges once against the donated reservation.
        let charge = registry
            .charge_owner(
                &mut admissions,
                server,
                cpu0,
                80_000,
                Duration::from_micros(80),
            )
            .expect("server charges donated reservation");
        assert_eq!(charge.serving_owner(), server);
        assert_eq!(charge.reservation(), r1);
        assert_eq!(charge.via_donation(), Some(token.id()));
        assert_eq!(charge.elapsed(), Duration::from_micros(80));
        assert_eq!(
            admissions.get(r1).expect("r1").stats().consumed(),
            Duration::from_micros(80)
        );

        // Unlock / restore returns server to pre-donation BestEffort exactly once.
        let receipt = registry
            .restore(&token, RestoreReason::Released)
            .expect("restore succeeds once");
        assert_eq!(receipt.donation(), token.id());
        assert_eq!(receipt.waiter(), waiter);
        assert_eq!(receipt.serving_owner(), server);
        assert_eq!(receipt.target(), lock);
        assert_eq!(receipt.reason(), RestoreReason::Released);
        assert_eq!(receipt.charged(), Duration::from_micros(80));
        assert_eq!(registry.donor_count(server), 0);
        assert_eq!(registry.active_donation_count(), 0);
        assert_eq!(
            registry.donation_lifecycle(token.id()),
            Some(DonationLifecycle::Restored(Some(RestoreReason::Released)))
        );
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::BestEffort)
        );

        // Waiter is unblocked and can resume charging its own reservation directly.
        let own_charge = registry
            .charge_owner(
                &mut admissions,
                waiter,
                cpu0,
                120_000,
                Duration::from_micros(40),
            )
            .expect("unblocked waiter charges own reservation");
        assert_eq!(own_charge.via_donation(), None);
        assert_eq!(
            admissions.get(r1).expect("r1").stats().consumed(),
            Duration::from_micros(120)
        );

        // Idle owners can be unregistered cleanly.
        registry
            .unregister_owner(server)
            .expect("unregister idle server");
        registry
            .unregister_owner(waiter)
            .expect("unregister idle waiter");
        assert!(!registry.is_owner_alive(server));
        assert_eq!(registry.owner_cpu(waiter), None);
    }

    #[test]
    fn scheme_queue_targets_explicit_serving_thread_not_unrelated_pool() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let waiter = OwnerId::new(1);
        let serving_thread = OwnerId::new(2);
        let unrelated_pool_worker = OwnerId::new(3);
        let queue = WaitTarget::SchemeQueue(ResourceId::new(7));
        assert_eq!(queue.resource_id(), ResourceId::new(7));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 200, 1_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, waiter, cpu0, r1)
            .expect("waiter");
        registry
            .register_best_effort(serving_thread, cpu0)
            .expect("serving_thread");
        registry
            .register_best_effort(unrelated_pool_worker, cpu0)
            .expect("unrelated worker");

        let token = registry
            .donate(&admissions, waiter, serving_thread, queue, cpu0)
            .expect("donate to serving thread");

        assert_eq!(
            registry.effective_context(&admissions, serving_thread),
            Ok(EffectiveContext::Donated {
                reservation: r1,
                origin_owner: waiter,
                direct_donor: waiter,
                via_donation: token.id(),
                depth: 1,
            })
        );
        assert_eq!(
            registry.effective_context(&admissions, unrelated_pool_worker),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(registry.donor_count(unrelated_pool_worker), 0);
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                unrelated_pool_worker,
                cpu0,
                10_000,
                Duration::from_micros(10),
            ),
            Err(InheritanceError::NoEffectiveReservation(
                unrelated_pool_worker
            ))
        );
        assert_eq!(
            admissions.get(r1).expect("r1").stats().consumed(),
            Duration::ZERO
        );
    }

    #[test]
    fn nested_donation_chain_propagates_with_bounded_depth_and_rejects_cycles() {
        let cpu0 = LogicalCpuId::new(0);
        let r_a = ReservationId::new(1);
        let owner_a = OwnerId::new(1);
        let owner_b = OwnerId::new(2);
        let owner_c = OwnerId::new(3);
        let owner_d = OwnerId::new(4);
        let owner_e = OwnerId::new(5);

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r_a, 300, 1_000, 0, true);

        let limits = InheritanceLimits::new(3, 4).expect("valid limits");
        let mut registry = InheritanceRegistry::with_limits(limits);
        registry
            .register_reservation_owner(&admissions, owner_a, cpu0, r_a)
            .expect("a");
        for owner in [owner_b, owner_c, owner_d, owner_e] {
            registry.register_best_effort(owner, cpu0).expect("server");
        }

        // Self-donation is rejected.
        assert_eq!(
            registry.donate(
                &admissions,
                owner_a,
                owner_a,
                WaitTarget::Lock(ResourceId::new(1)),
                cpu0
            ),
            Err(InheritanceError::SelfDonation(owner_a))
        );

        let d1 = registry
            .donate(
                &admissions,
                owner_a,
                owner_b,
                WaitTarget::Lock(ResourceId::new(1)),
                cpu0,
            )
            .expect("depth 1");
        let d2 = registry
            .donate(
                &admissions,
                owner_b,
                owner_c,
                WaitTarget::SchemeQueue(ResourceId::new(2)),
                cpu0,
            )
            .expect("depth 2");
        let d3 = registry
            .donate(
                &admissions,
                owner_c,
                owner_d,
                WaitTarget::Lock(ResourceId::new(3)),
                cpu0,
            )
            .expect("depth 3");

        // Terminal owner D inherits R_A at depth 3.
        assert_eq!(
            registry.effective_context(&admissions, owner_d),
            Ok(EffectiveContext::Donated {
                reservation: r_a,
                origin_owner: owner_a,
                direct_donor: owner_c,
                via_donation: d3.id(),
                depth: 3,
            })
        );

        // Cycle D -> A is rejected.
        assert_eq!(
            registry.donate(
                &admissions,
                owner_d,
                owner_a,
                WaitTarget::Lock(ResourceId::new(4)),
                cpu0,
            ),
            Err(InheritanceError::CycleDetected {
                waiter: owner_d,
                serving_owner: owner_a,
            })
        );

        // Exceeding configured max_depth (3) via D -> E is rejected.
        assert_eq!(
            registry.donate(
                &admissions,
                owner_d,
                owner_e,
                WaitTarget::Lock(ResourceId::new(5)),
                cpu0,
            ),
            Err(InheritanceError::MaxDepthExceeded { max: 3 })
        );

        // Intermediate blocked owners cannot charge; only terminal D charges R_A once.
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                owner_b,
                cpu0,
                25_000,
                Duration::from_micros(25),
            ),
            Err(InheritanceError::OwnerBlocked {
                owner: owner_b,
                active_donation: d2.id(),
                serving_owner: owner_c,
            })
        );
        let charge_d = registry
            .charge_owner(
                &mut admissions,
                owner_d,
                cpu0,
                60_000,
                Duration::from_micros(60),
            )
            .expect("terminal owner D charges R_A");
        assert_eq!(charge_d.reservation(), r_a);
        assert_eq!(charge_d.via_donation(), Some(d3.id()));
        assert_eq!(
            admissions.get(r_a).expect("r_a").stats().consumed(),
            Duration::from_micros(60)
        );

        // Unwinding D -> C -> B -> A restores each link cleanly without double charge.
        let r3 = registry
            .restore(&d3, RestoreReason::Released)
            .expect("restore d3");
        assert_eq!(r3.charged(), Duration::from_micros(60));
        assert_eq!(
            registry.effective_context(&admissions, owner_d),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(
            registry.effective_context(&admissions, owner_c),
            Ok(EffectiveContext::Donated {
                reservation: r_a,
                origin_owner: owner_a,
                direct_donor: owner_b,
                via_donation: d2.id(),
                depth: 2,
            })
        );

        let r2 = registry
            .restore(&d2, RestoreReason::Released)
            .expect("restore d2");
        assert_eq!(r2.charged(), Duration::ZERO);
        let r1 = registry
            .restore(&d1, RestoreReason::Released)
            .expect("restore d1");
        assert_eq!(r1.charged(), Duration::ZERO);
        assert_eq!(
            registry.effective_context(&admissions, owner_b),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(
            admissions.get(r_a).expect("r_a").stats().consumed(),
            Duration::from_micros(60)
        );
    }

    #[test]
    fn top_down_nested_chain_enforces_depth_and_propagates_higher_priority_donor() {
        let cpu0 = LogicalCpuId::new(0);
        let r_low = ReservationId::new(1);
        let r_high = ReservationId::new(2);
        let waiter_high = OwnerId::new(1);
        let mid_owner = OwnerId::new(2);
        let root_owner = OwnerId::new(3);
        let extra_waiter = OwnerId::new(4);

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r_low, 100, 2_000, 0, false);
        admit_active(&mut admissions, r_high, 100, 1_000, 0, false);
        let r_extra = ReservationId::new(3);
        admit_active(&mut admissions, r_extra, 100, 500, 0, false);

        let mut registry =
            InheritanceRegistry::with_limits(InheritanceLimits::new(2, 4).expect("limits"));
        registry
            .register_reservation_owner(&admissions, waiter_high, cpu0, r_high)
            .expect("high");
        registry
            .register_reservation_owner(&admissions, mid_owner, cpu0, r_low)
            .expect("mid");
        registry
            .register_best_effort(root_owner, cpu0)
            .expect("root");
        registry
            .register_reservation_owner(&admissions, extra_waiter, cpu0, r_extra)
            .expect("extra");

        // Mid blocks on Root first (depth 1).
        let d_mid_root = registry
            .donate(
                &admissions,
                mid_owner,
                root_owner,
                WaitTarget::Lock(ResourceId::new(1)),
                cpu0,
            )
            .expect("mid -> root");
        assert_eq!(
            registry.effective_context(&admissions, root_owner),
            Ok(EffectiveContext::Donated {
                reservation: r_low,
                origin_owner: mid_owner,
                direct_donor: mid_owner,
                via_donation: d_mid_root.id(),
                depth: 1,
            })
        );

        // High waiter now blocks on Mid (depth 2): Root immediately inherits r_high.
        let d_high_mid = registry
            .donate(
                &admissions,
                waiter_high,
                mid_owner,
                WaitTarget::Lock(ResourceId::new(2)),
                cpu0,
            )
            .expect("high -> mid");
        assert_eq!(
            registry.effective_context(&admissions, root_owner),
            Ok(EffectiveContext::Donated {
                reservation: r_high,
                origin_owner: waiter_high,
                direct_donor: mid_owner,
                via_donation: d_mid_root.id(),
                depth: 2,
            })
        );

        // Prepending another hop (extra -> waiter_high) would create depth 3 > max_depth(2).
        assert_eq!(
            registry.donate(
                &admissions,
                extra_waiter,
                waiter_high,
                WaitTarget::Lock(ResourceId::new(3)),
                cpu0,
            ),
            Err(InheritanceError::MaxDepthExceeded { max: 2 })
        );

        // Cancelling high waiter falls Root cleanly back to mid's r_low.
        let cancel_receipt = registry
            .restore(&d_high_mid, RestoreReason::Cancelled)
            .expect("cancel high -> mid");
        assert_eq!(cancel_receipt.reason(), RestoreReason::Cancelled);
        assert_eq!(
            registry.effective_context(&admissions, root_owner),
            Ok(EffectiveContext::Donated {
                reservation: r_low,
                origin_owner: mid_owner,
                direct_donor: mid_owner,
                via_donation: d_mid_root.id(),
                depth: 1,
            })
        );
    }

    #[test]
    fn multiple_donors_resolve_deterministically_and_fallback_when_winner_throttles() {
        let cpu0 = LogicalCpuId::new(0);
        let r_slow = ReservationId::new(10);
        let r_fast = ReservationId::new(20);
        let r_tie_short = ReservationId::new(30);
        let r_tie_id_low = ReservationId::new(5);

        let w_slow = OwnerId::new(1);
        let w_fast = OwnerId::new(2);
        let w_tie_short = OwnerId::new(3);
        let w_tie_id_low = OwnerId::new(4);
        let server = OwnerId::new(99);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        // r_slow: d = 3000us
        admit_active(&mut admissions, r_slow, 200, 3_000, 0, true);
        // r_fast: d = 1000us (earliest absolute deadline)
        admit_active(&mut admissions, r_fast, 100, 1_000, 0, true);
        // r_tie_short: woken at 1000us with D = 2000us -> d = 3000us (ties r_slow on d, wins on shorter D)
        admit_active(&mut admissions, r_tie_short, 200, 2_000, 1_000_000, false);
        // r_tie_id_low: woken at 0 with D = 3000us -> d = 3000us (ties r_slow on d and D, wins on lower id 5 < 10)
        admit_active(&mut admissions, r_tie_id_low, 200, 3_000, 0, false);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, w_slow, cpu0, r_slow)
            .expect("w_slow");
        registry
            .register_reservation_owner(&admissions, w_fast, cpu0, r_fast)
            .expect("w_fast");
        registry
            .register_reservation_owner(&admissions, w_tie_short, cpu0, r_tie_short)
            .expect("w_tie_short");
        registry
            .register_reservation_owner(&admissions, w_tie_id_low, cpu0, r_tie_id_low)
            .expect("w_tie_id_low");
        registry.register_best_effort(server, cpu0).expect("server");

        let d_slow = registry
            .donate(&admissions, w_slow, server, lock, cpu0)
            .expect("d_slow");
        let d_tie_id = registry
            .donate(&admissions, w_tie_id_low, server, lock, cpu0)
            .expect("d_tie_id");
        // Same d=3000us and D=3000us -> lower ReservationId(5) beats ReservationId(10).
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_tie_id_low,
                origin_owner: w_tie_id_low,
                direct_donor: w_tie_id_low,
                via_donation: d_tie_id.id(),
                depth: 1,
            })
        );

        let d_tie_short = registry
            .donate(&admissions, w_tie_short, server, lock, cpu0)
            .expect("d_tie_short");
        // Same d=3000us -> shorter relative deadline D=2000us beats D=3000us.
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_tie_short,
                origin_owner: w_tie_short,
                direct_donor: w_tie_short,
                via_donation: d_tie_short.id(),
                depth: 1,
            })
        );

        let d_fast = registry
            .donate(&admissions, w_fast, server, lock, cpu0)
            .expect("d_fast");
        // Earliest absolute deadline d=1000us beats all d=3000us donors.
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_fast,
                origin_owner: w_fast,
                direct_donor: w_fast,
                via_donation: d_fast.id(),
                depth: 1,
            })
        );

        // Exhaust r_fast's 100us budget so it throttles: server falls back to eligible r_tie_short.
        let charge = registry
            .charge_owner(
                &mut admissions,
                server,
                cpu0,
                100_000,
                Duration::from_micros(100),
            )
            .expect("exhaust r_fast");
        assert_eq!(charge.reservation(), r_fast);
        assert_eq!(
            admissions.get(r_fast).expect("r_fast").state(),
            ReservationState::Throttled
        );
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_tie_short,
                origin_owner: w_tie_short,
                direct_donor: w_tie_short,
                via_donation: d_tie_short.id(),
                depth: 1,
            })
        );

        // Restoring all donors returns server to BestEffort.
        for token in [&d_fast, &d_tie_short, &d_tie_id, &d_slow] {
            let receipt = registry
                .restore(token, RestoreReason::Released)
                .expect("restore donor");
            assert_eq!(receipt.reason(), RestoreReason::Released);
        }
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::BestEffort)
        );
    }

    #[test]
    fn eligibility_tiers_order_eligible_above_blocked_throttled_and_inactive() {
        let cpu0 = LogicalCpuId::new(0);
        let r_inactive = ReservationId::new(1);
        let r_throttled = ReservationId::new(2);
        let r_blocked = ReservationId::new(3);
        let r_eligible = ReservationId::new(4);
        let server = OwnerId::new(50);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        // r_inactive: very short D=200us, never woken (Tier 3)
        admissions
            .admit(
                r_inactive,
                ReservationParams::new(
                    Duration::from_micros(20),
                    Duration::from_micros(200),
                    Duration::from_micros(200),
                )
                .expect("params"),
                ServiceClaim::Firm,
                profile(cpu0),
            )
            .expect("admit inactive");
        // r_throttled: short d=400us, budget exhausted -> Throttled (Tier 2)
        admit_active(&mut admissions, r_throttled, 40, 400, 0, true);
        admissions
            .get_mut(r_throttled)
            .expect("throttled")
            .account(40_000, Duration::from_micros(40))
            .expect("exhaust");
        assert_eq!(
            admissions.get(r_throttled).expect("throttled").state(),
            ReservationState::Throttled
        );
        // r_blocked: d=600us, blocked with budget remaining (Tier 1)
        admit_active(&mut admissions, r_blocked, 60, 600, 0, true);
        admissions
            .get_mut(r_blocked)
            .expect("blocked")
            .block(10_000)
            .expect("block");
        // r_eligible: d=2000us, Active and eligible (Tier 0)
        admit_active(&mut admissions, r_eligible, 100, 2_000, 0, false);

        let mut registry = InheritanceRegistry::new();
        registry.register_best_effort(server, cpu0).expect("server");
        for (i, r) in [r_inactive, r_throttled, r_blocked, r_eligible]
            .into_iter()
            .enumerate()
        {
            registry
                .register_reservation_owner(&admissions, OwnerId::new(i as u64 + 1), cpu0, r)
                .expect("waiter");
        }

        let d_inactive = registry
            .donate(&admissions, OwnerId::new(1), server, lock, cpu0)
            .expect("inactive");
        assert_eq!(
            registry
                .effective_context(&admissions, server)
                .expect("eff")
                .reservation(),
            Some(r_inactive)
        );
        let d_throttled = registry
            .donate(&admissions, OwnerId::new(2), server, lock, cpu0)
            .expect("throttled");
        assert_eq!(
            registry
                .effective_context(&admissions, server)
                .expect("eff")
                .reservation(),
            Some(r_throttled)
        );
        let d_blocked = registry
            .donate(&admissions, OwnerId::new(3), server, lock, cpu0)
            .expect("blocked");
        assert_eq!(
            registry
                .effective_context(&admissions, server)
                .expect("eff")
                .reservation(),
            Some(r_blocked)
        );
        let d_eligible = registry
            .donate(&admissions, OwnerId::new(4), server, lock, cpu0)
            .expect("eligible");
        assert_eq!(
            registry
                .effective_context(&admissions, server)
                .expect("eff")
                .reservation(),
            Some(r_eligible)
        );

        for tok in [&d_eligible, &d_blocked, &d_throttled, &d_inactive] {
            let receipt = registry
                .restore(tok, RestoreReason::Released)
                .expect("restore");
            assert_eq!(receipt.reason(), RestoreReason::Released);
        }
    }

    #[test]
    fn lower_priority_donor_does_not_demote_server_ambient_reservation() {
        let cpu0 = LogicalCpuId::new(0);
        let r_server = ReservationId::new(1);
        let r_waiter = ReservationId::new(2);
        let server = OwnerId::new(1);
        let waiter = OwnerId::new(2);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r_server, 100, 1_000, 0, true);
        admit_active(&mut admissions, r_waiter, 200, 4_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, server, cpu0, r_server)
            .expect("server");
        registry
            .register_reservation_owner(&admissions, waiter, cpu0, r_waiter)
            .expect("waiter");

        let token = registry
            .donate(&admissions, waiter, server, lock, cpu0)
            .expect("waiter donates");
        // Server's own ambient r_server (d=1ms) beats waiter's r_waiter (d=4ms).
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Ambient(r_server))
        );

        // Once server's ambient budget throttles, bandwidth inheritance uses waiter's eligible r_waiter.
        let c1 = registry
            .charge_owner(
                &mut admissions,
                server,
                cpu0,
                100_000,
                Duration::from_micros(100),
            )
            .expect("exhaust server ambient");
        assert_eq!(c1.reservation(), r_server);
        assert_eq!(c1.via_donation(), None);
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_waiter,
                origin_owner: waiter,
                direct_donor: waiter,
                via_donation: token.id(),
                depth: 1,
            })
        );

        let receipt = registry
            .restore(&token, RestoreReason::Released)
            .expect("restore");
        assert_eq!(receipt.reason(), RestoreReason::Released);
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Ambient(r_server))
        );
    }

    #[test]
    fn donation_released_on_timeout_and_owner_death_including_mid_chain() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let r2 = ReservationId::new(2);
        let w1 = OwnerId::new(1);
        let w2 = OwnerId::new(2);
        let mid = OwnerId::new(3);
        let root = OwnerId::new(4);

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 100, 1_000, 0, true);
        admit_active(&mut admissions, r2, 100, 2_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, w1, cpu0, r1)
            .expect("w1");
        registry
            .register_reservation_owner(&admissions, w2, cpu0, r2)
            .expect("w2");
        registry.register_best_effort(mid, cpu0).expect("mid");
        registry.register_best_effort(root, cpu0).expect("root");

        // Timeout restores donation cleanly.
        let d_timeout = registry
            .donate(
                &admissions,
                w1,
                mid,
                WaitTarget::Lock(ResourceId::new(1)),
                cpu0,
            )
            .expect("w1 -> mid");
        let receipt = registry
            .restore(&d_timeout, RestoreReason::TimedOut)
            .expect("timeout restore");
        assert_eq!(receipt.reason(), RestoreReason::TimedOut);
        assert_eq!(
            registry.effective_context(&admissions, mid),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(registry.donor_count(mid), 0);

        // Build chain: w1 -> mid, w2 -> mid, mid -> root; then mid dies!
        let d1 = registry
            .donate(
                &admissions,
                w1,
                mid,
                WaitTarget::Lock(ResourceId::new(1)),
                cpu0,
            )
            .expect("w1 -> mid");
        let d2 = registry
            .donate(
                &admissions,
                w2,
                mid,
                WaitTarget::SchemeQueue(ResourceId::new(2)),
                cpu0,
            )
            .expect("w2 -> mid");
        let d_out = registry
            .donate(
                &admissions,
                mid,
                root,
                WaitTarget::Lock(ResourceId::new(3)),
                cpu0,
            )
            .expect("mid -> root");
        assert_eq!(
            registry.effective_context(&admissions, root),
            Ok(EffectiveContext::Donated {
                reservation: r1,
                origin_owner: w1,
                direct_donor: mid,
                via_donation: d_out.id(),
                depth: 2,
            })
        );

        let death = registry.owner_died(mid).expect("mid dies once");
        assert_eq!(death.owner(), mid);
        assert_eq!(death.restored_incoming().len(), 2);
        assert!(death.restored_outgoing().is_some());
        assert_eq!(death.total_restored(), 3);
        assert!(!registry.is_owner_alive(mid));
        assert_eq!(registry.active_donation_count(), 0);
        assert_eq!(registry.donor_count(root), 0);
        assert_eq!(
            registry.effective_context(&admissions, root),
            Ok(EffectiveContext::BestEffort)
        );

        // Duplicate death and late token restores are rejected.
        assert_eq!(
            registry.owner_died(mid),
            Err(InheritanceError::OwnerDead(mid))
        );
        assert_eq!(
            registry.restore(&d1, RestoreReason::Released),
            Err(InheritanceError::AlreadyRestored {
                donation: d1.id(),
                restored_by: Some(RestoreReason::OwnerDied),
            })
        );
        assert_eq!(
            registry.restore(&d2, RestoreReason::Cancelled),
            Err(InheritanceError::AlreadyRestored {
                donation: d2.id(),
                restored_by: Some(RestoreReason::OwnerDied),
            })
        );
        assert_eq!(
            registry.restore(&d_out, RestoreReason::Released),
            Err(InheritanceError::AlreadyRestored {
                donation: d_out.id(),
                restored_by: Some(RestoreReason::OwnerDied),
            })
        );

        // Surviving waiters w1 and w2 regained their reservations and can donate to root.
        let d_reused = registry
            .donate(
                &admissions,
                w1,
                root,
                WaitTarget::Lock(ResourceId::new(9)),
                cpu0,
            )
            .expect("w1 can donate again after mid died");
        assert_eq!(
            registry.effective_context(&admissions, root),
            Ok(EffectiveContext::Donated {
                reservation: r1,
                origin_owner: w1,
                direct_donor: w1,
                via_donation: d_reused.id(),
                depth: 1,
            })
        );

        // Waiter death while blocked on root releases root cleanly and frees reservation ownership.
        let waiter_death = registry.owner_died(w1).expect("w1 dies");
        assert_eq!(waiter_death.total_restored(), 1);
        assert_eq!(registry.donor_count(root), 0);
        assert_eq!(
            registry.effective_context(&admissions, root),
            Ok(EffectiveContext::BestEffort)
        );
        let replacement = OwnerId::new(99);
        registry
            .register_reservation_owner(&admissions, replacement, cpu0, r1)
            .expect("freed reservation can be registered to replacement owner");
    }

    #[test]
    fn release_target_restores_only_matching_resource_waiters() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let r2 = ReservationId::new(2);
        let r3 = ReservationId::new(3);
        let w1 = OwnerId::new(1);
        let w2 = OwnerId::new(2);
        let w3 = OwnerId::new(3);
        let server = OwnerId::new(10);
        let lock1 = WaitTarget::Lock(ResourceId::new(1));
        let queue2 = WaitTarget::SchemeQueue(ResourceId::new(2));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 100, 1_000, 0, false);
        admit_active(&mut admissions, r2, 100, 2_000, 0, false);
        admit_active(&mut admissions, r3, 100, 3_000, 0, false);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, w1, cpu0, r1)
            .expect("w1");
        registry
            .register_reservation_owner(&admissions, w2, cpu0, r2)
            .expect("w2");
        registry
            .register_reservation_owner(&admissions, w3, cpu0, r3)
            .expect("w3");
        registry.register_best_effort(server, cpu0).expect("server");

        let d1 = registry
            .donate(&admissions, w1, server, lock1, cpu0)
            .expect("d1");
        let d2 = registry
            .donate(&admissions, w2, server, lock1, cpu0)
            .expect("d2");
        let d3 = registry
            .donate(&admissions, w3, server, queue2, cpu0)
            .expect("d3");

        let released = registry
            .release_target(server, lock1)
            .expect("release lock1");
        assert_eq!(released.len(), 2);
        assert_eq!(registry.donor_count(server), 1);
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r3,
                origin_owner: w3,
                direct_donor: w3,
                via_donation: d3.id(),
                depth: 1,
            })
        );
        assert_eq!(
            registry.restore(&d1, RestoreReason::Released),
            Err(InheritanceError::AlreadyRestored {
                donation: d1.id(),
                restored_by: Some(RestoreReason::Released),
            })
        );
        assert_eq!(
            registry.restore(&d2, RestoreReason::Cancelled),
            Err(InheritanceError::AlreadyRestored {
                donation: d2.id(),
                restored_by: Some(RestoreReason::Released),
            })
        );
        let q_receipt = registry
            .restore(&d3, RestoreReason::Released)
            .expect("release queue2");
        assert_eq!(q_receipt.target(), queue2);
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::BestEffort)
        );
    }

    #[test]
    fn rejects_cross_cpu_and_concurrent_fanout_donations_fail_closed() {
        let cpu0 = LogicalCpuId::new(0);
        let cpu1 = LogicalCpuId::new(1);
        let r0 = ReservationId::new(1);
        let w0 = OwnerId::new(1);
        let w_dup = OwnerId::new(2);
        let s0_a = OwnerId::new(10);
        let s0_b = OwnerId::new(11);
        let s1 = OwnerId::new(20);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions0 = CpuAdmissions::new(cpu0);
        let admissions1 = CpuAdmissions::new(cpu1);
        admit_active(&mut admissions0, r0, 200, 1_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        // Cross-CPU registration rejected.
        assert_eq!(
            registry.register_reservation_owner(&admissions0, w0, cpu1, r0),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(r0),
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );

        registry
            .register_reservation_owner(&admissions0, w0, cpu0, r0)
            .expect("w0");
        // Duplicate ownership of the same reservation rejected.
        assert_eq!(
            registry.register_reservation_owner(&admissions0, w_dup, cpu0, r0),
            Err(InheritanceError::ReservationAlreadyOwned {
                reservation: r0,
                owner: w0,
            })
        );

        registry.register_best_effort(s0_a, cpu0).expect("s0_a");
        registry.register_best_effort(s0_b, cpu0).expect("s0_b");
        registry.register_best_effort(s1, cpu1).expect("s1");

        // Cross-CPU donation to server on cpu1 rejected.
        assert_eq!(
            registry.donate(&admissions0, w0, s1, lock, cpu0),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(r0),
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );
        // Cross-CPU caller cpu argument rejected.
        assert_eq!(
            registry.donate(&admissions0, w0, s0_a, lock, cpu1),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(r0),
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );
        // Cross-CPU admissions table rejected.
        assert_eq!(
            registry.donate(&admissions1, w0, s0_a, lock, cpu0),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: Some(r0),
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );

        // First donation on pinned cpu0 succeeds.
        let d1 = registry
            .donate(&admissions0, w0, s0_a, lock, cpu0)
            .expect("w0 -> s0_a");

        // Concurrent fan-out donation to a second server on cpu0 rejected fail-closed.
        assert_eq!(
            registry.donate(
                &admissions0,
                w0,
                s0_b,
                WaitTarget::Lock(ResourceId::new(2)),
                cpu0,
            ),
            Err(InheritanceError::WaiterAlreadyBlocked {
                waiter: w0,
                active_donation: d1.id(),
                serving_owner: s0_a,
            })
        );
        assert_eq!(registry.donor_count(s0_b), 0);

        // Cross-CPU charge rejected without charging reservation.
        assert_eq!(
            registry.charge_owner(
                &mut admissions0,
                s0_a,
                cpu1,
                50_000,
                Duration::from_micros(50),
            ),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: None,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );
        assert_eq!(
            admissions0.get(r0).expect("r0").stats().consumed(),
            Duration::ZERO
        );
    }

    #[test]
    fn rejects_donations_beyond_configured_and_default_depth_and_donor_count_limits() {
        assert_eq!(
            InheritanceLimits::new(0, 1),
            Err(InheritanceError::InvalidLimits {
                max_depth: 0,
                max_donors_per_owner: 1,
            })
        );
        assert_eq!(
            InheritanceLimits::new(MAX_DONATION_DEPTH + 1, 1),
            Err(InheritanceError::InvalidLimits {
                max_depth: MAX_DONATION_DEPTH + 1,
                max_donors_per_owner: 1,
            })
        );
        assert_eq!(
            InheritanceLimits::new(1, 0),
            Err(InheritanceError::InvalidLimits {
                max_depth: 1,
                max_donors_per_owner: 0,
            })
        );
        assert_eq!(
            InheritanceLimits::new(1, MAX_DONORS_PER_OWNER + 1),
            Err(InheritanceError::InvalidLimits {
                max_depth: 1,
                max_donors_per_owner: MAX_DONORS_PER_OWNER + 1,
            })
        );

        let cpu0 = LogicalCpuId::new(0);
        let server = OwnerId::new(100);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        for i in 1..=(MAX_DONORS_PER_OWNER as u64 + 1) {
            admit_active(&mut admissions, ReservationId::new(i), 10, 1_000, 0, false);
        }

        // Tight configured limits (depth = 1, donors = 2).
        let limits = InheritanceLimits::new(1, 2).expect("valid tight limits");
        let mut tight = InheritanceRegistry::with_limits(limits);
        tight.register_best_effort(server, cpu0).expect("server");
        let downstream = OwnerId::new(101);
        tight
            .register_best_effort(downstream, cpu0)
            .expect("downstream");
        for i in 1..=3u64 {
            tight
                .register_reservation_owner(
                    &admissions,
                    OwnerId::new(i),
                    cpu0,
                    ReservationId::new(i),
                )
                .expect("waiter");
        }

        let _d1 = tight
            .donate(&admissions, OwnerId::new(1), server, lock, cpu0)
            .expect("donor 1");
        let _d2 = tight
            .donate(&admissions, OwnerId::new(2), server, lock, cpu0)
            .expect("donor 2");
        assert_eq!(
            tight.donate(&admissions, OwnerId::new(3), server, lock, cpu0),
            Err(InheritanceError::MaxDonorsPerOwnerExceeded {
                serving_owner: server,
                max: 2,
            })
        );
        assert_eq!(
            tight.donate(
                &admissions,
                server,
                downstream,
                WaitTarget::Lock(ResourceId::new(2)),
                cpu0,
            ),
            Err(InheritanceError::MaxDepthExceeded { max: 1 })
        );

        // Default limits enforce MAX_DONORS_PER_OWNER and MAX_DONATION_DEPTH.
        let mut default_reg = InheritanceRegistry::new();
        default_reg
            .register_best_effort(server, cpu0)
            .expect("server");
        for i in 1..=(MAX_DONORS_PER_OWNER as u64 + 1) {
            default_reg
                .register_reservation_owner(
                    &admissions,
                    OwnerId::new(i),
                    cpu0,
                    ReservationId::new(i),
                )
                .expect("donor");
        }
        for i in 1..=(MAX_DONORS_PER_OWNER as u64) {
            let _tok = default_reg
                .donate(&admissions, OwnerId::new(i), server, lock, cpu0)
                .expect("within default donor cap");
        }
        assert_eq!(
            default_reg.donate(
                &admissions,
                OwnerId::new(MAX_DONORS_PER_OWNER as u64 + 1),
                server,
                lock,
                cpu0,
            ),
            Err(InheritanceError::MaxDonorsPerOwnerExceeded {
                serving_owner: server,
                max: MAX_DONORS_PER_OWNER,
            })
        );

        let mut chain_reg = InheritanceRegistry::new();
        chain_reg
            .register_reservation_owner(&admissions, OwnerId::new(1), cpu0, ReservationId::new(1))
            .expect("origin");
        for step in 2..=(MAX_DONATION_DEPTH as u64 + 2) {
            chain_reg
                .register_best_effort(OwnerId::new(step), cpu0)
                .expect("hop owner");
        }
        for hop in 1..=(MAX_DONATION_DEPTH as u64) {
            let _tok = chain_reg
                .donate(
                    &admissions,
                    OwnerId::new(hop),
                    OwnerId::new(hop + 1),
                    WaitTarget::Lock(ResourceId::new(hop)),
                    cpu0,
                )
                .expect("within default depth cap");
        }
        assert_eq!(
            chain_reg.donate(
                &admissions,
                OwnerId::new(MAX_DONATION_DEPTH as u64 + 1),
                OwnerId::new(MAX_DONATION_DEPTH as u64 + 2),
                WaitTarget::Lock(ResourceId::new(999)),
                cpu0,
            ),
            Err(InheritanceError::MaxDepthExceeded {
                max: MAX_DONATION_DEPTH,
            })
        );
    }

    #[test]
    fn rejects_invalid_admissions_foreign_tokens_and_evicted_history_double_restore() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let w_be = OwnerId::new(1);
        let w_rt = OwnerId::new(2);
        let server = OwnerId::new(3);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 100, 1_000, 0, false);

        let mut registry = InheritanceRegistry::new();
        registry.register_best_effort(w_be, cpu0).expect("w_be");
        registry
            .register_reservation_owner(&admissions, w_rt, cpu0, r1)
            .expect("w_rt");
        registry.register_best_effort(server, cpu0).expect("server");

        // Best-effort waiter with no reservation cannot donate.
        assert_eq!(
            registry.donate(&admissions, w_be, server, lock, cpu0),
            Err(InheritanceError::NoReservationToDonate(w_be))
        );

        // Token minted by another registry is rejected as UnknownDonation.
        let mut other = InheritanceRegistry::new();
        other
            .register_reservation_owner(&admissions, OwnerId::new(90), cpu0, r1)
            .expect("other waiter");
        other
            .register_best_effort(OwnerId::new(91), cpu0)
            .expect("other server");
        let foreign_token = other
            .donate(&admissions, OwnerId::new(90), OwnerId::new(91), lock, cpu0)
            .expect("foreign donate");
        assert_eq!(
            registry.restore(&foreign_token, RestoreReason::Released),
            Err(InheritanceError::UnknownDonation(foreign_token.id()))
        );

        // Evict oldest restored donation past MAX_RESTORED_HISTORY and verify still rejected.
        let first_token = registry
            .donate(&admissions, w_rt, server, lock, cpu0)
            .expect("first donate");
        let first_receipt = registry
            .restore(&first_token, RestoreReason::Released)
            .expect("first restore");
        assert_eq!(first_receipt.donation(), first_token.id());
        for _ in 0..=MAX_RESTORED_HISTORY {
            let tok = registry
                .donate(&admissions, w_rt, server, lock, cpu0)
                .expect("donate");
            let r = registry
                .restore(&tok, RestoreReason::Released)
                .expect("restore");
            assert_eq!(r.reason(), RestoreReason::Released);
        }
        assert_eq!(
            registry.donation_lifecycle(first_token.id()),
            Some(DonationLifecycle::Restored(None))
        );
        assert_eq!(
            registry.restore(&first_token, RestoreReason::Cancelled),
            Err(InheritanceError::AlreadyRestored {
                donation: first_token.id(),
                restored_by: None,
            })
        );

        // Revoking admission causes donate/effective_context to fail closed.
        admissions.remove(r1).expect("remove r1");
        assert_eq!(
            registry.donate(&admissions, w_rt, server, lock, cpu0),
            Err(InheritanceError::NotAdmitted(r1))
        );
        // Re-admitting with changed parameters is rejected as AdmissionChanged.
        admit_active(&mut admissions, r1, 200, 1_000, 0, false);
        assert_eq!(
            registry.donate(&admissions, w_rt, server, lock, cpu0),
            Err(InheritanceError::AdmissionChanged(r1))
        );

        // Verify Display and Error::source wiring on InheritanceError.
        let wrapped =
            InheritanceError::Reservation(ReservationError::NotRunning(ReservationState::Active));
        assert!(wrapped.source().is_some());
        assert!(!format!("{wrapped}").is_empty());
        assert!(InheritanceError::DonationIdExhausted.source().is_none());
    }

    #[test]
    fn enforces_max_active_donations_cap_and_isolates_independent_cpus() {
        let cpu0 = LogicalCpuId::new(0);
        let cpu1 = LogicalCpuId::new(1);
        let mut admissions0 = CpuAdmissions::new(cpu0);
        let mut admissions1 = CpuAdmissions::new(cpu1);

        let mut registry = InheritanceRegistry::new();

        // 32 independent chains of depth 8 = 256 active donations (MAX_ACTIVE_DONATIONS).
        let chains = MAX_ACTIVE_DONATIONS / MAX_DONATION_DEPTH;
        let mut next_owner = 1u64;
        for chain_idx in 0..chains {
            let res_id = ReservationId::new(chain_idx as u64 + 1);
            admit_active(&mut admissions0, res_id, 10, 1_000, 0, false);
            let origin = OwnerId::new(next_owner);
            next_owner += 1;
            registry
                .register_reservation_owner(&admissions0, origin, cpu0, res_id)
                .expect("origin registers");
            let mut prev = origin;
            for hop in 0..MAX_DONATION_DEPTH {
                let next = OwnerId::new(next_owner);
                next_owner += 1;
                registry.register_best_effort(next, cpu0).expect("hop");
                let _tok = registry
                    .donate(
                        &admissions0,
                        prev,
                        next,
                        WaitTarget::Lock(ResourceId::new(hop as u64 + 1)),
                        cpu0,
                    )
                    .expect("within MAX_ACTIVE_DONATIONS");
                prev = next;
            }
        }
        assert_eq!(registry.active_donation_count(), MAX_ACTIVE_DONATIONS);

        // A 257th simultaneous donation on cpu1 is rejected by MAX_ACTIVE_DONATIONS.
        let r_cpu1 = ReservationId::new(500);
        admit_active(&mut admissions1, r_cpu1, 100, 1_000, 0, true);
        let w_cpu1 = OwnerId::new(next_owner);
        let s_cpu1 = OwnerId::new(next_owner + 1);
        registry
            .register_reservation_owner(&admissions1, w_cpu1, cpu1, r_cpu1)
            .expect("w_cpu1");
        registry.register_best_effort(s_cpu1, cpu1).expect("s_cpu1");
        assert_eq!(
            registry.donate(
                &admissions1,
                w_cpu1,
                s_cpu1,
                WaitTarget::Lock(ResourceId::new(1)),
                cpu1,
            ),
            Err(InheritanceError::MaxActiveDonationsExceeded {
                max: MAX_ACTIVE_DONATIONS,
            })
        );

        // Free one donation on cpu0 by killing the last owner of chain 0; cpu1 donation now succeeds
        // independently while cross-CPU interaction remains rejected.
        let chain0_terminal = OwnerId::new(1 + MAX_DONATION_DEPTH as u64);
        let death = registry
            .owner_died(chain0_terminal)
            .expect("free one donation slot");
        assert_eq!(death.total_restored(), 1);
        assert_eq!(registry.active_donation_count(), MAX_ACTIVE_DONATIONS - 1);

        let d_cpu1 = registry
            .donate(
                &admissions1,
                w_cpu1,
                s_cpu1,
                WaitTarget::SchemeQueue(ResourceId::new(1)),
                cpu1,
            )
            .expect("cpu1 donation succeeds independently");
        assert_eq!(
            registry.effective_context(&admissions1, s_cpu1),
            Ok(EffectiveContext::Donated {
                reservation: r_cpu1,
                origin_owner: w_cpu1,
                direct_donor: w_cpu1,
                via_donation: d_cpu1.id(),
                depth: 1,
            })
        );
        let receipt = registry
            .restore(&d_cpu1, RestoreReason::Released)
            .expect("restore cpu1");
        assert_eq!(receipt.reason(), RestoreReason::Released);
    }

    /// Red-green regression (a): double-restoring a donation must return
    /// `AlreadyRestored` and must never corrupt the serving owner's ambient
    /// context or remaining active donations.
    #[test]
    fn regression_double_restore_does_not_corrupt_owner_ambient_context() {
        let cpu0 = LogicalCpuId::new(0);
        let r_server = ReservationId::new(1);
        let r_high = ReservationId::new(2);
        let r_mid = ReservationId::new(3);
        let server = OwnerId::new(10);
        let w_high = OwnerId::new(20);
        let w_mid = OwnerId::new(30);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r_server, 100, 5_000, 0, true);
        admit_active(&mut admissions, r_high, 100, 1_000, 0, true);
        admit_active(&mut admissions, r_mid, 100, 2_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, server, cpu0, r_server)
            .expect("server");
        registry
            .register_reservation_owner(&admissions, w_high, cpu0, r_high)
            .expect("w_high");
        registry
            .register_reservation_owner(&admissions, w_mid, cpu0, r_mid)
            .expect("w_mid");

        let d_high = registry
            .donate(&admissions, w_high, server, lock, cpu0)
            .expect("d_high");
        let d_mid = registry
            .donate(&admissions, w_mid, server, lock, cpu0)
            .expect("d_mid");

        // First restore of d_high leaves d_mid active and preserves ambient context.
        let r_high_receipt = registry
            .restore(&d_high, RestoreReason::Released)
            .expect("first restore of d_high succeeds");
        assert_eq!(r_high_receipt.reason(), RestoreReason::Released);
        assert_eq!(registry.donor_count(server), 1);
        assert_eq!(
            registry.ambient_context(server),
            Some(AmbientContext::Reservation(r_server))
        );
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_mid,
                origin_owner: w_mid,
                direct_donor: w_mid,
                via_donation: d_mid.id(),
                depth: 1,
            })
        );

        // Double-restore of d_high must fail and must not pop d_mid or corrupt ambient context.
        assert_eq!(
            registry.restore(&d_high, RestoreReason::TimedOut),
            Err(InheritanceError::AlreadyRestored {
                donation: d_high.id(),
                restored_by: Some(RestoreReason::Released),
            })
        );
        assert_eq!(registry.donor_count(server), 1);
        assert_eq!(
            registry.ambient_context(server),
            Some(AmbientContext::Reservation(r_server))
        );
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_mid,
                origin_owner: w_mid,
                direct_donor: w_mid,
                via_donation: d_mid.id(),
                depth: 1,
            })
        );

        // Restoring d_mid returns server to its own ambient reservation r_server.
        let r_mid_receipt = registry
            .restore(&d_mid, RestoreReason::Released)
            .expect("first restore of d_mid succeeds");
        assert_eq!(r_mid_receipt.reason(), RestoreReason::Released);
        assert_eq!(registry.donor_count(server), 0);
        assert_eq!(
            registry.ambient_context(server),
            Some(AmbientContext::Reservation(r_server))
        );
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Ambient(r_server))
        );

        // Double-restore of d_mid must fail and leave server's ambient r_server intact.
        assert_eq!(
            registry.restore(&d_mid, RestoreReason::Cancelled),
            Err(InheritanceError::AlreadyRestored {
                donation: d_mid.id(),
                restored_by: Some(RestoreReason::Released),
            })
        );
        assert_eq!(
            registry.ambient_context(server),
            Some(AmbientContext::Reservation(r_server))
        );
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Ambient(r_server))
        );
    }

    /// Red-green regression (b): a cancelled waiter must immediately unlink
    /// its donation so neither its direct serving owner nor any downstream
    /// owner in a transitive chain retains or charges the cancelled reservation.
    #[test]
    fn regression_cancelled_waiter_does_not_leak_donation_onto_owner() {
        let cpu0 = LogicalCpuId::new(0);
        let r_waiter = ReservationId::new(1);
        let waiter = OwnerId::new(1);
        let server_mid = OwnerId::new(2);
        let server_root = OwnerId::new(3);
        let lock1 = WaitTarget::Lock(ResourceId::new(1));
        let lock2 = WaitTarget::Lock(ResourceId::new(2));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r_waiter, 200, 1_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, waiter, cpu0, r_waiter)
            .expect("waiter");
        registry
            .register_best_effort(server_mid, cpu0)
            .expect("server_mid");
        registry
            .register_best_effort(server_root, cpu0)
            .expect("server_root");

        // Case 1: direct donation cancelled.
        let d_direct = registry
            .donate(&admissions, waiter, server_mid, lock1, cpu0)
            .expect("direct donate");
        assert_eq!(registry.donor_count(server_mid), 1);
        let cancel_direct = registry
            .restore(&d_direct, RestoreReason::Cancelled)
            .expect("cancel direct donation");
        assert_eq!(cancel_direct.reason(), RestoreReason::Cancelled);
        assert_eq!(registry.donor_count(server_mid), 0);
        assert_eq!(registry.active_donation_count(), 0);
        assert_eq!(
            registry.effective_context(&admissions, server_mid),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                server_mid,
                cpu0,
                20_000,
                Duration::from_micros(20),
            ),
            Err(InheritanceError::NoEffectiveReservation(server_mid))
        );
        assert_eq!(
            admissions
                .get(r_waiter)
                .expect("r_waiter")
                .stats()
                .consumed(),
            Duration::ZERO
        );

        // Case 2: transitive chain (waiter -> server_mid -> server_root), waiter cancels.
        let d_hop1 = registry
            .donate(&admissions, waiter, server_mid, lock1, cpu0)
            .expect("hop 1");
        let d_hop2 = registry
            .donate(&admissions, server_mid, server_root, lock2, cpu0)
            .expect("hop 2");
        assert_eq!(
            registry.effective_context(&admissions, server_root),
            Ok(EffectiveContext::Donated {
                reservation: r_waiter,
                origin_owner: waiter,
                direct_donor: server_mid,
                via_donation: d_hop2.id(),
                depth: 2,
            })
        );

        let cancel_hop1 = registry
            .restore(&d_hop1, RestoreReason::Cancelled)
            .expect("cancel hop 1");
        assert_eq!(cancel_hop1.reason(), RestoreReason::Cancelled);
        assert_eq!(registry.donor_count(server_mid), 0);
        assert_eq!(
            registry.effective_context(&admissions, server_mid),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(
            registry.effective_context(&admissions, server_root),
            Ok(EffectiveContext::BestEffort)
        );
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                server_root,
                cpu0,
                30_000,
                Duration::from_micros(30),
            ),
            Err(InheritanceError::NoEffectiveReservation(server_root))
        );
        assert_eq!(
            admissions
                .get(r_waiter)
                .expect("r_waiter")
                .stats()
                .consumed(),
            Duration::ZERO
        );

        // Cancelled waiter is unblocked and regains sole use of its reservation.
        let own = registry
            .charge_owner(
                &mut admissions,
                waiter,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .expect("cancelled waiter regains own reservation");
        assert_eq!(own.via_donation(), None);
        assert_eq!(
            admissions
                .get(r_waiter)
                .expect("r_waiter")
                .stats()
                .consumed(),
            Duration::from_micros(40)
        );

        let cleanup_hop2 = registry
            .restore(&d_hop2, RestoreReason::Released)
            .expect("cleanup hop 2");
        assert_eq!(cleanup_hop2.reason(), RestoreReason::Released);
        assert_eq!(registry.active_donation_count(), 0);
    }

    #[test]
    fn regression_foreign_token_cannot_cancel_live_donation_or_report_already_restored() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let waiter = OwnerId::new(10);
        let server = OwnerId::new(20);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 200, 1_000, 0, true);

        let mut registry_a = InheritanceRegistry::new();
        let mut registry_b = InheritanceRegistry::new();
        for registry in [&mut registry_a, &mut registry_b] {
            registry
                .register_reservation_owner(&admissions, waiter, cpu0, r1)
                .expect("waiter registers");
            registry
                .register_best_effort(server, cpu0)
                .expect("server registers");
        }

        let token_a = registry_a
            .donate(&admissions, waiter, server, lock, cpu0)
            .expect("registry_a donates");
        let token_b = registry_b
            .donate(&admissions, waiter, server, lock, cpu0)
            .expect("registry_b donates");
        assert_eq!(token_a.id().get(), 1);
        assert_eq!(token_b.id().get(), 1);
        assert_ne!(token_a.id(), token_b.id());

        // Foreign token with identical numeric id, waiter, server, target and CPU
        // must never cancel registry_b's live donation or appear active there.
        assert_eq!(
            registry_b.restore(&token_a, RestoreReason::Cancelled),
            Err(InheritanceError::UnknownDonation(token_a.id()))
        );
        assert_eq!(registry_b.donation_lifecycle(token_a.id()), None);
        assert_eq!(
            registry_b.donation_lifecycle(token_b.id()),
            Some(DonationLifecycle::Active)
        );
        assert_eq!(registry_b.active_donation_count(), 1);
        assert_eq!(registry_b.donor_count(server), 1);
        assert_eq!(
            registry_b.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r1,
                origin_owner: waiter,
                direct_donor: waiter,
                via_donation: token_b.id(),
                depth: 1,
            })
        );

        // Even after registry_b restores its own matching donation (retained in
        // recent history), the foreign token must still report UnknownDonation.
        let receipt_b = registry_b
            .restore(&token_b, RestoreReason::Released)
            .expect("registry_b restores own token");
        assert_eq!(receipt_b.donation(), token_b.id());
        assert_eq!(
            registry_b.restore(&token_a, RestoreReason::Cancelled),
            Err(InheritanceError::UnknownDonation(token_a.id()))
        );
        assert_eq!(registry_b.donation_lifecycle(token_a.id()), None);

        // After registry_b evicts its local id=1 past MAX_RESTORED_HISTORY,
        // the foreign token must still report UnknownDonation rather than
        // AlreadyRestored { restored_by: None }.
        for _ in 0..=MAX_RESTORED_HISTORY {
            let tok = registry_b
                .donate(&admissions, waiter, server, lock, cpu0)
                .expect("advance registry_b history");
            let rec = registry_b
                .restore(&tok, RestoreReason::Released)
                .expect("restore advance token");
            assert_eq!(rec.reason(), RestoreReason::Released);
        }
        assert_eq!(
            registry_b.donation_lifecycle(token_b.id()),
            Some(DonationLifecycle::Restored(None))
        );
        assert_eq!(
            registry_b.restore(&token_a, RestoreReason::Cancelled),
            Err(InheritanceError::UnknownDonation(token_a.id()))
        );
        assert_eq!(registry_b.donation_lifecycle(token_a.id()), None);

        // An empty registry also rejects foreign tokens and lifecycle queries.
        let mut empty = InheritanceRegistry::new();
        assert_eq!(
            empty.restore(&token_a, RestoreReason::Released),
            Err(InheritanceError::UnknownDonation(token_a.id()))
        );
        assert_eq!(empty.donation_lifecycle(token_a.id()), None);

        // Original owning registry can still restore token_a cleanly.
        let receipt_a = registry_a
            .restore(&token_a, RestoreReason::Released)
            .expect("registry_a restores own token");
        assert_eq!(receipt_a.donation(), token_a.id());
    }

    #[test]
    fn regression_identical_readmission_and_other_same_cpu_table_reject_stale_donations() {
        let cpu0 = LogicalCpuId::new(0);
        let r1 = ReservationId::new(1);
        let waiter = OwnerId::new(1);
        let server = OwnerId::new(2);
        let replacement_waiter = OwnerId::new(3);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut admissions, r1, 200, 1_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions, waiter, cpu0, r1)
            .expect("waiter registers");
        registry
            .register_best_effort(server, cpu0)
            .expect("server registers");

        let stale_token = registry
            .donate(&admissions, waiter, server, lock, cpu0)
            .expect("initial donate");
        registry
            .charge_owner(
                &mut admissions,
                server,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .expect("charge original admission");

        // Revoke r1 and immediately re-admit the same ReservationId with
        // identical CPU, parameters, service claim and profile.
        admissions.remove(r1).expect("revoke r1");
        admit_active(&mut admissions, r1, 200, 1_000, 0, true);

        assert_eq!(
            registry.effective_context(&admissions, server),
            Err(InheritanceError::AdmissionChanged(r1))
        );
        assert_eq!(
            registry.effective_context(&admissions, waiter),
            Err(InheritanceError::AdmissionChanged(r1))
        );
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                server,
                cpu0,
                60_000,
                Duration::from_micros(20),
            ),
            Err(InheritanceError::AdmissionChanged(r1))
        );
        assert_eq!(
            admissions
                .get(r1)
                .expect("replacement r1")
                .stats()
                .consumed(),
            Duration::ZERO
        );
        assert_eq!(
            admissions.get(r1).expect("replacement r1").remaining(),
            Duration::from_micros(200)
        );

        // Restoring the stale donation still succeeds for cleanup, and the
        // stale owner cannot donate or charge against the replacement either.
        let receipt = registry
            .restore(&stale_token, RestoreReason::Cancelled)
            .expect("cleanup stale donation");
        assert_eq!(receipt.charged(), Duration::from_micros(40));
        assert_eq!(
            registry.donate(&admissions, waiter, server, lock, cpu0),
            Err(InheritanceError::AdmissionChanged(r1))
        );
        assert_eq!(
            registry.charge_owner(
                &mut admissions,
                waiter,
                cpu0,
                60_000,
                Duration::from_micros(20),
            ),
            Err(InheritanceError::AdmissionChanged(r1))
        );

        // Unregister stale owner and bind a fresh owner to the replacement admission.
        registry
            .unregister_owner(waiter)
            .expect("unregister stale waiter");
        registry
            .register_reservation_owner(&admissions, replacement_waiter, cpu0, r1)
            .expect("register replacement waiter");
        let fresh_token = registry
            .donate(&admissions, replacement_waiter, server, lock, cpu0)
            .expect("donate against replacement admission");

        // A separate CpuAdmissions table on the same CPU with identical
        // settings must also be rejected as AdmissionChanged.
        let mut other_admissions = CpuAdmissions::new(cpu0);
        admit_active(&mut other_admissions, r1, 200, 1_000, 0, true);
        assert_eq!(
            registry.effective_context(&other_admissions, server),
            Err(InheritanceError::AdmissionChanged(r1))
        );
        assert_eq!(
            registry.charge_owner(
                &mut other_admissions,
                server,
                cpu0,
                50_000,
                Duration::from_micros(25),
            ),
            Err(InheritanceError::AdmissionChanged(r1))
        );
        assert_eq!(
            other_admissions
                .get(r1)
                .expect("other r1")
                .stats()
                .consumed(),
            Duration::ZERO
        );

        // The real replacement table still charges and restores normally.
        let charge = registry
            .charge_owner(
                &mut admissions,
                server,
                cpu0,
                50_000,
                Duration::from_micros(25),
            )
            .expect("charge genuine replacement table");
        assert_eq!(charge.reservation(), r1);
        assert_eq!(
            admissions
                .get(r1)
                .expect("replacement r1")
                .stats()
                .consumed(),
            Duration::from_micros(25)
        );
        let fresh_receipt = registry
            .restore(&fresh_token, RestoreReason::Released)
            .expect("restore fresh donation");
        assert_eq!(fresh_receipt.charged(), Duration::from_micros(25));
    }

    #[test]
    fn regression_same_reservation_id_on_different_cpus_are_independent() {
        let cpu0 = LogicalCpuId::new(0);
        let cpu1 = LogicalCpuId::new(1);
        let shared_res = ReservationId::new(1);
        let w0 = OwnerId::new(1);
        let w0_dup = OwnerId::new(2);
        let w0_replacement = OwnerId::new(3);
        let s0 = OwnerId::new(10);
        let w1 = OwnerId::new(101);
        let w1_dup = OwnerId::new(102);
        let s1 = OwnerId::new(110);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions0 = CpuAdmissions::new(cpu0);
        let mut admissions1 = CpuAdmissions::new(cpu1);
        admit_active(&mut admissions0, shared_res, 200, 1_000, 0, true);
        admit_active(&mut admissions1, shared_res, 300, 2_000, 0, true);

        let mut registry = InheritanceRegistry::new();
        registry
            .register_reservation_owner(&admissions0, w0, cpu0, shared_res)
            .expect("w0 registers shared_res on cpu0");
        registry
            .register_reservation_owner(&admissions1, w1, cpu1, shared_res)
            .expect("w1 registers same ReservationId independently on cpu1");
        registry.register_best_effort(s0, cpu0).expect("s0");
        registry.register_best_effort(s1, cpu1).expect("s1");

        // Same-CPU duplicate ownership is still rejected on each CPU.
        assert_eq!(
            registry.register_reservation_owner(&admissions0, w0_dup, cpu0, shared_res),
            Err(InheritanceError::ReservationAlreadyOwned {
                reservation: shared_res,
                owner: w0,
            })
        );
        assert_eq!(
            registry.register_reservation_owner(&admissions1, w1_dup, cpu1, shared_res),
            Err(InheritanceError::ReservationAlreadyOwned {
                reservation: shared_res,
                owner: w1,
            })
        );

        let d0 = registry
            .donate(&admissions0, w0, s0, lock, cpu0)
            .expect("cpu0 donation");
        let d1 = registry
            .donate(&admissions1, w1, s1, lock, cpu1)
            .expect("cpu1 donation");

        assert_eq!(
            registry.effective_context(&admissions0, s0),
            Ok(EffectiveContext::Donated {
                reservation: shared_res,
                origin_owner: w0,
                direct_donor: w0,
                via_donation: d0.id(),
                depth: 1,
            })
        );
        assert_eq!(
            registry.effective_context(&admissions1, s1),
            Ok(EffectiveContext::Donated {
                reservation: shared_res,
                origin_owner: w1,
                direct_donor: w1,
                via_donation: d1.id(),
                depth: 1,
            })
        );

        // Cross-CPU queries and charges remain rejected even with matching IDs.
        assert_eq!(
            registry.effective_context(&admissions1, s0),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: None,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );
        assert_eq!(
            registry.charge_owner(
                &mut admissions1,
                s0,
                cpu0,
                30_000,
                Duration::from_micros(30),
            ),
            Err(InheritanceError::CrossCpuNotAllowed {
                reservation: None,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );

        // Independent charges debit only their respective per-CPU reservation.
        registry
            .charge_owner(
                &mut admissions0,
                s0,
                cpu0,
                50_000,
                Duration::from_micros(50),
            )
            .expect("charge cpu0");
        registry
            .charge_owner(
                &mut admissions1,
                s1,
                cpu1,
                90_000,
                Duration::from_micros(90),
            )
            .expect("charge cpu1");
        assert_eq!(
            admissions0
                .get(shared_res)
                .expect("cpu0 res")
                .stats()
                .consumed(),
            Duration::from_micros(50)
        );
        assert_eq!(
            admissions1
                .get(shared_res)
                .expect("cpu1 res")
                .stats()
                .consumed(),
            Duration::from_micros(90)
        );

        // Owner death and unregister on cpu0 must not disturb cpu1's ownership.
        let death = registry.owner_died(w0).expect("w0 dies on cpu0");
        assert_eq!(death.total_restored(), 1);
        assert_eq!(
            registry.register_reservation_owner(&admissions1, w1_dup, cpu1, shared_res),
            Err(InheritanceError::ReservationAlreadyOwned {
                reservation: shared_res,
                owner: w1,
            })
        );
        registry
            .register_reservation_owner(&admissions0, w0_replacement, cpu0, shared_res)
            .expect("cpu0 reservation freed for replacement owner");
        registry
            .unregister_owner(w0_replacement)
            .expect("unregister cpu0 replacement");
        assert_eq!(
            registry.register_reservation_owner(&admissions1, w1_dup, cpu1, shared_res),
            Err(InheritanceError::ReservationAlreadyOwned {
                reservation: shared_res,
                owner: w1,
            })
        );
        assert_eq!(
            registry.effective_context(&admissions1, s1),
            Ok(EffectiveContext::Donated {
                reservation: shared_res,
                origin_owner: w1,
                direct_donor: w1,
                via_donation: d1.id(),
                depth: 1,
            })
        );

        let r1_receipt = registry
            .restore(&d1, RestoreReason::Released)
            .expect("restore cpu1 donation");
        assert_eq!(r1_receipt.charged(), Duration::from_micros(90));
        registry.unregister_owner(w1).expect("unregister w1");
        registry
            .register_reservation_owner(&admissions1, w1_dup, cpu1, shared_res)
            .expect("cpu1 reservation freed after w1 unregisters");
    }

    #[test]
    fn regression_exhausted_blocked_waiter_does_not_outrank_funded_blocked_waiter() {
        let cpu0 = LogicalCpuId::new(0);
        let r_throttled_earlier = ReservationId::new(1);
        let r_exhausted_blocked = ReservationId::new(2);
        let r_funded_blocked = ReservationId::new(3);
        let r_inactive = ReservationId::new(4);

        let w_throttled_earlier = OwnerId::new(1);
        let w_exhausted_blocked = OwnerId::new(2);
        let w_funded_blocked = OwnerId::new(3);
        let w_inactive = OwnerId::new(4);
        let server = OwnerId::new(50);
        let lock = WaitTarget::Lock(ResourceId::new(1));

        let mut admissions = CpuAdmissions::new(cpu0);

        // Throttled with earliest deadline d=300us (tier 2).
        admit_active(&mut admissions, r_throttled_earlier, 30, 300, 0, true);
        admissions
            .get_mut(r_throttled_earlier)
            .expect("throttled earlier")
            .account(30_000, Duration::from_micros(30))
            .expect("exhaust throttled earlier");
        assert_eq!(
            admissions
                .get(r_throttled_earlier)
                .expect("throttled earlier")
                .state(),
            ReservationState::Throttled
        );

        // Exhausted and then blocked from Throttled: Reservation::block leaves
        // state=Active with remaining==0 and d=400us (must be tier 2, not tier 1).
        admit_active(&mut admissions, r_exhausted_blocked, 40, 400, 0, true);
        {
            let mut handle = admissions
                .get_mut(r_exhausted_blocked)
                .expect("exhausted blocked");
            handle
                .account(40_000, Duration::from_micros(40))
                .expect("exhaust budget");
            handle.block(40_000).expect("block from Throttled");
        }
        let ex_blocked = admissions
            .get(r_exhausted_blocked)
            .expect("exhausted blocked");
        assert_eq!(ex_blocked.state(), ReservationState::Active);
        assert!(ex_blocked.remaining().is_zero());
        assert!(!ex_blocked.is_eligible());

        // Funded blocked waiter with later deadline d=800us and remaining=60us (tier 1).
        admit_active(&mut admissions, r_funded_blocked, 80, 800, 0, true);
        {
            let mut handle = admissions
                .get_mut(r_funded_blocked)
                .expect("funded blocked");
            handle
                .account(20_000, Duration::from_micros(20))
                .expect("partial charge");
            handle.block(20_000).expect("block with remaining budget");
        }
        let funded = admissions.get(r_funded_blocked).expect("funded blocked");
        assert_eq!(funded.state(), ReservationState::Active);
        assert_eq!(funded.remaining(), Duration::from_micros(60));
        assert!(!funded.is_eligible());

        // Inactive reservation with shortest relative deadline D=200us (tier 3).
        admissions
            .admit(
                r_inactive,
                ReservationParams::new(
                    Duration::from_micros(20),
                    Duration::from_micros(200),
                    Duration::from_micros(200),
                )
                .expect("inactive params"),
                ServiceClaim::Firm,
                profile(cpu0),
            )
            .expect("admit inactive");

        let mut registry = InheritanceRegistry::new();
        registry.register_best_effort(server, cpu0).expect("server");
        for (owner, res) in [
            (w_throttled_earlier, r_throttled_earlier),
            (w_exhausted_blocked, r_exhausted_blocked),
            (w_funded_blocked, r_funded_blocked),
            (w_inactive, r_inactive),
        ] {
            registry
                .register_reservation_owner(&admissions, owner, cpu0, res)
                .expect("register waiter");
        }

        let d_inactive = registry
            .donate(&admissions, w_inactive, server, lock, cpu0)
            .expect("donate inactive");
        let d_exhausted_blocked = registry
            .donate(&admissions, w_exhausted_blocked, server, lock, cpu0)
            .expect("donate exhausted blocked");
        // Tier 2 (exhausted blocked) beats tier 3 (inactive).
        assert_eq!(
            registry
                .effective_context(&admissions, server)
                .expect("effective")
                .reservation(),
            Some(r_exhausted_blocked)
        );

        let d_throttled_earlier = registry
            .donate(&admissions, w_throttled_earlier, server, lock, cpu0)
            .expect("donate throttled earlier");
        // Both are exhausted (tier 2), so earlier deadline d=300us beats d=400us.
        assert_eq!(
            registry
                .effective_context(&admissions, server)
                .expect("effective")
                .reservation(),
            Some(r_throttled_earlier)
        );

        let d_funded_blocked = registry
            .donate(&admissions, w_funded_blocked, server, lock, cpu0)
            .expect("donate funded blocked");
        // Tier 1 (blocked with remaining > 0, d=800us) must outrank both
        // exhausted blocked (d=400us) and Throttled (d=300us).
        assert_eq!(
            registry.effective_context(&admissions, server),
            Ok(EffectiveContext::Donated {
                reservation: r_funded_blocked,
                origin_owner: w_funded_blocked,
                direct_donor: w_funded_blocked,
                via_donation: d_funded_blocked.id(),
                depth: 1,
            })
        );

        for token in [
            &d_funded_blocked,
            &d_throttled_earlier,
            &d_exhausted_blocked,
            &d_inactive,
        ] {
            let receipt = registry
                .restore(token, RestoreReason::Released)
                .expect("restore");
            assert_eq!(receipt.reason(), RestoreReason::Released);
        }
    }
}
