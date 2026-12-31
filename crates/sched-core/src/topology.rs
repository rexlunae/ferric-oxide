//! Validated, vendor-neutral local CPU topology and capacity model.
//!
//! [`TopologySnapshot`] is an immutable, epoch-stamped description of one
//! machine's local scheduler topology. It relates each logical CPU to its
//! physical core, package/socket, optional die and cluster, optional cache
//! hierarchy, SMT sibling set and core class, and separately tracks NUMA
//! proximity domains, a dense symmetric NUMA distance matrix, devices and
//! CPU/memory/device affinity edges.
//!
//! The model deliberately keeps these relations independent: a NUMA node is
//! not a socket, an LLC, a core class or a contiguous range of CPU ids. A node
//! may span non-contiguous logical CPUs, and one package may contain several
//! NUMA nodes. A physical core id is machine-wide and belongs to one package,
//! and each CPU's SMT sibling set must match the other CPUs on its physical
//! core. [`TopologyBuilder`] validates every reference and invariant and
//! returns typed [`TopologyError`] values instead of panicking; the resulting
//! snapshot sorts and de-duplicates its records so host tests and diagnostics
//! are deterministic.
//!
//! This module is available behind the crate's `alloc` feature because a
//! variable-size topology needs dynamic storage. It is host-tested and not yet
//! wired into the kernel scheduler.
//!
//! # Examples
//!
//! ```
//! use ferric_sched_core::topology::{
//!     CoreClass, CpuSpec, LogicalCpuId, NumaDomainSpec, NumaNodeId, PackageId,
//!     PhysicalCoreId, TopologyEpoch, TopologySnapshot,
//! };
//!
//! let snapshot = TopologySnapshot::builder(TopologyEpoch::new(1))
//!     .add_cpu(CpuSpec {
//!         cpu: LogicalCpuId::new(0),
//!         physical_core: PhysicalCoreId::new(0),
//!         package: Some(PackageId::new(0)),
//!         die: None,
//!         cluster: None,
//!         numa_node: Some(NumaNodeId::new(0)),
//!         core_class: CoreClass::Performance,
//!         smt_siblings: Vec::new(),
//!     })
//!     .add_numa_domain(NumaDomainSpec {
//!         id: NumaNodeId::new(0),
//!         memory_bytes: Some(1 << 30),
//!     })
//!     .set_numa_distances(vec![vec![10]])
//!     .build()
//!     .expect("valid single-CPU topology");
//!
//! assert_eq!(snapshot.epoch().get(), 1);
//! assert_eq!(
//!     snapshot.numa_distance(NumaNodeId::new(0), NumaNodeId::new(0)),
//!     Some(10)
//! );
//! ```

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::fmt;

macro_rules! topology_id {
    ($($(#[$meta:meta])* $name:ident),+ $(,)?) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
            pub struct $name(u32);

            impl $name {
                /// Wraps a raw identifier value.
                pub const fn new(value: u32) -> Self {
                    Self(value)
                }

                /// Returns the raw identifier value.
                pub const fn get(self) -> u32 {
                    self.0
                }
            }
        )+
    };
}

topology_id! {
    /// Sparsely assigned logical CPU identifier.
    LogicalCpuId,
    /// Identifier of a physical core; SMT siblings share one physical core.
    ///
    /// Physical core ids are machine-wide, so hardware identifiers scoped to a
    /// socket must be normalized before building a snapshot.
    PhysicalCoreId,
    /// Identifier of a CPU package (socket).
    PackageId,
    /// Identifier of a die inside a package.
    DieId,
    /// Identifier of a core cluster, such as an AMD CCX or an ARM cluster.
    ClusterId,
    /// Identifier of a NUMA proximity domain; ids need not be contiguous.
    NumaNodeId,
    /// Identifier of a cache instance.
    CacheId,
    /// Identifier of a device with CPU or memory affinity.
    DeviceId,
}

/// Version counter identifying one immutable [`TopologySnapshot`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TopologyEpoch(u64);

impl TopologyEpoch {
    /// Wraps a caller-supplied monotonic epoch value.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the wrapped epoch value.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Cache hierarchy level.
///
/// Level 0 is not a cache and cannot be represented.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CacheLevel(u8);

impl CacheLevel {
    /// Creates a cache level for `level`, returning `None` when `level` is 0.
    pub const fn new(level: u8) -> Option<Self> {
        if level == 0 { None } else { Some(Self(level)) }
    }

    /// Returns the numeric cache level, starting at 1 for L1.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Descriptive class of a CPU core.
///
/// These labels are descriptive hints, not quantitative capacity guarantees.
/// [`Self::Other`] carries a vendor or firmware class code for parts with more
/// than the usual two classes.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum CoreClass {
    /// A performance-oriented core.
    Performance,
    /// An efficiency-oriented core.
    Efficiency,
    /// A class not known to the model.
    Unknown,
    /// A vendor- or firmware-defined class code.
    Other(u16),
}

/// Kind of a cache instance.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum CacheKind {
    /// A data cache.
    Data,
    /// An instruction cache.
    Instruction,
    /// A unified instruction and data cache.
    Unified,
    /// A cache whose kind is unknown.
    Unknown,
}

/// Raw CPU record accepted by [`TopologyBuilder`].
///
/// The package and NUMA-node fields are optional only so the builder can
/// reject a CPU that omits either one; every CPU in a built
/// [`TopologySnapshot`] has both.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CpuSpec {
    /// Unique logical CPU identifier.
    pub cpu: LogicalCpuId,
    /// Machine-wide physical core identifier shared by SMT siblings; every
    /// CPU on one core must name the same package.
    pub physical_core: PhysicalCoreId,
    /// Package/socket identifier; must be `Some` to build a snapshot.
    pub package: Option<PackageId>,
    /// Die identifier inside the package, when known.
    pub die: Option<DieId>,
    /// Cluster identifier, such as an AMD CCX or an ARM cluster, when known.
    pub cluster: Option<ClusterId>,
    /// NUMA proximity domain; must be `Some` and declared by the builder.
    pub numa_node: Option<NumaNodeId>,
    /// Descriptive core class.
    pub core_class: CoreClass,
    /// SMT sibling logical CPUs, excluding this CPU; must name known CPUs, be
    /// reciprocal and list exactly the other CPUs on the same physical core.
    pub smt_siblings: Vec<LogicalCpuId>,
}

/// Raw cache record accepted by [`TopologyBuilder`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheSpec {
    /// Unique cache identifier.
    pub id: CacheId,
    /// Cache level, starting at 1.
    pub level: CacheLevel,
    /// Cache kind.
    pub kind: CacheKind,
    /// Cache size in bytes, when known.
    pub size_bytes: Option<u64>,
    /// Logical CPUs sharing this cache instance.
    pub cpus: Vec<LogicalCpuId>,
}

/// Raw NUMA proximity-domain record accepted by [`TopologyBuilder`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NumaDomainSpec {
    /// Unique proximity-domain identifier.
    pub id: NumaNodeId,
    /// Memory capacity in bytes, when known; `None` means unknown or no memory.
    pub memory_bytes: Option<u64>,
}

/// Raw device record accepted by [`TopologyBuilder`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceSpec {
    /// Unique device identifier.
    pub id: DeviceId,
    /// Local NUMA proximity domain, when known.
    pub local_node: Option<NumaNodeId>,
}

/// One end of an [`AffinityEdge`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum AffinityEndpoint {
    /// A logical CPU.
    Cpu(LogicalCpuId),
    /// A memory proximity domain.
    Memory(NumaNodeId),
    /// A device.
    Device(DeviceId),
}

/// A directed affinity edge between a CPU, memory domain or device.
///
/// Both endpoints must name records present in the snapshot. The model does
/// not require every possible pair to be listed; an edge adds an explicit
/// affinity relation such as a device's candidate CPUs or memory locality.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AffinityEdge {
    /// Source endpoint of the directed relation.
    pub from: AffinityEndpoint,
    /// Destination endpoint of the directed relation.
    pub to: AffinityEndpoint,
}

impl AffinityEdge {
    /// Creates an edge from `from` to `to`.
    pub const fn new(from: AffinityEndpoint, to: AffinityEndpoint) -> Self {
        Self { from, to }
    }

    /// Creates a CPU-to-memory affinity edge.
    pub const fn cpu_memory(cpu: LogicalCpuId, node: NumaNodeId) -> Self {
        Self::new(AffinityEndpoint::Cpu(cpu), AffinityEndpoint::Memory(node))
    }

