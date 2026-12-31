//! Capacity- and NUMA-aware placement over a validated [`TopologySnapshot`].
//!
//! [`PlacementPolicy`] turns a [`TopologySnapshot`], a [`PlacementRequest`] and
//! caller-supplied [`CpuLoad`] run-queue occupancy into a deterministic
//! [`PlacementDecision`]. It is stateless: every input arrives through the
//! arguments, so host tests and diagnostics can replay any decision.
//!
//! Hard constraints filter candidates first: an optional [`CpuAffinity`] set
//! and an optional required NUMA node. Eligible candidates are then scored from
//! static topology and caller inputs:
//!
//! - core-class capacity for the candidate CPU's [`CoreClass`];
//! - SMT sibling contention when the request uses [`SmtPolicy::AvoidSiblings`];
//! - shared-cache contention from busy CPUs sharing any cache with the candidate;
//! - NUMA locality between the CPU's node and the request's locality node,
//!   using the snapshot's distance matrix when available and node identity
//!   equality otherwise;
//! - capacity-normalized run-queue occupancy from [`CpuLoad`];
//! - an extra contention penalty for latency-sensitive requests.
//!
//! Scores are signed, higher is better, and every component is recorded in
//! [`PlacementScore`] for diagnostics. Equal totals resolve to the lowest
//! [`LogicalCpuId`] so tests are stable.
//!
//! [`PlacementPolicy::steal_domains`] derives the groups within which a CPU may
//! steal work. CPUs group by NUMA node and shared last-level cache, and SMT
//! siblings always stay in one domain (using the lowest-numbered sibling's node
//! and cache key as the domain key).
//!
//! This module is host-tested and available behind the crate's `alloc` feature.
//! It stores no global state and is not yet wired into the kernel scheduler.
//!
//! # Examples
//!
//! ```
//! use ferric_sched_core::{
//!     CoreClass, CpuSpec, LogicalCpuId, NumaDomainSpec, NumaNodeId, PackageId,
//!     PhysicalCoreId, PlacementPolicy, PlacementRequest, PlacementTaskId,
//!     TopologyEpoch, TopologySnapshot,
//! };
//!
//! let performance = LogicalCpuId::new(0);
//! let efficiency = LogicalCpuId::new(1);
//! let snapshot = TopologySnapshot::builder(TopologyEpoch::new(1))
//!     .add_numa_domain(NumaDomainSpec {
//!         id: NumaNodeId::new(0),
//!         memory_bytes: Some(1 << 30),
//!     })
//!     .set_numa_distances(vec![vec![10]])
//!     .add_cpu(CpuSpec {
//!         cpu: performance,
//!         physical_core: PhysicalCoreId::new(0),
//!         package: Some(PackageId::new(0)),
//!         die: None,
//!         cluster: None,
//!         numa_node: Some(NumaNodeId::new(0)),
//!         core_class: CoreClass::Performance,
//!         smt_siblings: Vec::new(),
//!     })
//!     .add_cpu(CpuSpec {
//!         cpu: efficiency,
//!         physical_core: PhysicalCoreId::new(1),
//!         package: Some(PackageId::new(0)),
//!         die: None,
//!         cluster: None,
//!         numa_node: Some(NumaNodeId::new(0)),
//!         core_class: CoreClass::Efficiency,
//!         smt_siblings: Vec::new(),
//!     })
//!     .build()
//!     .expect("valid topology");
//!
//! let policy = PlacementPolicy::new();
//! let request = PlacementRequest::new(PlacementTaskId::new(7));
//! let decision = policy
//!     .place(&snapshot, &request, &[])
//!     .expect("placement succeeds");
//! assert_eq!(decision.cpu, performance);
//! assert!(decision.score.capacity > 0);
//! ```

use alloc::{collections::BTreeMap, vec::Vec};
use core::fmt;

use crate::topology::{
    CacheId, CacheTopology, CoreClass, CpuTopology, LogicalCpuId, NumaNodeId, PhysicalCoreId,
    TopologySnapshot,
};

const CAPACITY_UNIT: i64 = 1_000;
const MAX_CAPACITY_WEIGHT: i64 = 4;
const SMT_BUSY_SIBLING_PENALTY: i64 = 600;
const CACHE_BUSY_SHARER_PENALTY: i64 = 100;
const LATENCY_SMT_BUSY_SIBLING_PENALTY: i64 = 400;
const LATENCY_CACHE_BUSY_SHARER_PENALTY: i64 = 50;
const NUMA_LOCAL_BONUS: i64 = 500;
const NUMA_REMOTE_DISTANCE_PENALTY: i64 = 50;
const NUMA_REMOTE_FALLBACK_PENALTY: i64 = 500;
const LOAD_RUNNABLE_PENALTY: i64 = 150;

/// Caller-defined identity of the task or entity being placed.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PlacementTaskId(u64);

