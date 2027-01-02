//! Capacity- and NUMA-aware worker-pool placement over a validated
//! [`TopologySnapshot`].
//!
//! # Boundary with `ferric-sched-core`
//!
//! Topology discovery/validation and per-task CPU selection stay in
//! `ferric-sched-core`:
//!
//! - [`ferric_sched_core::topology`] owns the validated, epoch-stamped machine
//!   model ([`TopologySnapshot`], [`CpuTopology`], [`CacheTopology`],
//!   [`NumaDomain`], core classes, SMT sibling sets and the NUMA distance
//!   matrix).
//! - [`ferric_sched_core::placement`] decides **per-task CPU affinity**: given
//!   one runnable task and current run-queue occupancy, it applies hard
//!   affinity/NUMA constraints, scores candidate CPUs by capacity, SMT
//!   contention, shared-cache contention, NUMA locality, load and latency
//!   sensitivity, and derives steal domains.
//! - This module decides **worker-pool composition**: how many pinned executor
//!   workers to create for a pool and which logical CPU each worker is pinned
//!   to. It reuses `sched-core`'s topology types and
//!   [`ferric_sched_core::placement::PlacementPolicy`] scorer rather than
//!   reimplementing topology parsing or per-task affinity scoring.
//!
//! # Placement rules
//!
//! [`plan_workers`] validates the snapshot and [`WorkerPlacementPolicy`],
//! filters eligible CPUs by hard constraints (optional [`CpuAffinity`],
//! [`NumaPolicy::Require`], optional minimum core-class capacity), sizes the
//! pool without exceeding eligible online CPUs unless oversubscription is
//! explicitly allowed, and assigns workers one by one deterministically:
//!
//! 1. **Per-CPU cap and balance**: only CPUs below the effective per-CPU cap
//!    are considered, always filling the least-loaded eligible CPUs first so
//!    idle CPUs receive a worker before any CPU is oversubscribed.
//! 2. **NUMA locality**: when [`NumaPolicy::Prefer`] names a home NUMA domain,
//!    CPUs in that domain are preferred first, falling back to remote domains
//!    in ascending NUMA distance order (and ascending [`NumaNodeId`]).
//! 3. **Physical-core spreading**: under [`SmtPolicy::AvoidSiblings`] (the
//!    default), CPUs on the least-occupied [`PhysicalCoreId`] within the
//!    current tier are preferred so distinct physical cores are used before
//!    SMT siblings.
//! 4. **Capacity, cache and deterministic tie-breaking**: within the resulting
//!    candidate tier, [`ferric_sched_core::placement::PlacementPolicy::place`]
//!    selects the CPU by [`core_class_capacity`], shared-[`CacheTopology`]
//!    contention, SMT/latency penalties and lowest [`LogicalCpuId`].
//!
//! Pinned ownership is preserved: this planner selects static worker homes for
//! one [`TopologyEpoch`] and does not introduce work stealing or task
//! migration. This module is host-tested behind the crate's default-off
//! `placement` feature; kernel worker startup and hardware topology discovery
//! remain open on [#181] and [#191].
//!
//! # Examples
//!
//! ```
//! use ferric_exec_core::worker_placement::{
//!     WorkerPlacementPolicy, plan_workers,
//! };
//! use ferric_sched_core::topology::{
//!     CoreClass, CpuSpec, LogicalCpuId, NumaDomainSpec, NumaNodeId, PackageId,
//!     PhysicalCoreId, TopologyEpoch, TopologySnapshot,
//! };
//!
//! let snapshot = TopologySnapshot::builder(TopologyEpoch::new(1))
//!     .add_numa_domain(NumaDomainSpec {
//!         id: NumaNodeId::new(0),
//!         memory_bytes: Some(4 << 30),
//!     })
//!     .set_numa_distances(vec![vec![10]])
//!     .add_cpu(CpuSpec {
//!         cpu: LogicalCpuId::new(0),
//!         physical_core: PhysicalCoreId::new(0),
//!         package: Some(PackageId::new(0)),
//!         die: None,
//!         cluster: None,
//!         numa_node: Some(NumaNodeId::new(0)),
//!         core_class: CoreClass::Performance,
//!         smt_siblings: vec![LogicalCpuId::new(1)],
//!     })
//!     .add_cpu(CpuSpec {
//!         cpu: LogicalCpuId::new(1),
//!         physical_core: PhysicalCoreId::new(0),
//!         package: Some(PackageId::new(0)),
//!         die: None,
//!         cluster: None,
//!         numa_node: Some(NumaNodeId::new(0)),
//!         core_class: CoreClass::Performance,
//!         smt_siblings: vec![LogicalCpuId::new(0)],
//!     })
//!     .add_cpu(CpuSpec {
//!         cpu: LogicalCpuId::new(2),
//!         physical_core: PhysicalCoreId::new(1),
//!         package: Some(PackageId::new(0)),
//!         die: None,
//!         cluster: None,
//!         numa_node: Some(NumaNodeId::new(0)),
//!         core_class: CoreClass::Performance,
//!         smt_siblings: Vec::new(),
//!     })
//!     .build()
//!     .expect("valid topology");
//!
//! let plan = plan_workers(&snapshot, &WorkerPlacementPolicy::new(2))
//!     .expect("placement succeeds");
//! assert_eq!(plan.worker_count(), 2);
//! assert_eq!(plan.assignments()[0].cpu, LogicalCpuId::new(0));
//! assert_eq!(plan.assignments()[1].cpu, LogicalCpuId::new(2));
//! assert_eq!(plan.summary().distinct_physical_cores, 2);
//! assert_eq!(plan.summary().smt_sibling_workers, 0);
//! ```
//!
//! [#181]: https://github.com/rexlunae/ferric-oxide/issues/181
//! [#191]: https://github.com/rexlunae/ferric-oxide/issues/191

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::fmt;

use ferric_sched_core::{
    placement::{
        CpuAffinity, CpuLoad, PlacementError as SchedPlacementError,
        PlacementPolicy as SchedPlacementPolicy, PlacementRequest, PlacementScore, PlacementTaskId,
        SmtPolicy, core_class_capacity,
    },
    topology::{
        CacheId, CacheTopology, CoreClass, CpuTopology, LogicalCpuId, NumaDomain, NumaNodeId,
        PackageId, PhysicalCoreId, TopologyEpoch, TopologySnapshot,
    },
};

/// How [`plan_workers`] sizes the worker pool relative to eligible CPUs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerCount {
    /// Size automatically from eligible topology: one worker per distinct
    /// eligible physical core under [`SmtPolicy::AvoidSiblings`], or one per
    /// eligible logical CPU under [`SmtPolicy::Allow`]. Never exceeds eligible
    /// online CPUs.
    #[default]
    Auto,
    /// Create exactly this many workers, returning
    /// [`PlacementError::Oversubscribed`] when eligible CPUs and per-CPU caps
    /// cannot satisfy the count.
    Exact(usize),
    /// Create at most this many workers, clamping to the maximum placeable
    /// count under eligible CPUs and per-CPU limits.
    UpTo(usize),
}

/// NUMA locality preference or constraint for a worker pool.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum NumaPolicy {
    /// Consider all eligible NUMA domains equally.
    #[default]
    Any,
    /// Prefer CPUs in the given home NUMA domain, falling back to remote
    /// domains in ascending NUMA distance order (then ascending
    /// [`NumaNodeId`]).
    Prefer(NumaNodeId),
    /// Hard constraint: every worker in the pool must reside in the given NUMA
    /// domain.
    Require(NumaNodeId),
}

impl NumaPolicy {
    const fn home_node(self) -> Option<NumaNodeId> {
        match self {
            Self::Any => None,
            Self::Prefer(node) | Self::Require(node) => Some(node),
        }
    }

    const fn required_node(self) -> Option<NumaNodeId> {
        match self {
            Self::Require(node) => Some(node),
            Self::Any | Self::Prefer(_) => None,
        }
    }

    const fn preferred_node(self) -> Option<NumaNodeId> {
        match self {
            Self::Prefer(node) => Some(node),
            Self::Any | Self::Require(_) => None,
        }
    }
}

/// Policy inputs controlling worker-pool sizing and CPU selection.
///
/// [`Self::auto`] (also [`Default`]) sizes the pool to one worker per eligible
/// physical core with SMT sibling avoidance enabled, no oversubscription, and
/// no NUMA or affinity restriction. [`Self::new`] requests an exact worker
/// count with the same safe defaults.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerPlacementPolicy {
    worker_count: WorkerCount,
    allow_oversubscription: bool,
    max_workers_per_cpu: Option<usize>,
    numa_policy: NumaPolicy,
    affinity: Option<CpuAffinity>,
    smt_policy: SmtPolicy,
    latency_sensitive: bool,
    min_core_capacity: Option<u32>,
}