    /// Creates a CPU-to-device affinity edge.
    pub const fn cpu_device(cpu: LogicalCpuId, device: DeviceId) -> Self {
        Self::new(AffinityEndpoint::Cpu(cpu), AffinityEndpoint::Device(device))
    }

    /// Creates a device-to-memory affinity edge.
    pub const fn device_memory(device: DeviceId, node: NumaNodeId) -> Self {
        Self::new(
            AffinityEndpoint::Device(device),
            AffinityEndpoint::Memory(node),
        )
    }
}

/// Validated logical CPU record in a [`TopologySnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CpuTopology {
    /// Logical CPU identifier.
    pub cpu: LogicalCpuId,
    /// Machine-wide physical core identifier shared by SMT siblings.
    pub physical_core: PhysicalCoreId,
    /// Package/socket identifier.
    pub package: PackageId,
    /// Die identifier inside the package, when known.
    pub die: Option<DieId>,
    /// Cluster identifier, when known.
    pub cluster: Option<ClusterId>,
    /// NUMA proximity domain containing this CPU.
    pub numa_node: NumaNodeId,
    /// Descriptive core class.
    pub core_class: CoreClass,
    /// Sorted SMT sibling logical CPUs, excluding this CPU.
    pub smt_siblings: Vec<LogicalCpuId>,
}

/// Validated cache record in a [`TopologySnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheTopology {
    /// Cache identifier.
    pub id: CacheId,
    /// Cache level, starting at 1.
    pub level: CacheLevel,
    /// Cache kind.
    pub kind: CacheKind,
    /// Cache size in bytes, when known.
    pub size_bytes: Option<u64>,
    /// Sorted logical CPUs sharing this cache instance.
    pub cpus: Vec<LogicalCpuId>,
}

/// Validated NUMA proximity domain in a [`TopologySnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NumaDomain {
    /// Proximity-domain identifier.
    pub id: NumaNodeId,
    /// Memory capacity in bytes, when known; `None` means unknown or no memory.
    pub memory_bytes: Option<u64>,
}

/// Validated device record in a [`TopologySnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceTopology {
    /// Device identifier.
    pub id: DeviceId,
    /// Local NUMA proximity domain, when known.
    pub local_node: Option<NumaNodeId>,
}

/// Why [`TopologyBuilder::build`] rejected a topology description.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TopologyError {
    /// The topology contains no logical CPUs.
    EmptyTopology,
    /// Two CPU records use the same logical CPU identifier.
    DuplicateCpu {
        /// Duplicated logical CPU identifier.
        cpu: LogicalCpuId,
    },
    /// A CPU record omits its package/socket identifier.
    MissingCpuPackage {
        /// CPU without a package.
        cpu: LogicalCpuId,
    },
    /// A CPU record omits its NUMA proximity domain.
    MissingCpuNode {
        /// CPU without a NUMA node.
        cpu: LogicalCpuId,
    },
    /// A CPU references a NUMA node that the builder did not declare.
    UnknownCpuNode {
        /// CPU holding the reference.
        cpu: LogicalCpuId,
        /// Undeclared NUMA node.
        node: NumaNodeId,
    },
    /// A CPU lists itself in its SMT sibling set.
    SelfSmtSibling {
        /// CPU listing itself.
        cpu: LogicalCpuId,
    },
    /// A CPU lists an SMT sibling that is not present in the topology.
    UnknownSmtSibling {
        /// CPU holding the reference.
        cpu: LogicalCpuId,
        /// Unknown sibling CPU.
        sibling: LogicalCpuId,
    },
    /// A CPU lists an SMT sibling that does not list it back.
    AsymmetricSmtSibling {
        /// CPU holding the one-sided reference.
        cpu: LogicalCpuId,
        /// Sibling that does not reference `cpu`.
        sibling: LogicalCpuId,
    },
    /// A CPU lists an SMT sibling that does not share its physical core.
    SmtSiblingDifferentCore {
        /// CPU holding the reference.
        cpu: LogicalCpuId,
        /// Sibling on a different physical core.
        sibling: LogicalCpuId,
    },
    /// A CPU's SMT sibling list disagrees with the other CPUs on its physical
    /// core: it omits a core sibling or lists a CPU outside the core.
    InconsistentSmtSiblings {
        /// CPU with the inconsistent sibling list.
        cpu: LogicalCpuId,
        /// Sibling that a consistent list would contain or omit.
        sibling: LogicalCpuId,
    },
    /// CPUs with the same physical core identifier name different packages.
    PhysicalCoreAcrossPackages {
        /// Physical core identifier shared across packages.
        core: PhysicalCoreId,
        /// Package first associated with the core.
        package: PackageId,
        /// Conflicting package named by another CPU on the core.
        conflicting_package: PackageId,
    },
    /// Two NUMA domain records use the same identifier.
    DuplicateNumaNode {
        /// Duplicated NUMA node identifier.
        node: NumaNodeId,
    },
    /// The NUMA distance matrix has the wrong number of rows.
    DistanceMatrixWrongSize {
        /// Number of rows required by the declared NUMA domains.
        expected: usize,
        /// Number of rows supplied.
        actual: usize,
    },
    /// A NUMA distance matrix row has the wrong number of entries.
    DistanceMatrixNotSquare {
        /// Zero-based row index.
        row: usize,
        /// Required entries in the row.
        expected: usize,
        /// Supplied entries in the row.
        actual: usize,
    },
    /// A NUMA distance matrix is not symmetric.
    DistanceMatrixNotSymmetric {
        /// First NUMA node of the asymmetric pair.
        from: NumaNodeId,
        /// Second NUMA node of the asymmetric pair.
        to: NumaNodeId,
    },
    /// Two cache records use the same identifier.
    DuplicateCacheId {
        /// Duplicated cache identifier.
        cache: CacheId,
    },
    /// A cache references a logical CPU that the builder did not declare.
    UnknownCacheCpu {
        /// Cache holding the reference.
        cache: CacheId,
        /// Undeclared logical CPU.
        cpu: LogicalCpuId,
    },
    /// Two device records use the same identifier.
    DuplicateDeviceId {
        /// Duplicated device identifier.
        device: DeviceId,
    },
    /// A device references a NUMA node that the builder did not declare.
    UnknownDeviceNode {
        /// Device holding the reference.
        device: DeviceId,
        /// Undeclared NUMA node.
        node: NumaNodeId,
    },
    /// An affinity edge references an undeclared logical CPU.
    UnknownAffinityCpu {
        /// Undeclared logical CPU.
        cpu: LogicalCpuId,
    },
    /// An affinity edge references an undeclared NUMA node.
    UnknownAffinityNode {
        /// Undeclared NUMA node.
        node: NumaNodeId,
    },
    /// An affinity edge references an undeclared device.
    UnknownAffinityDevice {
        /// Undeclared device.
        device: DeviceId,
    },
}