impl PlacementTaskId {
    /// Wraps a raw task or entity identifier.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the raw task or entity identifier.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// How a placement request treats occupied SMT siblings.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum SmtPolicy {
    /// Penalize a candidate whose SMT sibling is occupied.
    ///
    /// A latency-sensitive request adds a further per-busy-sibling penalty.
    AvoidSiblings,
    /// Apply no SMT sibling-contention penalty.
    ///
    /// Shared-cache contention, NUMA locality, capacity and load still score
    /// candidates.
    Allow,
}

/// Sorted, de-duplicated set of logical CPUs a task is allowed to run on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CpuAffinity {
    cpus: Vec<LogicalCpuId>,
}

impl CpuAffinity {
    /// Builds an affinity set from CPU identifiers.
    ///
    /// The set sorts and removes duplicate identifiers, so iteration order is
    /// deterministic. An empty iterator produces an empty set, which a
    /// placement request rejects with
    /// [`PlacementError::EmptyCandidateSet`].
    pub fn new(cpus: impl IntoIterator<Item = LogicalCpuId>) -> Self {
        let mut cpus: Vec<LogicalCpuId> = cpus.into_iter().collect();
        cpus.sort_unstable();
        cpus.dedup();
        Self { cpus }
    }

    /// Returns the sorted logical CPUs in this set.
    pub fn cpus(&self) -> &[LogicalCpuId] {
        &self.cpus
    }

    /// Returns whether the set contains no CPUs.
    pub fn is_empty(&self) -> bool {
        self.cpus.is_empty()
    }

    /// Returns whether `cpu` belongs to this set.
    pub fn contains(&self, cpu: LogicalCpuId) -> bool {
        self.cpus.binary_search(&cpu).is_ok()
    }
}

/// Caller-supplied run-queue occupancy for one logical CPU.
///
/// The policy never reads global or kernel state: callers provide one entry
/// per CPU they know about, and CPUs without an entry count as idle. A CPU with
/// `runnable == 0` is treated as idle for sibling and cache contention.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuLoad {
    /// Logical CPU whose occupancy is reported.
    pub cpu: LogicalCpuId,
    /// Number of runnable contexts currently associated with the CPU.
    pub runnable: u32,
}

/// Inputs and hard constraints for one placement decision.
///
/// `new` starts with no affinity restriction, no NUMA node, SMT sibling
/// avoidance enabled and no latency sensitivity. Builder methods add hard
/// constraints or scoring hints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlacementRequest {
    task: PlacementTaskId,
    affinity: Option<CpuAffinity>,
    required_numa_node: Option<NumaNodeId>,
    preferred_numa_node: Option<NumaNodeId>,
    smt_policy: SmtPolicy,
    latency_sensitive: bool,
}

impl PlacementRequest {
    /// Creates a request for `task` with no affinity or NUMA node and with SMT
    /// sibling avoidance enabled.
    pub const fn new(task: PlacementTaskId) -> Self {
        Self {
            task,
            affinity: None,
            required_numa_node: None,
            preferred_numa_node: None,
            smt_policy: SmtPolicy::AvoidSiblings,
            latency_sensitive: false,
        }
    }

    /// Returns the task or entity identity being placed.
    pub const fn task(&self) -> PlacementTaskId {
        self.task
    }

    /// Restricts candidates to the CPUs in `affinity`.
    ///
    /// This is a hard constraint. Every CPU in the set must exist in the
    /// snapshot or placement returns [`PlacementError::UnknownCpu`]. An empty
    /// set returns [`PlacementError::EmptyCandidateSet`].
    #[must_use]
    pub fn with_affinity(mut self, affinity: CpuAffinity) -> Self {
        self.affinity = Some(affinity);
        self
    }

    /// Requires the chosen CPU to belong to `node`.
    ///
    /// This is a hard constraint and also becomes the NUMA locality target,
    /// taking precedence over [`Self::prefer_numa_node`].
    #[must_use]
    pub fn require_numa_node(mut self, node: NumaNodeId) -> Self {
        self.required_numa_node = Some(node);
        self
    }

    /// Prefers a CPU on `node` without excluding other nodes.
    ///
    /// This is a scoring hint used when no required NUMA node is set.
    #[must_use]
    pub fn prefer_numa_node(mut self, node: NumaNodeId) -> Self {
        self.preferred_numa_node = Some(node);
        self
    }

    /// Sets the SMT sibling policy.
    #[must_use]
    pub fn with_smt_policy(mut self, policy: SmtPolicy) -> Self {
        self.smt_policy = policy;
        self
    }

    /// Marks the task as latency-sensitive.
    ///
    /// Latency-sensitive tasks receive additional SMT and shared-cache
    /// contention penalties in the `latency` score component. Setting this flag
    /// does not relax any hard constraint.
    #[must_use]
    pub fn with_latency_sensitive(mut self, latency_sensitive: bool) -> Self {
        self.latency_sensitive = latency_sensitive;
        self
    }

