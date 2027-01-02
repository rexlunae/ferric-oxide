//! Host-testable real-time reservation propagation across async work and scheme IPC.
//!
//! This module implements the first host-testable slice of Phase S S8
//! ([#190](https://github.com/rexlunae/ferric-oxide/issues/190)). It builds on
//! [`crate::reservation`] (partitioned EDF/CBS reservations) and models how an
//! admitted reservation's scheduling authority and execution-time accounting
//! travel with an admitted request across a microkernel service chain:
//!
//! ```text
//!   Caller ──► KernelWorker ──► Scheme ──► DownstreamDriver
//!     ▲            ▲              ▲               │
//!     └────────────┴──────────────┴───────────────┘  (return hops & settle once)
//! ```
//!
//! ## Authority and lifetime invariants
//!
//! - **Unforgeable request-scoped authority.** [`ReservationContext`] has no
//!   public constructor and is deliberately neither `Clone` nor `Copy`. The only
//!   way to mint one is through [`PropagationTracker::acquire`] or
//!   [`PropagationTracker::acquire_nested`] against an admitted reservation in
//!   [`CpuAdmissions`]. Fabricated reservation identifiers, unadmitted
//!   reservations, soft claims and revoked admissions are rejected with typed
//!   [`PropagationError`] values.
//! - **Independent of ambient worker context.** A worker or server may have its
//!   own [`AmbientContext`] (best-effort EEVDF or a different reservation).
//!   While an active [`ReservationContext`] is attached to a request,
//!   [`PropagationTracker::effective_reservation`] resolves to the request's
//!   owning reservation and [`PropagationTracker::charge`] attributes execution
//!   to that reservation rather than the ambient worker. Once the request
//!   settles, the ambient context is restored.
//! - **Multi-hop charge conservation.** [`PropagationTracker::enter_hop`],
//!   [`PropagationTracker::return_hop`] and [`PropagationTracker::charge`]
//!   accumulate per-hop execution totals in [`HopAccounting`] across
//!   [`PropagationHop::Caller`], [`PropagationHop::KernelWorker`],
//!   [`PropagationHop::Scheme`] and [`PropagationHop::DownstreamDriver`],
//!   attributing every charged interval directly to the owning admitted
//!   [`crate::reservation::Reservation`].
//! - **Exactly-once settlement and late-reply rejection.** Each request settles
//!   at most once through [`SettlementReason::Completed`],
//!   [`SettlementReason::Cancelled`], [`SettlementReason::TimedOut`] or
//!   [`SettlementReason::ServerDied`]. Settlement never replenishes the
//!   reservation. Any late reply ([`PropagationTracker::complete_reply`] or
//!   [`PropagationTracker::deliver_reply`]) arriving after settlement returns
//!   [`PropagationError::LateReply`] without charging or replenishing; any
//!   other post-settlement mutation returns [`PropagationError::AlreadySettled`].
//!   Settled request history is bounded to [`MAX_SETTLED_HISTORY`] entries for
//!   detailed reason lookup while monotonic request identifiers keep evicted
//!   settled requests permanently rejected without unbounded memory growth.
//! - **Serial same-owner nesting.** While a request holds its reservation,
//!   [`PropagationTracker::acquire_nested`] permits a nested call by the **same**
//!   `(ReservationId, OwnerId)` on the pinned CPU (up to [`MAX_NESTING_DEPTH`]),
//!   charging the nested execution to the same reservation budget without
//!   multiplying or replenishing it. A nested acquire naming a different
//!   reservation or owner is rejected with
//!   [`PropagationError::NestedOwnerMismatch`]. Nesting is strictly LIFO: while
//!   a child call is active, the parent cannot charge, spawn a sibling child or
//!   settle early ([`PropagationError::NestedCallActive`]).
//! - **No concurrent consumption (fail-closed single-holder policy).** This
//!   module enforces a **strict exclusive-lease rejection policy** rather than
//!   implicitly queuing concurrent contenders:
//!   - Every reservation is pinned to its admitted CPU; any acquire, nested
//!     acquire, charge, reply or replenishment targeting another CPU is rejected
//!     with [`PropagationError::CrossCpuNotAllowed`].
//!   - A second concurrent top-level acquire for a reservation that is already
//!     held on its pinned CPU is rejected immediately with
//!     [`PropagationError::AlreadyHeld`]. Callers serialize fan-out by settling
//!     one request before acquiring the next, or by nesting serially within the
//!     active request. A shared reservation can therefore never execute
//!     concurrently on multiple CPUs, double-charge or multiply its budget
//!     through fan-out.
//! - **Owner-only replenishment.** Replenishment authority belongs strictly to
//!   the reservation's registered [`OwnerId`]. [`PropagationTracker::replenish`]
//!   delegates to [`crate::reservation::ReservationHandle::tick`] only when the
//!   caller matches the bound owner; any non-owner (worker, scheme server,
//!   driver or another reservation's owner) is rejected with
//!   [`PropagationError::NotReservationOwner`].
//!
//! ## Scope and limits
//!
//! This module is `no_std`, `#![forbid(unsafe_code)]`, and sits behind the
//! crate's optional `alloc` feature alongside [`crate::reservation`]. It is
//! host-tested and is not yet wired into kernel IPC, scheme queues, async
//! workers, lock priority/bandwidth inheritance or user-scheme ABIs.
//!
//! # Examples
//!
//! ```
//! use core::time::Duration;
//! use ferric_sched_core::{
//!     CoreClass, CpuAdmissions, HardClaimSupport, LogicalCpuId, OwnerId, PropagationHop,
//!     PropagationTracker, ReservationId, ReservationParams, ReservationProfile, ServiceClaim,
//!     SettlementReason, TopologyEpoch,
//! };
//!
//! let cpu0 = LogicalCpuId::new(0);
//! let res_id = ReservationId::new(1);
//! let owner = OwnerId::new(42);
//! let params = ReservationParams::new(
//!     Duration::from_micros(500),
//!     Duration::from_millis(2),
//!     Duration::from_millis(2),
//! )
//! .expect("valid reservation parameters");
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
//!     handle.dispatch(0).expect("active reservation dispatches");
//! }
//!
//! let mut tracker = PropagationTracker::new();
//! tracker
//!     .register(&admissions, res_id, owner)
//!     .expect("admitted reservation registers");
//! let ctx = tracker
//!     .acquire(&admissions, res_id, owner, cpu0)
//!     .expect("owner acquires request context");
//! tracker
//!     .charge(&mut admissions, &ctx, cpu0, 40_000, Duration::from_micros(40))
//!     .expect("caller charge succeeds");
//! tracker
//!     .enter_hop(&ctx, PropagationHop::Scheme)
//!     .expect("hop transition succeeds");
//! tracker
//!     .charge(&mut admissions, &ctx, cpu0, 120_000, Duration::from_micros(80))
//!     .expect("scheme charge succeeds");
//! let receipt = tracker
//!     .settle(&ctx, SettlementReason::Completed)
//!     .expect("request settles once");
//! assert_eq!(receipt.accounting().caller(), Duration::from_micros(40));
//! assert_eq!(receipt.accounting().scheme(), Duration::from_micros(80));
//! assert_eq!(receipt.accounting().total(), Duration::from_micros(120));
//! ```

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::{
    fmt,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

// Monotonic per-instance tracker identity shared across all PropagationTracker
// instances. Exhaustion is permanent so live or stale handles can never collide.
static NEXT_TRACKER_ID: AtomicU64 = AtomicU64::new(1);

use crate::reservation::{
    CpuAdmissions, ReservationError, ReservationId, ReservationParams, ReservationProfile,
    ServiceClaim,
};
use crate::topology::LogicalCpuId;

/// Maximum active call-stack depth (root plus nested calls) for one reservation.
pub const MAX_NESTING_DEPTH: usize = 16;

/// Maximum hop-stack depth recorded within one propagated request.
pub const MAX_HOP_DEPTH: usize = 16;

/// Maximum number of recently settled requests retained with detailed reasons.
///
/// Requests settled before eviction remain permanently rejected by monotonic
/// [`PropagationRequestId`] bounds, so memory stays bounded without weakening
/// late-reply or double-settlement rejection.
pub const MAX_SETTLED_HISTORY: usize = 256;

/// Stable identity of an execution principal (reservation owner, worker or server).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OwnerId(u64);

impl OwnerId {
    /// Wraps a caller-assigned owner/principal identifier.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the wrapped identifier.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Monotonic identifier assigned to a propagated request on acquisition.
///
/// Callers cannot construct this type directly; it is minted only when
/// [`PropagationTracker`] accepts an admitted reservation acquisition.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PropagationRequestId {
    tracker_id: NonZeroU64,
    id: u64,
}

impl PropagationRequestId {
    /// Returns the numeric request identifier.
    pub const fn get(self) -> u64 {
        self.id
    }
}

/// Execution hop along a microkernel async/scheme service chain.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum PropagationHop {
    /// Execution in the originating client/caller context.
    Caller,
    /// Execution in a kernel async worker or syscall mediation path.
    KernelWorker,
    /// Execution in a kernel or user-space scheme server.
    Scheme,
    /// Execution in a downstream driver or device service.
    DownstreamDriver,
}

/// Ambient scheduling context of a worker or thread independent of a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AmbientContext {
    /// Best-effort EEVDF execution with no real-time reservation.
    BestEffort,
    /// An admitted real-time reservation belonging to the worker itself.
    Reservation(ReservationId),
}

impl AmbientContext {
    /// Returns the ambient reservation identity, if any.
    pub const fn reservation(self) -> Option<ReservationId> {
        match self {
            Self::BestEffort => None,
            Self::Reservation(id) => Some(id),
        }
    }
}

/// Terminal reason a propagated request settled its accounting and lease.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum SettlementReason {
    /// The request completed normally and returned to its caller.
    Completed,
    /// The request was explicitly cancelled before completion.
    Cancelled,
    /// The request timed out before completion.
    TimedOut,
    /// The scheme server or downstream driver serving the request died.
    ServerDied,
}

/// Lifecycle state observed for a tracked request identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RequestLifecycle {
    /// Request is active and holds (or is nested inside) its reservation lease.
    Active,
    /// Request settled exactly once; `None` indicates the detailed reason was
    /// evicted from the bounded recent-settlement cache.
    Settled(Option<SettlementReason>),
}

/// Accumulated measured execution time broken down by [`PropagationHop`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HopAccounting {
    caller: Duration,
    kernel_worker: Duration,
    scheme: Duration,
    downstream_driver: Duration,
    charge_count: u64,
}

impl HopAccounting {
    /// Creates zeroed per-hop accounting.
    pub const fn new() -> Self {
        Self {
            caller: Duration::ZERO,
            kernel_worker: Duration::ZERO,
            scheme: Duration::ZERO,
            downstream_driver: Duration::ZERO,
            charge_count: 0,
        }
    }

    /// Returns accumulated execution time charged at `hop`.
    pub const fn for_hop(self, hop: PropagationHop) -> Duration {
        match hop {
            PropagationHop::Caller => self.caller,
            PropagationHop::KernelWorker => self.kernel_worker,
            PropagationHop::Scheme => self.scheme,
            PropagationHop::DownstreamDriver => self.downstream_driver,
        }
    }

    /// Returns accumulated execution time charged at [`PropagationHop::Caller`].
    pub const fn caller(self) -> Duration {
        self.caller
    }

    /// Returns accumulated execution time charged at [`PropagationHop::KernelWorker`].
    pub const fn kernel_worker(self) -> Duration {
        self.kernel_worker
    }

    /// Returns accumulated execution time charged at [`PropagationHop::Scheme`].
    pub const fn scheme(self) -> Duration {
        self.scheme
    }

    /// Returns accumulated execution time charged at [`PropagationHop::DownstreamDriver`].
    pub const fn downstream_driver(self) -> Duration {
        self.downstream_driver
    }

    /// Returns the total execution time accumulated across every hop.
    pub const fn total(self) -> Duration {
        self.caller
            .saturating_add(self.kernel_worker)
            .saturating_add(self.scheme)
            .saturating_add(self.downstream_driver)
    }

    /// Returns the number of charge operations recorded in this summary.
    pub const fn charge_count(self) -> u64 {
        self.charge_count
    }

    fn record(&mut self, hop: PropagationHop, elapsed: Duration) {
        match hop {
            PropagationHop::Caller => self.caller = self.caller.saturating_add(elapsed),
            PropagationHop::KernelWorker => {
                self.kernel_worker = self.kernel_worker.saturating_add(elapsed);
            }
            PropagationHop::Scheme => self.scheme = self.scheme.saturating_add(elapsed),
            PropagationHop::DownstreamDriver => {
                self.downstream_driver = self.downstream_driver.saturating_add(elapsed);
            }
        }
        self.charge_count = self.charge_count.saturating_add(1);
    }

    const fn combined_with(self, other: Self) -> Self {
        Self {
            caller: self.caller.saturating_add(other.caller),
            kernel_worker: self.kernel_worker.saturating_add(other.kernel_worker),
            scheme: self.scheme.saturating_add(other.scheme),
            downstream_driver: self
                .downstream_driver
                .saturating_add(other.downstream_driver),
            charge_count: self.charge_count.saturating_add(other.charge_count),
        }
    }

    fn merge(&mut self, other: Self) {
        *self = self.combined_with(other);
    }
}