impl fmt::Display for TopologyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTopology => f.write_str("topology has no logical CPUs"),
            Self::DuplicateCpu { cpu } => write!(f, "duplicate logical CPU id {}", cpu.get()),
            Self::MissingCpuPackage { cpu } => {
                write!(f, "logical CPU {} has no package", cpu.get())
            }
            Self::MissingCpuNode { cpu } => {
                write!(f, "logical CPU {} has no NUMA node", cpu.get())
            }
            Self::UnknownCpuNode { cpu, node } => write!(
                f,
                "logical CPU {} references unknown NUMA node {}",
                cpu.get(),
                node.get()
            ),
            Self::SelfSmtSibling { cpu } => write!(
                f,
                "logical CPU {} lists itself as an SMT sibling",
                cpu.get()
            ),
            Self::UnknownSmtSibling { cpu, sibling } => write!(
                f,
                "logical CPU {} lists unknown SMT sibling {}",
                cpu.get(),
                sibling.get()
            ),
            Self::AsymmetricSmtSibling { cpu, sibling } => write!(
                f,
                "logical CPU {} lists SMT sibling {} that does not list it back",
                cpu.get(),
                sibling.get()
            ),
            Self::SmtSiblingDifferentCore { cpu, sibling } => write!(
                f,
                "logical CPU {} lists SMT sibling {} on a different physical core",
                cpu.get(),
                sibling.get()
            ),
            Self::InconsistentSmtSiblings { cpu, sibling } => write!(
                f,
                "logical CPU {} has an SMT sibling list that disagrees with core membership of CPU {}",
                cpu.get(),
                sibling.get()
            ),
            Self::PhysicalCoreAcrossPackages {
                core,
                package,
                conflicting_package,
            } => write!(
                f,
                "physical core {} spans packages {} and {}",
                core.get(),
                package.get(),
                conflicting_package.get()
            ),
            Self::DuplicateNumaNode { node } => {
                write!(f, "duplicate NUMA node id {}", node.get())
            }
            Self::DistanceMatrixWrongSize { expected, actual } => write!(
                f,
                "NUMA distance matrix has {actual} rows, expected {expected}"
            ),
            Self::DistanceMatrixNotSquare {
                row,
                expected,
                actual,
            } => write!(
                f,
                "NUMA distance matrix row {row} has {actual} entries, expected {expected}"
            ),
            Self::DistanceMatrixNotSymmetric { from, to } => write!(
                f,
                "NUMA distance matrix is not symmetric between nodes {} and {}",
                from.get(),
                to.get()
            ),
            Self::DuplicateCacheId { cache } => {
                write!(f, "duplicate cache id {}", cache.get())
            }
            Self::UnknownCacheCpu { cache, cpu } => write!(
                f,
                "cache {} references unknown logical CPU {}",
                cache.get(),
                cpu.get()
            ),
            Self::DuplicateDeviceId { device } => {
                write!(f, "duplicate device id {}", device.get())
            }
            Self::UnknownDeviceNode { device, node } => write!(
                f,
                "device {} references unknown NUMA node {}",
                device.get(),
                node.get()
            ),
            Self::UnknownAffinityCpu { cpu } => write!(
                f,
                "affinity edge references unknown logical CPU {}",
                cpu.get()
            ),
            Self::UnknownAffinityNode { node } => write!(
                f,
                "affinity edge references unknown NUMA node {}",
                node.get()
            ),
            Self::UnknownAffinityDevice { device } => write!(
                f,
                "affinity edge references unknown device {}",
                device.get()
            ),
        }
    }
}

impl core::error::Error for TopologyError {}

/// Immutable, validated, epoch-stamped local topology snapshot.
///
/// Records are stored in ascending identifier order and NUMA distances are a
/// dense row-major matrix over the sorted NUMA node ids. Lookups allocate
/// nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TopologySnapshot {
    epoch: TopologyEpoch,
    cpus: Vec<CpuTopology>,
    caches: Vec<CacheTopology>,
    numa_nodes: Vec<NumaDomain>,
    numa_distances: Vec<u8>,
    devices: Vec<DeviceTopology>,
    affinity_edges: Vec<AffinityEdge>,
}

impl TopologySnapshot {
    /// Creates a builder for a snapshot stamped with `epoch`.
    pub fn builder(epoch: TopologyEpoch) -> TopologyBuilder {
        TopologyBuilder::new(epoch)
    }

    /// Returns this snapshot's epoch/version counter.
    pub const fn epoch(&self) -> TopologyEpoch {
        self.epoch
    }

    /// Returns every logical CPU in ascending id order.
    pub fn cpus(&self) -> &[CpuTopology] {
        &self.cpus
    }

    /// Looks up a logical CPU by id.
    pub fn cpu(&self, cpu: LogicalCpuId) -> Option<&CpuTopology> {
        self.cpus
            .binary_search_by_key(&cpu, |entry| entry.cpu)
            .ok()
            .and_then(|index| self.cpus.get(index))
    }

    /// Returns the sorted SMT siblings of `cpu`, or `None` if it is absent.
    ///
    /// A CPU without SMT siblings returns an empty slice.
    pub fn smt_siblings(&self, cpu: LogicalCpuId) -> Option<&[LogicalCpuId]> {
        self.cpu(cpu).map(|entry| entry.smt_siblings.as_slice())
    }

    /// Iterates over the logical CPUs in `package`, ascending by CPU id.
    pub fn package_cpus(&self, package: PackageId) -> impl Iterator<Item = LogicalCpuId> + '_ {
        self.cpus
            .iter()
            .filter(move |entry| entry.package == package)
            .map(|entry| entry.cpu)
    }

    /// Iterates over the logical CPUs in `node`, ascending by CPU id.
    pub fn numa_node_cpus(&self, node: NumaNodeId) -> impl Iterator<Item = LogicalCpuId> + '_ {
        self.cpus
            .iter()
            .filter(move |entry| entry.numa_node == node)
            .map(|entry| entry.cpu)
    }

    /// Iterates over the logical CPUs sharing `core`, ascending by CPU id.
    pub fn physical_core_cpus(
        &self,
        core: PhysicalCoreId,
    ) -> impl Iterator<Item = LogicalCpuId> + '_ {
        self.cpus
            .iter()
            .filter(move |entry| entry.physical_core == core)
            .map(|entry| entry.cpu)
    }

    /// Iterates over the logical CPUs in `class`, ascending by CPU id.
    pub fn cpus_with_class(&self, class: CoreClass) -> impl Iterator<Item = LogicalCpuId> + '_ {
        self.cpus
            .iter()
            .filter(move |entry| entry.core_class == class)
            .map(|entry| entry.cpu)
    }

    /// Returns every cache in ascending cache id order.
    pub fn caches(&self) -> &[CacheTopology] {
        &self.caches
    }

    /// Looks up a cache by id.
    pub fn cache(&self, id: CacheId) -> Option<&CacheTopology> {
        self.caches
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
            .and_then(|index| self.caches.get(index))
    }

    /// Returns every NUMA proximity domain in ascending node id order.
    pub fn numa_nodes(&self) -> &[NumaDomain] {
        &self.numa_nodes
    }

    /// Looks up a NUMA proximity domain by id.
    pub fn numa_domain(&self, id: NumaNodeId) -> Option<&NumaDomain> {
        self.numa_nodes
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
            .and_then(|index| self.numa_nodes.get(index))
    }

    /// Returns the relative distance between two NUMA nodes, if both exist.
    ///
    /// Distances are the validated matrix entries; they are relative costs,
    /// not nanoseconds.
    pub fn numa_distance(&self, from: NumaNodeId, to: NumaNodeId) -> Option<u8> {
        let width = self.numa_nodes.len();
        let from_index = self.numa_node_index(from)?;
        let to_index = self.numa_node_index(to)?;
        let index = from_index.checked_mul(width)?.checked_add(to_index)?;
        self.numa_distances.get(index).copied()
    }

    fn numa_node_index(&self, id: NumaNodeId) -> Option<usize> {
        self.numa_nodes
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
    }

    /// Returns every device in ascending device id order.
    pub fn devices(&self) -> &[DeviceTopology] {
        &self.devices
    }

    /// Looks up a device by id.
    pub fn device(&self, id: DeviceId) -> Option<&DeviceTopology> {
        self.devices
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
            .and_then(|index| self.devices.get(index))
    }

    /// Returns every validated affinity edge in insertion order, with repeated
    /// identical edges removed.
    pub fn affinity_edges(&self) -> &[AffinityEdge] {
        &self.affinity_edges
    }
}

/// Accumulates raw topology records and validates them on [`Self::build`].
#[derive(Clone, Debug)]
pub struct TopologyBuilder {
    epoch: TopologyEpoch,
    cpus: Vec<CpuSpec>,
    caches: Vec<CacheSpec>,
    numa_domains: Vec<NumaDomainSpec>,
    numa_distances: Vec<Vec<u8>>,
    devices: Vec<DeviceSpec>,
    affinity_edges: Vec<AffinityEdge>,
}

impl TopologyBuilder {
    /// Creates an empty builder whose resulting snapshot uses `epoch`.
    pub fn new(epoch: TopologyEpoch) -> Self {
        Self {
            epoch,
            cpus: Vec::new(),
            caches: Vec::new(),
            numa_domains: Vec::new(),
            numa_distances: Vec::new(),
            devices: Vec::new(),
            affinity_edges: Vec::new(),
        }
    }

    /// Adds one raw CPU record.
    #[must_use]
    pub fn add_cpu(mut self, cpu: CpuSpec) -> Self {
        self.cpus.push(cpu);
        self
    }

    /// Adds every raw CPU record in `cpus`.
    #[must_use]
    pub fn add_cpus(mut self, cpus: impl IntoIterator<Item = CpuSpec>) -> Self {
        self.cpus.extend(cpus);
        self
    }

    /// Adds one raw cache record.
    #[must_use]
    pub fn add_cache(mut self, cache: CacheSpec) -> Self {
        self.caches.push(cache);
        self
    }

    /// Adds one raw NUMA proximity-domain record.
    #[must_use]
    pub fn add_numa_domain(mut self, domain: NumaDomainSpec) -> Self {
        self.numa_domains.push(domain);
        self
    }