    /// Returns the optional hard affinity set.
    pub fn affinity(&self) -> Option<&CpuAffinity> {
        self.affinity.as_ref()
    }

    /// Returns the optional required NUMA node.
    pub const fn required_numa_node(&self) -> Option<NumaNodeId> {
        self.required_numa_node
    }

    /// Returns the optional preferred NUMA node.
    pub const fn preferred_numa_node(&self) -> Option<NumaNodeId> {
        self.preferred_numa_node
    }

    /// Returns the configured SMT sibling policy.
    pub const fn smt_policy(&self) -> SmtPolicy {
        self.smt_policy
    }

    /// Returns whether the task is marked latency-sensitive.
    pub const fn latency_sensitive(&self) -> bool {
        self.latency_sensitive
    }
}

/// Deterministic score breakdown for one candidate CPU.
///
/// Components are signed and sum to [`Self::total`]. Higher totals are better;
/// penalties are negative and bonuses are positive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacementScore {
    /// Core-class capacity contribution, from [`core_class_capacity`] times
    /// `CAPACITY_UNIT`: Performance 4000, Other 3000, Unknown 2000,
    /// Efficiency 1000.
    pub capacity: i64,
    /// SMT sibling contention penalty (non-positive), applied only under
    /// [`SmtPolicy::AvoidSiblings`].
    pub smt_contention: i64,
    /// Shared-cache contention penalty (non-positive): each cache containing
    /// both the candidate and a busy CPU contributes one penalty per busy
    /// sharer, so a sharer appears once per shared cache record it belongs to.
    pub cache_contention: i64,
    /// NUMA locality contribution: positive for the locality node, negative
    /// for remote nodes.
    pub numa_locality: i64,
    /// Capacity-normalized run-queue occupancy penalty (non-positive).
    pub load: i64,
    /// Additional latency-sensitive contention penalty (non-positive).
    pub latency: i64,
    /// Sum of every score component; larger values win.
    pub total: i64,
}

/// Successful result of one placement decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacementDecision {
    /// Task or entity that was placed.
    pub task: PlacementTaskId,
    /// Chosen logical CPU. Equal score totals resolve to the lowest CPU id.
    pub cpu: LogicalCpuId,
    /// Score breakdown that selected `cpu`.
    pub score: PlacementScore,
}

/// Why a placement or steal-domain query could not be satisfied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PlacementError {
    /// The request supplied an empty affinity set, or the snapshot has no
    /// logical CPUs.
    EmptyCandidateSet,
    /// Hard constraints (affinity and required NUMA node) left no candidate
    /// CPU.
    UnsatisfiableConstraints,
    /// A request, load entry or query named a CPU absent from the snapshot.
    UnknownCpu {
        /// Unknown logical CPU identifier.
        cpu: LogicalCpuId,
    },
    /// A request named a NUMA node absent from the snapshot.
    UnknownNumaNode {
        /// Unknown NUMA node identifier.
        node: NumaNodeId,
    },
    /// The caller supplied more than one [`CpuLoad`] entry for the same CPU.
    DuplicateLoad {
        /// Logical CPU with repeated load entries.
        cpu: LogicalCpuId,
    },
}

impl fmt::Display for PlacementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCandidateSet => f.write_str("placement candidate set is empty"),
            Self::UnsatisfiableConstraints => {
                f.write_str("placement hard constraints leave no eligible CPU")
            }
            Self::UnknownCpu { cpu } => write!(f, "unknown logical CPU {}", cpu.get()),
            Self::UnknownNumaNode { node } => write!(f, "unknown NUMA node {}", node.get()),
            Self::DuplicateLoad { cpu } => {
                write!(f, "duplicate load entry for logical CPU {}", cpu.get())
            }
        }
    }
}

impl core::error::Error for PlacementError {}

/// Static capacity weight assigned to a descriptive [`CoreClass`].
///
/// These weights are policy constants, not calibrated performance guarantees:
/// Performance is 4, a vendor/firmware `Other` class is 3, Unknown is 2 and
/// Efficiency is 1. The result is always in `1..=4` and is used both for the
/// capacity score and to normalize run-queue occupancy.
pub const fn core_class_capacity(class: CoreClass) -> u32 {
    match class {
        CoreClass::Performance => 4,
        CoreClass::Other(_) => 3,
        CoreClass::Unknown => 2,
        CoreClass::Efficiency => 1,
    }
}

/// A group of CPUs that may steal work from one another.
///
/// Domains group CPUs by NUMA node and shared last-level cache; CPUs without a
/// declared cache group at NUMA-node granularity. SMT siblings always stay in
/// the same domain, keyed by the lowest-numbered CPU on their physical core.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StealDomain {
    /// NUMA node that contains the domain, taken from its domain key CPU.
    pub numa_node: NumaNodeId,
    /// Shared last-level cache of the domain key CPU, when one is declared.
    pub last_level_cache: Option<CacheId>,
    /// Sorted logical CPUs in the domain.
    pub cpus: Vec<LogicalCpuId>,
}