impl Default for WorkerPlacementPolicy {
    fn default() -> Self {
        Self::auto()
    }
}

impl WorkerPlacementPolicy {
    /// Creates a policy requesting exactly `requested_workers` workers.
    ///
    /// Defaults disallow oversubscription (at most one worker per online CPU),
    /// spread across distinct physical cores ([`SmtPolicy::AvoidSiblings`]),
    /// and apply no NUMA or CPU-affinity restriction.
    pub const fn new(requested_workers: usize) -> Self {
        Self {
            worker_count: WorkerCount::Exact(requested_workers),
            allow_oversubscription: false,
            max_workers_per_cpu: None,
            numa_policy: NumaPolicy::Any,
            affinity: None,
            smt_policy: SmtPolicy::AvoidSiblings,
            latency_sensitive: false,
            min_core_capacity: None,
        }
    }

    /// Creates a policy that sizes the pool automatically from topology.
    pub const fn auto() -> Self {
        Self {
            worker_count: WorkerCount::Auto,
            allow_oversubscription: false,
            max_workers_per_cpu: None,
            numa_policy: NumaPolicy::Any,
            affinity: None,
            smt_policy: SmtPolicy::AvoidSiblings,
            latency_sensitive: false,
            min_core_capacity: None,
        }
    }

    /// Sets the pool-sizing strategy.
    #[must_use]
    pub const fn with_worker_count(mut self, worker_count: WorkerCount) -> Self {
        self.worker_count = worker_count;
        self
    }

    /// Requests an exact worker count (`WorkerCount::Exact(workers)`).
    #[must_use]
    pub const fn with_requested_workers(mut self, workers: usize) -> Self {
        self.worker_count = WorkerCount::Exact(workers);
        self
    }

    /// Requests up to `max_workers`, clamped to eligible capacity
    /// (`WorkerCount::UpTo(max_workers)`).
    #[must_use]
    pub const fn with_up_to_workers(mut self, max_workers: usize) -> Self {
        self.worker_count = WorkerCount::UpTo(max_workers);
        self
    }

    /// Controls whether the pool may exceed the number of eligible online CPUs
    /// by pinning multiple workers to the same logical CPU.
    ///
    /// When `false` (the default), effective per-CPU worker capacity is capped
    /// at `1` so the pool never exceeds eligible online CPUs.
    #[must_use]
    pub const fn with_allow_oversubscription(mut self, allow: bool) -> Self {
        self.allow_oversubscription = allow;
        self
    }

    /// Sets an optional upper bound on workers pinned to any single logical CPU.
    ///
    /// A cap of `0` is rejected with [`PlacementError::ZeroPerCpuCap`]. When
    /// [`Self::allow_oversubscription`] is `false`, the effective per-CPU cap
    /// remains `1` even if `cap > 1`.
    #[must_use]
    pub const fn with_max_workers_per_cpu(mut self, cap: usize) -> Self {
        self.max_workers_per_cpu = Some(cap);
        self
    }

    /// Sets the NUMA locality policy.
    #[must_use]
    pub const fn with_numa_policy(mut self, numa_policy: NumaPolicy) -> Self {
        self.numa_policy = numa_policy;
        self
    }

    /// Prefers CPUs in `node`, falling back deterministically by NUMA distance.
    #[must_use]
    pub const fn prefer_numa_node(mut self, node: NumaNodeId) -> Self {
        self.numa_policy = NumaPolicy::Prefer(node);
        self
    }

    /// Restricts every worker in the pool to `node`.
    #[must_use]
    pub const fn require_numa_node(mut self, node: NumaNodeId) -> Self {
        self.numa_policy = NumaPolicy::Require(node);
        self
    }

    /// Restricts candidate CPUs to the given [`CpuAffinity`] set.
    #[must_use]
    pub fn with_affinity(mut self, affinity: CpuAffinity) -> Self {
        self.affinity = Some(affinity);
        self
    }

    /// Sets the SMT sibling handling policy forwarded to `sched-core` and used
    /// for physical-core spreading.
    #[must_use]
    pub const fn with_smt_policy(mut self, smt_policy: SmtPolicy) -> Self {
        self.smt_policy = smt_policy;
        self
    }

    /// Marks the worker pool as latency-sensitive for `sched-core` contention
    /// scoring.
    #[must_use]
    pub const fn with_latency_sensitive(mut self, latency_sensitive: bool) -> Self {
        self.latency_sensitive = latency_sensitive;
        self
    }

    /// Restricts candidate CPUs to those whose [`core_class_capacity`] is at
    /// least `min_capacity`.
    #[must_use]
    pub const fn with_min_core_capacity(mut self, min_capacity: u32) -> Self {
        self.min_core_capacity = Some(min_capacity);
        self
    }

    /// Returns the configured pool-sizing mode.
    pub const fn worker_count(&self) -> WorkerCount {
        self.worker_count
    }

    /// Returns whether oversubscription above eligible online CPUs is allowed.
    pub const fn allow_oversubscription(&self) -> bool {
        self.allow_oversubscription
    }

    /// Returns the optional explicit per-CPU worker cap.
    pub const fn max_workers_per_cpu(&self) -> Option<usize> {
        self.max_workers_per_cpu
    }

    /// Returns the NUMA locality policy.
    pub const fn numa_policy(&self) -> NumaPolicy {
        self.numa_policy
    }

    /// Returns the optional hard CPU affinity set.
    pub fn affinity(&self) -> Option<&CpuAffinity> {
        self.affinity.as_ref()
    }

    /// Returns the SMT sibling policy.
    pub const fn smt_policy(&self) -> SmtPolicy {
        self.smt_policy
    }

    /// Returns whether latency-sensitive contention penalties are enabled.
    pub const fn latency_sensitive(&self) -> bool {
        self.latency_sensitive
    }

    /// Returns the optional minimum [`core_class_capacity`] threshold.
    pub const fn min_core_capacity(&self) -> Option<u32> {
        self.min_core_capacity
    }
}

/// Pinned CPU home assigned to one executor worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerAssignment {
    /// Zero-based worker index in the planned pool.
    pub worker_index: usize,
    /// Logical CPU this worker is pinned to.
    pub cpu: LogicalCpuId,
    /// Physical core containing [`Self::cpu`].
    pub physical_core: PhysicalCoreId,
    /// Package/socket containing [`Self::cpu`].
    pub package: PackageId,
    /// NUMA proximity domain containing [`Self::cpu`].
    pub numa_node: NumaNodeId,
    /// Descriptive core class of [`Self::cpu`].
    pub core_class: CoreClass,
    /// Static capacity weight from [`core_class_capacity`].
    pub capacity_weight: u32,
    /// Highest-level cache shared by [`Self::cpu`], if declared in the
    /// snapshot's [`CacheTopology`] records.
    pub last_level_cache: Option<CacheId>,
    /// Zero-based worker ordinal on [`Self::physical_core`].
    ///
    /// `0` means this worker was the first placed on the physical core; values
    /// `>= 1` indicate sharing the core with an earlier worker (an SMT sibling
    /// or an oversubscribed worker on the same logical CPU).
    pub core_slot: usize,
    /// Zero-based worker ordinal on [`Self::cpu`].
    ///
    /// `0` means a dedicated logical CPU; values `>= 1` indicate an
    /// oversubscribed worker stacked onto an already-occupied logical CPU.
    pub cpu_slot: usize,
    /// Whether this worker fell back outside the preferred home NUMA domain.
    pub numa_fallback: bool,
    /// Score breakdown produced by `ferric-sched-core` when selecting
    /// [`Self::cpu`] inside its candidate tier.
    pub score: PlacementScore,
}

impl WorkerAssignment {
    /// Returns whether this worker was placed on an SMT sibling of an
    /// already-occupied physical core (without oversubscribing a logical CPU).
    pub const fn is_smt_sibling_spill(&self) -> bool {
        self.cpu_slot == 0 && self.core_slot > 0
    }

    /// Returns whether this worker shares its logical CPU with an earlier
    /// worker in the plan.
    pub const fn is_oversubscribed(&self) -> bool {
        self.cpu_slot > 0
    }
}