    /// Sets the NUMA distance matrix, replacing any earlier matrix.
    ///
    /// Rows and columns follow the order in which NUMA domains were added; the
    /// matrix must be square and symmetric with one row per declared domain.
    #[must_use]
    pub fn set_numa_distances(mut self, distances: Vec<Vec<u8>>) -> Self {
        self.numa_distances = distances;
        self
    }

    /// Adds one raw device record.
    #[must_use]
    pub fn add_device(mut self, device: DeviceSpec) -> Self {
        self.devices.push(device);
        self
    }

    /// Adds one CPU/memory/device affinity edge.
    ///
    /// Building the snapshot keeps the first occurrence of each directed edge
    /// and drops exact repeats; the reverse edge is a distinct relation.
    #[must_use]
    pub fn add_affinity_edge(mut self, edge: AffinityEdge) -> Self {
        self.affinity_edges.push(edge);
        self
    }

    /// Validates all records and builds an immutable snapshot.
    ///
    /// # Errors
    ///
    /// Returns a [`TopologyError`] for an empty CPU set, duplicate identifiers,
    /// a CPU without a package or NUMA node, an unknown CPU/node/cache/device
    /// reference, a malformed or asymmetric distance matrix, a non-reciprocal
    /// SMT sibling relation, an SMT sibling list that disagrees with physical
    /// core membership, or a physical core split across packages.
    pub fn build(self) -> Result<TopologySnapshot, TopologyError> {
        let Self {
            epoch,
            cpus,
            caches,
            numa_domains,
            numa_distances,
            devices,
            affinity_edges,
        } = self;

        if cpus.is_empty() {
            return Err(TopologyError::EmptyTopology);
        }

        let mut input_nodes = Vec::with_capacity(numa_domains.len());
        let mut node_table: BTreeMap<NumaNodeId, (usize, Option<u64>)> = BTreeMap::new();
        for (input_index, domain) in numa_domains.into_iter().enumerate() {
            input_nodes.push(domain.id);
            if node_table
                .insert(domain.id, (input_index, domain.memory_bytes))
                .is_some()
            {
                return Err(TopologyError::DuplicateNumaNode { node: domain.id });
            }
        }
        let node_count = input_nodes.len();

        let mut cpu_table: BTreeMap<LogicalCpuId, CpuSpec> = BTreeMap::new();
        for spec in cpus {
            let id = spec.cpu;
            if cpu_table.insert(id, spec).is_some() {
                return Err(TopologyError::DuplicateCpu { cpu: id });
            }
        }

        let mut core_packages: BTreeMap<PhysicalCoreId, PackageId> = BTreeMap::new();
        for spec in cpu_table.values() {
            let cpu = spec.cpu;
            let Some(package) = spec.package else {
                return Err(TopologyError::MissingCpuPackage { cpu });
            };
            match core_packages.get(&spec.physical_core) {
                Some(&existing) if existing != package => {
                    return Err(TopologyError::PhysicalCoreAcrossPackages {
                        core: spec.physical_core,
                        package: existing,
                        conflicting_package: package,
                    });
                }
                Some(_) => {}
                None => {
                    core_packages.insert(spec.physical_core, package);
                }
            }
            let Some(node) = spec.numa_node else {
                return Err(TopologyError::MissingCpuNode { cpu });
            };
            if !node_table.contains_key(&node) {
                return Err(TopologyError::UnknownCpuNode { cpu, node });
            }
        }

        for spec in cpu_table.values() {
            let cpu = spec.cpu;
            for &sibling in &spec.smt_siblings {
                if sibling == cpu {
                    return Err(TopologyError::SelfSmtSibling { cpu });
                }
                let Some(sibling_spec) = cpu_table.get(&sibling) else {
                    return Err(TopologyError::UnknownSmtSibling { cpu, sibling });
                };
                if !sibling_spec.smt_siblings.contains(&cpu) {
                    return Err(TopologyError::AsymmetricSmtSibling { cpu, sibling });
                }
                if sibling_spec.physical_core != spec.physical_core {
                    return Err(TopologyError::SmtSiblingDifferentCore { cpu, sibling });
                }
            }
        }

        let mut validated_cpus = Vec::with_capacity(cpu_table.len());
        for spec in cpu_table.into_values() {
            let Some(package) = spec.package else {
                return Err(TopologyError::MissingCpuPackage { cpu: spec.cpu });
            };
            let Some(numa_node) = spec.numa_node else {
                return Err(TopologyError::MissingCpuNode { cpu: spec.cpu });
            };
            let mut smt_siblings = spec.smt_siblings;
            smt_siblings.sort_unstable();
            smt_siblings.dedup();
            validated_cpus.push(CpuTopology {
                cpu: spec.cpu,
                physical_core: spec.physical_core,
                package,
                die: spec.die,
                cluster: spec.cluster,
                numa_node,
                core_class: spec.core_class,
                smt_siblings,
            });
        }

        let mut core_groups: BTreeMap<PhysicalCoreId, Vec<&CpuTopology>> = BTreeMap::new();
        for entry in &validated_cpus {
            core_groups
                .entry(entry.physical_core)
                .or_default()
                .push(entry);
        }
        for group in core_groups.values() {
            for &entry in group {
                let expected = group
                    .iter()
                    .map(|other| other.cpu)
                    .filter(|&other| other != entry.cpu);
                check_smt_group_membership(
                    entry.cpu,
                    entry.smt_siblings.iter().copied(),
                    expected,
                )?;
            }
        }

        validate_distance_matrix(&numa_distances, &input_nodes)?;

        let mut sorted_nodes = Vec::with_capacity(node_count);
        let mut ordered_inputs = Vec::with_capacity(node_count);
        for (&id, &(input_index, memory_bytes)) in &node_table {
            sorted_nodes.push(NumaDomain { id, memory_bytes });
            ordered_inputs.push(input_index);
        }

        let mut ordered_distances = Vec::with_capacity(node_count * node_count);
        for &from_input in &ordered_inputs {
            let Some(from_row) = numa_distances.get(from_input) else {
                return Err(TopologyError::DistanceMatrixWrongSize {
                    expected: node_count,
                    actual: numa_distances.len(),
                });
            };
            for &to_input in &ordered_inputs {
                let Some(&distance) = from_row.get(to_input) else {
                    return Err(TopologyError::DistanceMatrixNotSquare {
                        row: from_input,
                        expected: node_count,
                        actual: from_row.len(),
                    });
                };
                ordered_distances.push(distance);
            }
        }

        let mut cache_table: BTreeMap<CacheId, CacheSpec> = BTreeMap::new();
        for spec in caches {
            let id = spec.id;
            if cache_table.insert(id, spec).is_some() {
                return Err(TopologyError::DuplicateCacheId { cache: id });
            }
        }
        let mut validated_caches = Vec::with_capacity(cache_table.len());
        for spec in cache_table.into_values() {
            let cache = spec.id;
            let mut cache_cpus = spec.cpus;
            for &cpu in &cache_cpus {
                if validated_cpus
                    .binary_search_by_key(&cpu, |entry| entry.cpu)
                    .is_err()
                {
                    return Err(TopologyError::UnknownCacheCpu { cache, cpu });
                }
            }
            cache_cpus.sort_unstable();
            cache_cpus.dedup();
            validated_caches.push(CacheTopology {
                id: cache,
                level: spec.level,
                kind: spec.kind,
                size_bytes: spec.size_bytes,
                cpus: cache_cpus,
            });
        }

        let mut device_table: BTreeMap<DeviceId, DeviceSpec> = BTreeMap::new();
        for spec in devices {
            let id = spec.id;
            if device_table.insert(id, spec).is_some() {
                return Err(TopologyError::DuplicateDeviceId { device: id });
            }
        }
        let mut validated_devices = Vec::with_capacity(device_table.len());
        for spec in device_table.into_values() {
            if let Some(node) = spec.local_node
                && sorted_nodes
                    .binary_search_by_key(&node, |entry| entry.id)
                    .is_err()
            {
                return Err(TopologyError::UnknownDeviceNode {
                    device: spec.id,
                    node,
                });
            }
            validated_devices.push(DeviceTopology {
                id: spec.id,
                local_node: spec.local_node,
            });
        }

        let mut validated_affinity = Vec::with_capacity(affinity_edges.len());
        let mut seen_affinity = BTreeSet::new();
        for edge in affinity_edges {
            validate_endpoint(
                edge.from,
                &validated_cpus,
                &sorted_nodes,
                &validated_devices,
            )?;
            validate_endpoint(edge.to, &validated_cpus, &sorted_nodes, &validated_devices)?;
            if seen_affinity.insert(edge) {
                validated_affinity.push(edge);
            }
        }

        Ok(TopologySnapshot {
            epoch,
            cpus: validated_cpus,
            caches: validated_caches,
            numa_nodes: sorted_nodes,
            numa_distances: ordered_distances,
            devices: validated_devices,
            affinity_edges: validated_affinity,
        })
    }
}