impl StealDomain {
    /// Returns whether `cpu` belongs to this domain.
    pub fn contains(&self, cpu: LogicalCpuId) -> bool {
        self.cpus.binary_search(&cpu).is_ok()
    }
}

/// Stateless capacity- and NUMA-aware placement policy.
///
/// The policy keeps no global state; every decision derives from the snapshot,
/// the request and the caller-supplied load slice. Scoring constants are fixed
/// and documented on [`PlacementScore`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlacementPolicy;

impl PlacementPolicy {
    /// Creates the placement policy.
    pub const fn new() -> Self {
        Self
    }

    /// Chooses a logical CPU for `request` from `snapshot`.
    ///
    /// Hard constraints are validated and applied first: an unknown CPU in the
    /// affinity set or an unknown NUMA node returns a typed error, as does an
    /// unknown or duplicated [`CpuLoad`] CPU. Candidate CPUs are then scored
    /// and the highest total wins, with ties broken by the lowest
    /// [`LogicalCpuId`].
    ///
    /// # Errors
    ///
    /// Returns [`PlacementError::EmptyCandidateSet`] for an empty affinity set
    /// or an empty snapshot, [`PlacementError::UnknownCpu`] for unknown CPU
    /// ids in the affinity set or load slice,
    /// [`PlacementError::DuplicateLoad`] for repeated load entries,
    /// [`PlacementError::UnknownNumaNode`] for an undeclared NUMA node, and
    /// [`PlacementError::UnsatisfiableConstraints`] when hard constraints leave
    /// no candidate.
    pub fn place(
        &self,
        snapshot: &TopologySnapshot,
        request: &PlacementRequest,
        loads: &[CpuLoad],
    ) -> Result<PlacementDecision, PlacementError> {
        if let Some(affinity) = request.affinity() {
            if affinity.is_empty() {
                return Err(PlacementError::EmptyCandidateSet);
            }
            for &cpu in affinity.cpus() {
                if snapshot.cpu(cpu).is_none() {
                    return Err(PlacementError::UnknownCpu { cpu });
                }
            }
        }
        if snapshot.cpus().is_empty() {
            return Err(PlacementError::EmptyCandidateSet);
        }
        if let Some(node) = request.required_numa_node()
            && snapshot.numa_domain(node).is_none()
        {
            return Err(PlacementError::UnknownNumaNode { node });
        }
        if let Some(node) = request.preferred_numa_node()
            && snapshot.numa_domain(node).is_none()
        {
            return Err(PlacementError::UnknownNumaNode { node });
        }

        let mut occupancy: BTreeMap<LogicalCpuId, u32> = BTreeMap::new();
        for load in loads {
            if snapshot.cpu(load.cpu).is_none() {
                return Err(PlacementError::UnknownCpu { cpu: load.cpu });
            }
            if occupancy.insert(load.cpu, load.runnable).is_some() {
                return Err(PlacementError::DuplicateLoad { cpu: load.cpu });
            }
        }

        let locality_node = request
            .required_numa_node()
            .or(request.preferred_numa_node());
        let mut best: Option<(LogicalCpuId, PlacementScore)> = None;
        for entry in snapshot.cpus() {
            if let Some(affinity) = request.affinity()
                && !affinity.contains(entry.cpu)
            {
                continue;
            }
            if let Some(required) = request.required_numa_node()
                && entry.numa_node != required
            {
                continue;
            }
            let score = score_cpu(snapshot, request, locality_node, entry, &occupancy);
            let better = match best {
                None => true,
                Some((best_cpu, best_score)) => {
                    score.total > best_score.total
                        || (score.total == best_score.total && entry.cpu < best_cpu)
                }
            };
            if better {
                best = Some((entry.cpu, score));
            }
        }
        let Some((cpu, score)) = best else {
            return Err(PlacementError::UnsatisfiableConstraints);
        };
        Ok(PlacementDecision {
            task: request.task(),
            cpu,
            score,
        })
    }

    /// Derives every steal domain from `snapshot`.
    ///
    /// Domains are sorted by their lowest logical CPU id, and each domain's
    /// `cpus` list is in ascending id order. The result is empty only for a
    /// snapshot with no CPUs, which a built [`TopologySnapshot`] rejects.
    pub fn steal_domains(&self, snapshot: &TopologySnapshot) -> Vec<StealDomain> {
        let mut core_representative: BTreeMap<PhysicalCoreId, LogicalCpuId> = BTreeMap::new();
        for entry in snapshot.cpus() {
            core_representative
                .entry(entry.physical_core)
                .or_insert(entry.cpu);
        }

        let mut groups: BTreeMap<(NumaNodeId, Option<CacheId>), Vec<LogicalCpuId>> =
            BTreeMap::new();
        for entry in snapshot.cpus() {
            let representative = core_representative
                .get(&entry.physical_core)
                .copied()
                .unwrap_or(entry.cpu);
            let representative_entry = snapshot.cpu(representative).unwrap_or(entry);
            let key = (
                representative_entry.numa_node,
                last_level_cache(snapshot, representative_entry.cpu),
            );
            groups.entry(key).or_default().push(entry.cpu);
        }

        let mut domains: Vec<StealDomain> = groups
            .into_iter()
            .map(|((numa_node, last_level_cache), cpus)| StealDomain {
                numa_node,
                last_level_cache,
                cpus,
            })
            .collect();
        domains.sort_unstable_by_key(|domain| domain.cpus.first().copied());
        domains
    }