/// Per-NUMA-domain placement breakdown inside [`PlacementSummary`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NumaPlacementSummary {
    /// NUMA proximity domain identifier.
    pub node: NumaNodeId,
    /// Memory capacity from the snapshot's [`NumaDomain`], when known.
    pub memory_bytes: Option<u64>,
    /// Number of workers assigned to this domain.
    pub worker_count: usize,
    /// Number of distinct logical CPUs used in this domain.
    pub distinct_cpus: usize,
    /// Number of distinct physical cores used in this domain.
    pub distinct_physical_cores: usize,
}

/// Aggregate summary of a [`WorkerPlacementPlan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlacementSummary {
    /// Snapshot epoch the plan was computed against.
    pub epoch: TopologyEpoch,
    /// Total online logical CPUs present in the snapshot.
    pub online_cpus: usize,
    /// Eligible logical CPUs after hard policy filters.
    pub eligible_cpus: usize,
    /// Total workers planned.
    pub worker_count: usize,
    /// Distinct logical CPUs receiving at least one worker.
    pub distinct_cpus: usize,
    /// Distinct physical cores receiving at least one worker.
    pub distinct_physical_cores: usize,
    /// Distinct last-level caches represented among assigned workers.
    pub distinct_last_level_caches: usize,
    /// Distinct NUMA domains receiving at least one worker.
    pub distinct_numa_nodes: usize,
    /// Workers placed on a distinct logical CPU whose physical core was
    /// already occupied by an earlier worker.
    pub smt_sibling_workers: usize,
    /// Workers stacked onto a logical CPU that already held a worker
    /// (`cpu_slot > 0`).
    pub oversubscribed_workers: usize,
    /// Highest number of workers pinned to any single logical CPU.
    pub max_workers_on_any_cpu: usize,
    /// Workers placed in the requested home NUMA domain (`0` for
    /// [`NumaPolicy::Any`]).
    pub home_numa_workers: usize,
    /// Workers placed outside the preferred home NUMA domain by fallback
    /// (`0` for [`NumaPolicy::Any`] and [`NumaPolicy::Require`]).
    pub fallback_numa_workers: usize,
    /// Sum of [`core_class_capacity`] weights across distinct used logical CPUs.
    pub total_distinct_cpu_capacity: u64,
    /// Per-NUMA-domain counts in ascending [`NumaNodeId`] order for every
    /// domain receiving at least one worker.
    pub per_numa_node: Vec<NumaPlacementSummary>,
}

/// Deterministic worker-pool placement plan produced by [`plan_workers`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerPlacementPlan {
    epoch: TopologyEpoch,
    assignments: Vec<WorkerAssignment>,
    summary: PlacementSummary,
}

impl WorkerPlacementPlan {
    /// Returns the topology epoch this plan was computed against.
    pub const fn epoch(&self) -> TopologyEpoch {
        self.epoch
    }

    /// Returns per-worker assignments indexed by [`WorkerAssignment::worker_index`].
    pub fn assignments(&self) -> &[WorkerAssignment] {
        &self.assignments
    }

    /// Returns the assignment for `worker_index`, if in range.
    pub fn worker(&self, worker_index: usize) -> Option<&WorkerAssignment> {
        self.assignments.get(worker_index)
    }

    /// Returns the total number of planned workers.
    pub fn worker_count(&self) -> usize {
        self.assignments.len()
    }

    /// Returns the aggregate placement summary.
    pub const fn summary(&self) -> &PlacementSummary {
        &self.summary
    }

    /// Returns how many workers are pinned to `cpu`.
    pub fn workers_on_cpu(&self, cpu: LogicalCpuId) -> usize {
        self.assignments
            .iter()
            .filter(|assignment| assignment.cpu == cpu)
            .count()
    }

    /// Returns how many workers are pinned to CPUs in `node`.
    pub fn workers_on_numa_node(&self, node: NumaNodeId) -> usize {
        self.assignments
            .iter()
            .filter(|assignment| assignment.numa_node == node)
            .count()
    }
}

/// Why [`plan_workers`] could not produce a valid worker placement plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PlacementError {
    /// The topology snapshot contains no logical CPUs.
    EmptyTopology,
    /// The policy's [`CpuAffinity`] set contains no logical CPUs.
    EmptyCandidateSet,
    /// The policy requested zero workers.
    ZeroWorkersRequested,
    /// The policy configured a per-CPU worker cap of zero.
    ZeroPerCpuCap,
    /// The policy referenced a logical CPU absent from the snapshot.
    UnknownCpu {
        /// Undeclared logical CPU identifier.
        cpu: LogicalCpuId,
    },
    /// The policy referenced a NUMA domain absent from the snapshot.
    UnknownNumaNode {
        /// Undeclared NUMA domain identifier.
        node: NumaNodeId,
    },
    /// Hard policy constraints (affinity, required NUMA domain, or minimum
    /// core capacity) left no eligible CPU in the snapshot.
    UnsatisfiableConstraints,
    /// Requested workers exceed what eligible CPUs and per-CPU limits allow.
    Oversubscribed {
        /// Requested number of workers.
        requested: usize,
        /// Maximum workers placeable under eligible CPUs and per-CPU limits.
        max_workers: usize,
        /// Effective per-CPU limit (`1` when oversubscription is disabled).
        effective_per_cpu_cap: usize,
    },
    /// Underlying `ferric-sched-core` per-task placement rejected a candidate
    /// query.
    SchedulerPlacement(SchedPlacementError),
}

impl fmt::Display for PlacementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTopology => f.write_str("topology snapshot has no logical CPUs"),
            Self::EmptyCandidateSet => f.write_str("worker placement affinity set is empty"),
            Self::ZeroWorkersRequested => {
                f.write_str("worker placement must request at least one worker")
            }
            Self::ZeroPerCpuCap => {
                f.write_str("worker placement per-CPU worker cap must be at least one")
            }
            Self::UnknownCpu { cpu } => {
                write!(f, "worker placement references unknown CPU {}", cpu.get())
            }
            Self::UnknownNumaNode { node } => write!(
                f,
                "worker placement references unknown NUMA node {}",
                node.get()
            ),
            Self::UnsatisfiableConstraints => {
                f.write_str("worker placement hard constraints leave no eligible CPU")
            }
            Self::Oversubscribed {
                requested,
                max_workers,
                effective_per_cpu_cap,
            } => write!(
                f,
                "requested {requested} workers exceeds capacity of {max_workers} (per-CPU limit {effective_per_cpu_cap})"
            ),
            Self::SchedulerPlacement(err) => {
                write!(f, "scheduler placement rejected worker candidate: {err}")
            }
        }
    }
}

impl core::error::Error for PlacementError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::SchedulerPlacement(err) => Some(err),
            _ => None,
        }
    }
}

impl From<SchedPlacementError> for PlacementError {
    fn from(err: SchedPlacementError) -> Self {
        Self::SchedulerPlacement(err)
    }
}