fn validate_distance_matrix(
    distances: &[Vec<u8>],
    input_nodes: &[NumaNodeId],
) -> Result<(), TopologyError> {
    let node_count = input_nodes.len();
    if distances.len() != node_count {
        return Err(TopologyError::DistanceMatrixWrongSize {
            expected: node_count,
            actual: distances.len(),
        });
    }
    for (row_index, row) in distances.iter().enumerate() {
        if row.len() != node_count {
            return Err(TopologyError::DistanceMatrixNotSquare {
                row: row_index,
                expected: node_count,
                actual: row.len(),
            });
        }
    }
    for from_input in 0..node_count {
        for to_input in (from_input + 1)..node_count {
            let forward = distance_at(distances, from_input, to_input, node_count)?;
            let reverse = distance_at(distances, to_input, from_input, node_count)?;
            if forward != reverse {
                let from = input_nodes.get(from_input).copied().ok_or(
                    TopologyError::DistanceMatrixWrongSize {
                        expected: node_count,
                        actual: input_nodes.len(),
                    },
                )?;
                let to = input_nodes.get(to_input).copied().ok_or(
                    TopologyError::DistanceMatrixWrongSize {
                        expected: node_count,
                        actual: input_nodes.len(),
                    },
                )?;
                return Err(TopologyError::DistanceMatrixNotSymmetric { from, to });
            }
        }
    }
    Ok(())
}

/// Checks that one CPU's SMT sibling list matches the other CPUs on its core.
///
/// Both iterators must be sorted and free of duplicates. Any mismatch is
/// reported as [`TopologyError::InconsistentSmtSiblings`]: the missing core
/// sibling while `expected` still has a CPU to compare, otherwise the listed
/// CPU that has no core sibling left to match.
fn check_smt_group_membership(
    cpu: LogicalCpuId,
    actual: impl Iterator<Item = LogicalCpuId>,
    expected: impl Iterator<Item = LogicalCpuId>,
) -> Result<(), TopologyError> {
    let mut actual = actual;
    let mut expected = expected;
    loop {
        match (actual.next(), expected.next()) {
            (Some(listed), Some(expected_cpu)) if listed == expected_cpu => {}
            (_, Some(expected_cpu)) => {
                return Err(TopologyError::InconsistentSmtSiblings {
                    cpu,
                    sibling: expected_cpu,
                });
            }
            (Some(sibling), None) => {
                return Err(TopologyError::InconsistentSmtSiblings { cpu, sibling });
            }
            (None, None) => return Ok(()),
        }
    }
}

fn distance_at(
    distances: &[Vec<u8>],
    row: usize,
    column: usize,
    width: usize,
) -> Result<u8, TopologyError> {
    distances
        .get(row)
        .and_then(|values| values.get(column))
        .copied()
        .ok_or(TopologyError::DistanceMatrixNotSquare {
            row,
            expected: width,
            actual: distances.get(row).map_or(0, |values| values.len()),
        })
}