/// Authorized scheduling/reservation context carried by one admitted request.
///
/// This handle records the owning reservation identity, bound owner and
/// admitted profile independently of the ambient worker context. It has no
/// public constructor and is deliberately neither `Clone` nor `Copy`.
///
/// # Examples
///
/// Callers cannot fabricate a `ReservationContext` from raw identifiers:
///
/// ```compile_fail
/// use ferric_sched_core::{OwnerId, ReservationContext, ReservationId};
///
/// let _forged = ReservationContext::new(ReservationId::new(1), OwnerId::new(1));
/// ```
///
/// A `ReservationContext` cannot be cloned to fan out concurrent authority:
///
/// ```compile_fail
/// use ferric_sched_core::ReservationContext;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<ReservationContext>();
/// ```
#[derive(Debug, Eq, PartialEq)]
pub struct ReservationContext {
    tracker_id: NonZeroU64,
    request_id: PropagationRequestId,
    reservation: ReservationId,
    admission_id: NonZeroU64,
    owner: OwnerId,
    profile: ReservationProfile,
    params: ReservationParams,
    service_claim: ServiceClaim,
    parent: Option<PropagationRequestId>,
    nesting_depth: usize,
}

impl ReservationContext {
    /// Returns the monotonic identifier of this propagated request.
    pub const fn request_id(&self) -> PropagationRequestId {
        self.request_id
    }

    /// Returns the owning admitted reservation identifier.
    pub const fn reservation(&self) -> ReservationId {
        self.reservation
    }

    /// Returns the bound owner principal of the reservation.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns the pinned profile captured from the admitted reservation.
    pub const fn profile(&self) -> ReservationProfile {
        self.profile
    }

    /// Returns the CBS parameters captured from the admitted reservation.
    pub const fn params(&self) -> ReservationParams {
        self.params
    }

    /// Returns the effective service claim captured from the admitted reservation.
    pub const fn service_claim(&self) -> ServiceClaim {
        self.service_claim
    }

    /// Returns the parent request identifier when this is a nested call.
    pub const fn parent(&self) -> Option<PropagationRequestId> {
        self.parent
    }

    /// Returns the zero-based nesting depth (`0` for a root request).
    pub const fn nesting_depth(&self) -> usize {
        self.nesting_depth
    }
}

/// Server-side reply capability bound to one active request and hop.
///
/// Issued by [`PropagationTracker::issue_reply_token`] and consumed by
/// reference in [`PropagationTracker::deliver_reply`]. It has no public
/// constructor and is deliberately neither `Clone` nor `Copy`.
///
/// # Examples
///
/// A `ReplyToken` cannot be cloned to fabricate duplicate reply capabilities:
///
/// ```compile_fail
/// use ferric_sched_core::ReplyToken;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<ReplyToken>();
/// ```
#[derive(Debug, Eq, PartialEq)]
pub struct ReplyToken {
    tracker_id: NonZeroU64,
    request_id: PropagationRequestId,
    reservation: ReservationId,
    admission_id: NonZeroU64,
    owner: OwnerId,
    pinned_cpu: LogicalCpuId,
    hop: PropagationHop,
}

impl ReplyToken {
    /// Returns the request identifier bound to this reply token.
    pub const fn request_id(&self) -> PropagationRequestId {
        self.request_id
    }

    /// Returns the owning reservation identifier bound to this reply token.
    pub const fn reservation(&self) -> ReservationId {
        self.reservation
    }

    /// Returns the hop from which this reply token was issued.
    pub const fn hop(&self) -> PropagationHop {
        self.hop
    }
}

/// Final accounting summary returned once when a propagated request settles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettlementReceipt {
    request_id: PropagationRequestId,
    reservation: ReservationId,
    owner: OwnerId,
    reason: SettlementReason,
    accounting: HopAccounting,
    nested_accounting: HopAccounting,
}

impl SettlementReceipt {
    /// Returns the settled request identifier.
    pub const fn request_id(&self) -> PropagationRequestId {
        self.request_id
    }

    /// Returns the owning reservation identifier.
    pub const fn reservation(&self) -> ReservationId {
        self.reservation
    }

    /// Returns the bound owner principal.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// Returns the terminal reason that settled this request.
    pub const fn reason(&self) -> SettlementReason {
        self.reason
    }

    /// Returns per-hop charges recorded directly on this request.
    pub const fn accounting(&self) -> HopAccounting {
        self.accounting
    }

    /// Returns per-hop charges rolled up from settled nested child requests.
    pub const fn nested_accounting(&self) -> HopAccounting {
        self.nested_accounting
    }

    /// Returns combined direct and nested per-hop charges for this request.
    pub const fn total_accounting(&self) -> HopAccounting {
        self.accounting.combined_with(self.nested_accounting)
    }
}

/// Why a reservation propagation operation was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PropagationError {
    /// The reservation is not admitted in the supplied [`CpuAdmissions`].
    NotAdmitted(ReservationId),
    /// The reservation has not been registered with an owner in this tracker.
    UnregisteredReservation(ReservationId),
    /// The reservation is already registered in this tracker.
    AlreadyRegistered(ReservationId),
    /// The admitted reservation instance, profile, parameters or claim changed since registration.
    AdmissionChanged(ReservationId),
    /// The caller principal does not match the reservation's bound owner.
    NotReservationOwner {
        /// Reservation whose ownership check failed.
        reservation: ReservationId,
        /// Registered owner principal.
        expected: OwnerId,
        /// Principal presented by the caller.
        actual: OwnerId,
    },
    /// The operation targeted a CPU other than the reservation's pinned CPU.
    CrossCpuNotAllowed {
        /// Reservation pinned to `pinned_cpu`.
        reservation: ReservationId,
        /// Logical CPU the reservation was admitted on.
        pinned_cpu: LogicalCpuId,
        /// Different logical CPU presented by the caller.
        requested_cpu: LogicalCpuId,
    },
    /// A concurrent top-level acquire failed because the reservation is already held.
    AlreadyHeld {
        /// Reservation that is currently leased.
        reservation: ReservationId,
        /// Active request currently holding the reservation.
        holder: PropagationRequestId,
    },
    /// A nested acquire named a different reservation or owner than its parent.
    NestedOwnerMismatch {
        /// Reservation owned by the parent request.
        expected_reservation: ReservationId,
        /// Reservation requested for the nested call.
        actual_reservation: ReservationId,
        /// Owner principal of the parent request.
        expected_owner: OwnerId,
        /// Owner principal requested for the nested call.
        actual_owner: OwnerId,
    },
    /// A parent request cannot act or settle while a nested child call is active.
    NestedCallActive {
        /// Suspended parent request.
        parent: PropagationRequestId,
        /// Currently active nested child request.
        active_child: PropagationRequestId,
    },
    /// Nested call depth exceeded [`MAX_NESTING_DEPTH`].
    MaxNestingDepthExceeded {
        /// Configured nesting depth ceiling.
        max: usize,
    },
    /// Hop stack depth exceeded [`MAX_HOP_DEPTH`].
    MaxHopDepthExceeded {
        /// Configured hop stack depth ceiling.
        max: usize,
    },
    /// `return_hop` was called while already at the request's initial hop.
    AtRootHop(PropagationHop),
    /// The request already settled and cannot be mutated or settled again.
    AlreadySettled {
        /// Request identifier that already settled.
        request: PropagationRequestId,
        /// Original settlement reason, if still retained in recent history.
        settled_by: Option<SettlementReason>,
    },
    /// A late reply arrived after the request already settled.
    LateReply {
        /// Request identifier that already settled.
        request: PropagationRequestId,
        /// Original settlement reason, if still retained in recent history.
        settled_by: Option<SettlementReason>,
    },
    /// The request identifier was never issued by this tracker or did not match.
    UnknownRequest(PropagationRequestId),
    /// The monotonic request identifier space was exhausted.
    RequestIdExhausted,
    /// The underlying admitted CBS reservation rejected the charge.
    Reservation(ReservationError),
}

impl fmt::Display for PropagationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAdmitted(id) => {
                write!(f, "reservation {} is not admitted", id.get())
            }
            Self::UnregisteredReservation(id) => {
                write!(
                    f,
                    "reservation {} is not registered for propagation",
                    id.get()
                )
            }
            Self::AlreadyRegistered(id) => {
                write!(f, "reservation {} is already registered", id.get())
            }
            Self::AdmissionChanged(id) => {
                write!(
                    f,
                    "admitted reservation instance, profile or parameters changed for reservation {}",
                    id.get()
                )
            }
            Self::NotReservationOwner {
                reservation,
                expected,
                actual,
            } => write!(
                f,
                "principal {} is not owner {} of reservation {}",
                actual.get(),
                expected.get(),
                reservation.get()
            ),
            Self::CrossCpuNotAllowed {
                reservation,
                pinned_cpu,
                requested_cpu,
            } => write!(
                f,
                "reservation {} is pinned to CPU {} and cannot execute on CPU {}",
                reservation.get(),
                pinned_cpu.get(),
                requested_cpu.get()
            ),
            Self::AlreadyHeld {
                reservation,
                holder,
            } => write!(
                f,
                "reservation {} is already held by active request {}",
                reservation.get(),
                holder.get()
            ),
            Self::NestedOwnerMismatch {
                expected_reservation,
                actual_reservation,
                expected_owner,
                actual_owner,
            } => write!(
                f,
                "nested acquire for reservation {} / owner {} does not match parent reservation {} / owner {}",
                actual_reservation.get(),
                actual_owner.get(),
                expected_reservation.get(),
                expected_owner.get()
            ),
            Self::NestedCallActive {
                parent,
                active_child,
            } => write!(
                f,
                "request {} has active nested child request {}",
                parent.get(),
                active_child.get()
            ),
            Self::MaxNestingDepthExceeded { max } => {
                write!(f, "nested call depth exceeded maximum of {max}")
            }
            Self::MaxHopDepthExceeded { max } => {
                write!(f, "hop stack depth exceeded maximum of {max}")
            }
            Self::AtRootHop(hop) => {
                write!(f, "cannot return past initial request hop {hop:?}")
            }
            Self::AlreadySettled {
                request,
                settled_by,
            } => write!(
                f,
                "request {} already settled ({settled_by:?})",
                request.get()
            ),
            Self::LateReply {
                request,
                settled_by,
            } => write!(
                f,
                "late reply rejected for request {} already settled by {settled_by:?}",
                request.get()
            ),
            Self::UnknownRequest(id) => {
                write!(f, "unknown propagated request {}", id.get())
            }
            Self::RequestIdExhausted => {
                f.write_str("propagated request identifier space exhausted")
            }
            Self::Reservation(err) => write!(f, "reservation accounting failed: {err}"),
        }
    }
}