/// Computes a deterministic pinned worker-pool placement plan for `snapshot`
/// under `policy`.
///
/// The returned [`WorkerPlacementPlan`] maps each worker index
/// `0..plan.worker_count()` to a pinned [`LogicalCpuId`], [`PhysicalCoreId`]
/// and [`NumaNodeId`], alongside its `sched-core` [`PlacementScore`] and an
/// aggregate [`PlacementSummary`].
///
/// # Errors
///
/// Returns:
/// - [`PlacementError::EmptyTopology`] if `snapshot.cpus()` is empty;
/// - [`PlacementError::ZeroPerCpuCap`] if `max_workers_per_cpu` is `Some(0)`;
/// - [`PlacementError::ZeroWorkersRequested`] if `Exact(0)` or `UpTo(0)` is
///   requested;
/// - [`PlacementError::EmptyCandidateSet`] if `policy.affinity()` is empty;
/// - [`PlacementError::UnknownCpu`] if `policy.affinity()` names a CPU absent
///   from `snapshot`;
/// - [`PlacementError::UnknownNumaNode`] if `policy.numa_policy()` names a
///   NUMA domain absent from `snapshot`;
/// - [`PlacementError::UnsatisfiableConstraints`] if hard filters leave no
///   eligible CPU;
/// - [`PlacementError::Oversubscribed`] if `WorkerCount::Exact(n)` exceeds the
///   eligible CPU count (when oversubscription is disabled) or the per-CPU cap;
/// - [`PlacementError::SchedulerPlacement`] if `ferric-sched-core` rejects a
///   candidate placement query.
pub fn plan_workers(
    snapshot: &TopologySnapshot,
    policy: &WorkerPlacementPolicy,
) -> Result<WorkerPlacementPlan, PlacementError> {
    let online_cpus = ensure_non_empty_topology(snapshot.cpus())?;
    let effective_per_cpu_cap = resolve_effective_per_cpu_cap(policy)?;
    validate_worker_count_request(policy.worker_count)?;

    if let Some(affinity) = policy.affinity() {
        if affinity.is_empty() {
            return Err(PlacementError::EmptyCandidateSet);
        }
        for &cpu in affinity.cpus() {
            if snapshot.cpu(cpu).is_none() {
                return Err(PlacementError::UnknownCpu { cpu });
            }
        }
    }

    if let Some(node) = policy.numa_policy.home_node()
        && snapshot.numa_domain(node).is_none()
    {
        return Err(PlacementError::UnknownNumaNode { node });
    }

    let eligible = collect_eligible_cpus(snapshot, policy);
    if eligible.is_empty() {
        return Err(PlacementError::UnsatisfiableConstraints);
    }

    let max_workers = eligible.len().saturating_mul(effective_per_cpu_cap);
    let target_workers =
        resolve_target_workers(&eligible, policy, max_workers, effective_per_cpu_cap)?;

    let sched_policy = SchedPlacementPolicy::new();
    let mut cpu_counts: BTreeMap<LogicalCpuId, usize> = BTreeMap::new();
    let mut core_counts: BTreeMap<PhysicalCoreId, usize> = BTreeMap::new();
    let mut assignments = Vec::with_capacity(target_workers);

    for worker_index in 0..target_workers {
        let tier_cpus = select_candidate_tier(
            snapshot,
            &eligible,
            policy,
            effective_per_cpu_cap,
            &cpu_counts,
            &core_counts,
        );
        if tier_cpus.is_empty() {
            return Err(PlacementError::Oversubscribed {
                requested: target_workers,
                max_workers,
                effective_per_cpu_cap,
            });
        }

        let mut request = PlacementRequest::new(PlacementTaskId::new(
            u64::try_from(worker_index).unwrap_or(u64::MAX),
        ))
        .with_affinity(CpuAffinity::new(tier_cpus))
        .with_smt_policy(policy.smt_policy)
        .with_latency_sensitive(policy.latency_sensitive);

        match policy.numa_policy {
            NumaPolicy::Any => {}
            NumaPolicy::Prefer(home) => request = request.prefer_numa_node(home),
            NumaPolicy::Require(home) => request = request.require_numa_node(home),
        }

        let loads: Vec<CpuLoad> = cpu_counts
            .iter()
            .map(|(&cpu, &count)| CpuLoad {
                cpu,
                runnable: u32::try_from(count).unwrap_or(u32::MAX),
            })
            .collect();

        let decision = sched_policy.place(snapshot, &request, &loads)?;
        let cpu_topo = snapshot
            .cpu(decision.cpu)
            .ok_or(PlacementError::UnknownCpu { cpu: decision.cpu })?;

        let cpu_slot = cpu_counts.get(&cpu_topo.cpu).copied().unwrap_or(0);
        let core_slot = core_counts
            .get(&cpu_topo.physical_core)
            .copied()
            .unwrap_or(0);
        cpu_counts.insert(cpu_topo.cpu, cpu_slot + 1);
        core_counts.insert(cpu_topo.physical_core, core_slot + 1);

        let numa_fallback = matches!(
            policy.numa_policy.preferred_node(),
            Some(home) if cpu_topo.numa_node != home
        );

        assignments.push(WorkerAssignment {
            worker_index,
            cpu: cpu_topo.cpu,
            physical_core: cpu_topo.physical_core,
            package: cpu_topo.package,
            numa_node: cpu_topo.numa_node,
            core_class: cpu_topo.core_class,
            capacity_weight: core_class_capacity(cpu_topo.core_class),
            last_level_cache: last_level_cache(snapshot, cpu_topo.cpu).map(|cache| cache.id),
            core_slot,
            cpu_slot,
            numa_fallback,
            score: decision.score,
        });
    }

    let summary = build_summary(snapshot, policy, online_cpus, eligible.len(), &assignments);
    Ok(WorkerPlacementPlan {
        epoch: snapshot.epoch(),
        assignments,
        summary,
    })
}

fn ensure_non_empty_topology(cpus: &[CpuTopology]) -> Result<usize, PlacementError> {
    if cpus.is_empty() {
        return Err(PlacementError::EmptyTopology);
    }
    Ok(cpus.len())
}

fn resolve_effective_per_cpu_cap(policy: &WorkerPlacementPolicy) -> Result<usize, PlacementError> {
    if let Some(cap) = policy.max_workers_per_cpu {
        if cap == 0 {
            return Err(PlacementError::ZeroPerCpuCap);
        }
        if policy.allow_oversubscription {
            return Ok(cap);
        }
        // Oversubscription is off, so never exceed one worker per online CPU.
        return Ok(1);
    }
    if policy.allow_oversubscription {
        Ok(usize::MAX)
    } else {
        Ok(1)
    }
}

fn validate_worker_count_request(worker_count: WorkerCount) -> Result<(), PlacementError> {
    match worker_count {
        WorkerCount::Auto => Ok(()),
        WorkerCount::Exact(0) | WorkerCount::UpTo(0) => Err(PlacementError::ZeroWorkersRequested),
        WorkerCount::Exact(_) | WorkerCount::UpTo(_) => Ok(()),
    }
}

fn collect_eligible_cpus<'a>(
    snapshot: &'a TopologySnapshot,
    policy: &WorkerPlacementPolicy,
) -> Vec<&'a CpuTopology> {
    snapshot
        .cpus()
        .iter()
        .filter(|entry| {
            if let Some(affinity) = policy.affinity()
                && !affinity.contains(entry.cpu)
            {
                return false;
            }
            if let Some(required) = policy.numa_policy.required_node()
                && entry.numa_node != required
            {
                return false;
            }
            if let Some(min_cap) = policy.min_core_capacity
                && core_class_capacity(entry.core_class) < min_cap
            {
                return false;
            }
            true
        })
        .collect()
}

fn avoids_smt_siblings(smt_policy: SmtPolicy) -> bool {
    !matches!(smt_policy, SmtPolicy::Allow)
}

fn resolve_target_workers(
    eligible: &[&CpuTopology],
    policy: &WorkerPlacementPolicy,
    max_workers: usize,
    effective_per_cpu_cap: usize,
) -> Result<usize, PlacementError> {
    match policy.worker_count {
        WorkerCount::Auto => {
            let auto_count = if avoids_smt_siblings(policy.smt_policy) {
                let mut cores: BTreeSet<PhysicalCoreId> = BTreeSet::new();
                for entry in eligible {
                    cores.insert(entry.physical_core);
                }
                cores.len()
            } else {
                eligible.len()
            };
            Ok(auto_count.min(max_workers))
        }
        WorkerCount::Exact(requested) => {
            if requested > max_workers {
                return Err(PlacementError::Oversubscribed {
                    requested,
                    max_workers,
                    effective_per_cpu_cap,
                });
            }
            Ok(requested)
        }
        WorkerCount::UpTo(limit) => Ok(limit.min(max_workers)),
    }
}

/// Filters eligible CPUs down to the best-ranked tier for the next worker:
/// 1. Least-loaded logical CPU (`assigned_on_cpu`, capped below `effective_per_cpu_cap`);
/// 2. Closest NUMA distance rank to preferred home node (if `NumaPolicy::Prefer`),
///    breaking equidistant remote ties by ascending [`NumaNodeId`];
/// 3. Least-occupied physical core (`assigned_on_core`) when avoiding SMT siblings.
fn select_candidate_tier(
    snapshot: &TopologySnapshot,
    eligible: &[&CpuTopology],
    policy: &WorkerPlacementPolicy,
    effective_per_cpu_cap: usize,
    cpu_counts: &BTreeMap<LogicalCpuId, usize>,
    core_counts: &BTreeMap<PhysicalCoreId, usize>,
) -> Vec<LogicalCpuId> {
    let mut best_key: Option<(usize, (bool, u16, NumaNodeId), usize)> = None;
    let mut tier = Vec::new();

    for &entry in eligible {
        let on_cpu = cpu_counts.get(&entry.cpu).copied().unwrap_or(0);
        if on_cpu >= effective_per_cpu_cap {
            continue;
        }
        let numa_rank = numa_distance_rank(snapshot, policy.numa_policy, entry.numa_node);
        let core_rank = if avoids_smt_siblings(policy.smt_policy) {
            core_counts.get(&entry.physical_core).copied().unwrap_or(0)
        } else {
            0
        };
        let key = (on_cpu, numa_rank, core_rank);

        match best_key {
            None => {
                best_key = Some(key);
                tier.push(entry.cpu);
            }
            Some(current) if key < current => {
                best_key = Some(key);
                tier.clear();
                tier.push(entry.cpu);
            }
            Some(current) if key == current => {
                tier.push(entry.cpu);
            }
            Some(_) => {}
        }
    }

    tier
}