fn validate_endpoint(
    endpoint: AffinityEndpoint,
    cpus: &[CpuTopology],
    nodes: &[NumaDomain],
    devices: &[DeviceTopology],
) -> Result<(), TopologyError> {
    match endpoint {
        AffinityEndpoint::Cpu(cpu) => {
            if cpus.binary_search_by_key(&cpu, |entry| entry.cpu).is_err() {
                return Err(TopologyError::UnknownAffinityCpu { cpu });
            }
        }
        AffinityEndpoint::Memory(node) => {
            if nodes.binary_search_by_key(&node, |entry| entry.id).is_err() {
                return Err(TopologyError::UnknownAffinityNode { node });
            }
        }
        AffinityEndpoint::Device(device) => {
            if devices
                .binary_search_by_key(&device, |entry| entry.id)
                .is_err()
            {
                return Err(TopologyError::UnknownAffinityDevice { device });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    fn id(value: u32) -> LogicalCpuId {
        LogicalCpuId::new(value)
    }

    fn ids(values: &[u32]) -> Vec<LogicalCpuId> {
        values.iter().copied().map(LogicalCpuId::new).collect()
    }

    fn cpu(
        cpu: u32,
        core: u32,
        package: u32,
        node: u32,
        class: CoreClass,
        siblings: &[u32],
    ) -> CpuSpec {
        CpuSpec {
            cpu: LogicalCpuId::new(cpu),
            physical_core: PhysicalCoreId::new(core),
            package: Some(PackageId::new(package)),
            die: None,
            cluster: None,
            numa_node: Some(NumaNodeId::new(node)),
            core_class: class,
            smt_siblings: ids(siblings),
        }
    }

    fn cache(id: u32, level: u8, kind: CacheKind, size_bytes: u64, cpus: &[u32]) -> CacheSpec {
        CacheSpec {
            id: CacheId::new(id),
            level: CacheLevel::new(level).expect("nonzero cache level"),
            kind,
            size_bytes: Some(size_bytes),
            cpus: ids(cpus),
        }
    }

    fn domain(id: u32, memory_bytes: u64) -> NumaDomainSpec {
        NumaDomainSpec {
            id: NumaNodeId::new(id),
            memory_bytes: Some(memory_bytes),
        }
    }

    fn device(id: u32, local_node: Option<u32>) -> DeviceSpec {
        DeviceSpec {
            id: DeviceId::new(id),
            local_node: local_node.map(NumaNodeId::new),
        }
    }

    fn base_builder() -> TopologyBuilder {
        TopologySnapshot::builder(TopologyEpoch::new(7))
            .add_numa_domain(domain(0, 1 << 30))
            .set_numa_distances(vec![vec![10]])
    }

    fn valid_builder() -> TopologyBuilder {
        base_builder().add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[]))
    }

    #[test]
    fn single_socket_four_cores_smt2() {
        let mut builder = TopologySnapshot::builder(TopologyEpoch::new(1))
            .add_numa_domain(domain(0, 32 << 30))
            .set_numa_distances(vec![vec![10]]);
        for pair in (0..4_u32).rev() {
            let first = pair * 2;
            let second = first + 1;
            builder = builder
                .add_cpu(cpu(first, pair, 0, 0, CoreClass::Performance, &[second]))
                .add_cpu(cpu(second, pair, 0, 0, CoreClass::Performance, &[first]))
                .add_cache(cache(
                    1 + pair * 2,
                    1,
                    CacheKind::Data,
                    32 << 10,
                    &[first, second],
                ))
                .add_cache(cache(
                    2 + pair * 2,
                    2,
                    CacheKind::Unified,
                    256 << 10,
                    &[first, second],
                ));
        }
        let all = [0, 1, 2, 3, 4, 5, 6, 7];
        let snapshot = builder
            .add_cache(cache(100, 3, CacheKind::Unified, 16 << 20, &all))
            .add_device(device(0, Some(0)))
            .add_affinity_edge(AffinityEdge::cpu_device(id(0), DeviceId::new(0)))
            .add_affinity_edge(AffinityEdge::cpu_memory(id(0), NumaNodeId::new(0)))
            .add_affinity_edge(AffinityEdge::device_memory(
                DeviceId::new(0),
                NumaNodeId::new(0),
            ))
            .build()
            .expect("valid single-socket SMT2 topology");

        assert_eq!(snapshot.epoch(), TopologyEpoch::new(1));
        assert_eq!(snapshot.cpus().len(), 8);
        assert_eq!(
            snapshot
                .cpus()
                .iter()
                .map(|entry| entry.cpu)
                .collect::<Vec<_>>(),
            ids(&all)
        );
        let sibling = ids(&[1]);
        assert_eq!(snapshot.smt_siblings(id(0)), Some(sibling.as_slice()));
        assert_eq!(
            snapshot.smt_siblings(id(7)).map(|s| s.to_vec()),
            Some(ids(&[6]))
        );
        assert_eq!(snapshot.smt_siblings(id(9)), None);
        assert_eq!(
            snapshot
                .cpu(id(0))
                .map(|entry| (entry.package, entry.core_class)),
            Some((PackageId::new(0), CoreClass::Performance))
        );
        assert_eq!(
            snapshot.package_cpus(PackageId::new(0)).collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(
            snapshot
                .numa_node_cpus(NumaNodeId::new(0))
                .collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(
            snapshot
                .physical_core_cpus(PhysicalCoreId::new(2))
                .collect::<Vec<_>>(),
            ids(&[4, 5])
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Performance)
                .collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(snapshot.caches().len(), 9);
        let llc = snapshot.cache(CacheId::new(100)).expect("LLC exists");
        assert_eq!(llc.level.get(), 3);
        assert_eq!(llc.size_bytes, Some(16 << 20));
        assert_eq!(llc.cpus, ids(&all));
        assert_eq!(
            snapshot
                .numa_nodes()
                .first()
                .and_then(|entry| entry.memory_bytes),
            Some(32 << 30)
        );
        assert_eq!(
            snapshot.numa_distance(NumaNodeId::new(0), NumaNodeId::new(0)),
            Some(10)
        );
        assert_eq!(
            snapshot.numa_distance(NumaNodeId::new(0), NumaNodeId::new(9)),
            None
        );
        assert_eq!(
            snapshot
                .device(DeviceId::new(0))
                .and_then(|entry| entry.local_node),
            Some(NumaNodeId::new(0))
        );
        assert_eq!(
            snapshot.affinity_edges(),
            &[
                AffinityEdge::cpu_device(id(0), DeviceId::new(0)),
                AffinityEdge::cpu_memory(id(0), NumaNodeId::new(0)),
                AffinityEdge::device_memory(DeviceId::new(0), NumaNodeId::new(0)),
            ]
        );
    }

    #[test]
    fn intel_hybrid_p_cores_and_e_cores_with_different_smt_and_cache() {
        let mut builder = TopologySnapshot::builder(TopologyEpoch::new(2))
            .add_numa_domain(domain(0, 64 << 30))
            .set_numa_distances(vec![vec![10]]);
        for core in 0..4_u32 {
            let first = core * 2;
            let second = first + 1;
            builder = builder
                .add_cpu(cpu(first, core, 0, 0, CoreClass::Performance, &[second]))
                .add_cpu(cpu(second, core, 0, 0, CoreClass::Performance, &[first]))
                .add_cache(cache(
                    1 + core,
                    1,
                    CacheKind::Data,
                    48 << 10,
                    &[first, second],
                ))
                .add_cache(cache(
                    10 + core,
                    2,
                    CacheKind::Unified,
                    1 << 20,
                    &[first, second],
                ));
        }
        for core in 0..4_u32 {
            let cpu_id = 8 + core;
            let physical = 4 + core;
            builder = builder
                .add_cpu(cpu(cpu_id, physical, 0, 0, CoreClass::Efficiency, &[]))
                .add_cache(cache(5 + core, 1, CacheKind::Data, 32 << 10, &[cpu_id]))
                .add_cache(cache(
                    20 + core,
                    2,
                    CacheKind::Unified,
                    512 << 10,
                    &[cpu_id],
                ));
        }
        let all: Vec<u32> = (0..12).collect();
        let snapshot = builder
            .add_cache(cache(100, 3, CacheKind::Unified, 24 << 20, &all))
            .build()
            .expect("valid hybrid topology");

        assert_eq!(
            snapshot.smt_siblings(id(0)).map(|s| s.to_vec()),
            Some(ids(&[1]))
        );
        assert_eq!(
            snapshot.smt_siblings(id(8)).map(|s| s.to_vec()),
            Some(Vec::new())
        );
        assert_eq!(
            snapshot
                .physical_core_cpus(PhysicalCoreId::new(0))
                .collect::<Vec<_>>(),
            ids(&[0, 1])
        );
        assert_eq!(
            snapshot
                .physical_core_cpus(PhysicalCoreId::new(4))
                .collect::<Vec<_>>(),
            ids(&[8])
        );
        let performance: Vec<u32> = (0..8).collect();
        let efficiency: Vec<u32> = (8..12).collect();
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Performance)
                .collect::<Vec<_>>(),
            ids(&performance)
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Efficiency)
                .collect::<Vec<_>>(),
            ids(&efficiency)
        );
        let p_l2 = snapshot.cache(CacheId::new(10)).expect("P-core L2");
        let e_l2 = snapshot.cache(CacheId::new(20)).expect("E-core L2");
        assert_eq!(p_l2.level.get(), 2);
        assert_eq!(p_l2.cpus, ids(&[0, 1]));
        assert_eq!(e_l2.level.get(), 2);
        assert_eq!(e_l2.cpus, ids(&[8]));
        assert_eq!(p_l2.size_bytes, Some(1 << 20));
        assert_eq!(e_l2.size_bytes, Some(512 << 10));
        assert!(
            p_l2.size_bytes.expect("known P-core L2 size")
                > e_l2.size_bytes.expect("known E-core L2 size")
        );
        assert_eq!(
            snapshot.package_cpus(PackageId::new(0)).collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(
            snapshot
                .cpus()
                .iter()
                .map(|entry| entry.core_class)
                .filter(|class| *class == CoreClass::Performance)
                .count(),
            8
        );
    }

    #[test]
    fn amd_multi_ccx_with_two_numa_nodes_in_one_socket() {
        let mut builder = TopologySnapshot::builder(TopologyEpoch::new(3))
            .add_numa_domain(domain(0, 64 << 30))
            .add_numa_domain(domain(1, 32 << 30))
            .set_numa_distances(vec![vec![10, 18], vec![18, 10]]);
        for cluster in 0..4_u32 {
            let node = cluster / 2;
            let cluster_cpus: Vec<u32> = (cluster * 4..cluster * 4 + 4).collect();
            for core_in_cluster in 0..2_u32 {
                let physical = cluster * 2 + core_in_cluster;
                let first = physical * 2;
                let second = first + 1;
                let mut first_spec =
                    cpu(first, physical, 0, node, CoreClass::Performance, &[second]);
                first_spec.die = Some(DieId::new(0));
                first_spec.cluster = Some(ClusterId::new(cluster));
                let mut second_spec =
                    cpu(second, physical, 0, node, CoreClass::Performance, &[first]);
                second_spec.die = Some(DieId::new(0));
                second_spec.cluster = Some(ClusterId::new(cluster));
                builder = builder
                    .add_cpu(first_spec)
                    .add_cpu(second_spec)
                    .add_cache(cache(
                        20 + physical,
                        2,
                        CacheKind::Unified,
                        512 << 10,
                        &[first, second],
                    ));
            }
            builder = builder.add_cache(cache(
                1 + cluster,
                3,
                CacheKind::Unified,
                16 << 20,
                &cluster_cpus,
            ));
        }
        let snapshot = builder.build().expect("valid AMD multi-CCX topology");

        assert_eq!(snapshot.numa_nodes().len(), 2);
        assert_eq!(
            snapshot
                .numa_domain(NumaNodeId::new(0))
                .and_then(|entry| entry.memory_bytes),
            Some(64 << 30)
        );
        assert_eq!(
            snapshot
                .numa_domain(NumaNodeId::new(1))
                .and_then(|entry| entry.memory_bytes),
            Some(32 << 30)
        );
        assert_eq!(
            snapshot.numa_distance(NumaNodeId::new(0), NumaNodeId::new(1)),
            Some(18)
        );
        assert_eq!(
            snapshot.numa_distance(NumaNodeId::new(1), NumaNodeId::new(0)),
            Some(18)
        );
        assert_eq!(
            snapshot.numa_distance(NumaNodeId::new(0), NumaNodeId::new(0)),
            Some(10)
        );
        let node0: Vec<u32> = (0..8).collect();
        let node1: Vec<u32> = (8..16).collect();
        assert_eq!(
            snapshot
                .numa_node_cpus(NumaNodeId::new(0))
                .collect::<Vec<_>>(),
            ids(&node0)
        );
        assert_eq!(
            snapshot
                .numa_node_cpus(NumaNodeId::new(1))
                .collect::<Vec<_>>(),
            ids(&node1)
        );
        let all: Vec<u32> = (0..16).collect();
        assert_eq!(
            snapshot.package_cpus(PackageId::new(0)).collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(
            snapshot
                .cpu(id(0))
                .map(|entry| (entry.die, entry.cluster, entry.numa_node)),
            Some((
                Some(DieId::new(0)),
                Some(ClusterId::new(0)),
                NumaNodeId::new(0)
            ))
        );
        assert_eq!(
            snapshot
                .cpu(id(8))
                .map(|entry| (entry.die, entry.cluster, entry.numa_node)),
            Some((
                Some(DieId::new(0)),
                Some(ClusterId::new(2)),
                NumaNodeId::new(1)
            ))
        );
        assert_eq!(
            snapshot
                .physical_core_cpus(PhysicalCoreId::new(0))
                .collect::<Vec<_>>(),
            ids(&[0, 1])
        );
        let cluster3: Vec<u32> = (12..16).collect();
        let ccx3 = snapshot.cache(CacheId::new(4)).expect("CCX 3 L3");
        assert_eq!(ccx3.level.get(), 3);
        assert_eq!(ccx3.cpus, ids(&[12, 13, 14, 15]));
        assert_eq!(
            snapshot
                .cpus()
                .iter()
                .filter(|entry| entry.package == PackageId::new(0))
                .map(|entry| entry.cpu)
                .collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(
            snapshot
                .cpus()
                .iter()
                .filter(|entry| entry.cluster == Some(ClusterId::new(3)))
                .map(|entry| entry.cpu)
                .collect::<Vec<_>>(),
            ids(&cluster3)
        );
    }

    #[test]
    fn arm_big_little_clusters() {
        let mut builder = TopologySnapshot::builder(TopologyEpoch::new(4))
            .add_numa_domain(domain(0, 16 << 30))
            .set_numa_distances(vec![vec![10]]);
        let layout = [
            (0_u32, 0_u32, 0_u32, CoreClass::Performance),
            (1, 1, 0, CoreClass::Performance),
            (2, 2, 1, CoreClass::Efficiency),
            (3, 3, 1, CoreClass::Efficiency),
            (4, 4, 1, CoreClass::Efficiency),
            (5, 5, 1, CoreClass::Efficiency),
            (6, 6, 1, CoreClass::Efficiency),
        ];
        for (cpu_id, physical, cluster, class) in layout {
            let mut spec = cpu(cpu_id, physical, 0, 0, class, &[]);
            spec.cluster = Some(ClusterId::new(cluster));
            builder = builder.add_cpu(spec);
        }
        let big = [0, 1];
        let little = [2, 3, 4, 5, 6];
        let snapshot = builder
            .add_cache(cache(1, 2, CacheKind::Unified, 2 << 20, &big))
            .add_cache(cache(2, 2, CacheKind::Unified, 512 << 10, &little))
            .add_cache(cache(10, 1, CacheKind::Data, 64 << 10, &[0]))
            .add_cache(cache(11, 1, CacheKind::Data, 64 << 10, &[1]))
            .add_cache(cache(12, 1, CacheKind::Data, 32 << 10, &[2]))
            .build()
            .expect("valid ARM big.LITTLE topology");

        assert_eq!(
            snapshot.cpu(id(0)).and_then(|entry| entry.cluster),
            Some(ClusterId::new(0))
        );
        assert_eq!(
            snapshot.cpu(id(2)).and_then(|entry| entry.cluster),
            Some(ClusterId::new(1))
        );
        assert_eq!(
            snapshot.smt_siblings(id(0)).map(|s| s.to_vec()),
            Some(Vec::new())
        );
        assert_eq!(
            snapshot
                .physical_core_cpus(PhysicalCoreId::new(3))
                .collect::<Vec<_>>(),
            ids(&[3])
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Performance)
                .collect::<Vec<_>>(),
            ids(&big)
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Efficiency)
                .collect::<Vec<_>>(),
            ids(&little)
        );
        let big_l2 = snapshot.cache(CacheId::new(1)).expect("big L2");
        let little_l2 = snapshot.cache(CacheId::new(2)).expect("little L2");
        assert_eq!(big_l2.level.get(), 2);
        assert_eq!(big_l2.cpus, ids(&big));
        assert_eq!(little_l2.level.get(), 2);
        assert_eq!(little_l2.cpus, ids(&little));
        assert_eq!(big_l2.size_bytes, Some(2 << 20));
        assert_eq!(little_l2.size_bytes, Some(512 << 10));
        assert!(
            big_l2.size_bytes.expect("known big L2 size")
                > little_l2.size_bytes.expect("known little L2 size")
        );
        let all = [0, 1, 2, 3, 4, 5, 6];
        assert_eq!(
            snapshot.package_cpus(PackageId::new(0)).collect::<Vec<_>>(),
            ids(&all)
        );
        assert_eq!(
            snapshot
                .numa_node_cpus(NumaNodeId::new(0))
                .collect::<Vec<_>>(),
            ids(&all)
        );
    }

    #[test]
    fn numa_node_spans_non_contiguous_cpus_and_socket_contains_two_nodes() {
        let mut builder = TopologySnapshot::builder(TopologyEpoch::new(5))
            .add_numa_domain(domain(0, 8 << 30))
            .add_numa_domain(domain(1, 4 << 30))
            .set_numa_distances(vec![vec![10, 20], vec![20, 10]]);
        let placements = [(5_u32, 0_u32), (0, 0), (7, 1), (2, 1)];
        for (cpu_id, node) in placements {
            builder = builder.add_cpu(cpu(cpu_id, cpu_id, 0, node, CoreClass::Unknown, &[]));
        }
        let snapshot = builder.build().expect("valid non-contiguous topology");

        assert_eq!(
            snapshot
                .numa_nodes()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![NumaNodeId::new(0), NumaNodeId::new(1)]
        );
        assert_eq!(
            snapshot
                .cpus()
                .iter()
                .map(|entry| entry.cpu)
                .collect::<Vec<_>>(),
            ids(&[0, 2, 5, 7])
        );
        assert_eq!(
            snapshot
                .numa_node_cpus(NumaNodeId::new(0))
                .collect::<Vec<_>>(),
            ids(&[0, 5])
        );
        assert_eq!(
            snapshot
                .numa_node_cpus(NumaNodeId::new(1))
                .collect::<Vec<_>>(),
            ids(&[2, 7])
        );
        assert_eq!(
            snapshot.package_cpus(PackageId::new(0)).collect::<Vec<_>>(),
            ids(&[0, 2, 5, 7])
        );
        assert_eq!(
            snapshot
                .cpus()
                .iter()
                .map(|entry| (entry.cpu, entry.package, entry.numa_node))
                .collect::<Vec<_>>(),
            vec![
                (id(0), PackageId::new(0), NumaNodeId::new(0)),
                (id(2), PackageId::new(0), NumaNodeId::new(1)),
                (id(5), PackageId::new(0), NumaNodeId::new(0)),
                (id(7), PackageId::new(0), NumaNodeId::new(1)),
            ]
        );
        assert_eq!(
            snapshot.numa_distance(NumaNodeId::new(0), NumaNodeId::new(1)),
            Some(20)
        );
    }

    #[test]
    fn core_classes_and_cache_levels_cover_more_than_two_values() {
        assert_eq!(CacheLevel::new(0), None);
        assert_eq!(CacheLevel::new(2).map(CacheLevel::get), Some(2));
        assert_eq!(id(42).get(), 42);

        let snapshot = base_builder()
            .add_cpu(cpu(0, 0, 0, 0, CoreClass::Performance, &[]))
            .add_cpu(cpu(1, 1, 0, 0, CoreClass::Efficiency, &[]))
            .add_cpu(cpu(2, 2, 0, 0, CoreClass::Other(7), &[]))
            .add_cpu(cpu(3, 3, 0, 0, CoreClass::Unknown, &[]))
            .build()
            .expect("valid multi-class topology");

        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Performance)
                .collect::<Vec<_>>(),
            ids(&[0])
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Efficiency)
                .collect::<Vec<_>>(),
            ids(&[1])
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Other(7))
                .collect::<Vec<_>>(),
            ids(&[2])
        );
        assert_eq!(
            snapshot
                .cpus_with_class(CoreClass::Unknown)
                .collect::<Vec<_>>(),
            ids(&[3])
        );
    }

    #[test]
    fn validation_rejects_empty_topology() {
        assert_eq!(
            TopologySnapshot::builder(TopologyEpoch::new(0)).build(),
            Err(TopologyError::EmptyTopology)
        );
    }

    #[test]
    fn validation_rejects_duplicate_ids() {
        assert_eq!(
            valid_builder()
                .add_cpu(cpu(0, 1, 0, 0, CoreClass::Unknown, &[]))
                .build(),
            Err(TopologyError::DuplicateCpu { cpu: id(0) })
        );
        assert_eq!(
            valid_builder().add_numa_domain(domain(0, 2 << 30)).build(),
            Err(TopologyError::DuplicateNumaNode {
                node: NumaNodeId::new(0),
            })
        );
        assert_eq!(
            valid_builder()
                .add_cache(cache(1, 1, CacheKind::Data, 1024, &[0]))
                .add_cache(cache(1, 2, CacheKind::Unified, 2048, &[0]))
                .build(),
            Err(TopologyError::DuplicateCacheId {
                cache: CacheId::new(1),
            })
        );
        assert_eq!(
            valid_builder()
                .add_device(device(4, Some(0)))
                .add_device(device(4, None))
                .build(),
            Err(TopologyError::DuplicateDeviceId {
                device: DeviceId::new(4),
            })
        );
    }

    #[test]
    fn validation_rejects_missing_or_unknown_cpu_placement() {
        let mut missing_package = cpu(0, 0, 0, 0, CoreClass::Unknown, &[]);
        missing_package.package = None;
        assert_eq!(
            base_builder().add_cpu(missing_package).build(),
            Err(TopologyError::MissingCpuPackage { cpu: id(0) })
        );

        let mut missing_node = cpu(0, 0, 0, 0, CoreClass::Unknown, &[]);
        missing_node.numa_node = None;
        assert_eq!(
            base_builder().add_cpu(missing_node).build(),
            Err(TopologyError::MissingCpuNode { cpu: id(0) })
        );

        let mut unknown_node = cpu(0, 0, 0, 0, CoreClass::Unknown, &[]);
        unknown_node.numa_node = Some(NumaNodeId::new(9));
        assert_eq!(
            base_builder().add_cpu(unknown_node).build(),
            Err(TopologyError::UnknownCpuNode {
                cpu: id(0),
                node: NumaNodeId::new(9),
            })
        );
    }

    #[test]
    fn validation_rejects_inconsistent_smt_siblings() {
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[0]))
                .build(),
            Err(TopologyError::SelfSmtSibling { cpu: id(0) })
        );
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[1]))
                .build(),
            Err(TopologyError::UnknownSmtSibling {
                cpu: id(0),
                sibling: id(1),
            })
        );
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[1]))
                .add_cpu(cpu(1, 0, 0, 0, CoreClass::Unknown, &[]))
                .build(),
            Err(TopologyError::AsymmetricSmtSibling {
                cpu: id(0),
                sibling: id(1),
            })
        );
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[1]))
                .add_cpu(cpu(1, 1, 0, 0, CoreClass::Unknown, &[0]))
                .build(),
            Err(TopologyError::SmtSiblingDifferentCore {
                cpu: id(0),
                sibling: id(1),
            })
        );
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[]))
                .add_cpu(cpu(1, 0, 0, 0, CoreClass::Unknown, &[]))
                .build(),
            Err(TopologyError::InconsistentSmtSiblings {
                cpu: id(0),
                sibling: id(1),
            })
        );
    }

    #[test]
    fn inconsistent_smt_siblings_names_the_omitted_cpu() {
        // CPUs 0-3 share core 0. Reciprocal pairs 0<->2 and 1<->3 pass the
        // symmetry and same-core checks, but CPU 0 omits core sibling 1.
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[2]))
                .add_cpu(cpu(1, 0, 0, 0, CoreClass::Unknown, &[3]))
                .add_cpu(cpu(2, 0, 0, 0, CoreClass::Unknown, &[0]))
                .add_cpu(cpu(3, 0, 0, 0, CoreClass::Unknown, &[1]))
                .build(),
            Err(TopologyError::InconsistentSmtSiblings {
                cpu: id(0),
                sibling: id(1),
            })
        );
    }

    #[test]
    fn smt_group_membership_reports_extra_sibling_when_expected_is_exhausted() {
        assert_eq!(
            check_smt_group_membership(id(0), ids(&[1, 2]).into_iter(), ids(&[1]).into_iter()),
            Err(TopologyError::InconsistentSmtSiblings {
                cpu: id(0),
                sibling: id(2),
            })
        );
        assert_eq!(
            check_smt_group_membership(id(0), ids(&[]).into_iter(), ids(&[1]).into_iter()),
            Err(TopologyError::InconsistentSmtSiblings {
                cpu: id(0),
                sibling: id(1),
            })
        );
    }

    #[test]
    fn validation_rejects_physical_core_across_packages() {
        assert_eq!(
            base_builder()
                .add_cpu(cpu(0, 7, 0, 0, CoreClass::Unknown, &[1]))
                .add_cpu(cpu(1, 7, 1, 0, CoreClass::Unknown, &[0]))
                .build(),
            Err(TopologyError::PhysicalCoreAcrossPackages {
                core: PhysicalCoreId::new(7),
                package: PackageId::new(0),
                conflicting_package: PackageId::new(1),
            })
        );
    }

    #[test]
    fn repeated_affinity_edges_are_deduplicated() {
        let edge = AffinityEdge::cpu_memory(id(0), NumaNodeId::new(0));
        let reverse = AffinityEdge::new(
            AffinityEndpoint::Memory(NumaNodeId::new(0)),
            AffinityEndpoint::Cpu(id(0)),
        );
        let once = valid_builder()
            .add_device(device(1, Some(0)))
            .add_affinity_edge(edge)
            .build()
            .expect("valid topology");
        let twice = valid_builder()
            .add_device(device(1, Some(0)))
            .add_affinity_edge(edge)
            .add_affinity_edge(edge)
            .build()
            .expect("valid topology");
        let distinct = valid_builder()
            .add_device(device(1, Some(0)))
            .add_affinity_edge(edge)
            .add_affinity_edge(reverse)
            .build()
            .expect("valid topology");

        assert_eq!(twice.affinity_edges(), &[edge]);
        assert_eq!(once, twice);
        assert_eq!(distinct.affinity_edges(), &[edge, reverse]);
    }

    #[test]
    fn validation_rejects_bad_distance_matrices() {
        let missing = TopologySnapshot::builder(TopologyEpoch::new(7))
            .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[]))
            .add_numa_domain(domain(0, 1 << 30));
        assert_eq!(
            missing.build(),
            Err(TopologyError::DistanceMatrixWrongSize {
                expected: 1,
                actual: 0,
            })
        );

        let ragged = TopologySnapshot::builder(TopologyEpoch::new(7))
            .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[]))
            .add_numa_domain(domain(0, 1 << 30))
            .add_numa_domain(domain(1, 1 << 30))
            .set_numa_distances(vec![vec![10, 12], vec![12]]);
        assert_eq!(
            ragged.build(),
            Err(TopologyError::DistanceMatrixNotSquare {
                row: 1,
                expected: 2,
                actual: 1,
            })
        );

        let asymmetric = TopologySnapshot::builder(TopologyEpoch::new(7))
            .add_cpu(cpu(0, 0, 0, 0, CoreClass::Unknown, &[]))
            .add_numa_domain(domain(0, 1 << 30))
            .add_numa_domain(domain(1, 1 << 30))
            .set_numa_distances(vec![vec![10, 14], vec![18, 10]]);
        assert_eq!(
            asymmetric.build(),
            Err(TopologyError::DistanceMatrixNotSymmetric {
                from: NumaNodeId::new(0),
                to: NumaNodeId::new(1),
            })
        );
    }

    #[test]
    fn validation_rejects_unknown_cache_and_device_references() {
        assert_eq!(
            valid_builder()
                .add_cache(cache(5, 1, CacheKind::Data, 1024, &[1]))
                .build(),
            Err(TopologyError::UnknownCacheCpu {
                cache: CacheId::new(5),
                cpu: id(1),
            })
        );
        assert_eq!(
            valid_builder().add_device(device(3, Some(9))).build(),
            Err(TopologyError::UnknownDeviceNode {
                device: DeviceId::new(3),
                node: NumaNodeId::new(9),
            })
        );
    }

    #[test]
    fn validation_rejects_unknown_affinity_endpoints() {
        assert_eq!(
            valid_builder()
                .add_affinity_edge(AffinityEdge::cpu_device(id(9), DeviceId::new(1)))
                .build(),
            Err(TopologyError::UnknownAffinityCpu { cpu: id(9) })
        );
        assert_eq!(
            valid_builder()
                .add_affinity_edge(AffinityEdge::cpu_memory(id(0), NumaNodeId::new(9)))
                .build(),
            Err(TopologyError::UnknownAffinityNode {
                node: NumaNodeId::new(9),
            })
        );
        assert_eq!(
            valid_builder()
                .add_affinity_edge(AffinityEdge::cpu_device(id(0), DeviceId::new(9)))
                .build(),
            Err(TopologyError::UnknownAffinityDevice {
                device: DeviceId::new(9),
            })
        );
    }
}