impl core::error::Error for PropagationError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Reservation(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct RegisteredReservation {
    admission_id: NonZeroU64,
    owner: OwnerId,
    profile: ReservationProfile,
    params: ReservationParams,
    service_claim: ServiceClaim,
    active_stack: Vec<PropagationRequestId>,
    cumulative_accounting: HopAccounting,
}

#[derive(Clone, Copy, Debug)]
struct HopStack {
    hops: [PropagationHop; MAX_HOP_DEPTH],
    len: usize,
}

impl HopStack {
    const fn new(initial: PropagationHop) -> Self {
        let mut hops = [PropagationHop::Caller; MAX_HOP_DEPTH];
        hops[0] = initial;
        Self { hops, len: 1 }
    }

    fn current(&self) -> PropagationHop {
        self.hops
            .get(self.len.saturating_sub(1))
            .copied()
            .unwrap_or(PropagationHop::Caller)
    }

    fn push(&mut self, hop: PropagationHop) -> Result<(), PropagationError> {
        if self.len >= MAX_HOP_DEPTH {
            return Err(PropagationError::MaxHopDepthExceeded { max: MAX_HOP_DEPTH });
        }
        if let Some(slot) = self.hops.get_mut(self.len) {
            *slot = hop;
            self.len += 1;
            Ok(())
        } else {
            Err(PropagationError::MaxHopDepthExceeded { max: MAX_HOP_DEPTH })
        }
    }

    fn pop(&mut self) -> Result<PropagationHop, PropagationError> {
        if self.len <= 1 {
            return Err(PropagationError::AtRootHop(self.current()));
        }
        self.len -= 1;
        Ok(self.current())
    }
}

#[derive(Debug)]
struct ActiveRequest {
    request_id: PropagationRequestId,
    reservation: ReservationId,
    admission_id: NonZeroU64,
    owner: OwnerId,
    profile: ReservationProfile,
    params: ReservationParams,
    service_claim: ServiceClaim,
    parent: Option<PropagationRequestId>,
    nesting_depth: usize,
    hops: HopStack,
    accounting: HopAccounting,
    nested_accounting: HopAccounting,
}

impl ActiveRequest {
    fn matches_context(&self, ctx: &ReservationContext) -> bool {
        self.request_id == ctx.request_id
            && self.reservation == ctx.reservation
            && self.admission_id == ctx.admission_id
            && self.owner == ctx.owner
            && self.profile == ctx.profile
            && self.params == ctx.params
            && self.service_claim == ctx.service_claim
            && self.parent == ctx.parent
            && self.nesting_depth == ctx.nesting_depth
    }
}

#[derive(Clone, Copy, Debug)]
struct SettledRecord {
    admission_id: NonZeroU64,
    receipt: SettlementReceipt,
}

#[derive(Clone, Copy, Debug)]
struct HopCharge {
    request_id: PropagationRequestId,
    hop: PropagationHop,
    cpu: LogicalCpuId,
    now: u128,
    elapsed: Duration,
}

/// Host-testable coordinator for authorized reservation propagation and accounting.
///
/// Tracks owner bindings, exclusive per-reservation active request stacks,
/// per-hop charge attribution and bounded settled-request history. See the
/// [module documentation](self) for the single-holder rejection policy,
/// serial same-owner nesting rules and exactly-once settlement invariants.
#[derive(Debug)]
pub struct PropagationTracker {
    tracker_id: Option<NonZeroU64>,
    reservations: BTreeMap<ReservationId, RegisteredReservation>,
    active_requests: BTreeMap<PropagationRequestId, ActiveRequest>,
    settled_history: BTreeMap<PropagationRequestId, SettledRecord>,
    settled_order: VecDeque<PropagationRequestId>,
    next_request_id: u64,
}

impl Default for PropagationTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PropagationTracker {
    /// Creates an empty propagation tracker.
    pub const fn new() -> Self {
        Self {
            tracker_id: None,
            reservations: BTreeMap::new(),
            active_requests: BTreeMap::new(),
            settled_history: BTreeMap::new(),
            settled_order: VecDeque::new(),
            next_request_id: 1,
        }
    }

    /// Registers an admitted reservation with its sole replenishment and root-acquire owner.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::NotAdmitted`], [`PropagationError::AlreadyRegistered`]
    /// or [`PropagationError::CrossCpuNotAllowed`].
    pub fn register(
        &mut self,
        admissions: &CpuAdmissions,
        reservation: ReservationId,
        owner: OwnerId,
    ) -> Result<(), PropagationError> {
        if self.reservations.contains_key(&reservation) {
            return Err(PropagationError::AlreadyRegistered(reservation));
        }
        let (admission_id, admitted) = admissions
            .get_admitted(reservation)
            .ok_or(PropagationError::NotAdmitted(reservation))?;
        let profile = admitted.profile();
        if admissions.cpu() != profile.cpu() {
            return Err(PropagationError::CrossCpuNotAllowed {
                reservation,
                pinned_cpu: profile.cpu(),
                requested_cpu: admissions.cpu(),
            });
        }
        self.reservations.insert(
            reservation,
            RegisteredReservation {
                admission_id,
                owner,
                profile,
                params: admitted.params(),
                service_claim: admitted.service_claim(),
                active_stack: Vec::new(),
                cumulative_accounting: HopAccounting::new(),
            },
        );
        Ok(())
    }

    /// Removes a registered reservation that has no active request.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::UnregisteredReservation`] or
    /// [`PropagationError::AlreadyHeld`].
    pub fn unregister(&mut self, reservation: ReservationId) -> Result<(), PropagationError> {
        let entry = self
            .reservations
            .get(&reservation)
            .ok_or(PropagationError::UnregisteredReservation(reservation))?;
        if let Some(&holder) = entry.active_stack.last() {
            return Err(PropagationError::AlreadyHeld {
                reservation,
                holder,
            });
        }
        self.reservations.remove(&reservation);
        Ok(())
    }

    /// Returns the registered owner principal for `reservation`, if registered.
    pub fn owner_of(&self, reservation: ReservationId) -> Option<OwnerId> {
        self.reservations.get(&reservation).map(|entry| entry.owner)
    }

    /// Returns the currently active top-of-stack request holding `reservation`, if any.
    pub fn active_holder(&self, reservation: ReservationId) -> Option<PropagationRequestId> {
        self.reservations
            .get(&reservation)
            .and_then(|entry| entry.active_stack.last().copied())
    }

    /// Acquires an authorized [`ReservationContext`] for a new top-level request.
    ///
    /// # Errors
    ///
    /// Returns a typed [`PropagationError`] when the reservation is unadmitted,
    /// unregistered, changed, owned by a different principal, pinned to another
    /// CPU, or already held by an active request.
    pub fn acquire(
        &mut self,
        admissions: &CpuAdmissions,
        reservation: ReservationId,
        owner: OwnerId,
        cpu: LogicalCpuId,
    ) -> Result<ReservationContext, PropagationError> {
        let (admission_id, expected_owner, profile, params, service_claim, holder) =
            match self.reservations.get(&reservation) {
                Some(entry) => (
                    entry.admission_id,
                    entry.owner,
                    entry.profile,
                    entry.params,
                    entry.service_claim,
                    entry.active_stack.last().copied(),
                ),
                None => {
                    return if admissions.get(reservation).is_none() {
                        Err(PropagationError::NotAdmitted(reservation))
                    } else {
                        Err(PropagationError::UnregisteredReservation(reservation))
                    };
                }
            };
        if owner != expected_owner {
            return Err(PropagationError::NotReservationOwner {
                reservation,
                expected: expected_owner,
                actual: owner,
            });
        }
        if cpu != profile.cpu() {
            return Err(PropagationError::CrossCpuNotAllowed {
                reservation,
                pinned_cpu: profile.cpu(),
                requested_cpu: cpu,
            });
        }
        Self::verify_admission(
            admissions,
            reservation,
            admission_id,
            profile,
            params,
            service_claim,
        )?;
        if let Some(holder) = holder {
            return Err(PropagationError::AlreadyHeld {
                reservation,
                holder,
            });
        }
        let request_id = self.allocate_request_id()?;
        if let Some(entry) = self.reservations.get_mut(&reservation) {
            entry.active_stack.push(request_id);
        }
        self.active_requests.insert(
            request_id,
            ActiveRequest {
                request_id,
                reservation,
                admission_id,
                owner,
                profile,
                params,
                service_claim,
                parent: None,
                nesting_depth: 0,
                hops: HopStack::new(PropagationHop::Caller),
                accounting: HopAccounting::new(),
                nested_accounting: HopAccounting::new(),
            },
        );
        Ok(ReservationContext {
            tracker_id: request_id.tracker_id,
            request_id,
            reservation,
            admission_id,
            owner,
            profile,
            params,
            service_claim,
            parent: None,
            nesting_depth: 0,
        })
    }

    /// Acquires a serial nested [`ReservationContext`] inside an active parent request.
    ///
    /// # Errors
    ///
    /// Returns a typed [`PropagationError`] when `parent` is settled or has an
    /// active child, when `reservation` or `owner` differs from `parent`, when
    /// `cpu` differs from the pinned CPU, when the admission changed, or when
    /// nesting exceeds [`MAX_NESTING_DEPTH`].
    pub fn acquire_nested(
        &mut self,
        admissions: &CpuAdmissions,
        parent: &ReservationContext,
        reservation: ReservationId,
        owner: OwnerId,
        cpu: LogicalCpuId,
        initial_hop: PropagationHop,
    ) -> Result<ReservationContext, PropagationError> {
        let (parent_res, admission_id, parent_owner, profile, params, service_claim, parent_depth) = {
            let active = self.active_top_request(parent, false)?;
            (
                active.reservation,
                active.admission_id,
                active.owner,
                active.profile,
                active.params,
                active.service_claim,
                active.nesting_depth,
            )
        };
        if reservation != parent_res || owner != parent_owner {
            return Err(PropagationError::NestedOwnerMismatch {
                expected_reservation: parent_res,
                actual_reservation: reservation,
                expected_owner: parent_owner,
                actual_owner: owner,
            });
        }
        if cpu != profile.cpu() {
            return Err(PropagationError::CrossCpuNotAllowed {
                reservation,
                pinned_cpu: profile.cpu(),
                requested_cpu: cpu,
            });
        }
        Self::verify_admission(
            admissions,
            reservation,
            admission_id,
            profile,
            params,
            service_claim,
        )?;
        let current_depth = self
            .reservations
            .get(&reservation)
            .map_or(0, |entry| entry.active_stack.len());
        if current_depth >= MAX_NESTING_DEPTH {
            return Err(PropagationError::MaxNestingDepthExceeded {
                max: MAX_NESTING_DEPTH,
            });
        }
        let request_id = self.allocate_request_id()?;
        let nesting_depth = parent_depth.saturating_add(1);
        if let Some(entry) = self.reservations.get_mut(&reservation) {
            entry.active_stack.push(request_id);
        }
        self.active_requests.insert(
            request_id,
            ActiveRequest {
                request_id,
                reservation,
                admission_id,
                owner,
                profile,
                params,
                service_claim,
                parent: Some(parent.request_id),
                nesting_depth,
                hops: HopStack::new(initial_hop),
                accounting: HopAccounting::new(),
                nested_accounting: HopAccounting::new(),
            },
        );
        Ok(ReservationContext {
            tracker_id: request_id.tracker_id,
            request_id,
            reservation,
            admission_id,
            owner,
            profile,
            params,
            service_claim,
            parent: Some(parent.request_id),
            nesting_depth,
        })
    }

    /// Pushes a downstream hop onto an active request's call chain.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::UnknownRequest`],
    /// [`PropagationError::AlreadySettled`], [`PropagationError::NestedCallActive`]
    /// or [`PropagationError::MaxHopDepthExceeded`].
    pub fn enter_hop(
        &mut self,
        ctx: &ReservationContext,
        hop: PropagationHop,
    ) -> Result<(), PropagationError> {
        let request_id = self.active_top_request(ctx, false)?.request_id;
        if let Some(active) = self.active_requests.get_mut(&request_id) {
            active.hops.push(hop)
        } else {
            Err(PropagationError::UnknownRequest(request_id))
        }
    }

    /// Pops the current hop and returns the hop resumed on the return path.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::UnknownRequest`],
    /// [`PropagationError::AlreadySettled`], [`PropagationError::NestedCallActive`]
    /// or [`PropagationError::AtRootHop`].
    pub fn return_hop(
        &mut self,
        ctx: &ReservationContext,
    ) -> Result<PropagationHop, PropagationError> {
        let request_id = self.active_top_request(ctx, false)?.request_id;
        if let Some(active) = self.active_requests.get_mut(&request_id) {
            active.hops.pop()
        } else {
            Err(PropagationError::UnknownRequest(request_id))
        }
    }

    /// Charges measured execution at the request's current hop to its owning reservation.
    ///
    /// A zero-duration charge validates the request, CPU pinning and admission,
    /// then returns without accounting, bumping `charge_count` or triggering
    /// CBS deadline replenishment.
    ///
    /// # Errors
    ///
    /// Returns a typed [`PropagationError`] if the request is unknown, settled,
    /// suspended by a nested child, executing on the wrong CPU, unadmitted or
    /// rejected by the underlying [`crate::reservation::Reservation`].
    pub fn charge(
        &mut self,
        admissions: &mut CpuAdmissions,
        ctx: &ReservationContext,
        cpu: LogicalCpuId,
        now: u128,
        elapsed: Duration,
    ) -> Result<(), PropagationError> {
        let (request_id, hop) = {
            let active = self.active_top_request(ctx, false)?;
            (active.request_id, active.hops.current())
        };
        self.charge_active_hop(
            admissions,
            HopCharge {
                request_id,
                hop,
                cpu,
                now,
                elapsed,
            },
        )
    }

    /// Issues a reply token bound to an active request's current hop.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::UnknownRequest`],
    /// [`PropagationError::AlreadySettled`] or [`PropagationError::NestedCallActive`].
    pub fn issue_reply_token(
        &self,
        ctx: &ReservationContext,
    ) -> Result<ReplyToken, PropagationError> {
        let active = self.active_top_request(ctx, false)?;
        Ok(ReplyToken {
            tracker_id: ctx.tracker_id,
            request_id: active.request_id,
            reservation: active.reservation,
            admission_id: active.admission_id,
            owner: active.owner,
            pinned_cpu: active.profile.cpu(),
            hop: active.hops.current(),
        })
    }

    /// Charges final reply execution and settles the request as [`SettlementReason::Completed`].
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::LateReply`] if the request already settled
    /// (without charging or replenishing), or another typed [`PropagationError`].
    pub fn complete_reply(
        &mut self,
        admissions: &mut CpuAdmissions,
        ctx: &ReservationContext,
        cpu: LogicalCpuId,
        now: u128,
        elapsed: Duration,
    ) -> Result<SettlementReceipt, PropagationError> {
        let (request_id, hop) = {
            let active = self.active_top_request(ctx, true)?;
            (active.request_id, active.hops.current())
        };
        self.charge_active_hop(
            admissions,
            HopCharge {
                request_id,
                hop,
                cpu,
                now,
                elapsed,
            },
        )?;
        self.settle_active(request_id, SettlementReason::Completed)
    }

    /// Delivers a server reply using a [`ReplyToken`], charging its bound hop and settling once.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::LateReply`] if the request already settled
    /// (without charging or replenishing), or another typed [`PropagationError`].
    pub fn deliver_reply(
        &mut self,
        admissions: &mut CpuAdmissions,
        token: &ReplyToken,
        cpu: LogicalCpuId,
        now: u128,
        elapsed: Duration,
    ) -> Result<SettlementReceipt, PropagationError> {
        let request_id = self.active_top_by_reply_token(token)?.request_id;
        self.charge_active_hop(
            admissions,
            HopCharge {
                request_id,
                hop: token.hop,
                cpu,
                now,
                elapsed,
            },
        )?;
        self.settle_active(request_id, SettlementReason::Completed)
    }

    /// Settles an active request exactly once with `reason`, without replenishing.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::AlreadySettled`],
    /// [`PropagationError::NestedCallActive`] or [`PropagationError::UnknownRequest`].
    pub fn settle(
        &mut self,
        ctx: &ReservationContext,
        reason: SettlementReason,
    ) -> Result<SettlementReceipt, PropagationError> {
        let request_id = self.active_top_request(ctx, false)?.request_id;
        self.settle_active(request_id, reason)
    }

    /// Services CBS replenishment for `reservation` on behalf of its registered owner only.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::NotReservationOwner`] for any non-owner, or
    /// [`PropagationError::UnregisteredReservation`], [`PropagationError::NotAdmitted`],
    /// [`PropagationError::AdmissionChanged`] or [`PropagationError::CrossCpuNotAllowed`].
    pub fn replenish(
        &self,
        admissions: &mut CpuAdmissions,
        reservation: ReservationId,
        caller: OwnerId,
        now: u128,
    ) -> Result<(), PropagationError> {
        let entry = self
            .reservations
            .get(&reservation)
            .ok_or(PropagationError::UnregisteredReservation(reservation))?;
        if caller != entry.owner {
            return Err(PropagationError::NotReservationOwner {
                reservation,
                expected: entry.owner,
                actual: caller,
            });
        }
        Self::verify_admission(
            admissions,
            reservation,
            entry.admission_id,
            entry.profile,
            entry.params,
            entry.service_claim,
        )?;
        let mut handle = admissions
            .get_mut(reservation)
            .ok_or(PropagationError::NotAdmitted(reservation))?;
        handle.tick(now);
        Ok(())
    }

    /// Resolves the effective reservation given an ambient worker context and optional request.
    ///
    /// While `request` is active in this tracker, its owning reservation takes
    /// precedence over `ambient`. Once `request` has settled (or when `None`),
    /// `ambient`'s reservation is restored.
    pub fn effective_reservation(
        &self,
        ambient: AmbientContext,
        request: Option<&ReservationContext>,
    ) -> Option<ReservationId> {
        if let Some(ctx) = request
            && self.owns_tracker_id(ctx.tracker_id)
            && ctx.request_id.tracker_id == ctx.tracker_id
            && let Some(active) = self.active_requests.get(&ctx.request_id)
            && active.matches_context(ctx)
        {
            return Some(active.reservation);
        }
        ambient.reservation()
    }

    /// Returns the current hop of an active request.
    ///
    /// # Errors
    ///
    /// Returns [`PropagationError::AlreadySettled`] or [`PropagationError::UnknownRequest`].
    pub fn current_hop(
        &self,
        request: PropagationRequestId,
    ) -> Result<PropagationHop, PropagationError> {
        if !self.owns_tracker_id(request.tracker_id) {
            return Err(PropagationError::UnknownRequest(request));
        }
        if let Some(active) = self.active_requests.get(&request) {
            Ok(active.hops.current())
        } else {
            Err(self.classify_inactive_request(request, false))
        }
    }

    /// Returns the lifecycle state of `request`, if known to this tracker.
    pub fn request_lifecycle(&self, request: PropagationRequestId) -> Option<RequestLifecycle> {
        if !self.owns_tracker_id(request.tracker_id) {
            return None;
        }
        if self.active_requests.contains_key(&request) {
            Some(RequestLifecycle::Active)
        } else if let Some(record) = self.settled_history.get(&request) {
            Some(RequestLifecycle::Settled(Some(record.receipt.reason)))
        } else if request.id > 0 && request.id < self.next_request_id {
            Some(RequestLifecycle::Settled(None))
        } else {
            None
        }
    }

    /// Returns direct per-hop accounting recorded on `request`, if active or recently settled.
    pub fn request_accounting(&self, request: PropagationRequestId) -> Option<HopAccounting> {
        if !self.owns_tracker_id(request.tracker_id) {
            return None;
        }
        if let Some(active) = self.active_requests.get(&request) {
            Some(active.accounting)
        } else {
            self.settled_history
                .get(&request)
                .map(|record| record.receipt.accounting)
        }
    }

    /// Returns combined direct and settled-nested per-hop accounting for `request`.
    pub fn request_total_accounting(&self, request: PropagationRequestId) -> Option<HopAccounting> {
        if !self.owns_tracker_id(request.tracker_id) {
            return None;
        }
        if let Some(active) = self.active_requests.get(&request) {
            Some(active.accounting.combined_with(active.nested_accounting))
        } else {
            self.settled_history
                .get(&request)
                .map(|record| record.receipt.total_accounting())
        }
    }

    /// Returns cumulative per-hop accounting attributed to `reservation`, if registered.
    pub fn reservation_accounting(&self, reservation: ReservationId) -> Option<HopAccounting> {
        self.reservations
            .get(&reservation)
            .map(|entry| entry.cumulative_accounting)
    }

    fn ensure_tracker_id(&mut self) -> Result<NonZeroU64, PropagationError> {
        if let Some(id) = self.tracker_id {
            return Ok(id);
        }
        let raw = NEXT_TRACKER_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| PropagationError::RequestIdExhausted)?;
        let id = NonZeroU64::new(raw).ok_or(PropagationError::RequestIdExhausted)?;
        self.tracker_id = Some(id);
        Ok(id)
    }

    fn owns_tracker_id(&self, tracker_id: NonZeroU64) -> bool {
        self.tracker_id == Some(tracker_id)
    }

    fn allocate_request_id(&mut self) -> Result<PropagationRequestId, PropagationError> {
        let id = self.next_request_id;
        let next = id
            .checked_add(1)
            .ok_or(PropagationError::RequestIdExhausted)?;
        let tracker_id = self.ensure_tracker_id()?;
        self.next_request_id = next;
        Ok(PropagationRequestId { tracker_id, id })
    }

    fn verify_admission(
        admissions: &CpuAdmissions,
        reservation: ReservationId,
        expected_admission_id: NonZeroU64,
        expected_profile: ReservationProfile,
        expected_params: ReservationParams,
        expected_claim: ServiceClaim,
    ) -> Result<(), PropagationError> {
        if admissions.cpu() != expected_profile.cpu() {
            return Err(PropagationError::CrossCpuNotAllowed {
                reservation,
                pinned_cpu: expected_profile.cpu(),
                requested_cpu: admissions.cpu(),
            });
        }
        let (admission_id, admitted) = admissions
            .get_admitted(reservation)
            .ok_or(PropagationError::NotAdmitted(reservation))?;
        if admission_id != expected_admission_id
            || admitted.profile() != expected_profile
            || admitted.params() != expected_params
            || admitted.service_claim() != expected_claim
        {
            return Err(PropagationError::AdmissionChanged(reservation));
        }
        Ok(())
    }

    fn classify_inactive_request(
        &self,
        request: PropagationRequestId,
        as_late_reply: bool,
    ) -> PropagationError {
        if !self.owns_tracker_id(request.tracker_id) {
            return PropagationError::UnknownRequest(request);
        }
        if let Some(record) = self.settled_history.get(&request) {
            if as_late_reply {
                PropagationError::LateReply {
                    request,
                    settled_by: Some(record.receipt.reason),
                }
            } else {
                PropagationError::AlreadySettled {
                    request,
                    settled_by: Some(record.receipt.reason),
                }
            }
        } else if request.id > 0 && request.id < self.next_request_id {
            if as_late_reply {
                PropagationError::LateReply {
                    request,
                    settled_by: None,
                }
            } else {
                PropagationError::AlreadySettled {
                    request,
                    settled_by: None,
                }
            }
        } else {
            PropagationError::UnknownRequest(request)
        }
    }

    fn classify_inactive_context(
        &self,
        ctx: &ReservationContext,
        as_late_reply: bool,
    ) -> PropagationError {
        if !self.owns_tracker_id(ctx.tracker_id) || ctx.request_id.tracker_id != ctx.tracker_id {
            return PropagationError::UnknownRequest(ctx.request_id);
        }
        if let Some(record) = self.settled_history.get(&ctx.request_id) {
            if record.receipt.reservation != ctx.reservation
                || record.admission_id != ctx.admission_id
                || record.receipt.owner != ctx.owner
            {
                return PropagationError::UnknownRequest(ctx.request_id);
            }
            if as_late_reply {
                PropagationError::LateReply {
                    request: ctx.request_id,
                    settled_by: Some(record.receipt.reason),
                }
            } else {
                PropagationError::AlreadySettled {
                    request: ctx.request_id,
                    settled_by: Some(record.receipt.reason),
                }
            }
        } else {
            self.classify_inactive_request(ctx.request_id, as_late_reply)
        }
    }

    fn classify_inactive_reply_token(&self, token: &ReplyToken) -> PropagationError {
        if !self.owns_tracker_id(token.tracker_id)
            || token.request_id.tracker_id != token.tracker_id
        {
            return PropagationError::UnknownRequest(token.request_id);
        }
        if let Some(record) = self.settled_history.get(&token.request_id) {
            if record.receipt.reservation != token.reservation
                || record.admission_id != token.admission_id
                || record.receipt.owner != token.owner
            {
                return PropagationError::UnknownRequest(token.request_id);
            }
            PropagationError::LateReply {
                request: token.request_id,
                settled_by: Some(record.receipt.reason),
            }
        } else {
            self.classify_inactive_request(token.request_id, true)
        }
    }

    fn active_top_request(
        &self,
        ctx: &ReservationContext,
        as_late_reply: bool,
    ) -> Result<&ActiveRequest, PropagationError> {
        if !self.owns_tracker_id(ctx.tracker_id) || ctx.request_id.tracker_id != ctx.tracker_id {
            return Err(PropagationError::UnknownRequest(ctx.request_id));
        }
        let active = self
            .active_requests
            .get(&ctx.request_id)
            .ok_or_else(|| self.classify_inactive_context(ctx, as_late_reply))?;
        if !active.matches_context(ctx) {
            return Err(PropagationError::UnknownRequest(ctx.request_id));
        }
        let top = self
            .reservations
            .get(&active.reservation)
            .and_then(|entry| entry.active_stack.last().copied());
        match top {
            Some(top_id) if top_id == ctx.request_id => Ok(active),
            Some(active_child) => Err(PropagationError::NestedCallActive {
                parent: ctx.request_id,
                active_child,
            }),
            None => Err(PropagationError::UnknownRequest(ctx.request_id)),
        }
    }

    fn active_top_by_reply_token(
        &self,
        token: &ReplyToken,
    ) -> Result<&ActiveRequest, PropagationError> {
        if !self.owns_tracker_id(token.tracker_id)
            || token.request_id.tracker_id != token.tracker_id
        {
            return Err(PropagationError::UnknownRequest(token.request_id));
        }
        let active = self
            .active_requests
            .get(&token.request_id)
            .ok_or_else(|| self.classify_inactive_reply_token(token))?;
        if active.reservation != token.reservation
            || active.admission_id != token.admission_id
            || active.owner != token.owner
            || active.profile.cpu() != token.pinned_cpu
        {
            return Err(PropagationError::UnknownRequest(token.request_id));
        }
        let top = self
            .reservations
            .get(&active.reservation)
            .and_then(|entry| entry.active_stack.last().copied());
        match top {
            Some(top_id) if top_id == token.request_id => Ok(active),
            Some(active_child) => Err(PropagationError::NestedCallActive {
                parent: token.request_id,
                active_child,
            }),
            None => Err(PropagationError::UnknownRequest(token.request_id)),
        }
    }

    fn charge_active_hop(
        &mut self,
        admissions: &mut CpuAdmissions,
        charge: HopCharge,
    ) -> Result<(), PropagationError> {
        let (reservation, admission_id, profile, params, service_claim) = {
            let active = self
                .active_requests
                .get(&charge.request_id)
                .ok_or(PropagationError::UnknownRequest(charge.request_id))?;
            (
                active.reservation,
                active.admission_id,
                active.profile,
                active.params,
                active.service_claim,
            )
        };
        if charge.cpu != profile.cpu() {
            return Err(PropagationError::CrossCpuNotAllowed {
                reservation,
                pinned_cpu: profile.cpu(),
                requested_cpu: charge.cpu,
            });
        }
        Self::verify_admission(
            admissions,
            reservation,
            admission_id,
            profile,
            params,
            service_claim,
        )?;
        if !charge.elapsed.is_zero() {
            let mut handle = admissions
                .get_mut(reservation)
                .ok_or(PropagationError::NotAdmitted(reservation))?;
            handle
                .account(charge.now, charge.elapsed)
                .map_err(PropagationError::Reservation)?;
            if let Some(active) = self.active_requests.get_mut(&charge.request_id) {
                active.accounting.record(charge.hop, charge.elapsed);
            }
            if let Some(entry) = self.reservations.get_mut(&reservation) {
                entry
                    .cumulative_accounting
                    .record(charge.hop, charge.elapsed);
            }
        }
        Ok(())
    }

    fn settle_active(
        &mut self,
        request_id: PropagationRequestId,
        reason: SettlementReason,
    ) -> Result<SettlementReceipt, PropagationError> {
        let active = self
            .active_requests
            .remove(&request_id)
            .ok_or(PropagationError::UnknownRequest(request_id))?;
        if let Some(entry) = self.reservations.get_mut(&active.reservation)
            && entry.active_stack.last().copied() == Some(request_id)
        {
            entry.active_stack.pop();
        }
        let receipt = SettlementReceipt {
            request_id: active.request_id,
            reservation: active.reservation,
            owner: active.owner,
            reason,
            accounting: active.accounting,
            nested_accounting: active.nested_accounting,
        };
        if let Some(parent_id) = active.parent
            && let Some(parent_active) = self.active_requests.get_mut(&parent_id)
        {
            parent_active
                .nested_accounting
                .merge(receipt.total_accounting());
        }
        self.settled_history.insert(
            request_id,
            SettledRecord {
                admission_id: active.admission_id,
                receipt,
            },
        );
        self.settled_order.push_back(request_id);
        while self.settled_history.len() > MAX_SETTLED_HISTORY {
            if let Some(oldest_settled) = self.settled_order.pop_front() {
                self.settled_history.remove(&oldest_settled);
            } else {
                break;
            }
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::{CoreClass, TopologyEpoch};
    use crate::{FairState, HardClaimSupport, ScheduleReason, VirtualTime, Weight};
    use alloc::vec::Vec;

    fn cpu(id: u32) -> LogicalCpuId {
        LogicalCpuId::new(id)
    }

    fn res_id(id: u64) -> ReservationId {
        ReservationId::new(id)
    }

    fn owner(id: u64) -> OwnerId {
        OwnerId::new(id)
    }

    fn params_us(budget_us: u64, period_us: u64) -> ReservationParams {
        ReservationParams::new(
            Duration::from_micros(budget_us),
            Duration::from_micros(period_us),
            Duration::from_micros(period_us),
        )
        .unwrap()
    }

    fn profile(logical_cpu: u32) -> ReservationProfile {
        ReservationProfile::new(
            cpu(logical_cpu),
            CoreClass::Performance,
            TopologyEpoch::new(1),
            HardClaimSupport::NotEstablished,
        )
    }

    fn setup_running_reservation(
        logical_cpu: u32,
        id: ReservationId,
        budget_us: u64,
        period_us: u64,
        owner_id: OwnerId,
    ) -> (CpuAdmissions, PropagationTracker) {
        let mut admissions = CpuAdmissions::new(cpu(logical_cpu));
        admissions
            .admit(
                id,
                params_us(budget_us, period_us),
                ServiceClaim::Firm,
                profile(logical_cpu),
            )
            .unwrap();
        {
            let mut handle = admissions.get_mut(id).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
        }
        let mut tracker = PropagationTracker::new();
        tracker.register(&admissions, id, owner_id).unwrap();
        (admissions, tracker)
    }

    #[test]
    fn cannot_acquire_from_unadmitted_or_revoked_reservation() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let mut admissions = CpuAdmissions::new(cpu0);
        let mut tracker = PropagationTracker::new();

        // Unadmitted reservation cannot be registered or acquired.
        assert_eq!(
            tracker.register(&admissions, r1, o1),
            Err(PropagationError::NotAdmitted(r1))
        );
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::NotAdmitted(r1))
        );

        // Admit, register, then revoke from admissions.
        admissions
            .admit(r1, params_us(200, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        tracker.register(&admissions, r1, o1).unwrap();
        admissions.remove(r1).unwrap();
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::NotAdmitted(r1))
        );
    }

    #[test]
    fn happy_path_multi_hop_charge_accumulation_and_return() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(100);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 500, 2_000, o1);

        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        assert_eq!(ctx.reservation(), r1);
        assert_eq!(ctx.owner(), o1);
        assert_eq!(ctx.profile(), profile(0));
        assert_eq!(ctx.parent(), None);
        assert_eq!(ctx.nesting_depth(), 0);
        assert_eq!(
            tracker.current_hop(ctx.request_id()),
            Ok(PropagationHop::Caller)
        );
        assert_eq!(
            tracker.effective_reservation(AmbientContext::BestEffort, Some(&ctx)),
            Some(r1)
        );

        // Caller -> KernelWorker -> Scheme -> DownstreamDriver -> back to Caller.
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .unwrap();
        tracker
            .enter_hop(&ctx, PropagationHop::KernelWorker)
            .unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                70_000,
                Duration::from_micros(30),
            )
            .unwrap();
        tracker.enter_hop(&ctx, PropagationHop::Scheme).unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                170_000,
                Duration::from_micros(100),
            )
            .unwrap();
        tracker
            .enter_hop(&ctx, PropagationHop::DownstreamDriver)
            .unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                250_000,
                Duration::from_micros(80),
            )
            .unwrap();

        // Return path back up the chain.
        assert_eq!(tracker.return_hop(&ctx), Ok(PropagationHop::Scheme));
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                285_000,
                Duration::from_micros(35),
            )
            .unwrap();
        assert_eq!(tracker.return_hop(&ctx), Ok(PropagationHop::KernelWorker));
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                305_000,
                Duration::from_micros(20),
            )
            .unwrap();
        assert_eq!(tracker.return_hop(&ctx), Ok(PropagationHop::Caller));
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                320_000,
                Duration::from_micros(15),
            )
            .unwrap();
        assert_eq!(
            tracker.return_hop(&ctx),
            Err(PropagationError::AtRootHop(PropagationHop::Caller))
        );

        let receipt = tracker.settle(&ctx, SettlementReason::Completed).unwrap();
        assert_eq!(receipt.request_id(), ctx.request_id());
        assert_eq!(receipt.reservation(), r1);
        assert_eq!(receipt.owner(), o1);
        assert_eq!(receipt.reason(), SettlementReason::Completed);

        let acc = receipt.accounting();
        assert_eq!(acc.caller(), Duration::from_micros(55));
        assert_eq!(acc.kernel_worker(), Duration::from_micros(50));
        assert_eq!(acc.scheme(), Duration::from_micros(135));
        assert_eq!(acc.downstream_driver(), Duration::from_micros(80));
        assert_eq!(
            acc.for_hop(PropagationHop::Caller),
            Duration::from_micros(55)
        );
        assert_eq!(
            acc.for_hop(PropagationHop::KernelWorker),
            Duration::from_micros(50)
        );
        assert_eq!(
            acc.for_hop(PropagationHop::Scheme),
            Duration::from_micros(135)
        );
        assert_eq!(
            acc.for_hop(PropagationHop::DownstreamDriver),
            Duration::from_micros(80)
        );
        assert_eq!(acc.total(), Duration::from_micros(320));
        assert_eq!(acc.charge_count(), 7);
        assert_eq!(receipt.total_accounting(), acc);
        assert_eq!(tracker.request_accounting(ctx.request_id()), Some(acc));
        assert_eq!(tracker.reservation_accounting(r1), Some(acc));

        // Owning reservation budget and consumed counters match exact hop total.
        let res = admissions.get(r1).unwrap();
        assert_eq!(res.stats().consumed(), Duration::from_micros(320));
        assert_eq!(res.remaining(), Duration::from_micros(180));

        // Ambient worker context is restored after settlement.
        assert_eq!(
            tracker.effective_reservation(AmbientContext::BestEffort, Some(&ctx)),
            None
        );
        assert_eq!(tracker.active_holder(r1), None);
    }

    #[test]
    fn request_context_charges_owner_independently_of_ambient_worker_context() {
        let cpu0 = cpu(0);
        let r_caller = res_id(1);
        let r_worker = res_id(2);
        let o_caller = owner(10);
        let o_worker = owner(20);

        let mut admissions = CpuAdmissions::new(cpu0);
        admissions
            .admit(
                r_caller,
                params_us(300, 1_000),
                ServiceClaim::Firm,
                profile(0),
            )
            .unwrap();
        admissions
            .admit(
                r_worker,
                params_us(300, 1_000),
                ServiceClaim::Firm,
                profile(0),
            )
            .unwrap();
        for id in [r_caller, r_worker] {
            let mut handle = admissions.get_mut(id).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
        }
        let mut tracker = PropagationTracker::new();
        tracker.register(&admissions, r_caller, o_caller).unwrap();
        tracker.register(&admissions, r_worker, o_worker).unwrap();

        let ambient_worker = AmbientContext::Reservation(r_worker);
        let mut best_effort_worker = FairState::new();
        let weight = Weight::for_priority(20).unwrap();
        best_effort_worker.activate(VirtualTime::ZERO, weight);
        let be_before = best_effort_worker.remaining();

        let ctx = tracker
            .acquire(&admissions, r_caller, o_caller, cpu0)
            .unwrap();
        assert_eq!(
            tracker.effective_reservation(ambient_worker, Some(&ctx)),
            Some(r_caller)
        );
        tracker
            .enter_hop(&ctx, PropagationHop::KernelWorker)
            .unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                90_000,
                Duration::from_micros(90),
            )
            .unwrap();

        // Caller reservation absorbed the charge; ambient worker reservation and
        // best-effort state were untouched.
        assert_eq!(
            admissions.get(r_caller).unwrap().stats().consumed(),
            Duration::from_micros(90)
        );
        assert_eq!(
            admissions.get(r_worker).unwrap().stats().consumed(),
            Duration::ZERO
        );
        assert_eq!(
            admissions.get(r_worker).unwrap().remaining(),
            Duration::from_micros(300)
        );
        assert_eq!(best_effort_worker.remaining(), be_before);

        tracker.settle(&ctx, SettlementReason::Completed).unwrap();
        // Ambient reservation context is restored after settlement.
        assert_eq!(
            tracker.effective_reservation(ambient_worker, Some(&ctx)),
            Some(r_worker)
        );
        // Best-effort worker can account its own work separately afterwards.
        best_effort_worker.account(Duration::from_micros(10), weight, ScheduleReason::Preempt);
        assert_eq!(
            best_effort_worker.remaining(),
            be_before - Duration::from_micros(10)
        );
    }

    #[test]
    fn exactly_once_settlement_for_completion_cancel_timeout_and_server_death() {
        let reasons = [
            SettlementReason::Completed,
            SettlementReason::Cancelled,
            SettlementReason::TimedOut,
            SettlementReason::ServerDied,
        ];
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);

        for reason in reasons {
            let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);
            let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
            tracker.enter_hop(&ctx, PropagationHop::Scheme).unwrap();
            let reply_token = tracker.issue_reply_token(&ctx).unwrap();
            tracker
                .charge(
                    &mut admissions,
                    &ctx,
                    cpu0,
                    60_000,
                    Duration::from_micros(60),
                )
                .unwrap();

            let receipt = tracker.settle(&ctx, reason).unwrap();
            assert_eq!(receipt.reason(), reason);
            assert_eq!(receipt.accounting().scheme(), Duration::from_micros(60));
            assert_eq!(
                tracker.request_lifecycle(ctx.request_id()),
                Some(RequestLifecycle::Settled(Some(reason)))
            );
            assert_eq!(tracker.active_holder(r1), None);

            // Settlement never replenishes the reservation.
            let remaining_after = admissions.get(r1).unwrap().remaining();
            let consumed_after = admissions.get(r1).unwrap().stats().consumed();
            let deadline_after = admissions.get(r1).unwrap().deadline();
            assert_eq!(remaining_after, Duration::from_micros(140));
            assert_eq!(consumed_after, Duration::from_micros(60));

            // Every duplicate or contradictory settlement is rejected.
            for second_reason in reasons {
                assert_eq!(
                    tracker.settle(&ctx, second_reason),
                    Err(PropagationError::AlreadySettled {
                        request: ctx.request_id(),
                        settled_by: Some(reason),
                    })
                );
            }

            // Late replies via both context and reply token are rejected without
            // charging or replenishing, even past the CBS replenishment deadline.
            assert_eq!(
                tracker.complete_reply(
                    &mut admissions,
                    &ctx,
                    cpu0,
                    2_000_000,
                    Duration::from_micros(50),
                ),
                Err(PropagationError::LateReply {
                    request: ctx.request_id(),
                    settled_by: Some(reason),
                })
            );
            assert_eq!(
                tracker.deliver_reply(
                    &mut admissions,
                    &reply_token,
                    cpu0,
                    2_000_000,
                    Duration::from_micros(50),
                ),
                Err(PropagationError::LateReply {
                    request: ctx.request_id(),
                    settled_by: Some(reason),
                })
            );
            assert_eq!(
                tracker.charge(
                    &mut admissions,
                    &ctx,
                    cpu0,
                    2_000_000,
                    Duration::from_micros(50),
                ),
                Err(PropagationError::AlreadySettled {
                    request: ctx.request_id(),
                    settled_by: Some(reason),
                })
            );

            // Accounting, budget and deadline did not move on late replies.
            assert_eq!(admissions.get(r1).unwrap().remaining(), remaining_after);
            assert_eq!(
                admissions.get(r1).unwrap().stats().consumed(),
                consumed_after
            );
            assert_eq!(admissions.get(r1).unwrap().deadline(), deadline_after);
            assert_eq!(
                tracker.reservation_accounting(r1).unwrap().total(),
                Duration::from_micros(60)
            );
        }
    }

    #[test]
    fn nested_same_owner_allowed_and_different_owner_rejected() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let r2 = res_id(2);
        let o1 = owner(10);
        let o2 = owner(20);

        let mut admissions = CpuAdmissions::new(cpu0);
        admissions
            .admit(r1, params_us(400, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        admissions
            .admit(r2, params_us(300, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        for id in [r1, r2] {
            let mut handle = admissions.get_mut(id).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
        }
        let mut tracker = PropagationTracker::new();
        tracker.register(&admissions, r1, o1).unwrap();
        tracker.register(&admissions, r2, o2).unwrap();

        let root = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker
            .charge(
                &mut admissions,
                &root,
                cpu0,
                50_000,
                Duration::from_micros(50),
            )
            .unwrap();
        tracker.enter_hop(&root, PropagationHop::Scheme).unwrap();
        tracker
            .charge(
                &mut admissions,
                &root,
                cpu0,
                110_000,
                Duration::from_micros(60),
            )
            .unwrap();

        // Nested acquire with a different reservation or owner is rejected.
        assert_eq!(
            tracker.acquire_nested(
                &admissions,
                &root,
                r2,
                o2,
                cpu0,
                PropagationHop::DownstreamDriver,
            ),
            Err(PropagationError::NestedOwnerMismatch {
                expected_reservation: r1,
                actual_reservation: r2,
                expected_owner: o1,
                actual_owner: o2,
            })
        );
        assert_eq!(
            tracker.acquire_nested(
                &admissions,
                &root,
                r1,
                o2,
                cpu0,
                PropagationHop::DownstreamDriver,
            ),
            Err(PropagationError::NestedOwnerMismatch {
                expected_reservation: r1,
                actual_reservation: r1,
                expected_owner: o1,
                actual_owner: o2,
            })
        );
        assert_eq!(
            tracker.acquire_nested(
                &admissions,
                &root,
                r2,
                o1,
                cpu0,
                PropagationHop::DownstreamDriver,
            ),
            Err(PropagationError::NestedOwnerMismatch {
                expected_reservation: r1,
                actual_reservation: r2,
                expected_owner: o1,
                actual_owner: o1,
            })
        );

        // Nested acquire by the same owner is allowed and shares the same budget.
        let nested = tracker
            .acquire_nested(
                &admissions,
                &root,
                r1,
                o1,
                cpu0,
                PropagationHop::DownstreamDriver,
            )
            .unwrap();
        assert_eq!(nested.parent(), Some(root.request_id()));
        assert_eq!(nested.nesting_depth(), 1);
        assert_eq!(nested.reservation(), r1);
        assert_eq!(nested.owner(), o1);
        assert_eq!(tracker.active_holder(r1), Some(nested.request_id()));

        // Parent cannot charge, spawn a sibling child or settle while child is active.
        assert_eq!(
            tracker.charge(
                &mut admissions,
                &root,
                cpu0,
                120_000,
                Duration::from_micros(10)
            ),
            Err(PropagationError::NestedCallActive {
                parent: root.request_id(),
                active_child: nested.request_id(),
            })
        );
        assert_eq!(
            tracker.acquire_nested(
                &admissions,
                &root,
                r1,
                o1,
                cpu0,
                PropagationHop::DownstreamDriver,
            ),
            Err(PropagationError::NestedCallActive {
                parent: root.request_id(),
                active_child: nested.request_id(),
            })
        );
        assert_eq!(
            tracker.settle(&root, SettlementReason::Completed),
            Err(PropagationError::NestedCallActive {
                parent: root.request_id(),
                active_child: nested.request_id(),
            })
        );

        // Nested work charges the same R1 budget and settles via reply.
        let nested_receipt = tracker
            .complete_reply(
                &mut admissions,
                &nested,
                cpu0,
                200_000,
                Duration::from_micros(90),
            )
            .unwrap();
        assert_eq!(
            nested_receipt.accounting().downstream_driver(),
            Duration::from_micros(90)
        );
        // R1 is still held by root, and its budget was not multiplied or replenished.
        assert_eq!(tracker.active_holder(r1), Some(root.request_id()));
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(200)
        );
        // R2 was completely untouched.
        assert_eq!(
            admissions.get(r2).unwrap().stats().consumed(),
            Duration::ZERO
        );

        // Root resumes, adds return work and settles.
        assert_eq!(tracker.return_hop(&root), Ok(PropagationHop::Caller));
        tracker
            .charge(
                &mut admissions,
                &root,
                cpu0,
                230_000,
                Duration::from_micros(30),
            )
            .unwrap();
        let root_receipt = tracker.settle(&root, SettlementReason::Completed).unwrap();
        assert_eq!(
            root_receipt.accounting().caller(),
            Duration::from_micros(80)
        );
        assert_eq!(
            root_receipt.accounting().scheme(),
            Duration::from_micros(60)
        );
        assert_eq!(
            root_receipt.nested_accounting().downstream_driver(),
            Duration::from_micros(90)
        );
        assert_eq!(
            root_receipt.total_accounting().total(),
            Duration::from_micros(230)
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(230)
        );
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(170)
        );
    }

    #[test]
    fn concurrent_second_acquire_on_same_and_remote_cpu_is_rejected_without_double_charge() {
        let cpu0 = cpu(0);
        let cpu1 = cpu(1);
        let r1 = res_id(1);
        let o1 = owner(10);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 300, 1_000, o1);

        let first = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();

        // Concurrent acquire on another CPU is rejected.
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu1),
            Err(PropagationError::CrossCpuNotAllowed {
                reservation: r1,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );
        // Concurrent second acquire on the same CPU (fan-out) is rejected per policy.
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::AlreadyHeld {
                reservation: r1,
                holder: first.request_id(),
            })
        );
        // Charging an active context from another CPU is rejected without charging.
        assert_eq!(
            tracker.charge(
                &mut admissions,
                &first,
                cpu1,
                50_000,
                Duration::from_micros(50)
            ),
            Err(PropagationError::CrossCpuNotAllowed {
                reservation: r1,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::ZERO
        );

        // Only the sole holder charges the reservation.
        tracker
            .charge(
                &mut admissions,
                &first,
                cpu0,
                75_000,
                Duration::from_micros(75),
            )
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(75)
        );
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(225)
        );

        // After settlement, a serialized second request may acquire cleanly.
        tracker.settle(&first, SettlementReason::Completed).unwrap();
        let second = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        assert_ne!(second.request_id(), first.request_id());
        tracker
            .charge(
                &mut admissions,
                &second,
                cpu0,
                100_000,
                Duration::from_micros(25),
            )
            .unwrap();
        tracker
            .settle(&second, SettlementReason::Completed)
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(100)
        );
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
    }

    #[test]
    fn replenishment_by_non_owner_is_rejected_and_owner_replenishes_at_deadline() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let scheme_actor = owner(200);
        let worker_actor = owner(300);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        // Exhaust the budget through a propagated request.
        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker.enter_hop(&ctx, PropagationHop::Scheme).unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                200_000,
                Duration::from_micros(200),
            )
            .unwrap();
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);
        tracker.settle(&ctx, SettlementReason::Completed).unwrap();
        // Settling did not replenish.
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);

        // Non-owners (scheme server, worker) cannot replenish even past the deadline.
        for non_owner in [scheme_actor, worker_actor] {
            assert_eq!(
                tracker.replenish(&mut admissions, r1, non_owner, 1_000_000),
                Err(PropagationError::NotReservationOwner {
                    reservation: r1,
                    expected: o1,
                    actual: non_owner,
                })
            );
            assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);
            assert_eq!(admissions.get(r1).unwrap().deadline(), Some(1_000_000));
        }

        // The owner cannot mint budget early (before d), and replenishes at d.
        tracker.replenish(&mut admissions, r1, o1, 999_999).unwrap();
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);

        tracker
            .replenish(&mut admissions, r1, o1, 1_000_000)
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(2_000_000));
    }

    #[test]
    fn regression_late_reply_and_double_settlement_after_timeout_never_double_charge_or_replenish()
    {
        // Red-green regression test: a naive implementation that forgets to
        // reject settled requests before accounting or that allows a second
        // settlement/reply to charge again (or replenish at the deadline) will
        // double-charge the reservation, double-count hop totals, or mint budget.
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(42);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        let root = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker.enter_hop(&root, PropagationHop::Scheme).unwrap();
        let root_reply = tracker.issue_reply_token(&root).unwrap();
        tracker
            .charge(
                &mut admissions,
                &root,
                cpu0,
                80_000,
                Duration::from_micros(80),
            )
            .unwrap();

        let child = tracker
            .acquire_nested(
                &admissions,
                &root,
                r1,
                o1,
                cpu0,
                PropagationHop::DownstreamDriver,
            )
            .unwrap();
        let child_reply = tracker.issue_reply_token(&child).unwrap();
        tracker
            .charge(
                &mut admissions,
                &child,
                cpu0,
                140_000,
                Duration::from_micros(60),
            )
            .unwrap();

        // Child times out and settles once; its 60us rolls up to root once.
        let child_receipt = tracker.settle(&child, SettlementReason::TimedOut).unwrap();
        assert_eq!(
            child_receipt.accounting().downstream_driver(),
            Duration::from_micros(60)
        );

        // Late driver reply arrives after timeout; must NOT charge or roll up again.
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &child_reply,
                cpu0,
                1_500_000,
                Duration::from_micros(60),
            ),
            Err(PropagationError::LateReply {
                request: child.request_id(),
                settled_by: Some(SettlementReason::TimedOut),
            })
        );
        assert_eq!(
            tracker.settle(&child, SettlementReason::Completed),
            Err(PropagationError::AlreadySettled {
                request: child.request_id(),
                settled_by: Some(SettlementReason::TimedOut),
            })
        );

        // Root then settles due to the same timeout.
        let root_receipt = tracker.settle(&root, SettlementReason::TimedOut).unwrap();
        assert_eq!(
            root_receipt.accounting().scheme(),
            Duration::from_micros(80)
        );
        assert_eq!(
            root_receipt.nested_accounting().downstream_driver(),
            Duration::from_micros(60)
        );
        assert_eq!(
            root_receipt.total_accounting().total(),
            Duration::from_micros(140)
        );

        // Late scheme reply after root settlement must NOT charge or replenish.
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &root_reply,
                cpu0,
                2_000_000,
                Duration::from_micros(80),
            ),
            Err(PropagationError::LateReply {
                request: root.request_id(),
                settled_by: Some(SettlementReason::TimedOut),
            })
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(140)
        );
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(60)
        );
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(1_000_000));
        assert_eq!(
            tracker.reservation_accounting(r1).unwrap().total(),
            Duration::from_micros(140)
        );
    }

    #[test]
    fn settled_history_stays_bounded_while_permanently_rejecting_evicted_late_replies() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(7);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 500, 1_000, o1);

        let first = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        let first_reply = tracker.issue_reply_token(&first).unwrap();
        tracker.settle(&first, SettlementReason::Cancelled).unwrap();

        // Settle more than MAX_SETTLED_HISTORY requests so the first entry is evicted.
        for _ in 0..=MAX_SETTLED_HISTORY {
            let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
            tracker.settle(&ctx, SettlementReason::Completed).unwrap();
        }

        // The evicted first request is still recognized as settled and rejects late replies.
        assert_eq!(
            tracker.request_lifecycle(first.request_id()),
            Some(RequestLifecycle::Settled(None))
        );
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &first_reply,
                cpu0,
                50_000,
                Duration::from_micros(10),
            ),
            Err(PropagationError::LateReply {
                request: first.request_id(),
                settled_by: None,
            })
        );
        assert_eq!(
            tracker.settle(&first, SettlementReason::Completed),
            Err(PropagationError::AlreadySettled {
                request: first.request_id(),
                settled_by: None,
            })
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::ZERO
        );
    }

    #[test]
    fn nesting_and_hop_depth_limits_are_enforced_with_typed_errors() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(9);
        let (admissions, mut tracker) = setup_running_reservation(0, r1, 500, 1_000, o1);

        // Exhaust hop stack depth on one request.
        let root = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        for _ in 1..MAX_HOP_DEPTH {
            tracker.enter_hop(&root, PropagationHop::Scheme).unwrap();
        }
        assert_eq!(
            tracker.enter_hop(&root, PropagationHop::DownstreamDriver),
            Err(PropagationError::MaxHopDepthExceeded { max: MAX_HOP_DEPTH })
        );
        tracker.settle(&root, SettlementReason::Completed).unwrap();

        // Exhaust nesting depth up to MAX_NESTING_DEPTH active frames.
        let mut stack: Vec<ReservationContext> = Vec::new();
        stack.push(tracker.acquire(&admissions, r1, o1, cpu0).unwrap());
        while stack.len() < MAX_NESTING_DEPTH {
            let parent = stack.last().unwrap();
            let child = tracker
                .acquire_nested(&admissions, parent, r1, o1, cpu0, PropagationHop::Scheme)
                .unwrap();
            stack.push(child);
        }
        assert_eq!(
            tracker.acquire_nested(
                &admissions,
                stack.last().unwrap(),
                r1,
                o1,
                cpu0,
                PropagationHop::Scheme,
            ),
            Err(PropagationError::MaxNestingDepthExceeded {
                max: MAX_NESTING_DEPTH,
            })
        );

        // Unwind LIFO cleanly.
        while let Some(frame) = stack.pop() {
            tracker.settle(&frame, SettlementReason::Completed).unwrap();
        }
        assert_eq!(tracker.active_holder(r1), None);
    }

    #[test]
    fn unregister_rejects_active_reservation_and_admission_change_is_detected() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(11);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        assert_eq!(
            tracker.unregister(r1),
            Err(PropagationError::AlreadyHeld {
                reservation: r1,
                holder: ctx.request_id(),
            })
        );
        tracker.settle(&ctx, SettlementReason::Completed).unwrap();

        // Replace admission with different parameters; stale registration is rejected.
        admissions.remove(r1).unwrap();
        admissions
            .admit(r1, params_us(400, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::AdmissionChanged(r1))
        );

        // Unregister and re-register under the new admission.
        tracker.unregister(r1).unwrap();
        assert_eq!(tracker.owner_of(r1), None);
        tracker.register(&admissions, r1, o1).unwrap();
        assert_eq!(tracker.owner_of(r1), Some(o1));
    }

    #[test]
    fn charge_propagates_reservation_not_running_error_without_phantom_hop_totals() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(12);
        let mut admissions = CpuAdmissions::new(cpu0);
        admissions
            .admit(r1, params_us(200, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        let mut tracker = PropagationTracker::new();
        tracker.register(&admissions, r1, o1).unwrap();

        // Reservation is still Inactive (not woken/dispatched).
        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        assert_eq!(
            tracker.charge(
                &mut admissions,
                &ctx,
                cpu0,
                10_000,
                Duration::from_micros(10)
            ),
            Err(PropagationError::Reservation(ReservationError::NotRunning(
                crate::ReservationState::Inactive
            )))
        );
        assert_eq!(
            tracker.request_accounting(ctx.request_id()),
            Some(HopAccounting::new())
        );
        assert_eq!(
            tracker.reservation_accounting(r1),
            Some(HopAccounting::new())
        );
    }

    #[test]
    fn regression_concurrent_fanout_and_duplicate_reply_never_double_charge_or_multiply_budget() {
        // Red-green regression test: a naive implementation that permits
        // concurrent acquires (fan-out) or fails to reject a duplicate
        // ReplyToken delivery would double-charge or multiply the reservation's
        // budget.
        let cpu0 = cpu(0);
        let cpu1 = cpu(1);
        let r1 = res_id(1);
        let o1 = owner(55);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        let primary = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker.enter_hop(&primary, PropagationHop::Scheme).unwrap();
        let reply = tracker.issue_reply_token(&primary).unwrap();
        assert_eq!(reply.hop(), PropagationHop::Scheme);

        // Concurrent fan-out on the same CPU and on a remote CPU must both fail.
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::AlreadyHeld {
                reservation: r1,
                holder: primary.request_id(),
            })
        );
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu1),
            Err(PropagationError::CrossCpuNotAllowed {
                reservation: r1,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );

        // First reply charges 70us and settles Completed.
        let receipt = tracker
            .deliver_reply(
                &mut admissions,
                &reply,
                cpu0,
                70_000,
                Duration::from_micros(70),
            )
            .unwrap();
        assert_eq!(receipt.reason(), SettlementReason::Completed);
        assert_eq!(receipt.accounting().scheme(), Duration::from_micros(70));

        // Duplicate delivery of the same reply token is rejected as a late reply
        // and must not charge the reservation a second time.
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &reply,
                cpu0,
                140_000,
                Duration::from_micros(70),
            ),
            Err(PropagationError::LateReply {
                request: primary.request_id(),
                settled_by: Some(SettlementReason::Completed),
            })
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(70)
        );
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(130)
        );
        assert_eq!(
            tracker.reservation_accounting(r1).unwrap().total(),
            Duration::from_micros(70)
        );
    }

    #[test]
    fn overrun_across_hops_records_deficit_and_owner_replenishment_repays_it() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(33);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 100, 1_000, o1);

        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .unwrap();
        tracker.enter_hop(&ctx, PropagationHop::Scheme).unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                120_000,
                Duration::from_micros(80),
            )
            .unwrap();
        tracker
            .enter_hop(&ctx, PropagationHop::DownstreamDriver)
            .unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                150_000,
                Duration::from_micros(30),
            )
            .unwrap();

        let receipt = tracker.settle(&ctx, SettlementReason::Completed).unwrap();
        assert_eq!(receipt.accounting().caller(), Duration::from_micros(40));
        assert_eq!(receipt.accounting().scheme(), Duration::from_micros(80));
        assert_eq!(
            receipt.accounting().downstream_driver(),
            Duration::from_micros(30)
        );
        assert_eq!(receipt.accounting().total(), Duration::from_micros(150));

        let res = admissions.get(r1).unwrap();
        assert_eq!(res.state(), crate::ReservationState::Throttled);
        assert_eq!(res.remaining(), Duration::ZERO);
        assert_eq!(res.stats().consumed(), Duration::from_micros(150));
        assert_eq!(res.stats().max_overrun(), Duration::from_micros(30));

        // Owner replenishes at d = 1_000 us; the 50 us overrun deficit is repaid
        // so only 50 us remains available in the renewed cycle.
        tracker
            .replenish(&mut admissions, r1, o1, 1_000_000)
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(50)
        );
    }

    #[test]
    fn non_owner_acquire_registration_errors_and_blocked_settlement_work_cleanly() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let intruder = owner(99);
        let mut admissions = CpuAdmissions::new(cpu0);
        admissions
            .admit(r1, params_us(200, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        {
            let mut handle = admissions.get_mut(r1).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
        }
        let mut tracker = PropagationTracker::new();

        // Admitted but unregistered reservation cannot be acquired or unregistered.
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::UnregisteredReservation(r1))
        );
        assert_eq!(
            tracker.unregister(r1),
            Err(PropagationError::UnregisteredReservation(r1))
        );

        tracker.register(&admissions, r1, o1).unwrap();
        assert_eq!(
            tracker.register(&admissions, r1, o1),
            Err(PropagationError::AlreadyRegistered(r1))
        );
        assert_eq!(
            tracker.acquire(&admissions, r1, intruder, cpu0),
            Err(PropagationError::NotReservationOwner {
                reservation: r1,
                expected: o1,
                actual: intruder,
            })
        );

        // Acquire, block the reservation while waiting on IPC, then settle on timeout.
        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        admissions.get_mut(r1).unwrap().block(50_000).unwrap();
        let receipt = tracker.settle(&ctx, SettlementReason::TimedOut).unwrap();
        assert_eq!(receipt.reason(), SettlementReason::TimedOut);
        assert_eq!(receipt.accounting(), HopAccounting::new());

        // Caller exit / admission revocation while a request is in flight:
        // charge fails with NotAdmitted, settle still releases the lease cleanly.
        let ctx2 = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        admissions.remove(r1).unwrap();
        assert_eq!(
            tracker.charge(
                &mut admissions,
                &ctx2,
                cpu0,
                60_000,
                Duration::from_micros(5)
            ),
            Err(PropagationError::NotAdmitted(r1))
        );
        tracker.settle(&ctx2, SettlementReason::Cancelled).unwrap();
        tracker.unregister(r1).unwrap();
    }

    #[test]
    fn error_display_and_source_chain_preserve_typed_context() {
        use alloc::format;
        use core::error::Error;

        let nested_err = PropagationError::Reservation(ReservationError::NotRunning(
            crate::ReservationState::Inactive,
        ));
        assert!(nested_err.source().is_some());
        assert!(format!("{nested_err}").contains("reservation accounting failed"));

        let owner_err = PropagationError::NotReservationOwner {
            reservation: res_id(3),
            expected: owner(10),
            actual: owner(20),
        };
        assert!(owner_err.source().is_none());
        assert!(format!("{owner_err}").contains("not owner"));

        // Passing a context from tracker A to tracker B returns UnknownRequest.
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let r2 = res_id(2);
        let (admissions_a, mut tracker_a) = setup_running_reservation(0, r1, 200, 1_000, owner(1));
        let (admissions_b, mut tracker_b) = setup_running_reservation(0, r2, 200, 1_000, owner(2));
        let ctx_a = tracker_a
            .acquire(&admissions_a, r1, owner(1), cpu0)
            .unwrap();
        let ctx_b = tracker_b
            .acquire(&admissions_b, r2, owner(2), cpu0)
            .unwrap();
        tracker_b
            .settle(&ctx_b, SettlementReason::Completed)
            .unwrap();
        assert_eq!(
            tracker_b.settle(&ctx_a, SettlementReason::Completed),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
    }

    #[test]
    fn foreign_cpu_reply_token_and_same_config_context_are_rejected_as_unknown_request() {
        // Per-CPU trackers on CPU 0 and CPU 1 independently admit ReservationId(1)
        // and both mint local request number 1. CPU 0's ReplyToken must not match
        // CPU 1's active request, charge CPU 1's owner, or settle it.
        let cpu0 = cpu(0);
        let cpu1 = cpu(1);
        let r1 = res_id(1);
        let o_cpu0 = owner(10);
        let o_cpu1 = owner(20);
        let (admissions0, mut tracker0) = setup_running_reservation(0, r1, 200, 1_000, o_cpu0);
        let (mut admissions1, mut tracker1) = setup_running_reservation(1, r1, 200, 1_000, o_cpu1);

        let ctx0 = tracker0.acquire(&admissions0, r1, o_cpu0, cpu0).unwrap();
        tracker0.enter_hop(&ctx0, PropagationHop::Scheme).unwrap();
        let token0 = tracker0.issue_reply_token(&ctx0).unwrap();

        let ctx1 = tracker1.acquire(&admissions1, r1, o_cpu1, cpu1).unwrap();
        tracker1.enter_hop(&ctx1, PropagationHop::Scheme).unwrap();
        assert_eq!(ctx0.request_id().get(), 1);
        assert_eq!(ctx1.request_id().get(), 1);
        assert_ne!(ctx0.request_id(), ctx1.request_id());

        assert_eq!(
            tracker1.deliver_reply(
                &mut admissions1,
                &token0,
                cpu1,
                50_000,
                Duration::from_micros(50),
            ),
            Err(PropagationError::UnknownRequest(token0.request_id()))
        );
        assert_eq!(
            admissions1.get(r1).unwrap().stats().consumed(),
            Duration::ZERO
        );
        assert_eq!(
            admissions1.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
        assert_eq!(tracker1.active_holder(r1), Some(ctx1.request_id()));
        assert_eq!(
            tracker1.current_hop(ctx0.request_id()),
            Err(PropagationError::UnknownRequest(ctx0.request_id()))
        );
        assert_eq!(tracker1.request_lifecycle(ctx0.request_id()), None);
        assert_eq!(tracker1.request_accounting(ctx0.request_id()), None);
        assert_eq!(tracker1.request_total_accounting(ctx0.request_id()), None);

        // Two trackers with identical CPU, reservation ID, owner, params and profile
        // must also reject each other's ReservationContext and ReplyToken.
        let (admissions_a, mut tracker_a) = setup_running_reservation(0, r1, 200, 1_000, o_cpu0);
        let (mut admissions_b, mut tracker_b) =
            setup_running_reservation(0, r1, 200, 1_000, o_cpu0);
        let ctx_a = tracker_a.acquire(&admissions_a, r1, o_cpu0, cpu0).unwrap();
        let token_a = tracker_a.issue_reply_token(&ctx_a).unwrap();
        let ctx_b = tracker_b.acquire(&admissions_b, r1, o_cpu0, cpu0).unwrap();

        assert_eq!(
            tracker_b.charge(
                &mut admissions_b,
                &ctx_a,
                cpu0,
                30_000,
                Duration::from_micros(30),
            ),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.enter_hop(&ctx_a, PropagationHop::Scheme),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.issue_reply_token(&ctx_a),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.acquire_nested(
                &admissions_b,
                &ctx_a,
                r1,
                o_cpu0,
                cpu0,
                PropagationHop::Scheme,
            ),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.complete_reply(
                &mut admissions_b,
                &ctx_a,
                cpu0,
                30_000,
                Duration::from_micros(30),
            ),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.deliver_reply(
                &mut admissions_b,
                &token_a,
                cpu0,
                30_000,
                Duration::from_micros(30),
            ),
            Err(PropagationError::UnknownRequest(token_a.request_id()))
        );
        assert_eq!(
            tracker_b.settle(&ctx_a, SettlementReason::Cancelled),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.effective_reservation(AmbientContext::BestEffort, Some(&ctx_a)),
            None
        );
        assert_eq!(
            admissions_b.get(r1).unwrap().stats().consumed(),
            Duration::ZERO
        );
        assert_eq!(tracker_b.active_holder(r1), Some(ctx_b.request_id()));

        // A freshly constructed empty tracker also rejects foreign handles.
        let mut tracker_empty = PropagationTracker::new();
        assert_eq!(
            tracker_empty.settle(&ctx_a, SettlementReason::Completed),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_empty.deliver_reply(
                &mut admissions_b,
                &token_a,
                cpu0,
                30_000,
                Duration::from_micros(30),
            ),
            Err(PropagationError::UnknownRequest(token_a.request_id()))
        );
        assert_eq!(tracker_empty.request_lifecycle(ctx_a.request_id()), None);
    }

    #[test]
    fn foreign_handles_return_unknown_request_after_target_tracker_evicts_history() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let (admissions_a, mut tracker_a) = setup_running_reservation(0, r1, 200, 1_000, o1);
        let (mut admissions_b, mut tracker_b) = setup_running_reservation(0, r1, 200, 1_000, o1);

        let ctx_a = tracker_a.acquire(&admissions_a, r1, o1, cpu0).unwrap();
        let token_a = tracker_a.issue_reply_token(&ctx_a).unwrap();

        // Advance tracker_b past MAX_SETTLED_HISTORY so its local request id 1 is evicted.
        for _ in 0..=(MAX_SETTLED_HISTORY + 1) {
            let ctx = tracker_b.acquire(&admissions_b, r1, o1, cpu0).unwrap();
            tracker_b.settle(&ctx, SettlementReason::Completed).unwrap();
        }

        // Foreign handles from tracker_a must still return UnknownRequest, never
        // AlreadySettled or LateReply, even though local id 1 was evicted on tracker_b.
        assert_eq!(
            tracker_b.settle(&ctx_a, SettlementReason::Completed),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.charge(
                &mut admissions_b,
                &ctx_a,
                cpu0,
                10_000,
                Duration::from_micros(5),
            ),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.complete_reply(
                &mut admissions_b,
                &ctx_a,
                cpu0,
                10_000,
                Duration::from_micros(5),
            ),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(
            tracker_b.deliver_reply(
                &mut admissions_b,
                &token_a,
                cpu0,
                10_000,
                Duration::from_micros(5),
            ),
            Err(PropagationError::UnknownRequest(token_a.request_id()))
        );
        assert_eq!(
            tracker_b.current_hop(ctx_a.request_id()),
            Err(PropagationError::UnknownRequest(ctx_a.request_id()))
        );
        assert_eq!(tracker_b.request_lifecycle(ctx_a.request_id()), None);
        assert_eq!(tracker_b.request_accounting(ctx_a.request_id()), None);
        assert_eq!(tracker_b.request_total_accounting(ctx_a.request_id()), None);
    }

    #[test]
    fn zero_duration_charge_does_not_replenish_throttled_reservation_or_bump_charge_count() {
        let cpu0 = cpu(0);
        let cpu1 = cpu(1);
        let r1 = res_id(1);
        let o1 = owner(10);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        let ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker.enter_hop(&ctx, PropagationHop::Scheme).unwrap();
        tracker
            .charge(
                &mut admissions,
                &ctx,
                cpu0,
                200_000,
                Duration::from_micros(200),
            )
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().state(),
            crate::ReservationState::Throttled
        );
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(1_000_000));
        assert_eq!(
            tracker
                .request_accounting(ctx.request_id())
                .unwrap()
                .charge_count(),
            1
        );

        // Zero-duration charges at or past the replenishment deadline must not
        // bypass owner-only replenishment or inflate charge_count.
        tracker
            .charge(&mut admissions, &ctx, cpu0, 1_000_000, Duration::ZERO)
            .unwrap();
        tracker
            .charge(&mut admissions, &ctx, cpu0, 2_000_000, Duration::ZERO)
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().state(),
            crate::ReservationState::Throttled
        );
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(1_000_000));
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(200)
        );
        assert_eq!(
            tracker
                .request_accounting(ctx.request_id())
                .unwrap()
                .charge_count(),
            1
        );
        assert_eq!(
            tracker.reservation_accounting(r1).unwrap().charge_count(),
            1
        );

        // Zero-duration charge still validates CPU pinning.
        assert_eq!(
            tracker.charge(&mut admissions, &ctx, cpu1, 1_000_000, Duration::ZERO),
            Err(PropagationError::CrossCpuNotAllowed {
                reservation: r1,
                pinned_cpu: cpu0,
                requested_cpu: cpu1,
            })
        );

        // Only the registered owner can replenish at the deadline.
        tracker
            .replenish(&mut admissions, r1, o1, 1_000_000)
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(2_000_000));
    }

    #[test]
    fn settled_history_evicts_by_settlement_order_preserving_long_lived_parent() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(77);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 1_000, 10_000, o1);

        let parent = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        assert_eq!(parent.request_id().get(), 1);
        tracker
            .charge(
                &mut admissions,
                &parent,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .unwrap();
        let parent_reply = tracker.issue_reply_token(&parent).unwrap();

        // Settle more than MAX_SETTLED_HISTORY nested children while parent stays active.
        let nested_count = MAX_SETTLED_HISTORY + 5;
        let mut first_child_id = None;
        let mut last_child_id = None;
        for i in 0..nested_count {
            let child = tracker
                .acquire_nested(&admissions, &parent, r1, o1, cpu0, PropagationHop::Scheme)
                .unwrap();
            let now = 40_000 + u128::try_from(i + 1).unwrap() * 1_000;
            tracker
                .charge(&mut admissions, &child, cpu0, now, Duration::from_micros(1))
                .unwrap();
            tracker.settle(&child, SettlementReason::Completed).unwrap();
            if first_child_id.is_none() {
                first_child_id = Some(child.request_id());
            }
            last_child_id = Some(child.request_id());
        }
        let first_child_id = first_child_id.unwrap();
        let last_child_id = last_child_id.unwrap();

        // Settling the long-lived parent (id=1) now must keep its receipt, accounting
        // and SettlementReason instead of immediately evicting id=1.
        let parent_receipt = tracker.settle(&parent, SettlementReason::TimedOut).unwrap();
        assert_eq!(parent_receipt.reason(), SettlementReason::TimedOut);
        assert_eq!(
            parent_receipt.accounting().caller(),
            Duration::from_micros(40)
        );
        assert_eq!(
            parent_receipt.nested_accounting().scheme(),
            Duration::from_micros(u64::try_from(nested_count).unwrap())
        );
        assert_eq!(
            tracker.request_lifecycle(parent.request_id()),
            Some(RequestLifecycle::Settled(Some(SettlementReason::TimedOut)))
        );
        assert_eq!(
            tracker.request_accounting(parent.request_id()),
            Some(parent_receipt.accounting())
        );
        assert_eq!(
            tracker.request_total_accounting(parent.request_id()),
            Some(parent_receipt.total_accounting())
        );
        assert_eq!(
            tracker.settle(&parent, SettlementReason::Completed),
            Err(PropagationError::AlreadySettled {
                request: parent.request_id(),
                settled_by: Some(SettlementReason::TimedOut),
            })
        );
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &parent_reply,
                cpu0,
                500_000,
                Duration::from_micros(10),
            ),
            Err(PropagationError::LateReply {
                request: parent.request_id(),
                settled_by: Some(SettlementReason::TimedOut),
            })
        );

        // The earliest-settled child was evicted by settlement order, while the
        // most recently settled child remains retained.
        assert_eq!(
            tracker.request_lifecycle(first_child_id),
            Some(RequestLifecycle::Settled(None))
        );
        assert_eq!(tracker.request_accounting(first_child_id), None);
        assert_eq!(
            tracker.request_lifecycle(last_child_id),
            Some(RequestLifecycle::Settled(Some(SettlementReason::Completed)))
        );
    }

    #[test]
    fn regression_revoked_and_identically_readmitted_reservation_rejects_stale_handles() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let o2 = owner(20);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        let stale_ctx = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker
            .enter_hop(&stale_ctx, PropagationHop::Scheme)
            .unwrap();
        let stale_token = tracker.issue_reply_token(&stale_ctx).unwrap();
        tracker
            .charge(
                &mut admissions,
                &stale_ctx,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .unwrap();

        // Revoke r1 and immediately re-admit the same ID with identical CPU,
        // parameters, service claim and profile.
        admissions.remove(r1).unwrap();
        admissions
            .admit(r1, params_us(200, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        {
            let mut handle = admissions.get_mut(r1).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
        }

        // Stale ReservationContext and ReplyToken must be rejected everywhere
        // against the replacement admission without charging or settling.
        assert_eq!(
            tracker.charge(
                &mut admissions,
                &stale_ctx,
                cpu0,
                65_000,
                Duration::from_micros(25),
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.charge(&mut admissions, &stale_ctx, cpu0, 65_000, Duration::ZERO),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.acquire_nested(
                &admissions,
                &stale_ctx,
                r1,
                o1,
                cpu0,
                PropagationHop::DownstreamDriver,
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.complete_reply(
                &mut admissions,
                &stale_ctx,
                cpu0,
                80_000,
                Duration::from_micros(20),
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.complete_reply(&mut admissions, &stale_ctx, cpu0, 80_000, Duration::ZERO),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &stale_token,
                cpu0,
                90_000,
                Duration::from_micros(20),
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.deliver_reply(&mut admissions, &stale_token, cpu0, 90_000, Duration::ZERO),
            Err(PropagationError::AdmissionChanged(r1))
        );

        // Replacement reservation budget and counters must remain untouched.
        let replacement = admissions.get(r1).unwrap();
        assert_eq!(replacement.state(), crate::ReservationState::Running);
        assert_eq!(replacement.stats().consumed(), Duration::ZERO);
        assert_eq!(replacement.remaining(), Duration::from_micros(200));
        assert_eq!(replacement.deadline(), Some(1_000_000));
        assert_eq!(tracker.active_holder(r1), Some(stale_ctx.request_id()));
        assert_eq!(
            tracker.reservation_accounting(r1).unwrap().total(),
            Duration::from_micros(40)
        );

        // Terminal cleanup after revocation/replacement must still succeed so
        // the caller can release the old lease and register the replacement.
        let receipt = tracker
            .settle(&stale_ctx, SettlementReason::Cancelled)
            .unwrap();
        assert_eq!(receipt.reason(), SettlementReason::Cancelled);
        assert_eq!(receipt.accounting().scheme(), Duration::from_micros(40));
        tracker.unregister(r1).unwrap();

        tracker.register(&admissions, r1, o2).unwrap();
        let new_ctx = tracker.acquire(&admissions, r1, o2, cpu0).unwrap();
        tracker
            .charge(
                &mut admissions,
                &new_ctx,
                cpu0,
                30_000,
                Duration::from_micros(30),
            )
            .unwrap();

        // Settled stale handles remain permanently rejected after re-registration.
        assert_eq!(
            tracker.deliver_reply(
                &mut admissions,
                &stale_token,
                cpu0,
                100_000,
                Duration::from_micros(10),
            ),
            Err(PropagationError::LateReply {
                request: stale_ctx.request_id(),
                settled_by: Some(SettlementReason::Cancelled),
            })
        );
        assert_eq!(
            tracker.charge(
                &mut admissions,
                &stale_ctx,
                cpu0,
                100_000,
                Duration::from_micros(10),
            ),
            Err(PropagationError::AlreadySettled {
                request: stale_ctx.request_id(),
                settled_by: Some(SettlementReason::Cancelled),
            })
        );
        assert_eq!(
            admissions.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(30)
        );
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(170)
        );
        tracker
            .settle(&new_ctx, SettlementReason::Completed)
            .unwrap();
    }

    #[test]
    fn regression_stale_registration_cannot_acquire_or_replenish_identical_replacement() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let o2 = owner(20);
        let (mut admissions, mut tracker) = setup_running_reservation(0, r1, 200, 1_000, o1);

        // Complete one request under the original admission so the registration
        // remains idle when r1 is revoked and identically re-admitted.
        let initial = tracker.acquire(&admissions, r1, o1, cpu0).unwrap();
        tracker
            .settle(&initial, SettlementReason::Completed)
            .unwrap();

        admissions.remove(r1).unwrap();
        admissions
            .admit(r1, params_us(200, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        {
            let mut handle = admissions.get_mut(r1).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
            handle.account(200_000, Duration::from_micros(200)).unwrap();
        }
        assert_eq!(
            admissions.get(r1).unwrap().state(),
            crate::ReservationState::Throttled
        );
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(1_000_000));

        // The stale registration must not let the old owner acquire or replenish
        // the replacement reservation.
        assert_eq!(
            tracker.acquire(&admissions, r1, o1, cpu0),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker.replenish(&mut admissions, r1, o1, 1_000_000),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            admissions.get(r1).unwrap().state(),
            crate::ReservationState::Throttled
        );
        assert_eq!(admissions.get(r1).unwrap().remaining(), Duration::ZERO);
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(1_000_000));
        assert_eq!(tracker.active_holder(r1), None);

        // Replacing the registration lets the new owner replenish and acquire,
        // while continuing to reject the old owner.
        tracker.unregister(r1).unwrap();
        tracker.register(&admissions, r1, o2).unwrap();
        assert_eq!(
            tracker.replenish(&mut admissions, r1, o1, 1_000_000),
            Err(PropagationError::NotReservationOwner {
                reservation: r1,
                expected: o2,
                actual: o1,
            })
        );
        tracker
            .replenish(&mut admissions, r1, o2, 1_000_000)
            .unwrap();
        assert_eq!(
            admissions.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
        assert_eq!(admissions.get(r1).unwrap().deadline(), Some(2_000_000));
        let ctx = tracker.acquire(&admissions, r1, o2, cpu0).unwrap();
        tracker.settle(&ctx, SettlementReason::Completed).unwrap();
    }

    #[test]
    fn regression_second_cpu_admissions_with_identical_settings_rejects_first_trackers_handles() {
        let cpu0 = cpu(0);
        let r1 = res_id(1);
        let o1 = owner(10);
        let (mut admissions_a, mut tracker_a) = setup_running_reservation(0, r1, 200, 1_000, o1);

        // Create a second independent CpuAdmissions table on the same CPU with
        // identical reservation ID, parameters, service claim and profile.
        let mut admissions_b = CpuAdmissions::new(cpu0);
        admissions_b
            .admit(r1, params_us(200, 1_000), ServiceClaim::Firm, profile(0))
            .unwrap();
        {
            let mut handle = admissions_b.get_mut(r1).unwrap();
            handle.wake(0);
            handle.dispatch(0).unwrap();
        }

        let ctx_a = tracker_a.acquire(&admissions_a, r1, o1, cpu0).unwrap();
        tracker_a.enter_hop(&ctx_a, PropagationHop::Scheme).unwrap();
        let token_a = tracker_a.issue_reply_token(&ctx_a).unwrap();

        // None of tracker_a's handles may charge, nest or settle against admissions_b.
        assert_eq!(
            tracker_a.charge(
                &mut admissions_b,
                &ctx_a,
                cpu0,
                50_000,
                Duration::from_micros(25),
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker_a.acquire_nested(
                &admissions_b,
                &ctx_a,
                r1,
                o1,
                cpu0,
                PropagationHop::DownstreamDriver,
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker_a.complete_reply(
                &mut admissions_b,
                &ctx_a,
                cpu0,
                60_000,
                Duration::from_micros(20),
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            tracker_a.deliver_reply(
                &mut admissions_b,
                &token_a,
                cpu0,
                70_000,
                Duration::from_micros(20),
            ),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            admissions_b.get(r1).unwrap().stats().consumed(),
            Duration::ZERO
        );
        assert_eq!(
            admissions_b.get(r1).unwrap().remaining(),
            Duration::from_micros(200)
        );
        assert_eq!(tracker_a.active_holder(r1), Some(ctx_a.request_id()));

        // Exhaust admissions_b and verify tracker_a's stale registration cannot
        // replenish or acquire against admissions_b either.
        admissions_b
            .get_mut(r1)
            .unwrap()
            .account(200_000, Duration::from_micros(200))
            .unwrap();
        assert_eq!(
            tracker_a.replenish(&mut admissions_b, r1, o1, 1_000_000),
            Err(PropagationError::AdmissionChanged(r1))
        );
        assert_eq!(
            admissions_b.get(r1).unwrap().state(),
            crate::ReservationState::Throttled
        );
        assert_eq!(admissions_b.get(r1).unwrap().remaining(), Duration::ZERO);
        assert_eq!(admissions_b.get(r1).unwrap().deadline(), Some(1_000_000));

        // tracker_a still operates normally on its own admissions_a, and after
        // settling ctx_a still cannot acquire against admissions_b.
        let receipt = tracker_a
            .deliver_reply(
                &mut admissions_a,
                &token_a,
                cpu0,
                40_000,
                Duration::from_micros(40),
            )
            .unwrap();
        assert_eq!(receipt.accounting().scheme(), Duration::from_micros(40));
        assert_eq!(
            admissions_a.get(r1).unwrap().stats().consumed(),
            Duration::from_micros(40)
        );
        assert_eq!(
            tracker_a.acquire(&admissions_b, r1, o1, cpu0),
            Err(PropagationError::AdmissionChanged(r1))
        );
    }
}