    /// Returns the steal domain containing `cpu`.
    ///
    /// # Errors
    ///
    /// Returns [`PlacementError::UnknownCpu`] when `cpu` is absent from
    /// `snapshot`.
    pub fn steal_domain(
        &self,
        snapshot: &TopologySnapshot,
        cpu: LogicalCpuId,
    ) -> Result<StealDomain, PlacementError> {
        if snapshot.cpu(cpu).is_none() {
            return Err(PlacementError::UnknownCpu { cpu });
        }
        self.steal_domains(snapshot)
            .into_iter()
            .find(|domain| domain.contains(cpu))
            .ok_or(PlacementError::UnknownCpu { cpu })
    }
}

fn score_cpu(
    snapshot: &TopologySnapshot,
    request: &PlacementRequest,
    locality_node: Option<NumaNodeId>,
    entry: &CpuTopology,
    occupancy: &BTreeMap<LogicalCpuId, u32>,
) -> PlacementScore {
    let capacity_weight = i64::from(core_class_capacity(entry.core_class));
    let capacity = capacity_weight * CAPACITY_UNIT;

    let busy_siblings = entry
        .smt_siblings
        .iter()
        .filter(|&&sibling| occupancy.get(&sibling).copied().unwrap_or(0) > 0)
        .count() as i64;
    let (smt_contention, latency_smt) = match request.smt_policy() {
        SmtPolicy::AvoidSiblings => {
            let smt = -busy_siblings * SMT_BUSY_SIBLING_PENALTY;
            let latency = if request.latency_sensitive() {
                -busy_siblings * LATENCY_SMT_BUSY_SIBLING_PENALTY
            } else {
                0
            };
            (smt, latency)
        }
        SmtPolicy::Allow => (0, 0),
    };

    let busy_cache_sharers = busy_cache_sharers(snapshot, entry.cpu, occupancy);
    let cache_contention = -busy_cache_sharers * CACHE_BUSY_SHARER_PENALTY;
    let latency_cache = if request.latency_sensitive() {
        -busy_cache_sharers * LATENCY_CACHE_BUSY_SHARER_PENALTY
    } else {
        0
    };

    let numa_locality = match locality_node {
        None => 0,
        Some(target) if entry.numa_node == target => NUMA_LOCAL_BONUS,
        Some(target) => match snapshot.numa_distance(entry.numa_node, target) {
            Some(distance) => -i64::from(distance) * NUMA_REMOTE_DISTANCE_PENALTY,
            None => -NUMA_REMOTE_FALLBACK_PENALTY,
        },
    };

    let runnable = i64::from(occupancy.get(&entry.cpu).copied().unwrap_or(0));
    let load = -(LOAD_RUNNABLE_PENALTY
        .saturating_mul(runnable)
        .saturating_mul(MAX_CAPACITY_WEIGHT)
        / capacity_weight);
    let latency = latency_smt + latency_cache;

    let total = capacity + smt_contention + cache_contention + numa_locality + load + latency;
    PlacementScore {
        capacity,
        smt_contention,
        cache_contention,
        numa_locality,
        load,
        latency,
        total,
    }
}

fn busy_cache_sharers(
    snapshot: &TopologySnapshot,
    cpu: LogicalCpuId,
    occupancy: &BTreeMap<LogicalCpuId, u32>,
) -> i64 {
    let mut busy = 0_i64;
    for cache in snapshot.caches() {
        if cache.cpus.binary_search(&cpu).is_err() {
            continue;
        }
        for &sharer in &cache.cpus {
            if sharer != cpu && occupancy.get(&sharer).copied().unwrap_or(0) > 0 {
                busy += 1;
            }
        }
    }
    busy
}