fn numa_distance_rank(
    snapshot: &TopologySnapshot,
    numa_policy: NumaPolicy,
    candidate_node: NumaNodeId,
) -> (bool, u16, NumaNodeId) {
    match numa_policy {
        NumaPolicy::Prefer(home) => {
            if candidate_node == home {
                (false, 0, NumaNodeId::new(0))
            } else {
                let distance = snapshot
                    .numa_distance(home, candidate_node)
                    .map_or(u16::MAX, u16::from);
                (true, distance, candidate_node)
            }
        }
        NumaPolicy::Any | NumaPolicy::Require(_) => (false, 0, NumaNodeId::new(0)),
    }
}

fn last_level_cache(snapshot: &TopologySnapshot, cpu: LogicalCpuId) -> Option<&CacheTopology> {
    let mut best: Option<&CacheTopology> = None;
    for cache in snapshot.caches() {
        if cache.cpus.binary_search(&cpu).is_err() {
            continue;
        }
        let replace = match best {
            None => true,
            Some(current) => cache.level > current.level,
        };
        if replace {
            best = Some(cache);
        }
    }
    best
}

fn build_summary(
    snapshot: &TopologySnapshot,
    policy: &WorkerPlacementPolicy,
    online_cpus: usize,
    eligible_cpus: usize,
    assignments: &[WorkerAssignment],
) -> PlacementSummary {
    let mut distinct_cpus: BTreeMap<LogicalCpuId, (usize, u32)> = BTreeMap::new();
    let mut distinct_cores: BTreeSet<PhysicalCoreId> = BTreeSet::new();
    let mut distinct_caches: BTreeSet<CacheId> = BTreeSet::new();
    let mut per_node: BTreeMap<
        NumaNodeId,
        (usize, BTreeSet<LogicalCpuId>, BTreeSet<PhysicalCoreId>),
    > = BTreeMap::new();

    let mut smt_sibling_workers = 0_usize;
    let mut oversubscribed_workers = 0_usize;
    let mut home_numa_workers = 0_usize;
    let mut fallback_numa_workers = 0_usize;

    let home_node = policy.numa_policy.home_node();

    for assignment in assignments {
        let entry = distinct_cpus
            .entry(assignment.cpu)
            .or_insert((0, assignment.capacity_weight));
        entry.0 += 1;

        distinct_cores.insert(assignment.physical_core);
        if let Some(cache) = assignment.last_level_cache {
            distinct_caches.insert(cache);
        }
        if assignment.is_smt_sibling_spill() {
            smt_sibling_workers += 1;
        }
        if assignment.is_oversubscribed() {
            oversubscribed_workers += 1;
        }
        if let Some(home) = home_node {
            if assignment.numa_node == home {
                home_numa_workers += 1;
            } else {
                fallback_numa_workers += 1;
            }
        }

        let node_entry = per_node.entry(assignment.numa_node).or_default();
        node_entry.0 += 1;
        node_entry.1.insert(assignment.cpu);
        node_entry.2.insert(assignment.physical_core);
    }

    let max_workers_on_any_cpu = distinct_cpus
        .values()
        .map(|&(count, _)| count)
        .max()
        .unwrap_or(0);
    let total_distinct_cpu_capacity = distinct_cpus
        .values()
        .map(|&(_, weight)| u64::from(weight))
        .sum();

    let per_numa_node = per_node
        .into_iter()
        .map(|(node, (worker_count, cpus, cores))| {
            let domain: Option<&NumaDomain> = snapshot.numa_domain(node);
            NumaPlacementSummary {
                node,
                memory_bytes: domain.and_then(|d| d.memory_bytes),
                worker_count,
                distinct_cpus: cpus.len(),
                distinct_physical_cores: cores.len(),
            }
        })
        .collect::<Vec<_>>();

    PlacementSummary {
        epoch: snapshot.epoch(),
        online_cpus,
        eligible_cpus,
        worker_count: assignments.len(),
        distinct_cpus: distinct_cpus.len(),
        distinct_physical_cores: distinct_cores.len(),
        distinct_last_level_caches: distinct_caches.len(),
        distinct_numa_nodes: per_numa_node.len(),
        smt_sibling_workers,
        oversubscribed_workers,
        max_workers_on_any_cpu,
        home_numa_workers,
        fallback_numa_workers,
        total_distinct_cpu_capacity,
        per_numa_node,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec, vec::Vec};
    use core::error::Error;
    use ferric_sched_core::topology::{
        CacheKind, CacheLevel, CacheSpec, CpuSpec, NumaDomainSpec, TopologyError,
    };

    fn id(value: u32) -> LogicalCpuId {
        LogicalCpuId::new(value)
    }

    fn ids(values: &[u32]) -> Vec<LogicalCpuId> {
        values.iter().copied().map(LogicalCpuId::new).collect()
    }

    fn core_id(value: u32) -> PhysicalCoreId {
        PhysicalCoreId::new(value)
    }

    fn node(value: u32) -> NumaNodeId {
        NumaNodeId::new(value)
    }

    fn cpu(cpu: u32, core: u32, numa_node: u32, class: CoreClass, siblings: &[u32]) -> CpuSpec {
        CpuSpec {
            cpu: LogicalCpuId::new(cpu),
            physical_core: PhysicalCoreId::new(core),
            package: Some(PackageId::new(0)),
            die: None,
            cluster: None,
            numa_node: Some(NumaNodeId::new(numa_node)),
            core_class: class,
            smt_siblings: ids(siblings),
        }
    }

    fn domain(id: u32, memory_bytes: Option<u64>) -> NumaDomainSpec {
        NumaDomainSpec {
            id: NumaNodeId::new(id),
            memory_bytes,
        }
    }

    fn l3_cache(cache_id: u32, cpus: &[u32]) -> CacheSpec {
        CacheSpec {
            id: CacheId::new(cache_id),
            level: CacheLevel::new(3).expect("nonzero cache level"),
            kind: CacheKind::Unified,
            size_bytes: Some(16 << 20),
            cpus: ids(cpus),
        }
    }

    fn single_cpu_snapshot() -> TopologySnapshot {
        TopologySnapshot::builder(TopologyEpoch::new(1))
            .add_numa_domain(domain(0, Some(1 << 30)))
            .set_numa_distances(vec![vec![10]])
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .build()
            .expect("valid single-CPU topology")
    }

    fn four_core_smt2_snapshot() -> TopologySnapshot {
        let mut builder = TopologySnapshot::builder(TopologyEpoch::new(2))
            .add_numa_domain(domain(0, Some(16 << 30)))
            .set_numa_distances(vec![vec![10]]);
        for core in 0..4_u32 {
            let first = core * 2;
            let second = first + 1;
            builder = builder
                .add_cpu(cpu(first, core, 0, CoreClass::Performance, &[second]))
                .add_cpu(cpu(second, core, 0, CoreClass::Performance, &[first]));
        }
        builder.build().expect("valid 4-core SMT2 topology")
    }

    fn three_node_asymmetric_snapshot() -> TopologySnapshot {
        TopologySnapshot::builder(TopologyEpoch::new(3))
            .add_numa_domain(domain(0, Some(8 << 30)))
            .add_numa_domain(domain(1, Some(8 << 30)))
            .add_numa_domain(domain(2, Some(8 << 30)))
            // Node 2 (distance 20) is closer to Node 0 than Node 1 (distance 40).
            .set_numa_distances(vec![vec![10, 40, 20], vec![40, 10, 30], vec![20, 30, 10]])
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[1]))
            .add_cpu(cpu(1, 0, 0, CoreClass::Performance, &[0]))
            .add_cpu(cpu(2, 1, 1, CoreClass::Performance, &[3]))
            .add_cpu(cpu(3, 1, 1, CoreClass::Performance, &[2]))
            .add_cpu(cpu(4, 2, 2, CoreClass::Performance, &[5]))
            .add_cpu(cpu(5, 2, 2, CoreClass::Performance, &[4]))
            .build()
            .expect("valid 3-node asymmetric topology")
    }

    #[test]
    fn empty_topology_and_invalid_policies_return_typed_errors() {
        // TopologySnapshot itself refuses to build an empty topology.
        let empty_build = TopologySnapshot::builder(TopologyEpoch::new(1)).build();
        assert_eq!(empty_build, Err(TopologyError::EmptyTopology));

        // The planner's defensive guard also rejects an empty CPU slice.
        assert_eq!(
            ensure_non_empty_topology(&[]),
            Err(PlacementError::EmptyTopology)
        );

        let snapshot = single_cpu_snapshot();

        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(1).with_affinity(CpuAffinity::new(Vec::new()))
            ),
            Err(PlacementError::EmptyCandidateSet)
        );
        assert_eq!(
            plan_workers(&snapshot, &WorkerPlacementPolicy::new(0)),
            Err(PlacementError::ZeroWorkersRequested)
        );
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::auto().with_up_to_workers(0)
            ),
            Err(PlacementError::ZeroWorkersRequested)
        );
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(1).with_max_workers_per_cpu(0)
            ),
            Err(PlacementError::ZeroPerCpuCap)
        );
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(1).with_affinity(CpuAffinity::new([id(9)]))
            ),
            Err(PlacementError::UnknownCpu { cpu: id(9) })
        );
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(1).prefer_numa_node(node(7))
            ),
            Err(PlacementError::UnknownNumaNode { node: node(7) })
        );
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(1).require_numa_node(node(7))
            ),
            Err(PlacementError::UnknownNumaNode { node: node(7) })
        );
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(1).with_min_core_capacity(99)
            ),
            Err(PlacementError::UnsatisfiableConstraints)
        );

        // Display and Error::source coverage.
        assert!(format!("{}", PlacementError::EmptyTopology).contains("no logical CPUs"));
        let wrapped = PlacementError::from(SchedPlacementError::EmptyCandidateSet);
        assert!(wrapped.source().is_some());
        assert!(PlacementError::ZeroWorkersRequested.source().is_none());
    }

    #[test]
    fn single_cpu_sizing_caps_and_oversubscription() {
        let snapshot = single_cpu_snapshot();

        let auto_plan = plan_workers(&snapshot, &WorkerPlacementPolicy::auto())
            .expect("auto sizing on single CPU");
        assert_eq!(auto_plan.epoch(), TopologyEpoch::new(1));
        assert_eq!(auto_plan.worker_count(), 1);
        assert_eq!(auto_plan.worker(0).expect("worker 0").cpu, id(0));
        assert_eq!(auto_plan.workers_on_cpu(id(0)), 1);
        assert_eq!(auto_plan.workers_on_numa_node(node(0)), 1);
        assert_eq!(auto_plan.summary().online_cpus, 1);
        assert_eq!(auto_plan.summary().distinct_cpus, 1);
        assert_eq!(auto_plan.summary().distinct_physical_cores, 1);
        assert_eq!(auto_plan.summary().smt_sibling_workers, 0);
        assert_eq!(auto_plan.summary().oversubscribed_workers, 0);
        assert_eq!(auto_plan.summary().total_distinct_cpu_capacity, 4);

        let up_to_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::auto().with_up_to_workers(8),
        )
        .expect("UpTo clamps to single online CPU");
        assert_eq!(up_to_plan.worker_count(), 1);

        // Exact(2) without oversubscription must fail with a typed error.
        assert_eq!(
            plan_workers(&snapshot, &WorkerPlacementPolicy::new(2)),
            Err(PlacementError::Oversubscribed {
                requested: 2,
                max_workers: 1,
                effective_per_cpu_cap: 1,
            })
        );

        // Explicit oversubscription allows 2 workers on the single CPU.
        let oversub = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(2)
                .with_allow_oversubscription(true)
                .with_max_workers_per_cpu(2),
        )
        .expect("explicit oversubscription succeeds");
        assert_eq!(oversub.worker_count(), 2);
        assert_eq!(oversub.assignments()[0].cpu_slot, 0);
        assert_eq!(oversub.assignments()[1].cpu_slot, 1);
        assert!(oversub.assignments()[1].is_oversubscribed());
        assert!(!oversub.assignments()[1].is_smt_sibling_spill());
        assert_eq!(oversub.summary().oversubscribed_workers, 1);
        assert_eq!(oversub.summary().max_workers_on_any_cpu, 2);
        assert_eq!(oversub.summary().total_distinct_cpu_capacity, 4);

        // Exceeding per-CPU cap fails with Oversubscribed.
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(3)
                    .with_allow_oversubscription(true)
                    .with_max_workers_per_cpu(2),
            ),
            Err(PlacementError::Oversubscribed {
                requested: 3,
                max_workers: 2,
                effective_per_cpu_cap: 2,
            })
        );
    }

    #[test]
    fn smt_sibling_spreading_uses_distinct_physical_cores_first() {
        let snapshot = four_core_smt2_snapshot();

        // Auto under AvoidSiblings chooses 4 workers on 4 distinct cores.
        let auto_plan =
            plan_workers(&snapshot, &WorkerPlacementPolicy::auto()).expect("auto SMT plan");
        assert_eq!(auto_plan.worker_count(), 4);
        assert_eq!(auto_plan.summary().distinct_physical_cores, 4);
        assert_eq!(auto_plan.summary().smt_sibling_workers, 0);
        let auto_cpus: Vec<LogicalCpuId> = auto_plan.assignments().iter().map(|a| a.cpu).collect();
        assert_eq!(auto_cpus, ids(&[0, 2, 4, 6]));

        // Auto under SmtPolicy::Allow uses all 8 logical CPUs.
        let allow_auto = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::auto().with_smt_policy(SmtPolicy::Allow),
        )
        .expect("auto SMT-allow plan");
        assert_eq!(allow_auto.worker_count(), 8);

        // Requesting 6 workers fills all 4 physical cores first, then 2 SMT siblings.
        let six_plan =
            plan_workers(&snapshot, &WorkerPlacementPolicy::new(6)).expect("6-worker SMT plan");
        let six_cpus: Vec<LogicalCpuId> = six_plan.assignments().iter().map(|a| a.cpu).collect();
        assert_eq!(six_cpus, ids(&[0, 2, 4, 6, 1, 3]));
        let six_cores: Vec<PhysicalCoreId> = six_plan
            .assignments()
            .iter()
            .map(|a| a.physical_core)
            .collect();
        assert_eq!(
            six_cores,
            vec![
                core_id(0),
                core_id(1),
                core_id(2),
                core_id(3),
                core_id(0),
                core_id(1),
            ]
        );
        assert_eq!(six_plan.summary().distinct_cpus, 6);
        assert_eq!(six_plan.summary().distinct_physical_cores, 4);
        assert_eq!(six_plan.summary().smt_sibling_workers, 2);
        assert_eq!(six_plan.summary().oversubscribed_workers, 0);
        assert!(!six_plan.assignments()[3].is_smt_sibling_spill());
        assert!(six_plan.assignments()[4].is_smt_sibling_spill());
        assert!(six_plan.assignments()[4].score.smt_contention < 0);
    }

    #[test]
    fn hybrid_topology_prefers_capacity_and_spreads_cores_before_smt_siblings() {
        // Core 0: Performance with 2 SMT siblings (CPUs 0, 1).
        // Core 1, Core 2: Efficiency without SMT (CPUs 2, 3).
        let snapshot = TopologySnapshot::builder(TopologyEpoch::new(4))
            .add_numa_domain(domain(0, Some(8 << 30)))
            .set_numa_distances(vec![vec![10]])
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[1]))
            .add_cpu(cpu(1, 0, 0, CoreClass::Performance, &[0]))
            .add_cpu(cpu(2, 1, 0, CoreClass::Efficiency, &[]))
            .add_cpu(cpu(3, 2, 0, CoreClass::Efficiency, &[]))
            .build()
            .expect("valid hybrid topology");

        // Under AvoidSiblings, worker 0 gets the P-core, workers 1..3 take the
        // remaining distinct physical cores (E-cores), and worker 3 finally
        // spills onto the P-core's SMT sibling.
        let plan =
            plan_workers(&snapshot, &WorkerPlacementPolicy::new(4)).expect("hybrid plan succeeds");
        let assigned_cpus: Vec<LogicalCpuId> = plan.assignments().iter().map(|a| a.cpu).collect();
        assert_eq!(assigned_cpus, ids(&[0, 2, 3, 1]));
        assert_eq!(plan.assignments()[0].capacity_weight, 4);
        assert_eq!(plan.assignments()[1].capacity_weight, 1);
        assert_eq!(plan.summary().distinct_physical_cores, 3);
        assert_eq!(plan.summary().smt_sibling_workers, 1);

        // Filtering by minimum core capacity restricts the pool to P-cores.
        let p_only = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(2)
                .with_min_core_capacity(core_class_capacity(CoreClass::Performance)),
        )
        .expect("P-core-only plan succeeds");
        assert_eq!(
            p_only
                .assignments()
                .iter()
                .map(|a| a.cpu)
                .collect::<Vec<_>>(),
            ids(&[0, 1])
        );
        assert_eq!(p_only.summary().eligible_cpus, 2);
    }

    #[test]
    fn numa_locality_preference_and_distance_ordered_fallback() {
        let snapshot = three_node_asymmetric_snapshot();

        // 2 workers with Prefer(Node 0) stay entirely inside Node 0.
        let local_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(2).prefer_numa_node(node(0)),
        )
        .expect("local NUMA placement succeeds");
        assert_eq!(
            local_plan
                .assignments()
                .iter()
                .map(|a| a.cpu)
                .collect::<Vec<_>>(),
            ids(&[0, 1])
        );
        assert_eq!(local_plan.summary().home_numa_workers, 2);
        assert_eq!(local_plan.summary().fallback_numa_workers, 0);
        assert!(local_plan.assignments().iter().all(|a| !a.numa_fallback));

        // 5 workers with Prefer(Node 0): Node 0 first (CPUs 0, 1), then closer
        // Node 2 (distance 20: CPUs 4, 5), then farther Node 1 (distance 40: CPU 2).
        let fallback_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(5).prefer_numa_node(node(0)),
        )
        .expect("NUMA fallback placement succeeds");
        assert_eq!(
            fallback_plan
                .assignments()
                .iter()
                .map(|a| a.cpu)
                .collect::<Vec<_>>(),
            ids(&[0, 1, 4, 5, 2])
        );
        assert_eq!(fallback_plan.summary().home_numa_workers, 2);
        assert_eq!(fallback_plan.summary().fallback_numa_workers, 3);
        assert_eq!(fallback_plan.summary().distinct_numa_nodes, 3);
        assert!(!fallback_plan.assignments()[0].numa_fallback);
        assert!(!fallback_plan.assignments()[1].numa_fallback);
        assert!(fallback_plan.assignments()[2].numa_fallback);
        assert!(fallback_plan.assignments()[4].numa_fallback);

        // per_numa_node summary is sorted by NumaNodeId and carries NumaDomain memory.
        let per_node = &fallback_plan.summary().per_numa_node;
        assert_eq!(per_node.len(), 3);
        assert_eq!(per_node[0].node, node(0));
        assert_eq!(per_node[0].worker_count, 2);
        assert_eq!(per_node[0].memory_bytes, Some(8 << 30));
        assert_eq!(per_node[1].node, node(1));
        assert_eq!(per_node[1].worker_count, 1);
        assert_eq!(per_node[2].node, node(2));
        assert_eq!(per_node[2].worker_count, 2);

        // Hard Require(Node 0) refuses to spill to remote nodes.
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(3).require_numa_node(node(0))
            ),
            Err(PlacementError::Oversubscribed {
                requested: 3,
                max_workers: 2,
                effective_per_cpu_cap: 1,
            })
        );

        // Memory-only home node (0 CPUs on Node 0) falls back to closest node
        // under Prefer, and returns UnsatisfiableConstraints under Require.
        let mem_only_snapshot = TopologySnapshot::builder(TopologyEpoch::new(5))
            .add_numa_domain(domain(0, Some(64 << 30)))
            .add_numa_domain(domain(1, Some(8 << 30)))
            .add_numa_domain(domain(2, Some(8 << 30)))
            .set_numa_distances(vec![vec![10, 30, 20], vec![30, 10, 25], vec![20, 25, 10]])
            .add_cpu(cpu(0, 0, 1, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 2, CoreClass::Performance, &[]))
            .build()
            .expect("valid memory-only node topology");

        let mem_prefer = plan_workers(
            &mem_only_snapshot,
            &WorkerPlacementPolicy::new(1).prefer_numa_node(node(0)),
        )
        .expect("memory-only node falls back cleanly");
        assert_eq!(mem_prefer.assignments()[0].cpu, id(1));
        assert_eq!(mem_prefer.assignments()[0].numa_node, node(2));
        assert!(mem_prefer.assignments()[0].numa_fallback);
        assert_eq!(mem_prefer.summary().home_numa_workers, 0);
        assert_eq!(mem_prefer.summary().fallback_numa_workers, 1);

        assert_eq!(
            plan_workers(
                &mem_only_snapshot,
                &WorkerPlacementPolicy::new(1).require_numa_node(node(0)),
            ),
            Err(PlacementError::UnsatisfiableConstraints)
        );
    }

    #[test]
    fn numa_prefer_breaks_equidistant_remote_ties_by_ascending_node_id() {
        // Node 0 is home (CPU 3). Remote nodes 1 and 2 are equidistant from
        // Node 0 (distance 20), while Node 2 has a lower LogicalCpuId (CPU 0,
        // Performance) than Node 1's CPUs (CPU 1 Efficiency, CPU 2 Performance).
        // Under Prefer(Node 0), Node 1 must win before Node 2 despite CPU 0's
        // lower CPU ID and equal/higher core class.
        let snapshot = TopologySnapshot::builder(TopologyEpoch::new(8))
            .add_numa_domain(domain(0, Some(8 << 30)))
            .add_numa_domain(domain(1, Some(8 << 30)))
            .add_numa_domain(domain(2, Some(8 << 30)))
            .set_numa_distances(vec![vec![10, 20, 20], vec![20, 10, 30], vec![20, 30, 10]])
            .add_cpu(cpu(0, 0, 2, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 1, CoreClass::Efficiency, &[]))
            .add_cpu(cpu(2, 2, 1, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 3, 0, CoreClass::Performance, &[]))
            .build()
            .expect("valid equidistant-node topology");

        let prefer_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(4).prefer_numa_node(node(0)),
        )
        .expect("equidistant NUMA fallback succeeds");
        assert_eq!(
            prefer_plan
                .assignments()
                .iter()
                .map(|a| a.cpu)
                .collect::<Vec<_>>(),
            ids(&[3, 2, 1, 0])
        );
        assert_eq!(
            prefer_plan
                .assignments()
                .iter()
                .map(|a| a.numa_node)
                .collect::<Vec<_>>(),
            vec![node(0), node(1), node(1), node(2)]
        );
        assert!(!prefer_plan.assignments()[0].numa_fallback);
        assert!(prefer_plan.assignments()[1].numa_fallback);
        assert!(prefer_plan.assignments()[2].numa_fallback);
        assert!(prefer_plan.assignments()[3].numa_fallback);

        // NumaPolicy::Any must still treat all NUMA domains equally (picking
        // Performance CPU 0 on Node 2 by lowest LogicalCpuId, not forcing Node 0).
        let any_plan = plan_workers(&snapshot, &WorkerPlacementPolicy::new(1))
            .expect("Any NUMA placement succeeds");
        assert_eq!(any_plan.assignments()[0].cpu, id(0));
        assert_eq!(any_plan.assignments()[0].numa_node, node(2));
    }

    #[test]
    fn per_cpu_caps_and_oversubscription_policies() {
        let snapshot = TopologySnapshot::builder(TopologyEpoch::new(6))
            .add_numa_domain(domain(0, Some(4 << 30)))
            .add_numa_domain(domain(1, Some(4 << 30)))
            .set_numa_distances(vec![vec![10, 20], vec![20, 10]])
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(2, 2, 1, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 3, 1, CoreClass::Performance, &[]))
            .build()
            .expect("valid 4-CPU 2-node topology");

        // Without allow_oversubscription, max_workers_per_cpu > 1 still cannot
        // exceed online CPUs.
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(5).with_max_workers_per_cpu(3)
            ),
            Err(PlacementError::Oversubscribed {
                requested: 5,
                max_workers: 4,
                effective_per_cpu_cap: 1,
            })
        );
        let clamped_no_oversub = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::auto()
                .with_up_to_workers(10)
                .with_max_workers_per_cpu(3),
        )
        .expect("UpTo without oversubscription clamps to online CPUs");
        assert_eq!(clamped_no_oversub.worker_count(), 4);

        // With allow_oversubscription + cap 2 + Prefer(Node 0) + 6 workers:
        // Round 0 fills all 4 idle CPUs (Node 0 first, then Node 1).
        // Round 1 stacks 2 oversubscribed workers on home Node 0 (CPUs 0, 1).
        let oversub_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(6)
                .with_allow_oversubscription(true)
                .with_max_workers_per_cpu(2)
                .prefer_numa_node(node(0)),
        )
        .expect("capped oversubscription succeeds");
        assert_eq!(
            oversub_plan
                .assignments()
                .iter()
                .map(|a| a.cpu)
                .collect::<Vec<_>>(),
            ids(&[0, 1, 2, 3, 0, 1])
        );
        assert_eq!(oversub_plan.workers_on_cpu(id(0)), 2);
        assert_eq!(oversub_plan.workers_on_cpu(id(1)), 2);
        assert_eq!(oversub_plan.workers_on_cpu(id(2)), 1);
        assert_eq!(oversub_plan.workers_on_cpu(id(3)), 1);
        assert_eq!(oversub_plan.summary().max_workers_on_any_cpu, 2);
        assert_eq!(oversub_plan.summary().oversubscribed_workers, 2);

        // Requesting 9 workers exceeds 4 CPUs * cap 2 = 8.
        assert_eq!(
            plan_workers(
                &snapshot,
                &WorkerPlacementPolicy::new(9)
                    .with_allow_oversubscription(true)
                    .with_max_workers_per_cpu(2),
            ),
            Err(PlacementError::Oversubscribed {
                requested: 9,
                max_workers: 8,
                effective_per_cpu_cap: 2,
            })
        );

        // UpTo(20) with oversubscription + cap 2 clamps cleanly to 8.
        let clamped_capped = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::auto()
                .with_up_to_workers(20)
                .with_allow_oversubscription(true)
                .with_max_workers_per_cpu(2),
        )
        .expect("UpTo with cap clamps to 8");
        assert_eq!(clamped_capped.worker_count(), 8);
        assert_eq!(clamped_capped.summary().max_workers_on_any_cpu, 2);
    }

    #[test]
    fn shared_cache_spreading_uses_sched_core_cache_contention() {
        let snapshot = TopologySnapshot::builder(TopologyEpoch::new(7))
            .add_numa_domain(domain(0, Some(8 << 30)))
            .set_numa_distances(vec![vec![10]])
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(2, 2, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 3, 0, CoreClass::Performance, &[]))
            .add_cache(l3_cache(10, &[0, 1]))
            .add_cache(l3_cache(20, &[2, 3]))
            .build()
            .expect("valid dual-LLC topology");

        let plan = plan_workers(&snapshot, &WorkerPlacementPolicy::new(2)).expect("dual-LLC plan");
        assert_eq!(plan.assignments()[0].cpu, id(0));
        assert_eq!(
            plan.assignments()[0].last_level_cache,
            Some(CacheId::new(10))
        );
        assert_eq!(plan.assignments()[1].cpu, id(2));
        assert_eq!(
            plan.assignments()[1].last_level_cache,
            Some(CacheId::new(20))
        );
        assert_eq!(plan.summary().distinct_last_level_caches, 2);
    }

    #[test]
    fn determinism_across_repeated_calls_and_shuffled_inputs() {
        let build_variant = |reverse_order: bool| -> TopologySnapshot {
            let mut cpus = vec![
                cpu(0, 0, 0, CoreClass::Performance, &[1]),
                cpu(1, 0, 0, CoreClass::Performance, &[0]),
                cpu(2, 1, 0, CoreClass::Efficiency, &[]),
                cpu(4, 2, 1, CoreClass::Performance, &[5]),
                cpu(5, 2, 1, CoreClass::Performance, &[4]),
                cpu(6, 3, 2, CoreClass::Performance, &[]),
            ];
            let mut caches = vec![
                l3_cache(10, &[0, 1, 2]),
                l3_cache(20, &[4, 5]),
                l3_cache(30, &[6]),
            ];
            let mut builder = TopologySnapshot::builder(TopologyEpoch::new(9));
            if reverse_order {
                cpus.reverse();
                caches.reverse();
                builder = builder
                    .add_numa_domain(domain(2, Some(8 << 30)))
                    .add_numa_domain(domain(0, Some(16 << 30)))
                    .add_numa_domain(domain(1, Some(8 << 30)))
                    // Permuted to match domain insertion order [2, 0, 1]:
                    // d(0,2)=20, d(0,1)=35, d(1,2)=25.
                    .set_numa_distances(vec![vec![10, 20, 25], vec![20, 10, 35], vec![25, 35, 10]]);
            } else {
                builder = builder
                    .add_numa_domain(domain(0, Some(16 << 30)))
                    .add_numa_domain(domain(1, Some(8 << 30)))
                    .add_numa_domain(domain(2, Some(8 << 30)))
                    .set_numa_distances(vec![vec![10, 35, 20], vec![35, 10, 25], vec![20, 25, 10]]);
            }
            builder = builder.add_cpus(cpus);
            for cache in caches {
                builder = builder.add_cache(cache);
            }
            builder.build().expect("valid shuffled topology")
        };

        let forward_snap = build_variant(false);
        let shuffled_snap = build_variant(true);

        let policy_a = WorkerPlacementPolicy::new(5)
            .prefer_numa_node(node(0))
            .with_affinity(CpuAffinity::new(ids(&[0, 1, 2, 4, 5, 6])));
        let policy_b = WorkerPlacementPolicy::new(5)
            .prefer_numa_node(node(0))
            .with_affinity(CpuAffinity::new(ids(&[6, 4, 1, 5, 2, 0, 4, 0])));

        let baseline = plan_workers(&forward_snap, &policy_a).expect("baseline plan succeeds");
        for _ in 0..10 {
            let repeated = plan_workers(&forward_snap, &policy_a).expect("repeated plan succeeds");
            assert_eq!(repeated, baseline);
        }

        let from_shuffled =
            plan_workers(&shuffled_snap, &policy_b).expect("shuffled-input plan succeeds");
        assert_eq!(from_shuffled, baseline);
    }

    #[test]
    fn policy_accessors_smt_allow_and_latency_sensitive_scoring() {
        let affinity = CpuAffinity::new(ids(&[0, 1, 2, 3]));
        let policy = WorkerPlacementPolicy::auto()
            .with_worker_count(WorkerCount::Exact(2))
            .with_requested_workers(2)
            .with_allow_oversubscription(true)
            .with_max_workers_per_cpu(3)
            .with_numa_policy(NumaPolicy::Prefer(node(0)))
            .with_affinity(affinity.clone())
            .with_smt_policy(SmtPolicy::Allow)
            .with_latency_sensitive(true)
            .with_min_core_capacity(1);

        assert_eq!(policy.worker_count(), WorkerCount::Exact(2));
        assert!(policy.allow_oversubscription());
        assert_eq!(policy.max_workers_per_cpu(), Some(3));
        assert_eq!(policy.numa_policy(), NumaPolicy::Prefer(node(0)));
        assert_eq!(policy.affinity(), Some(&affinity));
        assert_eq!(policy.smt_policy(), SmtPolicy::Allow);
        assert!(policy.latency_sensitive());
        assert_eq!(policy.min_core_capacity(), Some(1));

        let snapshot = four_core_smt2_snapshot();

        // With SmtPolicy::Allow and no caches, CPUs 0 and 1 tie on score and
        // lowest CPU ids win (packing onto SMT sibling CPU 1).
        let allow_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(2).with_smt_policy(SmtPolicy::Allow),
        )
        .expect("SMT-allow plan succeeds");
        assert_eq!(
            allow_plan
                .assignments()
                .iter()
                .map(|a| a.cpu)
                .collect::<Vec<_>>(),
            ids(&[0, 1])
        );
        assert_eq!(allow_plan.assignments()[1].score.smt_contention, 0);

        // Latency-sensitive SMT spill forwards the extra penalty from sched-core.
        let latency_plan = plan_workers(
            &snapshot,
            &WorkerPlacementPolicy::new(5).with_latency_sensitive(true),
        )
        .expect("latency-sensitive SMT spill succeeds");
        assert!(latency_plan.assignments()[4].is_smt_sibling_spill());
        assert!(latency_plan.assignments()[4].score.latency < 0);
    }
}