fn last_level_cache(snapshot: &TopologySnapshot, cpu: LogicalCpuId) -> Option<CacheId> {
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
    best.map(|cache| cache.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::{
        CacheKind, CacheLevel, CacheSpec, CpuSpec, NumaDomainSpec, PackageId, TopologyBuilder,
        TopologyEpoch,
    };
    use alloc::{vec, vec::Vec};

    fn id(value: u32) -> LogicalCpuId {
        LogicalCpuId::new(value)
    }

    fn ids(values: &[u32]) -> Vec<LogicalCpuId> {
        values.iter().copied().map(LogicalCpuId::new).collect()
    }

    fn node(value: u32) -> NumaNodeId {
        NumaNodeId::new(value)
    }

    fn task(value: u64) -> PlacementTaskId {
        PlacementTaskId::new(value)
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

    fn domain(id: u32) -> NumaDomainSpec {
        NumaDomainSpec {
            id: NumaNodeId::new(id),
            memory_bytes: Some(1 << 30),
        }
    }

    fn cache(id: u32, cpus: &[u32]) -> CacheSpec {
        CacheSpec {
            id: CacheId::new(id),
            level: CacheLevel::new(3).expect("nonzero cache level"),
            kind: CacheKind::Unified,
            size_bytes: Some(16 << 20),
            cpus: ids(cpus),
        }
    }

    fn single_node_builder() -> TopologyBuilder {
        TopologySnapshot::builder(TopologyEpoch::new(1))
            .add_numa_domain(domain(0))
            .set_numa_distances(vec![vec![10]])
    }

    fn two_node_builder() -> TopologyBuilder {
        TopologySnapshot::builder(TopologyEpoch::new(2))
            .add_numa_domain(domain(0))
            .add_numa_domain(domain(1))
            .set_numa_distances(vec![vec![10, 20], vec![20, 10]])
    }

    fn smt_topology() -> TopologySnapshot {
        single_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[1]))
            .add_cpu(cpu(1, 0, 0, CoreClass::Performance, &[0]))
            .add_cpu(cpu(2, 1, 0, CoreClass::Performance, &[3]))
            .add_cpu(cpu(3, 1, 0, CoreClass::Performance, &[2]))
            .build()
            .expect("valid SMT topology")
    }

    fn two_node_topology() -> TopologySnapshot {
        two_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(2, 2, 1, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 3, 1, CoreClass::Performance, &[]))
            .build()
            .expect("valid two-node topology")
    }

    #[test]
    fn smt_policy_avoids_a_candidate_with_a_busy_sibling() {
        let snapshot = smt_topology();
        let policy = PlacementPolicy::new();
        let loads = [CpuLoad {
            cpu: id(1),
            runnable: 1,
        }];

        let avoid = policy
            .place(&snapshot, &PlacementRequest::new(task(1)), &loads)
            .expect("avoid-siblings placement succeeds");
        assert_eq!(avoid.cpu, id(2));
        assert_eq!(avoid.score.total, 4000);

        let allow = policy
            .place(
                &snapshot,
                &PlacementRequest::new(task(2)).with_smt_policy(SmtPolicy::Allow),
                &loads,
            )
            .expect("allow-siblings placement succeeds");
        assert_eq!(allow.cpu, id(0));
        assert_eq!(allow.score.smt_contention, 0);
        assert_eq!(allow.score.total, 4000);

        let only_zero = PlacementRequest::new(task(3)).with_affinity(CpuAffinity::new([id(0)]));
        let decision = policy
            .place(&snapshot, &only_zero, &loads)
            .expect("affinity-restricted placement succeeds");
        assert_eq!(decision.cpu, id(0));
        assert_eq!(decision.score.smt_contention, -600);
        assert_eq!(decision.score.total, 3400);
    }

    #[test]
    fn numa_preference_and_required_node_select_local_cpus() {
        let snapshot = two_node_topology();
        let policy = PlacementPolicy::new();

        let unconstrained = policy
            .place(&snapshot, &PlacementRequest::new(task(1)), &[])
            .expect("unconstrained placement succeeds");
        assert_eq!(unconstrained.cpu, id(0));
        assert_eq!(unconstrained.score.numa_locality, 0);

        let preferred = policy
            .place(
                &snapshot,
                &PlacementRequest::new(task(2)).prefer_numa_node(node(1)),
                &[],
            )
            .expect("preferred-node placement succeeds");
        assert_eq!(preferred.cpu, id(2));
        assert_eq!(preferred.score.numa_locality, 500);
        assert_eq!(preferred.score.total, 4500);

        let required = policy
            .place(
                &snapshot,
                &PlacementRequest::new(task(3)).require_numa_node(node(1)),
                &[],
            )
            .expect("required-node placement succeeds");
        assert_eq!(required.cpu, id(2));
        assert_eq!(required.score.numa_locality, 500);
    }

    #[test]
    fn capacity_preference_follows_core_class() {
        let snapshot = single_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Efficiency, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Unknown, &[]))
            .add_cpu(cpu(2, 2, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 3, 0, CoreClass::Other(9), &[]))
            .build()
            .expect("valid hybrid topology");
        let policy = PlacementPolicy::new();

        let decision = policy
            .place(&snapshot, &PlacementRequest::new(task(1)), &[])
            .expect("capacity placement succeeds");
        assert_eq!(decision.cpu, id(2));
        assert_eq!(decision.score.capacity, 4000);
        assert_eq!(decision.score.total, 4000);

        let restricted = policy
            .place(
                &snapshot,
                &PlacementRequest::new(task(2)).with_affinity(CpuAffinity::new([id(0), id(1)])),
                &[],
            )
            .expect("restricted capacity placement succeeds");
        assert_eq!(restricted.cpu, id(1));
        assert_eq!(restricted.score.capacity, 2000);

        assert_eq!(core_class_capacity(CoreClass::Performance), 4);
        assert_eq!(core_class_capacity(CoreClass::Other(0)), 3);
        assert_eq!(core_class_capacity(CoreClass::Unknown), 2);
        assert_eq!(core_class_capacity(CoreClass::Efficiency), 1);
    }

    #[test]
    fn faster_remote_core_can_beat_local_efficiency_core() {
        let snapshot = two_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Efficiency, &[]))
            .add_cpu(cpu(1, 1, 1, CoreClass::Performance, &[]))
            .build()
            .expect("valid mixed-node topology");
        let policy = PlacementPolicy::new();

        let decision = policy
            .place(
                &snapshot,
                &PlacementRequest::new(task(1)).prefer_numa_node(node(0)),
                &[],
            )
            .expect("remote-capacity placement succeeds");
        assert_eq!(decision.cpu, id(1));
        assert_eq!(decision.score.capacity, 4000);
        assert_eq!(decision.score.numa_locality, -1000);
        assert_eq!(decision.score.total, 3000);
    }

    #[test]
    fn hard_affinity_filters_candidates_and_reports_invalid_sets() {
        let snapshot = smt_topology();
        let policy = PlacementPolicy::new();

        let affinity = CpuAffinity::new([id(3), id(1), id(3)]);
        assert_eq!(affinity.cpus(), ids(&[1, 3]));
        assert!(affinity.contains(id(1)));
        assert!(!affinity.contains(id(2)));

        let decision = policy
            .place(
                &snapshot,
                &PlacementRequest::new(task(1)).with_affinity(CpuAffinity::new([id(3)])),
                &[],
            )
            .expect("affinity placement succeeds");
        assert_eq!(decision.cpu, id(3));

        assert_eq!(
            policy.place(
                &snapshot,
                &PlacementRequest::new(task(2)).with_affinity(CpuAffinity::new(Vec::new())),
                &[],
            ),
            Err(PlacementError::EmptyCandidateSet)
        );
        assert_eq!(
            policy.place(
                &snapshot,
                &PlacementRequest::new(task(3)).with_affinity(CpuAffinity::new([id(9)])),
                &[],
            ),
            Err(PlacementError::UnknownCpu { cpu: id(9) })
        );
    }

    #[test]
    fn unsatisfiable_constraints_and_unknown_nodes_are_typed_errors() {
        let snapshot = two_node_topology();
        let policy = PlacementPolicy::new();

        assert_eq!(
            policy.place(
                &snapshot,
                &PlacementRequest::new(task(1))
                    .require_numa_node(node(1))
                    .with_affinity(CpuAffinity::new([id(0)])),
                &[],
            ),
            Err(PlacementError::UnsatisfiableConstraints)
        );
        assert_eq!(
            policy.place(
                &snapshot,
                &PlacementRequest::new(task(2)).require_numa_node(node(9)),
                &[],
            ),
            Err(PlacementError::UnknownNumaNode { node: node(9) })
        );
        assert_eq!(
            policy.place(
                &snapshot,
                &PlacementRequest::new(task(3)).prefer_numa_node(node(7)),
                &[],
            ),
            Err(PlacementError::UnknownNumaNode { node: node(7) })
        );
    }

    #[test]
    fn load_inputs_are_checked_and_capacity_normalized() {
        let snapshot = single_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Efficiency, &[]))
            .build()
            .expect("valid mixed-capacity topology");
        let policy = PlacementPolicy::new();
        let request = PlacementRequest::new(task(1));

        let loads = [CpuLoad {
            cpu: id(0),
            runnable: 2,
        }];
        let decision = policy
            .place(&snapshot, &request, &loads)
            .expect("loaded placement succeeds");
        assert_eq!(decision.cpu, id(0));
        assert_eq!(decision.score.load, -300);
        assert_eq!(decision.score.total, 3700);

        assert_eq!(
            policy.place(
                &snapshot,
                &request,
                &[
                    CpuLoad {
                        cpu: id(0),
                        runnable: 1,
                    },
                    CpuLoad {
                        cpu: id(0),
                        runnable: 1,
                    },
                ],
            ),
            Err(PlacementError::DuplicateLoad { cpu: id(0) })
        );
        assert_eq!(
            policy.place(
                &snapshot,
                &request,
                &[CpuLoad {
                    cpu: id(5),
                    runnable: 1,
                }],
            ),
            Err(PlacementError::UnknownCpu { cpu: id(5) })
        );
    }

    #[test]
    fn latency_sensitive_requests_penalize_busy_siblings_more() {
        let snapshot = smt_topology();
        let policy = PlacementPolicy::new();
        let loads = [
            CpuLoad {
                cpu: id(1),
                runnable: 1,
            },
            CpuLoad {
                cpu: id(2),
                runnable: 4,
            },
        ];
        let request =
            PlacementRequest::new(task(1)).with_affinity(CpuAffinity::new([id(0), id(2)]));

        let normal = policy
            .place(&snapshot, &request, &loads)
            .expect("normal placement succeeds");
        assert_eq!(normal.cpu, id(0));
        assert_eq!(normal.score.total, 3400);

        let latency_request = request.with_latency_sensitive(true);
        let latency = policy
            .place(&snapshot, &latency_request, &loads)
            .expect("latency-sensitive placement succeeds");
        assert_eq!(latency.cpu, id(2));
        assert_eq!(latency.score.load, -600);
        assert_eq!(latency.score.total, 3400);

        let only_zero = PlacementRequest::new(task(2))
            .with_affinity(CpuAffinity::new([id(0)]))
            .with_latency_sensitive(true);
        let forced = policy
            .place(&snapshot, &only_zero, &loads)
            .expect("forced latency placement succeeds");
        assert_eq!(forced.cpu, id(0));
        assert_eq!(forced.score.latency, -400);
        assert_eq!(forced.score.total, 3000);
    }

    #[test]
    fn shared_cache_contention_penalizes_busy_sharers() {
        let snapshot = single_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Performance, &[]))
            .add_cache(cache(10, &[0, 1]))
            .build()
            .expect("valid shared-cache topology");
        let policy = PlacementPolicy::new();
        let loads = [CpuLoad {
            cpu: id(0),
            runnable: 1,
        }];

        let decision = policy
            .place(&snapshot, &PlacementRequest::new(task(1)), &loads)
            .expect("shared-cache placement succeeds");
        assert_eq!(decision.cpu, id(1));
        assert_eq!(decision.score.cache_contention, -100);
        assert_eq!(decision.score.total, 3900);
    }

    #[test]
    fn steal_domains_group_by_node_and_last_level_cache_keeping_siblings() {
        let snapshot = two_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[1]))
            .add_cpu(cpu(1, 0, 0, CoreClass::Performance, &[0]))
            .add_cpu(cpu(2, 1, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 2, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(4, 3, 1, CoreClass::Performance, &[5]))
            .add_cpu(cpu(5, 3, 1, CoreClass::Performance, &[4]))
            .add_cache(cache(10, &[0, 2]))
            .build()
            .expect("valid cached topology");
        let policy = PlacementPolicy::new();

        let domains = policy.steal_domains(&snapshot);
        assert_eq!(domains.len(), 3);
        assert_eq!(domains[0].numa_node, node(0));
        assert_eq!(domains[0].last_level_cache, Some(CacheId::new(10)));
        assert_eq!(domains[0].cpus, ids(&[0, 1, 2]));
        assert!(domains[0].contains(id(1)));
        assert_eq!(domains[1].numa_node, node(0));
        assert_eq!(domains[1].last_level_cache, None);
        assert_eq!(domains[1].cpus, ids(&[3]));
        assert_eq!(domains[2].numa_node, node(1));
        assert_eq!(domains[2].last_level_cache, None);
        assert_eq!(domains[2].cpus, ids(&[4, 5]));

        assert_eq!(
            policy
                .steal_domain(&snapshot, id(2))
                .expect("known CPU has a domain"),
            domains[0]
        );
        assert_eq!(
            policy.steal_domain(&snapshot, id(99)),
            Err(PlacementError::UnknownCpu { cpu: id(99) })
        );
    }

    #[test]
    fn steal_domains_fall_back_to_numa_nodes_without_caches() {
        let snapshot = two_node_builder()
            .add_cpu(cpu(0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(2, 2, 1, CoreClass::Performance, &[]))
            .add_cpu(cpu(3, 3, 1, CoreClass::Performance, &[]))
            .build()
            .expect("valid cache-free topology");
        let policy = PlacementPolicy::new();

        let domains = policy.steal_domains(&snapshot);
        assert_eq!(domains.len(), 2);
        assert_eq!(domains[0].numa_node, node(0));
        assert_eq!(domains[0].last_level_cache, None);
        assert_eq!(domains[0].cpus, ids(&[0, 1]));
        assert_eq!(domains[1].numa_node, node(1));
        assert_eq!(domains[1].last_level_cache, None);
        assert_eq!(domains[1].cpus, ids(&[2, 3]));
    }

    #[test]
    fn deterministic_tie_break_picks_the_lowest_logical_cpu() {
        let snapshot = two_node_topology();
        let policy = PlacementPolicy::new();
        let request = PlacementRequest::new(task(1));

        let first = policy
            .place(&snapshot, &request, &[])
            .expect("first placement succeeds");
        let second = policy
            .place(&snapshot, &request, &[])
            .expect("second placement succeeds");
        assert_eq!(first, second);
        assert_eq!(first.task, task(1));
        assert_eq!(first.cpu, id(0));
        assert_eq!(first.score.total, 4000);
    }
}
