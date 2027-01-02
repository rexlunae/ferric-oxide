//! Host-testable CPU-pinned executor worker binding model for Phase S S5
//! ([issue #181]).
//!
//! This module models the pinned per-CPU worker layer described in
//! `docs/src/ferric-async.md` ("Worker model") without depending on kernel
//! context switching, hardware interrupts, or `std`:
//!
//! - **Bounded worker count.** [`WorkerConfig`] bounds the worker count to
//!   `min(max_workers, online_cpus)` (at least `1` when `online_cpus >= 1`),
//!   independent of how many rings or tasks are submitted. Zero online CPUs or
//!   zero `max_workers` fail with a typed [`WorkerConfigError`].
//! - **Per-worker ownership and immutable CPU pinning.** Each [`WorkerId`]
//!   owns one `Executor` and is pinned to one immutable
//!   [`CpuId`] for its entire lifetime. Every task is identified by a
//!   [`WorkerTaskId`] binding it to its single owning worker; there is no task
//!   migration or work stealing.
//! - **Allocation-free, drop-free wake routing.** `WorkerPool::wake_local`
//!   (same CPU) and `WorkerPool::wake_remote` (cross-CPU) only set atomic
//!   flags/bits or push a `Copy` [`RemoteWakeEntry`] into a preallocated,
//!   bounded `RemoteWakeQueue`. They never allocate, free task storage, or
//!   run destructors. A full remote queue returns
//!   [`WakeError::RemoteQueueFull`] rather than silently dropping a wake.
//! - **Unified sleep/wake handshake.** Local completions, timer expiries, and
//!   remote wakes all feed the worker's latched wake state and
//!   `Executor::prepare_sleep`, so a wake arriving between the empty-queue
//!   check and sleep cannot be stranded.
//! - **Worker-context waker release before teardown.** Interrupt-context
//!   registrations borrow `IrqWaker` handles to signal wakes and hand them
//!   back through a preallocated return queue without dropping them. Worker
//!   context releases every handle via `Executor::release_waker` before
//!   dropping the executor and its notifier.
//! - **Deterministic single-threaded simulation.** `WorkerSim` provides a
//!   fake multi-CPU / IPI / one-shot timer harness so every routing, race,
//!   backpressure, and teardown invariant runs deterministically without
//!   threads.
//!
//! # Examples
//!
//! ```
//! # #[cfg(feature = "alloc")] {
//! use ferric_exec_core::{
//!     Config, CpuId, JoinOutcome, Step, WorkerConfig, WorkerId, WorkerSim,
//! };
//!
//! let worker_cfg = WorkerConfig::new(2, 4).expect("valid worker config");
//! let exec_cfg = Config::new(16, 8).expect("valid executor config");
//! let mut sim = WorkerSim::new(worker_cfg, exec_cfg);
//! let task = sim
//!     .pool_mut()
//!     .spawn_on(WorkerId::new(0), {
//!         let mut waited = false;
//!         move |_| {
//!             if waited {
//!                 Step::Done { result: 7 }
//!             } else {
//!                 waited = true;
//!                 Step::Wait
//!             }
//!         }
//!     })
//!     .expect("spawn task");
//!
//! // First cycle runs until Wait and puts worker 0 to sleep.
//! sim.run_worker_cycle(WorkerId::new(0)).expect("cycle");
//! // CPU 3 wakes the task remotely and raises an IPI on CPU 0.
//! sim.irq_wake(CpuId::new(3), task).expect("remote wake");
//! sim.run_until_quiescent(16);
//! assert_eq!(
//!     sim.pool_mut().join_on(WorkerId::new(0), task).expect("join"),
//!     Some(JoinOutcome::Done(7))
//! );
//! # }
//! ```
//!
//! [issue #181]: https://github.com/rexlunae/ferric-oxide/issues/181

use core::fmt;

#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::sync::Arc;
#[cfg(feature = "alloc")]
use alloc::vec;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(feature = "alloc")]
use crate::clock::{Clock, FakeClock};
#[cfg(feature = "alloc")]
use crate::exec::{
    AdmissionError, CancelError, Config, Executor, JoinOutcome, Notify, PollOutcome, TaskState,
    Waker,
};
use crate::task::TaskId;
#[cfg(feature = "alloc")]
use crate::task::{Step, TaskCtx};

/// Default bounded capacity of each worker's preallocated remote wake queue.
pub const DEFAULT_REMOTE_QUEUE_CAPACITY: u16 = 256;

/// Monotonic pool id generator so checked-out [`IrqWaker`] handles cannot be
/// handed back to a different [`WorkerPool`].
#[cfg(feature = "alloc")]
static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

/// Logical CPU identifier for pinning workers and routing wakes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CpuId(u32);

impl CpuId {
    /// Creates a logical CPU identifier.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw CPU number.
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the CPU number as a `usize` index.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for CpuId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cpu {}", self.0)
    }
}

/// Identifier of one CPU-pinned executor worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkerId(u32);

impl WorkerId {
    /// Creates a worker identifier.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw worker number.
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the worker number as a `usize` index.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for WorkerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "worker {}", self.0)
    }
}

/// A task identity scoped to its single owning [`WorkerId`].
///
/// Tasks are owned by exactly one worker and never migrate between workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkerTaskId {
    worker: WorkerId,
    task: TaskId,
}

impl WorkerTaskId {
    /// Pairs a [`WorkerId`] with a [`TaskId`] owned by that worker.
    pub const fn new(worker: WorkerId, task: TaskId) -> Self {
        Self { worker, task }
    }

    /// Returns the single worker that owns this task.
    pub const fn worker(self) -> WorkerId {
        self.worker
    }

    /// Returns the underlying executor [`TaskId`].
    pub const fn task(self) -> TaskId {
        self.task
    }
}

impl fmt::Display for WorkerTaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} on {}", self.task, self.worker)
    }
}

/// Why a [`WorkerConfig`] was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerConfigError {
    /// At least one online CPU is required to host a pinned worker.
    ZeroOnlineCpus,
    /// Configuration must allow at least one worker.
    ZeroMaxWorkers,
    /// Each worker's bounded remote wake queue must hold at least one entry.
    ZeroRemoteQueueCapacity,
}

impl fmt::Display for WorkerConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroOnlineCpus => f.write_str("online CPU count must be at least one"),
            Self::ZeroMaxWorkers => f.write_str("maximum worker count must be at least one"),
            Self::ZeroRemoteQueueCapacity => {
                f.write_str("remote wake queue capacity must be at least one")
            }
        }
    }
}

impl core::error::Error for WorkerConfigError {}

/// Validated worker-pool configuration bounding pinned worker count.
///
/// The active worker count is `min(max_workers, online_cpus)`, guaranteed to
/// be at least `1` because both bounds are validated non-zero at construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerConfig {
    max_workers: u32,
    online_cpus: u32,
    remote_queue_capacity: u16,
}

impl WorkerConfig {
    /// Creates a validated worker configuration with the default remote queue
    /// capacity ([`DEFAULT_REMOTE_QUEUE_CAPACITY`]).
    ///
    /// # Errors
    ///
    /// Returns [`WorkerConfigError::ZeroOnlineCpus`] when `online_cpus == 0`,
    /// or [`WorkerConfigError::ZeroMaxWorkers`] when `max_workers == 0`.
    pub const fn new(max_workers: u32, online_cpus: u32) -> Result<Self, WorkerConfigError> {
        if online_cpus == 0 {
            return Err(WorkerConfigError::ZeroOnlineCpus);
        }
        if max_workers == 0 {
            return Err(WorkerConfigError::ZeroMaxWorkers);
        }
        Ok(Self {
            max_workers,
            online_cpus,
            remote_queue_capacity: DEFAULT_REMOTE_QUEUE_CAPACITY,
        })
    }

    /// Sets the per-worker bounded remote wake queue capacity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerConfigError::ZeroRemoteQueueCapacity`] when
    /// `capacity == 0`.
    pub const fn with_remote_queue_capacity(
        mut self,
        capacity: u16,
    ) -> Result<Self, WorkerConfigError> {
        if capacity == 0 {
            return Err(WorkerConfigError::ZeroRemoteQueueCapacity);
        }
        self.remote_queue_capacity = capacity;
        Ok(self)
    }

    /// Returns the configured maximum worker bound.
    pub const fn max_workers(self) -> usize {
        self.max_workers as usize
    }

    /// Returns the configured online CPU count.
    pub const fn online_cpus(self) -> usize {
        self.online_cpus as usize
    }

    /// Returns the pinned worker count: `min(max_workers, online_cpus)`.
    pub const fn worker_count(self) -> usize {
        let count = if self.max_workers < self.online_cpus {
            self.max_workers
        } else {
            self.online_cpus
        };
        count as usize
    }

    /// Returns the per-worker bounded remote wake queue capacity.
    pub const fn remote_queue_capacity(self) -> usize {
        self.remote_queue_capacity as usize
    }
}

/// Kind of notification routed to a task's owning worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WakeKind {
    /// Wake the task so its owning worker polls it.
    Wake,
    /// Request cancellation of the task on its owning worker.
    Cancel,
}

/// Which routing path delivered a wake notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WakeRoute {
    /// Same-CPU wake applied directly to the owning worker's wake channel.
    Local,
    /// Cross-CPU wake enqueued into the owning worker's bounded remote queue.
    Remote {
        /// Whether a cross-CPU wakeup IPI was raised for an armed/sleeping worker.
        ipi_sent: bool,
    },
}

/// Result of routing a wake notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WakeOutcome {
    /// The wake was accepted along `route`.
    Accepted {
        /// Local or remote path taken.
        route: WakeRoute,
        /// Whether the owning worker's armed sleep latch was signalled.
        signalled_worker: bool,
    },
    /// The task id was stale or already settled; nothing was woken or signalled.
    Stale,
}

/// Why a wake or remote notification failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WakeError {
    /// The target worker id does not exist in this pool.
    InvalidWorker {
        /// Unknown worker id.
        worker: WorkerId,
    },
    /// The target worker has already been torn down.
    WorkerTornDown {
        /// Torn-down worker id.
        worker: WorkerId,
    },
    /// The calling CPU is not online in this configuration.
    OfflineCpu {
        /// Unknown or offline CPU id.
        cpu: CpuId,
    },
    /// A local wake was attempted from a CPU other than the worker's pinned CPU.
    WrongCpu {
        /// Owning worker id.
        worker: WorkerId,
        /// Pinned CPU of `worker`.
        expected: CpuId,
        /// Calling CPU.
        actual: CpuId,
    },
    /// A remote wake was attempted from the worker's own pinned CPU.
    LocalCpuOnRemotePath {
        /// Owning worker id.
        worker: WorkerId,
        /// Pinned CPU of `worker`.
        cpu: CpuId,
    },
    /// The target task slot index is out of range for the worker's executor.
    InvalidTask {
        /// Target worker id.
        worker: WorkerId,
        /// Out-of-pool task id.
        task: TaskId,
    },
    /// The target worker's bounded remote wake queue is full; nothing was lost.
    RemoteQueueFull {
        /// Saturated worker id.
        worker: WorkerId,
        /// Bounded remote queue capacity.
        capacity: usize,
    },
    /// The provided waker handle belongs to a different pool instance.
    WrongPool,
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorker { worker } => write!(f, "unknown {worker}"),
            Self::WorkerTornDown { worker } => write!(f, "{worker} is already torn down"),
            Self::OfflineCpu { cpu } => write!(f, "{cpu} is not online"),
            Self::WrongCpu {
                worker,
                expected,
                actual,
            } => write!(
                f,
                "local wake for {worker} must run on {expected}, not {actual}"
            ),
            Self::LocalCpuOnRemotePath { worker, cpu } => write!(
                f,
                "remote wake for {worker} cannot originate from its pinned {cpu}"
            ),
            Self::InvalidTask { worker, task } => {
                write!(f, "{task} is out of pool bounds on {worker}")
            }
            Self::RemoteQueueFull { worker, capacity } => write!(
                f,
                "remote wake queue for {worker} is full (capacity {capacity})"
            ),
            Self::WrongPool => f.write_str("waker handle belongs to a different worker pool"),
        }
    }
}

impl core::error::Error for WakeError {}

/// Scheduling and lifecycle state of one CPU-pinned worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerState {
    /// Ready to poll its executor on its pinned CPU.
    Runnable,
    /// Actively polling its executor on its pinned CPU.
    Polling,
    /// Armed its sleep latch via `prepare_sleep` and is about to enter sleep.
    ArmedToSleep {
        /// Earliest sleeping task deadline to arm on the local one-shot timer.
        next_deadline: Option<u64>,
    },
    /// Sleeping on its pinned CPU until a local wake, timer expiry, or remote IPI arrives.
    Sleeping {
        /// Earliest sleeping task deadline armed on the local one-shot timer.
        next_deadline: Option<u64>,
    },
    /// Torn down after releasing all waker handles in worker context.
    TornDown,
}

/// Decision returned by the worker sleep-preparation handshake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SleepDecision {
    /// Pending work or an in-flight wake was detected; disarm and keep polling.
    StayAwake,
    /// No work is pending and the latch is armed; caller may enter sleep.
    Sleep {
        /// Earliest sleeping task deadline for the shared one-shot timer.
        next_deadline: Option<u64>,
    },
}

/// Result of committing a sleep transition after `prepare_sleep`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EnterSleepOutcome {
    /// A local wake, remote wake, or due deadline arrived before sleep; stayed awake.
    WokenBeforeSleep,
    /// Entered [`WorkerState::Sleeping`] with the wake latch armed.
    EnteredSleep {
        /// Earliest sleeping task deadline for the shared one-shot timer.
        next_deadline: Option<u64>,
    },
}

/// Why a worker-context operation failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerError {
    /// The worker id does not exist in this pool.
    InvalidWorker {
        /// Unknown worker id.
        worker: WorkerId,
    },
    /// The task belongs to a different worker.
    WrongWorker {
        /// Worker that actually owns the task.
        expected: WorkerId,
        /// Worker on which the operation was attempted.
        actual: WorkerId,
    },
    /// The worker has already been torn down.
    WorkerTornDown {
        /// Torn-down worker id.
        worker: WorkerId,
    },
    /// The worker is not in a valid state for the requested operation.
    InvalidState {
        /// Target worker id.
        worker: WorkerId,
        /// Current worker state.
        state: WorkerState,
    },
    /// The worker's executor refused task admission.
    #[cfg(feature = "alloc")]
    Admission(AdmissionError),
    /// The worker's executor refused task cancellation.
    #[cfg(feature = "alloc")]
    Cancel(CancelError),
    /// The task is stale or settled, so no IRQ waker can be checked out.
    TaskNotLive {
        /// Target task.
        task: WorkerTaskId,
    },
    /// The worker's preallocated IRQ waker return capacity is exhausted.
    WakerTableFull {
        /// Saturated worker id.
        worker: WorkerId,
        /// Bounded IRQ waker capacity.
        capacity: usize,
    },
    /// The handle belongs to a different pool instance.
    WrongPool,
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorker { worker } => write!(f, "unknown {worker}"),
            Self::WrongWorker { expected, actual } => {
                write!(f, "task is owned by {expected}, not {actual}")
            }
            Self::WorkerTornDown { worker } => write!(f, "{worker} is already torn down"),
            Self::InvalidState { worker, state } => {
                write!(f, "{worker} cannot perform operation in state {state:?}")
            }
            #[cfg(feature = "alloc")]
            Self::Admission(err) => write!(f, "{err}"),
            #[cfg(feature = "alloc")]
            Self::Cancel(err) => write!(f, "{err}"),
            Self::TaskNotLive { task } => write!(f, "{task} is not live"),
            Self::WakerTableFull { worker, capacity } => write!(
                f,
                "IRQ waker table for {worker} is full (capacity {capacity})"
            ),
            Self::WrongPool => f.write_str("waker handle belongs to a different worker pool"),
        }
    }
}

impl core::error::Error for WorkerError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            #[cfg(feature = "alloc")]
            Self::Admission(err) => Some(err),
            #[cfg(feature = "alloc")]
            Self::Cancel(err) => Some(err),
            _ => None,
        }
    }
}

/// Why worker teardown was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TeardownError {
    /// The worker id does not exist in this pool.
    InvalidWorker {
        /// Unknown worker id.
        worker: WorkerId,
    },
    /// The worker was already torn down.
    AlreadyTornDown {
        /// Worker id.
        worker: WorkerId,
    },
    /// One or more checked-out IRQ waker handles have not yet been handed back.
    OutstandingWakers {
        /// Worker id.
        worker: WorkerId,
        /// Number of handles still held outside worker context.
        count: usize,
    },
}

impl fmt::Display for TeardownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorker { worker } => write!(f, "unknown {worker}"),
            Self::AlreadyTornDown { worker } => write!(f, "{worker} is already torn down"),
            Self::OutstandingWakers { worker, count } => write!(
                f,
                "cannot tear down {worker} with {count} outstanding IRQ waker handle(s)"
            ),
        }
    }
}

impl core::error::Error for TeardownError {}

/// Summary returned when a worker completes clean teardown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TeardownOutcome {
    /// Worker that was torn down.
    pub worker: WorkerId,
    /// Handed-back IRQ waker handles released in worker context before teardown.
    pub released_returned_wakers: usize,
    /// Internal worker waker-table handles released in worker context before teardown.
    pub released_internal_wakers: usize,
    /// Unconsumed remote wake entries discarded at teardown.
    pub discarded_remote_wakes: usize,
}

/// Per-worker counters for diagnostics and deterministic tests.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WorkerStats {
    /// Same-CPU wake notifications applied to this worker.
    pub local_wakes: u64,
    /// Cross-CPU wake notifications accepted into this worker's remote queue.
    pub remote_wakes: u64,
    /// Cross-CPU wake attempts rejected because the remote queue was full.
    pub remote_queue_full: u64,
    /// Remote queue entries drained in worker context.
    pub remote_drained: u64,
    /// Remote entries applied to live tasks.
    pub remote_applied: u64,
    /// Remote entries discarded because the target task was stale or settled.
    pub remote_stale: u64,
    /// Cross-CPU wakeup IPIs requested for this worker's pinned CPU.
    pub ipis_requested: u64,
    /// Local timer expiries that woke this worker.
    pub timer_wakes: u64,
    /// Worker sleep preparations that aborted because work arrived first.
    pub sleep_aborts: u64,
    /// Successful entries into [`WorkerState::Sleeping`].
    pub sleeps: u64,
    /// Worker poll cycles executed.
    pub worker_polls: u64,
    /// Waker handles released in worker context through `Executor::release_waker`.
    pub wakers_released: u64,
}

/// One queued cross-CPU wake entry stored in a worker's preallocated remote ring.
///
/// This type is `Copy` and has no destructor (`!core::mem::needs_drop`), so
/// enqueuing on a remote CPU or IRQ path never allocates and never runs a drop
/// hook.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoteWakeEntry {
    /// CPU that initiated the cross-CPU wake.
    pub from_cpu: CpuId,
    /// Target task owned by the destination worker.
    pub task: TaskId,
    /// Notification kind (wake or cancel).
    pub kind: WakeKind,
}

/// Atomic sequence tracker observing waker release and notifier teardown order.
///
/// Uses only `core::sync::atomic` primitives so teardown ordering can be
/// verified in `no_std` code without locks or `std`.
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct LifecycleTracker {
    seq: AtomicU64,
    wakers_released: AtomicU64,
    last_waker_release_seq: AtomicU64,
    all_waker_releases_in_worker: AtomicBool,
    notifier_drops: AtomicU64,
    notifier_drop_seq: AtomicU64,
    notifier_drop_in_worker: AtomicBool,
    in_worker_context: AtomicBool,
}

#[cfg(feature = "alloc")]
impl Default for LifecycleTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc")]
impl LifecycleTracker {
    /// Creates a fresh lifecycle tracker with zero recorded events.
    pub const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            wakers_released: AtomicU64::new(0),
            last_waker_release_seq: AtomicU64::new(0),
            all_waker_releases_in_worker: AtomicBool::new(true),
            notifier_drops: AtomicU64::new(0),
            notifier_drop_seq: AtomicU64::new(0),
            notifier_drop_in_worker: AtomicBool::new(false),
            in_worker_context: AtomicBool::new(false),
        }
    }

    /// Number of waker handles released in worker context.
    pub fn wakers_released(&self) -> u64 {
        self.wakers_released.load(Ordering::SeqCst)
    }

    /// Sequence number of the last waker release (`0` if none yet).
    pub fn last_waker_release_seq(&self) -> u64 {
        self.last_waker_release_seq.load(Ordering::SeqCst)
    }

    /// Whether every recorded waker release occurred in worker context.
    pub fn all_waker_releases_in_worker(&self) -> bool {
        self.all_waker_releases_in_worker.load(Ordering::SeqCst)
    }

    /// Number of times the worker's `Notify` implementation dropped.
    pub fn notifier_drops(&self) -> u64 {
        self.notifier_drops.load(Ordering::SeqCst)
    }

    /// Sequence number of the `Notify` drop (`0` if not yet dropped).
    pub fn notifier_drop_seq(&self) -> u64 {
        self.notifier_drop_seq.load(Ordering::SeqCst)
    }

    /// Whether the worker's `Notify` implementation dropped in worker context.
    pub fn notifier_dropped_in_worker(&self) -> bool {
        self.notifier_drop_in_worker.load(Ordering::SeqCst)
    }

    fn enter_worker(&self) -> WorkerContextGuard<'_> {
        let prev = self.in_worker_context.swap(true, Ordering::SeqCst);
        WorkerContextGuard {
            tracker: self,
            prev,
        }
    }

    fn record_waker_release(&self) {
        if !self.in_worker_context.load(Ordering::SeqCst) {
            self.all_waker_releases_in_worker
                .store(false, Ordering::SeqCst);
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.wakers_released.fetch_add(1, Ordering::SeqCst);
        self.last_waker_release_seq.store(seq, Ordering::SeqCst);
    }

    fn record_notifier_drop(&self) {
        let in_worker = self.in_worker_context.load(Ordering::SeqCst);
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.notifier_drops.fetch_add(1, Ordering::SeqCst);
        self.notifier_drop_seq.store(seq, Ordering::SeqCst);
        self.notifier_drop_in_worker
            .store(in_worker, Ordering::SeqCst);
    }
}

/// Restores `PinnedWorker::state` from `Polling` back to `Runnable` even if a
/// task body panics during `Executor::poll`.
#[cfg(feature = "alloc")]
struct PollingStateGuard<'a> {
    worker: &'a mut PinnedWorker,
}

#[cfg(feature = "alloc")]
impl Drop for PollingStateGuard<'_> {
    fn drop(&mut self) {
        if self.worker.state == WorkerState::Polling {
            self.worker.state = WorkerState::Runnable;
        }
    }
}

/// Restores `LifecycleTracker::in_worker_context` even if a task body unwinds.
#[cfg(feature = "alloc")]
struct WorkerContextGuard<'a> {
    tracker: &'a LifecycleTracker,
    prev: bool,
}

#[cfg(feature = "alloc")]
impl Drop for WorkerContextGuard<'_> {
    fn drop(&mut self) {
        self.tracker
            .in_worker_context
            .store(self.prev, Ordering::SeqCst);
    }
}

/// Bounded, preallocated FIFO ring for cross-CPU wake notifications.
///
/// Storage is allocated once in [`Self::new`]. Pushing and popping never
/// allocate, never grow, and never run destructors (`RemoteWakeEntry` is
/// `Copy`).
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct RemoteWakeQueue {
    slots: Box<[Option<RemoteWakeEntry>]>,
    head: usize,
    len: usize,
}

#[cfg(feature = "alloc")]
impl RemoteWakeQueue {
    /// Creates a preallocated queue of exact `capacity`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerConfigError::ZeroRemoteQueueCapacity`] if `capacity == 0`.
    pub fn new(capacity: usize) -> Result<Self, WorkerConfigError> {
        if capacity == 0 {
            return Err(WorkerConfigError::ZeroRemoteQueueCapacity);
        }
        Ok(Self {
            slots: vec![None; capacity].into_boxed_slice(),
            head: 0,
            len: 0,
        })
    }

    /// Returns the fixed capacity of the queue.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Returns the number of queued entries.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns whether no remote wakes are queued.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns whether the queue is at capacity.
    pub fn is_full(&self) -> bool {
        self.len == self.slots.len()
    }

    /// Enqueues `entry` without allocating or dropping, returning `Err(entry)` if full.
    ///
    /// # Errors
    ///
    /// Returns `Err(entry)` when the queue is full.
    pub fn push(&mut self, entry: RemoteWakeEntry) -> Result<(), RemoteWakeEntry> {
        if self.len == self.slots.len() {
            return Err(entry);
        }
        let tail = (self.head + self.len) % self.slots.len();
        self.slots[tail] = Some(entry);
        self.len += 1;
        Ok(())
    }

    /// Pops the oldest queued remote wake entry.
    pub fn pop(&mut self) -> Option<RemoteWakeEntry> {
        if self.len == 0 {
            return None;
        }
        let entry = self.slots[self.head].take();
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        entry
    }
}

/// Bounded preallocated ring holding handed-back IRQ [`Waker`] handles until
/// worker context releases them through [`Executor::release_waker`].
#[cfg(feature = "alloc")]
struct WakerReturnQueue {
    slots: Box<[Option<Waker>]>,
    head: usize,
    len: usize,
}

#[cfg(feature = "alloc")]
impl WakerReturnQueue {
    fn new(capacity: usize) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        slots.resize_with(capacity, || None);
        Self {
            slots: slots.into_boxed_slice(),
            head: 0,
            len: 0,
        }
    }

    fn capacity(&self) -> usize {
        self.slots.len()
    }

    fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, waker: Waker) -> Result<(), Waker> {
        if self.len == self.slots.len() {
            return Err(waker);
        }
        let tail = (self.head + self.len) % self.slots.len();
        debug_assert!(self.slots[tail].is_none());
        self.slots[tail] = Some(waker);
        self.len += 1;
        Ok(())
    }

    fn pop(&mut self) -> Option<Waker> {
        if self.len == 0 {
            return None;
        }
        let waker = self.slots[self.head].take();
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        waker
    }
}

/// Move-only waker registration checked out for an IRQ or completion path.
///
/// IRQ code borrows `&IrqWaker` to signal wakes and returns ownership via
/// [`WorkerPool::hand_back_irq_waker`] without dropping the handle in IRQ
/// context.
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct IrqWaker {
    pool_id: u64,
    worker: WorkerId,
    cpu: CpuId,
    waker: Waker,
}

#[cfg(feature = "alloc")]
impl IrqWaker {
    /// Returns the owning worker id.
    pub fn worker(&self) -> WorkerId {
        self.worker
    }

    /// Returns the immutable pinned CPU of the owning worker.
    pub fn cpu(&self) -> CpuId {
        self.cpu
    }

    /// Returns the task id this handle targets.
    pub fn task(&self) -> WorkerTaskId {
        WorkerTaskId::new(self.worker, self.waker.id())
    }

    /// Returns whether the underlying task occupancy is already stale.
    pub fn is_stale(&self) -> bool {
        self.waker.is_stale()
    }
}

/// Result of draining a worker's bounded remote wake queue in worker context.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DrainOutcome {
    /// Total entries popped from the remote queue.
    pub drained: usize,
    /// Distinct live tasks woken into the worker's ready set, in FIFO order.
    pub tasks_to_poll: Vec<TaskId>,
    /// Live remote cancel requests forwarded to the executor channel.
    pub cancelled: usize,
    /// Stale or settled entries ignored harmlessly.
    pub stale: usize,
}

/// Result of one worker poll step (remote drain + executor poll + waker release).
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerPollOutcome {
    /// Remote wakes drained into the worker's ready set before polling.
    pub remote: DrainOutcome,
    /// Outcome of [`Executor::poll`].
    pub poll: PollOutcome,
    /// Waker handles released in worker context during this poll step.
    pub released_wakers: usize,
    /// Earliest remaining sleeping deadline on this worker.
    pub next_deadline: Option<u64>,
    /// Whether the worker still has schedulable work after this poll step.
    pub schedulable: bool,
}

/// Shared atomic sleep-latch state observed by both `PinnedWorker` and its
/// `Executor`'s [`Notify`] adapter.
#[cfg(feature = "alloc")]
struct LatchState {
    signaled: AtomicBool,
    sleeping_or_arming: AtomicBool,
    notifications: AtomicU64,
}

#[cfg(feature = "alloc")]
impl LatchState {
    fn new() -> Self {
        Self {
            signaled: AtomicBool::new(false),
            sleeping_or_arming: AtomicBool::new(false),
            notifications: AtomicU64::new(0),
        }
    }

    fn arm(&self) {
        self.signaled.store(false, Ordering::SeqCst);
        self.sleeping_or_arming.store(true, Ordering::SeqCst);
    }

    fn disarm(&self) {
        self.sleeping_or_arming.store(false, Ordering::SeqCst);
        self.signaled.store(false, Ordering::SeqCst);
    }

    fn is_signaled(&self) -> bool {
        self.signaled.load(Ordering::SeqCst)
    }

    fn is_armed(&self) -> bool {
        self.sleeping_or_arming.load(Ordering::SeqCst)
    }

    fn notifications(&self) -> u64 {
        self.notifications.load(Ordering::SeqCst)
    }

    fn signal_if_armed(&self) -> bool {
        if self.sleeping_or_arming.load(Ordering::SeqCst) {
            self.signaled.store(true, Ordering::SeqCst);
            self.notifications.fetch_add(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    }
}

/// `Notify` adapter owned exclusively by one `Executor`'s wake channel.
///
/// Keeping ownership inside the executor guarantees its `Drop` runs at the
/// exact moment the executor drops after every waker handle has been released
/// in worker context.
#[cfg(feature = "alloc")]
struct WorkerNotify {
    latch: Arc<LatchState>,
    lifecycle: Arc<LifecycleTracker>,
}

#[cfg(feature = "alloc")]
impl Notify for WorkerNotify {
    fn notify(&self) {
        let _ = self.latch.signal_if_armed();
    }
}

#[cfg(feature = "alloc")]
impl Drop for WorkerNotify {
    fn drop(&mut self) {
        self.lifecycle.record_notifier_drop();
    }
}

/// State owned exclusively by one CPU-pinned worker.
#[cfg(feature = "alloc")]
struct PinnedWorker {
    id: WorkerId,
    cpu: CpuId,
    exec_capacity: usize,
    executor: Option<Executor>,
    /// Preallocated internal waker table so `wake_local` and `drain_remote`
    /// never allocate or drop handles.
    wakers: Box<[Option<Waker>]>,
    /// Bounded preallocated remote wake queue.
    remote_queue: RemoteWakeQueue,
    /// Bounded preallocated queue holding IRQ wakers handed back for worker release.
    return_queue: WakerReturnQueue,
    /// Count of checked-out `IrqWaker` handles not yet handed back.
    outstanding_irq_wakers: usize,
    /// Shared sleep/wake latch connected to `Executor`'s `Notify`.
    latch: Arc<LatchState>,
    /// Atomic lifecycle tracker for verifying worker-context release order.
    lifecycle: Arc<LifecycleTracker>,
    /// Whether a cross-CPU wakeup IPI is pending delivery on `cpu`.
    pending_ipi: bool,
    state: WorkerState,
    stats: WorkerStats,
}

#[cfg(feature = "alloc")]
impl PinnedWorker {
    fn new(
        id: WorkerId,
        cpu: CpuId,
        clock: Arc<dyn Clock>,
        exec_config: Config,
        remote_queue_capacity: usize,
    ) -> Self {
        let capacity = exec_config.capacity();
        let latch = Arc::new(LatchState::new());
        let lifecycle = Arc::new(LifecycleTracker::new());
        let notifier: Arc<dyn Notify> = Arc::new(WorkerNotify {
            latch: Arc::clone(&latch),
            lifecycle: Arc::clone(&lifecycle),
        });
        let executor = Executor::with_notifier(clock, exec_config, notifier);
        let mut wakers = Vec::with_capacity(capacity);
        wakers.resize_with(capacity, || None);
        let remote_queue = RemoteWakeQueue::new(remote_queue_capacity)
            .expect("WorkerConfig guarantees remote_queue_capacity >= 1");
        Self {
            id,
            cpu,
            exec_capacity: capacity,
            executor: Some(executor),
            wakers: wakers.into_boxed_slice(),
            remote_queue,
            return_queue: WakerReturnQueue::new(capacity),
            outstanding_irq_wakers: 0,
            latch,
            lifecycle,
            pending_ipi: false,
            state: WorkerState::Runnable,
            stats: WorkerStats::default(),
        }
    }

    fn release_waker_in_worker(
        exec: &mut Executor,
        lifecycle: &LifecycleTracker,
        stats: &mut WorkerStats,
        waker: Waker,
    ) {
        let _guard = lifecycle.enter_worker();
        exec.release_waker(waker);
        lifecycle.record_waker_release();
        stats.wakers_released += 1;
    }

    fn release_slot_waker(&mut self, task: TaskId) -> bool {
        let Some(exec) = self.executor.as_mut() else {
            return false;
        };
        let Some(waker) = self
            .wakers
            .get_mut(task.index())
            .and_then(|slot| slot.take_if(|waker| waker.id() == task || waker.is_stale()))
        else {
            return false;
        };
        Self::release_waker_in_worker(exec, &self.lifecycle, &mut self.stats, waker);
        true
    }

    fn release_returned(&mut self) -> usize {
        let Some(exec) = self.executor.as_mut() else {
            return 0;
        };
        let mut count = 0;
        while let Some(waker) = self.return_queue.pop() {
            Self::release_waker_in_worker(exec, &self.lifecycle, &mut self.stats, waker);
            count += 1;
        }
        count
    }

    fn release_stale_internal_wakers(&mut self) -> usize {
        let Some(exec) = self.executor.as_mut() else {
            return 0;
        };
        let mut count = 0;
        for slot in self.wakers.iter_mut() {
            let stale = slot.as_ref().is_some_and(Waker::is_stale);
            if stale && let Some(waker) = slot.take() {
                Self::release_waker_in_worker(exec, &self.lifecycle, &mut self.stats, waker);
                count += 1;
            }
        }
        count
    }

    fn teardown_in_worker(&mut self) -> TeardownOutcome {
        let _guard = self.lifecycle.enter_worker();
        let mut released_returned_wakers = 0;
        let mut released_internal_wakers = 0;
        if let Some(exec) = self.executor.as_mut() {
            while let Some(waker) = self.return_queue.pop() {
                exec.release_waker(waker);
                self.lifecycle.record_waker_release();
                self.stats.wakers_released += 1;
                released_returned_wakers += 1;
            }
            for slot in self.wakers.iter_mut() {
                if let Some(waker) = slot.take() {
                    exec.release_waker(waker);
                    self.lifecycle.record_waker_release();
                    self.stats.wakers_released += 1;
                    released_internal_wakers += 1;
                }
            }
        }
        let mut discarded_remote_wakes = 0;
        while self.remote_queue.pop().is_some() {
            discarded_remote_wakes += 1;
        }
        self.latch.disarm();
        self.pending_ipi = false;
        // Mark the worker torn down before dropping the executor so a
        // panicking task destructor cannot leave `executor == None` with a
        // live `WorkerState`. All wakers are now released; dropping the
        // executor drops its channel and `WorkerNotify` inside this
        // worker-context guard.
        let executor = self.executor.take();
        self.state = WorkerState::TornDown;
        drop(executor);
        TeardownOutcome {
            worker: self.id,
            released_returned_wakers,
            released_internal_wakers,
            discarded_remote_wakes,
        }
    }
}

/// CPU-pinned pool of executor workers with immutable worker-to-CPU bindings.
#[cfg(feature = "alloc")]
pub struct WorkerPool {
    pool_id: u64,
    config: WorkerConfig,
    /// Immutable worker->CPU mapping established at construction.
    pin_map: Box<[CpuId]>,
    workers: Vec<PinnedWorker>,
    clock: Arc<dyn Clock>,
}

#[cfg(feature = "alloc")]
impl WorkerPool {
    /// Creates a CPU-pinned worker pool with `worker_config.worker_count()`
    /// workers pinned immutably to `CpuId(0)..CpuId(worker_count)`.
    pub fn new(clock: Arc<dyn Clock>, worker_config: WorkerConfig, exec_config: Config) -> Self {
        let count = worker_config.worker_count();
        let remote_cap = worker_config.remote_queue_capacity();
        let mut pin_map = Vec::with_capacity(count);
        let mut workers = Vec::with_capacity(count);
        for index in 0..count {
            let worker_id = WorkerId::new(index as u32);
            let cpu_id = CpuId::new(index as u32);
            pin_map.push(cpu_id);
            workers.push(PinnedWorker::new(
                worker_id,
                cpu_id,
                Arc::clone(&clock),
                exec_config,
                remote_cap,
            ));
        }
        Self {
            pool_id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            config: worker_config,
            pin_map: pin_map.into_boxed_slice(),
            workers,
            clock,
        }
    }

    /// Returns the validated worker configuration.
    pub fn config(&self) -> WorkerConfig {
        self.config
    }

    /// Returns the active number of CPU-pinned workers.
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Returns the immutable pinned CPU for `worker`, if `worker` exists.
    pub fn worker_cpu(&self, worker: WorkerId) -> Option<CpuId> {
        self.pin_map.get(worker.index()).copied()
    }

    /// Returns the worker pinned to `cpu`, if any.
    pub fn cpu_worker(&self, cpu: CpuId) -> Option<WorkerId> {
        self.pin_map
            .iter()
            .position(|&pinned| pinned == cpu)
            .map(|index| WorkerId::new(index as u32))
    }

    /// Returns the current scheduling/lifecycle state of `worker`.
    pub fn worker_state(&self, worker: WorkerId) -> Option<WorkerState> {
        self.workers.get(worker.index()).map(|w| w.state)
    }

    /// Returns accumulated counters for `worker`.
    pub fn worker_stats(&self, worker: WorkerId) -> Option<WorkerStats> {
        self.workers.get(worker.index()).map(|w| w.stats)
    }

    /// Returns the atomic lifecycle tracker observing waker release and notifier teardown.
    pub fn lifecycle_tracker(&self, worker: WorkerId) -> Option<Arc<LifecycleTracker>> {
        self.workers
            .get(worker.index())
            .map(|w| Arc::clone(&w.lifecycle))
    }

    /// Returns the current number of queued entries in `worker`'s remote queue.
    pub fn remote_queue_len(&self, worker: WorkerId) -> Option<usize> {
        self.workers
            .get(worker.index())
            .map(|w| w.remote_queue.len())
    }

    /// Returns the fixed capacity of `worker`'s remote wake queue.
    pub fn remote_queue_capacity(&self, worker: WorkerId) -> Option<usize> {
        self.workers
            .get(worker.index())
            .map(|w| w.remote_queue.capacity())
    }

    /// Returns whether a cross-CPU wakeup IPI is pending for `worker`'s CPU.
    pub fn has_pending_ipi(&self, worker: WorkerId) -> Option<bool> {
        self.workers.get(worker.index()).map(|w| w.pending_ipi)
    }

    /// Returns the number of checked-out IRQ wakers not yet handed back to `worker`.
    pub fn outstanding_irq_wakers(&self, worker: WorkerId) -> Option<usize> {
        self.workers
            .get(worker.index())
            .map(|w| w.outstanding_irq_wakers)
    }

    /// Returns the earliest sleeping deadline currently tracked by `worker`.
    pub fn next_deadline(&self, worker: WorkerId) -> Option<u64> {
        self.workers
            .get(worker.index())
            .and_then(|w| w.executor.as_ref())
            .and_then(Executor::next_deadline)
    }

    /// Spawns a task owned exclusively by `worker`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] when `worker` is invalid, torn down, or its
    /// executor pool is full.
    pub fn spawn_on(
        &mut self,
        worker: WorkerId,
        body: impl FnMut(&mut TaskCtx<'_>) -> Step + 'static,
    ) -> Result<WorkerTaskId, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        let exec = slot_worker
            .executor
            .as_mut()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        let task_id = exec.spawn(body).map_err(WorkerError::Admission)?;
        let waker = exec.waker(task_id);
        let slot = task_id.index();
        // If a detached task previously self-reaped this slot, release its
        // stale table waker in worker context before installing the new one.
        if let Some(old) = slot_worker.wakers[slot].take() {
            PinnedWorker::release_waker_in_worker(
                exec,
                &slot_worker.lifecycle,
                &mut slot_worker.stats,
                old,
            );
        }
        slot_worker.wakers[slot] = waker;
        Ok(WorkerTaskId::new(worker, task_id))
    }

    /// Returns the current [`TaskState`] of `id`, or `None` if stale or invalid.
    pub fn task_state(&self, id: WorkerTaskId) -> Option<TaskState> {
        self.workers
            .get(id.worker.index())
            .and_then(|w| w.executor.as_ref())
            .and_then(|exec| exec.state(id.task))
    }

    /// Cancels `id` on `worker`, rejecting cross-worker ownership mismatches.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::WrongWorker`] if `id` belongs to another worker,
    /// or [`WorkerError::Cancel`] if the task is stale or settled.
    pub fn cancel_on(&mut self, worker: WorkerId, id: WorkerTaskId) -> Result<(), WorkerError> {
        if id.worker != worker {
            return Err(WorkerError::WrongWorker {
                expected: id.worker,
                actual: worker,
            });
        }
        let slot_worker = self.live_worker_mut(worker)?;
        let exec = slot_worker
            .executor
            .as_mut()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        exec.cancel(id.task).map_err(WorkerError::Cancel)?;
        let settled = exec.state(id.task).is_none_or(TaskState::is_terminal);
        if settled {
            slot_worker.release_slot_waker(id.task);
        }
        Ok(())
    }

    /// Reaps `id` on `worker`, rejecting cross-worker ownership mismatches.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::WrongWorker`] if `id` belongs to another worker.
    pub fn join_on(
        &mut self,
        worker: WorkerId,
        id: WorkerTaskId,
    ) -> Result<Option<JoinOutcome>, WorkerError> {
        if id.worker != worker {
            return Err(WorkerError::WrongWorker {
                expected: id.worker,
                actual: worker,
            });
        }
        let slot_worker = self.live_worker_mut(worker)?;
        let exec = slot_worker
            .executor
            .as_mut()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        let outcome = exec.join(id.task);
        if outcome.is_some() {
            slot_worker.release_slot_waker(id.task);
        }
        Ok(outcome)
    }

    /// Releases join interest in `id` on `worker`, rejecting cross-worker
    /// ownership mismatches.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::WrongWorker`] if `id` belongs to another worker.
    pub fn drop_interest_on(
        &mut self,
        worker: WorkerId,
        id: WorkerTaskId,
    ) -> Result<(), WorkerError> {
        if id.worker != worker {
            return Err(WorkerError::WrongWorker {
                expected: id.worker,
                actual: worker,
            });
        }
        let slot_worker = self.live_worker_mut(worker)?;
        let exec = slot_worker
            .executor
            .as_mut()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        exec.drop_interest(id.task);
        if exec.state(id.task).is_none() {
            slot_worker.release_slot_waker(id.task);
        }
        Ok(())
    }

    /// Checks out a move-only [`IrqWaker`] handle for `id` in worker context.
    ///
    /// Reserves one preallocated slot in the owning worker's return queue so
    /// [`Self::hand_back_irq_waker`] can later return the handle from IRQ
    /// context without allocating or dropping it.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if the worker is invalid/torn down, the task is
    /// not live, or the preallocated return capacity is full.
    pub fn checkout_irq_waker(&mut self, id: WorkerTaskId) -> Result<IrqWaker, WorkerError> {
        let worker_id = id.worker;
        let pool_id = self.pool_id;
        let slot_worker = self.live_worker_mut(worker_id)?;
        let reserved = slot_worker.outstanding_irq_wakers + slot_worker.return_queue.len();
        if reserved >= slot_worker.return_queue.capacity() {
            return Err(WorkerError::WakerTableFull {
                worker: worker_id,
                capacity: slot_worker.return_queue.capacity(),
            });
        }
        let exec = slot_worker
            .executor
            .as_ref()
            .ok_or(WorkerError::WorkerTornDown { worker: worker_id })?;
        let Some(waker) = exec.waker(id.task) else {
            return Err(WorkerError::TaskNotLive { task: id });
        };
        slot_worker.outstanding_irq_wakers += 1;
        Ok(IrqWaker {
            pool_id,
            worker: worker_id,
            cpu: slot_worker.cpu,
            waker,
        })
    }

    /// Wakes the task named by `handle` from `from_cpu` without allocating or
    /// dropping the handle.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError`] on wrong pool, offline CPU, torn-down worker, or
    /// full remote queue.
    pub fn wake_with_irq_handle(
        &mut self,
        from_cpu: CpuId,
        handle: &IrqWaker,
    ) -> Result<WakeOutcome, WakeError> {
        if handle.pool_id != self.pool_id {
            return Err(WakeError::WrongPool);
        }
        self.check_online_cpu(from_cpu)?;
        let worker_id = handle.worker;
        let slot_worker = self
            .workers
            .get(worker_id.index())
            .ok_or(WakeError::InvalidWorker { worker: worker_id })?;
        if slot_worker.state == WorkerState::TornDown {
            return Err(WakeError::WorkerTornDown { worker: worker_id });
        }
        if handle.is_stale() {
            return Ok(WakeOutcome::Stale);
        }
        let id = handle.task();
        if from_cpu == handle.cpu {
            self.notify_local_inner(from_cpu, id, WakeKind::Wake, Some(&handle.waker))
        } else {
            self.notify_remote_inner(from_cpu, id, WakeKind::Wake)
        }
    }

    /// Hands a checked-out [`IrqWaker`] back to its owning worker's
    /// preallocated return queue without allocating or dropping it.
    ///
    /// # Errors
    ///
    /// Returns `(WorkerError, handle)` without dropping `handle` if the handle
    /// does not belong to this pool or its worker is invalid or torn down.
    pub fn hand_back_irq_waker(&mut self, handle: IrqWaker) -> Result<(), (WorkerError, IrqWaker)> {
        if handle.pool_id != self.pool_id {
            return Err((WorkerError::WrongPool, handle));
        }
        let worker_id = handle.worker;
        let Some(slot_worker) = self.workers.get_mut(worker_id.index()) else {
            return Err((WorkerError::InvalidWorker { worker: worker_id }, handle));
        };
        if slot_worker.state == WorkerState::TornDown {
            return Err((WorkerError::WorkerTornDown { worker: worker_id }, handle));
        }
        let IrqWaker {
            pool_id,
            worker,
            cpu,
            waker,
        } = handle;
        match slot_worker.return_queue.push(waker) {
            Ok(()) => {
                slot_worker.outstanding_irq_wakers =
                    slot_worker.outstanding_irq_wakers.saturating_sub(1);
                Ok(())
            }
            Err(waker) => Err((
                WorkerError::WakerTableFull {
                    worker: worker_id,
                    capacity: slot_worker.return_queue.capacity(),
                },
                IrqWaker {
                    pool_id,
                    worker,
                    cpu,
                    waker,
                },
            )),
        }
    }

    /// Releases all handed-back IRQ waker handles in worker context via
    /// [`Executor::release_waker`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid or torn down.
    pub fn release_returned_wakers(&mut self, worker: WorkerId) -> Result<usize, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        Ok(slot_worker.release_returned())
    }

    /// Routes a same-CPU wake notification without allocating or dropping.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError`] if `caller_cpu` is not the owning worker's pinned
    /// CPU, the worker is invalid/torn down, or the task index is out of range.
    pub fn wake_local(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
    ) -> Result<WakeOutcome, WakeError> {
        self.notify_local_inner(caller_cpu, id, WakeKind::Wake, None)
    }

    /// Routes a same-CPU cancel notification without allocating or dropping.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError`] if `caller_cpu` is not the owning worker's pinned
    /// CPU, the worker is invalid/torn down, or the task index is out of range.
    pub fn cancel_local(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
    ) -> Result<WakeOutcome, WakeError> {
        self.notify_local_inner(caller_cpu, id, WakeKind::Cancel, None)
    }

    /// Routes a cross-CPU wake notification into the owning worker's bounded
    /// preallocated remote queue without allocating or dropping.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError::RemoteQueueFull`] when the remote queue is full,
    /// [`WakeError::LocalCpuOnRemotePath`] if `caller_cpu` is the worker's own
    /// CPU, or other [`WakeError`] variants for invalid inputs.
    pub fn wake_remote(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
    ) -> Result<WakeOutcome, WakeError> {
        self.notify_remote_inner(caller_cpu, id, WakeKind::Wake)
    }

    /// Routes a cross-CPU cancel notification into the owning worker's bounded
    /// preallocated remote queue without allocating or dropping.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError::RemoteQueueFull`] when the remote queue is full,
    /// [`WakeError::LocalCpuOnRemotePath`] if `caller_cpu` is the worker's own
    /// CPU, or other [`WakeError`] variants for invalid inputs.
    pub fn cancel_remote(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
    ) -> Result<WakeOutcome, WakeError> {
        self.notify_remote_inner(caller_cpu, id, WakeKind::Cancel)
    }

    /// Routes a wake from `caller_cpu`, dispatching to [`Self::wake_local`] on
    /// the owning CPU or [`Self::wake_remote`] across CPUs.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError`] for invalid worker/CPU/task or full remote queue.
    pub fn wake_from_cpu(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
    ) -> Result<WakeOutcome, WakeError> {
        self.check_online_cpu(caller_cpu)?;
        let owner_cpu = self
            .worker_cpu(id.worker)
            .ok_or(WakeError::InvalidWorker { worker: id.worker })?;
        if caller_cpu == owner_cpu {
            self.wake_local(caller_cpu, id)
        } else {
            self.wake_remote(caller_cpu, id)
        }
    }

    /// Delivers a pending cross-CPU wakeup IPI on `worker`'s pinned CPU,
    /// returning `true` when an IPI was pending.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid or torn down.
    pub fn deliver_ipi(&mut self, worker: WorkerId) -> Result<bool, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        if !slot_worker.pending_ipi {
            return Ok(false);
        }
        slot_worker.pending_ipi = false;
        if matches!(slot_worker.state, WorkerState::Sleeping { .. }) {
            slot_worker.latch.disarm();
            slot_worker.state = WorkerState::Runnable;
        }
        Ok(true)
    }

    /// Signals a local one-shot timer expiry for `worker` when its armed
    /// deadline is due at `clock.now()`, using the same wake latch as local and
    /// remote wakes.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid or torn down.
    pub fn notify_timer_expiry(&mut self, worker: WorkerId) -> Result<bool, WorkerError> {
        let now = self.clock.now();
        let slot_worker = self.live_worker_mut(worker)?;
        let armed_deadline = match slot_worker.state {
            WorkerState::Sleeping { next_deadline }
            | WorkerState::ArmedToSleep { next_deadline } => next_deadline,
            _ => None,
        };
        let Some(deadline) = armed_deadline else {
            return Ok(false);
        };
        if now < deadline {
            return Ok(false);
        }
        let _ = slot_worker.latch.signal_if_armed();
        slot_worker.stats.timer_wakes += 1;
        match &mut slot_worker.state {
            WorkerState::Sleeping { .. } => {
                slot_worker.latch.disarm();
                slot_worker.pending_ipi = false;
                slot_worker.state = WorkerState::Runnable;
            }
            WorkerState::ArmedToSleep { next_deadline } => {
                // Consume the one-shot deadline while keeping the wake latch
                // signalled so `enter_sleep` aborts cleanly without double-firing.
                *next_deadline = None;
            }
            _ => {}
        }
        Ok(true)
    }

    /// Transitions a [`WorkerState::Sleeping`] worker back to
    /// [`WorkerState::Runnable`] when its wake latch, remote queue, or executor
    /// has pending work.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid or torn down.
    pub fn acknowledge_wake(&mut self, worker: WorkerId) -> Result<bool, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        if !matches!(slot_worker.state, WorkerState::Sleeping { .. }) {
            return Ok(false);
        }
        let exec = slot_worker
            .executor
            .as_ref()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        if slot_worker.latch.is_signaled()
            || !slot_worker.remote_queue.is_empty()
            || exec.schedulable()
        {
            slot_worker.latch.disarm();
            slot_worker.pending_ipi = false;
            slot_worker.state = WorkerState::Runnable;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Drains `worker`'s bounded remote wake queue in worker context, moving
    /// live wakes into the worker's ready set and returning the woken tasks.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid, torn down, or not in
    /// active worker context (`Runnable` or `Polling`).
    pub fn drain_remote(&mut self, worker: WorkerId) -> Result<DrainOutcome, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        if !matches!(
            slot_worker.state,
            WorkerState::Runnable | WorkerState::Polling
        ) {
            return Err(WorkerError::InvalidState {
                worker,
                state: slot_worker.state,
            });
        }
        let mut outcome = DrainOutcome::default();
        while let Some(entry) = slot_worker.remote_queue.pop() {
            outcome.drained += 1;
            slot_worker.stats.remote_drained += 1;
            let live_waker = slot_worker
                .wakers
                .get(entry.task.index())
                .and_then(Option::as_ref)
                .filter(|w| w.id() == entry.task && !w.is_stale());
            if let Some(waker) = live_waker {
                match entry.kind {
                    WakeKind::Wake => {
                        waker.wake_by_ref();
                        if !outcome.tasks_to_poll.contains(&entry.task) {
                            outcome.tasks_to_poll.push(entry.task);
                        }
                    }
                    WakeKind::Cancel => {
                        waker.cancel();
                        outcome.cancelled += 1;
                    }
                }
                slot_worker.stats.remote_applied += 1;
            } else {
                outcome.stale += 1;
                slot_worker.stats.remote_stale += 1;
            }
        }
        Ok(outcome)
    }

    /// Runs one worker poll step in worker context: drains remote wakes, polls
    /// the worker's [`Executor`], and releases settled/returned waker handles.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid, torn down, or not runnable.
    pub fn poll_worker(&mut self, worker: WorkerId) -> Result<WorkerPollOutcome, WorkerError> {
        {
            let slot_worker = self.live_worker_mut(worker)?;
            if slot_worker.state != WorkerState::Runnable {
                return Err(WorkerError::InvalidState {
                    worker,
                    state: slot_worker.state,
                });
            }
            slot_worker.state = WorkerState::Polling;
        }
        let remote = self.drain_remote(worker)?;
        let slot_worker = self.live_worker_mut(worker)?;
        let mut released_wakers = slot_worker.release_returned();
        let (poll, settled_changed, next_deadline, exec_schedulable) = {
            let state_guard = PollingStateGuard {
                worker: slot_worker,
            };
            let w = &mut *state_guard.worker;
            let _ctx_guard = w.lifecycle.enter_worker();
            let exec = w
                .executor
                .as_mut()
                .ok_or(WorkerError::WorkerTornDown { worker })?;
            let before_settled = exec.stats().completed + exec.stats().cancelled;
            let poll = exec.poll();
            let after_settled = exec.stats().completed + exec.stats().cancelled;
            (
                poll,
                after_settled != before_settled,
                exec.next_deadline(),
                exec.schedulable(),
            )
        };
        if settled_changed {
            released_wakers += slot_worker.release_stale_internal_wakers();
        }
        slot_worker.stats.worker_polls += 1;
        let schedulable = exec_schedulable || !slot_worker.remote_queue.is_empty();
        Ok(WorkerPollOutcome {
            remote,
            poll,
            released_wakers,
            next_deadline,
            schedulable,
        })
    }

    /// Runs the atomic empty-queue check and sleep-latch arming handshake.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid, torn down, or not runnable.
    pub fn prepare_sleep(&mut self, worker: WorkerId) -> Result<SleepDecision, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        if slot_worker.state != WorkerState::Runnable {
            return Err(WorkerError::InvalidState {
                worker,
                state: slot_worker.state,
            });
        }
        // Step 1: arm the worker latch before checking either queue.
        slot_worker.latch.arm();
        // Step 2: check the bounded remote wake queue.
        if !slot_worker.remote_queue.is_empty() {
            slot_worker.latch.disarm();
            slot_worker.stats.sleep_aborts += 1;
            return Ok(SleepDecision::StayAwake);
        }
        // Step 3: arm the executor's channel latch and recheck ready tasks,
        // bitmap hints, in-flight producers, and due deadlines.
        let exec = slot_worker
            .executor
            .as_ref()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        if !exec.prepare_sleep() {
            slot_worker.latch.disarm();
            slot_worker.stats.sleep_aborts += 1;
            return Ok(SleepDecision::StayAwake);
        }
        // Step 4: final recheck covers any remote wake or notification landing
        // between step 2 and step 3.
        if !slot_worker.remote_queue.is_empty() || slot_worker.latch.is_signaled() {
            slot_worker.latch.disarm();
            slot_worker.stats.sleep_aborts += 1;
            return Ok(SleepDecision::StayAwake);
        }
        let next_deadline = exec.next_deadline();
        slot_worker.state = WorkerState::ArmedToSleep { next_deadline };
        Ok(SleepDecision::Sleep { next_deadline })
    }

    /// Commits sleep after [`Self::prepare_sleep`] returned [`SleepDecision::Sleep`].
    ///
    /// If any local wake, remote wake, or due deadline arrived since
    /// `prepare_sleep`, aborts sleep cleanly and returns
    /// [`EnterSleepOutcome::WokenBeforeSleep`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid, torn down, or not armed.
    pub fn enter_sleep(&mut self, worker: WorkerId) -> Result<EnterSleepOutcome, WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        let WorkerState::ArmedToSleep { next_deadline } = slot_worker.state else {
            return Err(WorkerError::InvalidState {
                worker,
                state: slot_worker.state,
            });
        };
        let exec = slot_worker
            .executor
            .as_ref()
            .ok_or(WorkerError::WorkerTornDown { worker })?;
        if slot_worker.latch.is_signaled()
            || !slot_worker.remote_queue.is_empty()
            || exec.schedulable()
        {
            slot_worker.latch.disarm();
            slot_worker.pending_ipi = false;
            slot_worker.state = WorkerState::Runnable;
            slot_worker.stats.sleep_aborts += 1;
            return Ok(EnterSleepOutcome::WokenBeforeSleep);
        }
        slot_worker.state = WorkerState::Sleeping { next_deadline };
        slot_worker.stats.sleeps += 1;
        Ok(EnterSleepOutcome::EnteredSleep { next_deadline })
    }

    /// Disarms an [`WorkerState::ArmedToSleep`] worker without entering sleep.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid, torn down, or not armed.
    pub fn cancel_sleep(&mut self, worker: WorkerId) -> Result<(), WorkerError> {
        let slot_worker = self.live_worker_mut(worker)?;
        if !matches!(slot_worker.state, WorkerState::ArmedToSleep { .. }) {
            return Err(WorkerError::InvalidState {
                worker,
                state: slot_worker.state,
            });
        }
        slot_worker.latch.disarm();
        slot_worker.pending_ipi = false;
        slot_worker.state = WorkerState::Runnable;
        Ok(())
    }

    /// Tears down `worker` in worker context, releasing all waker handles
    /// through [`Executor::release_waker`] before dropping the executor.
    ///
    /// # Errors
    ///
    /// Returns [`TeardownError::OutstandingWakers`] if any checked-out
    /// [`IrqWaker`] has not been handed back yet.
    pub fn try_teardown_worker(
        &mut self,
        worker: WorkerId,
    ) -> Result<TeardownOutcome, TeardownError> {
        let slot_worker = self
            .workers
            .get_mut(worker.index())
            .ok_or(TeardownError::InvalidWorker { worker })?;
        if slot_worker.state == WorkerState::TornDown {
            return Err(TeardownError::AlreadyTornDown { worker });
        }
        if slot_worker.outstanding_irq_wakers != 0 {
            return Err(TeardownError::OutstandingWakers {
                worker,
                count: slot_worker.outstanding_irq_wakers,
            });
        }
        Ok(slot_worker.teardown_in_worker())
    }

    /// Tears down every non-torn-down worker in worker context.
    ///
    /// # Errors
    ///
    /// Returns the first [`TeardownError::OutstandingWakers`] encountered
    /// before tearing down any worker (atomic check across the pool).
    pub fn try_teardown_all(&mut self) -> Result<Vec<TeardownOutcome>, TeardownError> {
        for worker in &self.workers {
            if worker.state != WorkerState::TornDown && worker.outstanding_irq_wakers != 0 {
                return Err(TeardownError::OutstandingWakers {
                    worker: worker.id,
                    count: worker.outstanding_irq_wakers,
                });
            }
        }
        let mut outcomes = Vec::new();
        for worker in &mut self.workers {
            if worker.state != WorkerState::TornDown {
                outcomes.push(worker.teardown_in_worker());
            }
        }
        Ok(outcomes)
    }

    fn check_online_cpu(&self, cpu: CpuId) -> Result<(), WakeError> {
        if cpu.index() >= self.config.online_cpus() {
            return Err(WakeError::OfflineCpu { cpu });
        }
        Ok(())
    }

    fn live_worker_mut(&mut self, worker: WorkerId) -> Result<&mut PinnedWorker, WorkerError> {
        let slot_worker = self
            .workers
            .get_mut(worker.index())
            .ok_or(WorkerError::InvalidWorker { worker })?;
        if slot_worker.state == WorkerState::TornDown {
            return Err(WorkerError::WorkerTornDown { worker });
        }
        Ok(slot_worker)
    }

    fn notify_local_inner(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
        kind: WakeKind,
        external_waker: Option<&Waker>,
    ) -> Result<WakeOutcome, WakeError> {
        let worker_id = id.worker;
        let slot_worker = self
            .workers
            .get_mut(worker_id.index())
            .ok_or(WakeError::InvalidWorker { worker: worker_id })?;
        if slot_worker.state == WorkerState::TornDown {
            return Err(WakeError::WorkerTornDown { worker: worker_id });
        }
        if caller_cpu != slot_worker.cpu {
            return Err(WakeError::WrongCpu {
                worker: worker_id,
                expected: slot_worker.cpu,
                actual: caller_cpu,
            });
        }
        if id.task.index() >= slot_worker.exec_capacity {
            return Err(WakeError::InvalidTask {
                worker: worker_id,
                task: id.task,
            });
        }
        let waker = match external_waker {
            Some(w) => {
                if w.id() != id.task || w.is_stale() {
                    return Ok(WakeOutcome::Stale);
                }
                w
            }
            None => match slot_worker.wakers[id.task.index()].as_ref() {
                Some(w) if w.id() == id.task && !w.is_stale() => w,
                _ => return Ok(WakeOutcome::Stale),
            },
        };
        let notifications_before = slot_worker.latch.notifications();
        match kind {
            WakeKind::Wake => waker.wake_by_ref(),
            WakeKind::Cancel => waker.cancel(),
        }
        let notifications_after = slot_worker.latch.notifications();
        slot_worker.stats.local_wakes += 1;

        let mut signalled_worker = notifications_after > notifications_before;
        if matches!(slot_worker.state, WorkerState::Sleeping { .. }) {
            slot_worker.latch.disarm();
            slot_worker.pending_ipi = false;
            slot_worker.state = WorkerState::Runnable;
            signalled_worker = true;
        }
        Ok(WakeOutcome::Accepted {
            route: WakeRoute::Local,
            signalled_worker,
        })
    }

    fn notify_remote_inner(
        &mut self,
        caller_cpu: CpuId,
        id: WorkerTaskId,
        kind: WakeKind,
    ) -> Result<WakeOutcome, WakeError> {
        self.check_online_cpu(caller_cpu)?;
        let worker_id = id.worker;
        let slot_worker = self
            .workers
            .get_mut(worker_id.index())
            .ok_or(WakeError::InvalidWorker { worker: worker_id })?;
        if slot_worker.state == WorkerState::TornDown {
            return Err(WakeError::WorkerTornDown { worker: worker_id });
        }
        if caller_cpu == slot_worker.cpu {
            return Err(WakeError::LocalCpuOnRemotePath {
                worker: worker_id,
                cpu: caller_cpu,
            });
        }
        if id.task.index() >= slot_worker.exec_capacity {
            return Err(WakeError::InvalidTask {
                worker: worker_id,
                task: id.task,
            });
        }
        let entry = RemoteWakeEntry {
            from_cpu: caller_cpu,
            task: id.task,
            kind,
        };
        if slot_worker.remote_queue.push(entry).is_err() {
            slot_worker.stats.remote_queue_full += 1;
            return Err(WakeError::RemoteQueueFull {
                worker: worker_id,
                capacity: slot_worker.remote_queue.capacity(),
            });
        }
        slot_worker.stats.remote_wakes += 1;
        let (ipi_sent, signalled_worker) = if slot_worker.latch.is_armed() {
            let ipi_sent = !core::mem::replace(&mut slot_worker.pending_ipi, true);
            if ipi_sent {
                slot_worker.stats.ipis_requested += 1;
            }
            let signalled = slot_worker.latch.signal_if_armed();
            (ipi_sent, signalled)
        } else {
            (false, false)
        };
        Ok(WakeOutcome::Accepted {
            route: WakeRoute::Remote { ipi_sent },
            signalled_worker,
        })
    }
}

#[cfg(feature = "alloc")]
impl Drop for WorkerPool {
    fn drop(&mut self) {
        for worker in &mut self.workers {
            if worker.state != WorkerState::TornDown {
                worker.teardown_in_worker();
            }
        }
    }
}

/// Snapshot of a simulated CPU's wake/timer state inside [`WorkerSim`].
#[cfg(feature = "alloc")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FakeCpuSnapshot {
    /// CPU id.
    pub cpu: CpuId,
    /// Worker pinned to this CPU, or `None` when `max_workers < online_cpus`.
    pub hosted_worker: Option<WorkerId>,
    /// Whether a cross-CPU wakeup IPI is pending delivery on this CPU.
    pub pending_ipi: bool,
    /// Total cross-CPU wakeup IPIs delivered to this CPU.
    pub ipis_received: u64,
    /// Armed one-shot local timer deadline, if any.
    pub armed_timer_deadline: Option<u64>,
    /// Total timer expiry interrupts delivered on this CPU.
    pub timer_irqs: u64,
    /// Total local completion wakes delivered on this CPU.
    pub local_irqs: u64,
}

/// Outcome of one full simulated worker cycle in [`WorkerSim`].
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerCycleOutcome {
    /// Worker remained asleep because no wake or due timer was pending.
    StillSleeping,
    /// Worker polled its executor and still has work to run.
    Polled(WorkerPollOutcome),
    /// Worker polled (if needed), found no pending work, and entered sleep.
    Slept {
        /// Poll outcome before sleeping.
        poll: WorkerPollOutcome,
        /// Earliest sleeping deadline armed on the CPU's one-shot timer.
        next_deadline: Option<u64>,
    },
    /// Worker armed to sleep, observed a late wake before sleep, and stayed runnable.
    SleepAborted(WorkerPollOutcome),
}

#[cfg(feature = "alloc")]
#[derive(Clone, Copy, Debug)]
struct FakeCpu {
    cpu: CpuId,
    hosted_worker: Option<WorkerId>,
    ipis_received: u64,
    timer_irqs: u64,
    local_irqs: u64,
}

/// Deterministic single-threaded multi-CPU simulation harness for [`WorkerPool`].
#[cfg(feature = "alloc")]
pub struct WorkerSim {
    clock: Arc<FakeClock>,
    pool: WorkerPool,
    cpus: Box<[FakeCpu]>,
}

#[cfg(feature = "alloc")]
impl WorkerSim {
    /// Creates a deterministic simulation harness with a fresh [`FakeClock`].
    pub fn new(worker_config: WorkerConfig, exec_config: Config) -> Self {
        Self::with_clock(Arc::new(FakeClock::new()), worker_config, exec_config)
    }

    /// Creates a deterministic simulation harness backed by an existing [`FakeClock`].
    pub fn with_clock(
        clock: Arc<FakeClock>,
        worker_config: WorkerConfig,
        exec_config: Config,
    ) -> Self {
        let pool = WorkerPool::new(
            Arc::clone(&clock) as Arc<dyn Clock>,
            worker_config,
            exec_config,
        );
        let mut cpus = Vec::with_capacity(worker_config.online_cpus());
        for raw in 0..worker_config.online_cpus() {
            let cpu = CpuId::new(raw as u32);
            cpus.push(FakeCpu {
                cpu,
                hosted_worker: pool.cpu_worker(cpu),
                ipis_received: 0,
                timer_irqs: 0,
                local_irqs: 0,
            });
        }
        Self {
            clock,
            pool,
            cpus: cpus.into_boxed_slice(),
        }
    }

    /// Returns the shared simulation clock.
    pub fn clock(&self) -> &Arc<FakeClock> {
        &self.clock
    }

    /// Returns the underlying [`WorkerPool`].
    pub fn pool(&self) -> &WorkerPool {
        &self.pool
    }

    /// Returns a mutable handle to the underlying [`WorkerPool`].
    pub fn pool_mut(&mut self) -> &mut WorkerPool {
        &mut self.pool
    }

    /// Returns a snapshot of the fake CPU's IPI/timer/IRQ state.
    pub fn cpu_state(&self, cpu: CpuId) -> Option<FakeCpuSnapshot> {
        let fake = self.cpus.get(cpu.index())?;
        let pending_ipi = fake
            .hosted_worker
            .and_then(|w| self.pool.has_pending_ipi(w))
            .unwrap_or(false);
        let armed_timer_deadline =
            fake.hosted_worker
                .and_then(|w| match self.pool.worker_state(w)? {
                    WorkerState::ArmedToSleep { next_deadline }
                    | WorkerState::Sleeping { next_deadline } => next_deadline,
                    _ => None,
                });
        Some(FakeCpuSnapshot {
            cpu: fake.cpu,
            hosted_worker: fake.hosted_worker,
            pending_ipi,
            ipis_received: fake.ipis_received,
            armed_timer_deadline,
            timer_irqs: fake.timer_irqs,
            local_irqs: fake.local_irqs,
        })
    }

    /// Advances the simulation clock by `ns` and fires any due one-shot timers.
    pub fn advance_time(&mut self, ns: u64) -> usize {
        self.clock.advance(ns);
        self.fire_due_timers()
    }

    /// Fires any due one-shot timers on armed or sleeping worker CPUs.
    pub fn fire_due_timers(&mut self) -> usize {
        let mut fired = 0;
        for index in 0..self.pool.worker_count() {
            let worker = WorkerId::new(index as u32);
            if matches!(self.pool.notify_timer_expiry(worker), Ok(true)) {
                if let Some(cpu) = self.pool.worker_cpu(worker) {
                    self.cpus[cpu.index()].timer_irqs += 1;
                }
                fired += 1;
            }
        }
        fired
    }

    /// Delivers pending cross-CPU wakeup IPIs on all fake CPUs.
    pub fn deliver_ipis(&mut self) -> usize {
        let mut delivered = 0;
        for index in 0..self.pool.worker_count() {
            let worker = WorkerId::new(index as u32);
            if matches!(self.pool.deliver_ipi(worker), Ok(true)) {
                if let Some(cpu) = self.pool.worker_cpu(worker) {
                    self.cpus[cpu.index()].ipis_received += 1;
                }
                delivered += 1;
            }
        }
        delivered
    }

    /// Routes a wake from simulated IRQ context on `cpu`.
    ///
    /// # Errors
    ///
    /// Returns [`WakeError`] on invalid CPU/worker/task or saturated remote queue.
    pub fn irq_wake(&mut self, cpu: CpuId, id: WorkerTaskId) -> Result<WakeOutcome, WakeError> {
        let outcome = self.pool.wake_from_cpu(cpu, id)?;
        if matches!(
            outcome,
            WakeOutcome::Accepted {
                route: WakeRoute::Local,
                ..
            }
        ) {
            self.cpus[cpu.index()].local_irqs += 1;
        }
        Ok(outcome)
    }

    /// Runs one deterministic worker cycle (wake if pending -> poll -> sleep handshake).
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError`] if `worker` is invalid or torn down.
    pub fn run_worker_cycle(
        &mut self,
        worker: WorkerId,
    ) -> Result<WorkerCycleOutcome, WorkerError> {
        let cpu = self
            .pool
            .worker_cpu(worker)
            .ok_or(WorkerError::InvalidWorker { worker })?;
        if self.pool.worker_state(worker) == Some(WorkerState::TornDown) {
            return Err(WorkerError::WorkerTornDown { worker });
        }
        if self.pool.deliver_ipi(worker)? {
            self.cpus[cpu.index()].ipis_received += 1;
        }
        if self.pool.notify_timer_expiry(worker)? {
            self.cpus[cpu.index()].timer_irqs += 1;
        }
        let _ = self.pool.acknowledge_wake(worker)?;

        match self.pool.worker_state(worker) {
            Some(WorkerState::Sleeping { .. }) => return Ok(WorkerCycleOutcome::StillSleeping),
            Some(WorkerState::ArmedToSleep { .. }) => match self.pool.enter_sleep(worker)? {
                EnterSleepOutcome::EnteredSleep { next_deadline } => {
                    return Ok(WorkerCycleOutcome::Slept {
                        poll: WorkerPollOutcome::default(),
                        next_deadline,
                    });
                }
                EnterSleepOutcome::WokenBeforeSleep => {}
            },
            Some(WorkerState::TornDown) => return Err(WorkerError::WorkerTornDown { worker }),
            Some(WorkerState::Runnable | WorkerState::Polling) | None => {}
        }

        let poll = self.pool.poll_worker(worker)?;
        if poll.schedulable {
            return Ok(WorkerCycleOutcome::Polled(poll));
        }
        match self.pool.prepare_sleep(worker)? {
            SleepDecision::StayAwake => Ok(WorkerCycleOutcome::SleepAborted(poll)),
            SleepDecision::Sleep { .. } => match self.pool.enter_sleep(worker)? {
                EnterSleepOutcome::WokenBeforeSleep => Ok(WorkerCycleOutcome::SleepAborted(poll)),
                EnterSleepOutcome::EnteredSleep { next_deadline } => {
                    Ok(WorkerCycleOutcome::Slept {
                        poll,
                        next_deadline,
                    })
                }
            },
        }
    }

    /// Deterministically runs all runnable workers (delivering IPIs and due
    /// timers) until quiescent or `max_steps` is reached.
    pub fn run_until_quiescent(&mut self, max_steps: usize) -> usize {
        let mut steps = 0;
        let count = self.pool.worker_count();
        while steps < max_steps {
            let _ = self.deliver_ipis();
            let _ = self.fire_due_timers();
            let mut progressed = false;
            for index in 0..count {
                if steps >= max_steps {
                    break;
                }
                let worker = WorkerId::new(index as u32);
                match self.pool.worker_state(worker) {
                    Some(WorkerState::TornDown) => continue,
                    Some(WorkerState::Sleeping { .. })
                        if !matches!(self.pool.acknowledge_wake(worker), Ok(true)) =>
                    {
                        continue;
                    }
                    _ => {}
                }
                if let Ok(outcome) = self.run_worker_cycle(worker)
                    && !matches!(outcome, WorkerCycleOutcome::StillSleeping)
                {
                    steps += 1;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_config_bounds_count_by_online_cpus_and_max_workers() {
        assert_eq!(
            WorkerConfig::new(0, 4),
            Err(WorkerConfigError::ZeroMaxWorkers)
        );
        assert_eq!(
            WorkerConfig::new(4, 0),
            Err(WorkerConfigError::ZeroOnlineCpus)
        );
        assert_eq!(
            WorkerConfig::new(0, 0),
            Err(WorkerConfigError::ZeroOnlineCpus)
        );

        let single = WorkerConfig::new(1, 1).expect("1x1 config");
        assert_eq!(single.worker_count(), 1);

        let cpu_bounded = WorkerConfig::new(8, 3).expect("cpu bounded");
        assert_eq!(cpu_bounded.worker_count(), 3);
        assert_eq!(cpu_bounded.max_workers(), 8);
        assert_eq!(cpu_bounded.online_cpus(), 3);

        let cfg_bounded = WorkerConfig::new(2, 8).expect("config bounded");
        assert_eq!(cfg_bounded.worker_count(), 2);

        let huge_max = WorkerConfig::new(u32::MAX, 4).expect("huge max");
        assert_eq!(huge_max.worker_count(), 4);

        assert_eq!(
            single.with_remote_queue_capacity(0),
            Err(WorkerConfigError::ZeroRemoteQueueCapacity)
        );
        let custom = single
            .with_remote_queue_capacity(16)
            .expect("custom queue cap");
        assert_eq!(custom.remote_queue_capacity(), 16);
    }

    #[test]
    fn remote_wake_entry_has_no_destructor() {
        assert!(!core::mem::needs_drop::<RemoteWakeEntry>());
    }

    #[test]
    fn ids_and_errors_expose_typed_accessors() {
        let cpu = CpuId::new(3);
        assert_eq!(cpu.as_u32(), 3);
        assert_eq!(cpu.index(), 3);
        let worker = WorkerId::new(1);
        assert_eq!(worker.as_u32(), 1);
        assert_eq!(worker.index(), 1);
        let wtask = WorkerTaskId::new(worker, TaskId::new(4, 9));
        assert_eq!(wtask.worker(), worker);
        assert_eq!(wtask.task(), TaskId::new(4, 9));
    }
}

#[cfg(all(test, feature = "alloc"))]
mod alloc_tests {
    extern crate std;

    use super::*;
    use alloc::rc::Rc;
    use alloc::string::ToString;
    use core::cell::Cell;

    fn exec_cfg(cap: u16, budget: u16) -> Config {
        Config::new(cap, budget).expect("valid exec config")
    }

    #[test]
    fn worker_count_is_independent_of_ring_and_task_count() {
        // 32 logical rings submitting work onto a pool bounded to 2 workers on 4 CPUs.
        let cfg = WorkerConfig::new(2, 4).expect("2 workers on 4 cpus");
        let mut sim = WorkerSim::new(cfg, exec_cfg(16, 16));
        assert_eq!(sim.pool().worker_count(), 2);

        for ring_idx in 0..32u32 {
            let worker = WorkerId::new(ring_idx % 2);
            let id = sim
                .pool_mut()
                .spawn_on(worker, move |_| Step::Done {
                    result: u64::from(ring_idx),
                })
                .expect("admit ring task");
            assert_eq!(id.worker(), worker);
        }
        // Pool worker count remains strictly bounded by config & online CPUs.
        assert_eq!(sim.pool().worker_count(), 2);

        // Worker 0's pool is now saturated (16/16); admitting a 17th fails with typed error.
        assert_eq!(
            sim.pool_mut().spawn_on(WorkerId::new(0), |_| Step::Wait),
            Err(WorkerError::Admission(AdmissionError::PoolFull))
        );
        // Draining all tasks settles them cleanly across both pinned workers.
        sim.run_until_quiescent(16);
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(0)),
            Some(WorkerState::Sleeping {
                next_deadline: None
            })
        );
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(1)),
            Some(WorkerState::Sleeping {
                next_deadline: None
            })
        );
    }

    #[test]
    fn cpu_pinning_is_immutable_and_tasks_are_owned_by_one_worker() {
        let cfg = WorkerConfig::new(2, 4).expect("2 workers on 4 cpus");
        let mut sim = WorkerSim::new(cfg, exec_cfg(8, 4));
        assert_eq!(sim.pool().worker_count(), 2);
        assert_eq!(sim.pool().worker_cpu(WorkerId::new(0)), Some(CpuId::new(0)));
        assert_eq!(sim.pool().worker_cpu(WorkerId::new(1)), Some(CpuId::new(1)));
        assert_eq!(sim.pool().worker_cpu(WorkerId::new(2)), None);
        assert_eq!(sim.pool().cpu_worker(CpuId::new(0)), Some(WorkerId::new(0)));
        assert_eq!(sim.pool().cpu_worker(CpuId::new(1)), Some(WorkerId::new(1)));
        assert_eq!(sim.pool().cpu_worker(CpuId::new(2)), None);
        assert_eq!(sim.pool().cpu_worker(CpuId::new(3)), None);

        let t0 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| Step::Wait)
            .expect("spawn on w0");
        assert_eq!(t0.worker(), WorkerId::new(0));
        assert_eq!(sim.pool().task_state(t0), Some(TaskState::Ready));
        assert_eq!(
            sim.pool_mut().cancel_on(WorkerId::new(1), t0),
            Err(WorkerError::WrongWorker {
                expected: WorkerId::new(0),
                actual: WorkerId::new(1),
            })
        );
        assert_eq!(
            sim.pool_mut().join_on(WorkerId::new(1), t0),
            Err(WorkerError::WrongWorker {
                expected: WorkerId::new(0),
                actual: WorkerId::new(1),
            })
        );
        assert_eq!(
            sim.pool_mut().drop_interest_on(WorkerId::new(1), t0),
            Err(WorkerError::WrongWorker {
                expected: WorkerId::new(0),
                actual: WorkerId::new(1),
            })
        );

        sim.run_worker_cycle(WorkerId::new(0)).expect("cycle w0");
        assert_eq!(sim.pool().worker_cpu(WorkerId::new(0)), Some(CpuId::new(0)));
        assert_eq!(sim.pool().worker_cpu(WorkerId::new(1)), Some(CpuId::new(1)));
        assert_eq!(sim.pool().task_state(t0), Some(TaskState::Waiting));
        sim.pool_mut()
            .cancel_on(WorkerId::new(0), t0)
            .expect("owner cancels");
        assert_eq!(
            sim.pool_mut().join_on(WorkerId::new(0), t0).expect("join"),
            Some(JoinOutcome::Cancelled)
        );
    }

    #[test]
    fn local_and_remote_wake_routing_follow_distinct_paths() {
        let cfg = WorkerConfig::new(2, 4).expect("2 workers on 4 cpus");
        let mut sim = WorkerSim::new(cfg, exec_cfg(8, 4));
        let runs = Rc::new(Cell::new(0u64));
        let t0 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), {
                let runs = Rc::clone(&runs);
                move |_| {
                    let n = runs.get() + 1;
                    runs.set(n);
                    if n >= 3 {
                        Step::Done { result: n }
                    } else {
                        Step::Wait
                    }
                }
            })
            .expect("spawn");

        // First poll enters Waiting, then sleeps.
        assert!(matches!(
            sim.run_worker_cycle(WorkerId::new(0)).expect("cycle"),
            WorkerCycleOutcome::Slept { .. }
        ));
        assert_eq!(runs.get(), 1);
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(0)),
            Some(WorkerState::Sleeping {
                next_deadline: None
            })
        );

        // Wrong-CPU local wake, same-CPU remote wake, and offline CPU are rejected.
        assert_eq!(
            sim.pool_mut().wake_local(CpuId::new(1), t0),
            Err(WakeError::WrongCpu {
                worker: WorkerId::new(0),
                expected: CpuId::new(0),
                actual: CpuId::new(1),
            })
        );
        assert_eq!(
            sim.pool_mut().wake_remote(CpuId::new(0), t0),
            Err(WakeError::LocalCpuOnRemotePath {
                worker: WorkerId::new(0),
                cpu: CpuId::new(0),
            })
        );
        assert_eq!(
            sim.pool_mut().wake_remote(CpuId::new(4), t0),
            Err(WakeError::OfflineCpu { cpu: CpuId::new(4) })
        );

        // Local wake from CPU 0 wakes worker 0 directly without using remote queue or IPI.
        let local_res = sim.irq_wake(CpuId::new(0), t0).expect("local irq wake");
        assert_eq!(
            local_res,
            WakeOutcome::Accepted {
                route: WakeRoute::Local,
                signalled_worker: true,
            }
        );
        assert_eq!(sim.pool().remote_queue_len(WorkerId::new(0)), Some(0));
        assert_eq!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").local_irqs, 1);
        assert!(matches!(
            sim.run_worker_cycle(WorkerId::new(0)).expect("cycle 2"),
            WorkerCycleOutcome::Slept { .. }
        ));
        assert_eq!(runs.get(), 2);

        // Remote wake from non-worker online CPU 3 pushes to remote queue and raises IPI.
        let remote_res = sim.irq_wake(CpuId::new(3), t0).expect("remote irq wake");
        assert_eq!(
            remote_res,
            WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: true },
                signalled_worker: true,
            }
        );
        assert_eq!(sim.pool().remote_queue_len(WorkerId::new(0)), Some(1));
        assert!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").pending_ipi);

        // Calling poll_worker before delivering the IPI while Sleeping is rejected.
        assert_eq!(
            sim.pool_mut().poll_worker(WorkerId::new(0)),
            Err(WorkerError::InvalidState {
                worker: WorkerId::new(0),
                state: WorkerState::Sleeping {
                    next_deadline: None
                },
            })
        );

        assert_eq!(sim.deliver_ipis(), 1);
        assert_eq!(
            sim.cpu_state(CpuId::new(0)).expect("cpu 0").ipis_received,
            1
        );
        let outcome = sim
            .pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll w0");
        assert_eq!(outcome.remote.drained, 1);
        assert_eq!(outcome.remote.tasks_to_poll, alloc::vec![t0.task()]);
        assert_eq!(outcome.poll.ran, 1);
        assert_eq!(runs.get(), 3);
        assert_eq!(
            sim.pool_mut().join_on(WorkerId::new(0), t0).expect("join"),
            Some(JoinOutcome::Done(3))
        );
    }

    #[test]
    fn remote_wake_before_prepare_sleep_aborts_sleep_without_stranding() {
        let cfg = WorkerConfig::new(2, 2).expect("2x2");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let mut waited = false;
        let t0 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), move |_| {
                if waited {
                    Step::Done { result: 99 }
                } else {
                    waited = true;
                    Step::Wait
                }
            })
            .expect("spawn");

        sim.pool_mut().poll_worker(WorkerId::new(0)).expect("poll");
        // Remote wake lands while worker 0 is still Runnable (before prepare_sleep).
        let res = sim
            .pool_mut()
            .wake_remote(CpuId::new(1), t0)
            .expect("remote wake");
        assert_eq!(
            res,
            WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: false },
                signalled_worker: false,
            }
        );
        // prepare_sleep sees the pending remote queue entry and refuses to sleep.
        assert_eq!(
            sim.pool_mut()
                .prepare_sleep(WorkerId::new(0))
                .expect("prepare_sleep"),
            SleepDecision::StayAwake
        );
        assert_eq!(
            sim.pool()
                .worker_stats(WorkerId::new(0))
                .unwrap()
                .sleep_aborts,
            1
        );
        let polled = sim.pool_mut().poll_worker(WorkerId::new(0)).expect("poll");
        assert_eq!(polled.remote.tasks_to_poll, alloc::vec![t0.task()]);
        assert_eq!(polled.poll.ran, 1);
        assert_eq!(
            sim.pool_mut().join_on(WorkerId::new(0), t0).expect("join"),
            Some(JoinOutcome::Done(99))
        );
    }

    #[test]
    fn no_stranded_wake_across_empty_check_and_sleep_boundary() {
        // Test both local and remote wakes arriving strictly between prepare_sleep and enter_sleep.
        for remote in [false, true] {
            let cfg = WorkerConfig::new(2, 2).expect("2x2");
            let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
            let runs = Rc::new(Cell::new(0u64));
            let t0 = sim
                .pool_mut()
                .spawn_on(WorkerId::new(0), {
                    let runs = Rc::clone(&runs);
                    move |_| {
                        let n = runs.get() + 1;
                        runs.set(n);
                        if n >= 2 {
                            Step::Done { result: n }
                        } else {
                            Step::Wait
                        }
                    }
                })
                .expect("spawn");

            sim.pool_mut()
                .poll_worker(WorkerId::new(0))
                .expect("initial poll");
            assert_eq!(runs.get(), 1);

            // Step 1: empty-queue check succeeds and arms the sleep latch.
            assert_eq!(
                sim.pool_mut()
                    .prepare_sleep(WorkerId::new(0))
                    .expect("prepare"),
                SleepDecision::Sleep {
                    next_deadline: None
                }
            );
            assert_eq!(
                sim.pool().worker_state(WorkerId::new(0)),
                Some(WorkerState::ArmedToSleep {
                    next_deadline: None
                })
            );

            // Step 2: wake lands RIGHT inside the gap before enter_sleep!
            let from_cpu = if remote { CpuId::new(1) } else { CpuId::new(0) };
            let wake_res = sim.irq_wake(from_cpu, t0).expect("wake in gap");
            assert!(matches!(
                wake_res,
                WakeOutcome::Accepted {
                    signalled_worker: true,
                    ..
                }
            ));

            // Step 3: enter_sleep MUST abort rather than stranding the wake.
            assert_eq!(
                sim.pool_mut()
                    .enter_sleep(WorkerId::new(0))
                    .expect("enter_sleep"),
                EnterSleepOutcome::WokenBeforeSleep
            );
            assert_eq!(
                sim.pool().worker_state(WorkerId::new(0)),
                Some(WorkerState::Runnable)
            );

            let polled = sim.pool_mut().poll_worker(WorkerId::new(0)).expect("poll");
            assert_eq!(polled.poll.ran, 1);
            assert_eq!(
                sim.pool_mut().join_on(WorkerId::new(0), t0).expect("join"),
                Some(JoinOutcome::Done(2))
            );
        }
    }

    #[test]
    fn timer_expiry_takes_unified_wake_path_across_armed_and_sleeping_states() {
        let cfg = WorkerConfig::new(1, 1).expect("1x1");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let step = Rc::new(Cell::new(0u64));
        let t0 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), {
                let step = Rc::clone(&step);
                move |_| {
                    let n = step.get() + 1;
                    step.set(n);
                    match n {
                        1 => Step::WaitDeadline { deadline: 100 },
                        2 => Step::WaitDeadline { deadline: 250 },
                        _ => Step::Done { result: n },
                    }
                }
            })
            .expect("spawn");

        // Poll 1: task sleeps until t=100; arm sleep, then let timer expire BEFORE enter_sleep.
        sim.pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll 1");
        assert_eq!(
            sim.pool_mut()
                .prepare_sleep(WorkerId::new(0))
                .expect("prepare 1"),
            SleepDecision::Sleep {
                next_deadline: Some(100)
            }
        );
        assert_eq!(
            sim.cpu_state(CpuId::new(0))
                .expect("cpu 0")
                .armed_timer_deadline,
            Some(100)
        );
        assert_eq!(sim.advance_time(100), 1);
        assert_eq!(
            sim.pool_mut()
                .enter_sleep(WorkerId::new(0))
                .expect("enter 1"),
            EnterSleepOutcome::WokenBeforeSleep
        );

        // Poll 2: runs due task, sleeps until t=250, enters full Sleeping state.
        let cycle = sim.run_worker_cycle(WorkerId::new(0)).expect("cycle 2");
        assert!(matches!(
            cycle,
            WorkerCycleOutcome::Slept {
                next_deadline: Some(250),
                ..
            }
        ));
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(0)),
            Some(WorkerState::Sleeping {
                next_deadline: Some(250)
            })
        );

        // Advance before deadline: worker stays asleep, zero timer IRQs.
        assert_eq!(sim.advance_time(100), 0);
        assert_eq!(
            sim.run_worker_cycle(WorkerId::new(0))
                .expect("still sleeping"),
            WorkerCycleOutcome::StillSleeping
        );

        // Advance to deadline (t=250): timer wakes worker via the unified latch.
        assert_eq!(sim.advance_time(50), 1);
        assert_eq!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").timer_irqs, 2);
        sim.run_until_quiescent(8);
        assert_eq!(
            sim.pool_mut().join_on(WorkerId::new(0), t0).expect("join"),
            Some(JoinOutcome::Done(3))
        );
    }

    #[test]
    fn remote_queue_full_returns_typed_error_and_never_loses_wakes() {
        assert_eq!(
            RemoteWakeQueue::new(0).unwrap_err(),
            WorkerConfigError::ZeroRemoteQueueCapacity
        );
        let cfg = WorkerConfig::new(2, 2)
            .expect("2x2")
            .with_remote_queue_capacity(2)
            .expect("cap 2");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        assert_eq!(sim.pool().remote_queue_capacity(WorkerId::new(0)), Some(2));
        let mut tasks = Vec::new();
        for i in 0..3u64 {
            let mut waited = false;
            tasks.push(
                sim.pool_mut()
                    .spawn_on(WorkerId::new(0), move |_| {
                        if waited {
                            Step::Done { result: i }
                        } else {
                            waited = true;
                            Step::Wait
                        }
                    })
                    .expect("spawn"),
            );
        }
        sim.pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll to wait");

        assert!(sim.pool_mut().wake_remote(CpuId::new(1), tasks[0]).is_ok());
        assert!(sim.pool_mut().wake_remote(CpuId::new(1), tasks[1]).is_ok());
        assert_eq!(
            sim.pool_mut().wake_remote(CpuId::new(1), tasks[2]),
            Err(WakeError::RemoteQueueFull {
                worker: WorkerId::new(0),
                capacity: 2,
            })
        );
        assert_eq!(sim.pool().remote_queue_len(WorkerId::new(0)), Some(2));
        assert_eq!(
            sim.pool()
                .worker_stats(WorkerId::new(0))
                .unwrap()
                .remote_queue_full,
            1
        );

        // Draining delivers both queued wakes without loss, freeing space for retry.
        let drained = sim
            .pool_mut()
            .drain_remote(WorkerId::new(0))
            .expect("drain");
        assert_eq!(drained.drained, 2);
        assert_eq!(
            drained.tasks_to_poll,
            alloc::vec![tasks[0].task(), tasks[1].task()]
        );
        assert_eq!(sim.pool().remote_queue_len(WorkerId::new(0)), Some(0));

        // Retry of the third wake now succeeds (exercising ring wrap-around too).
        assert!(sim.pool_mut().wake_remote(CpuId::new(1), tasks[2]).is_ok());
        let polled = sim
            .pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll all 3");
        assert_eq!(polled.poll.ran, 3);
        for (i, t) in tasks.into_iter().enumerate() {
            assert_eq!(
                sim.pool_mut().join_on(WorkerId::new(0), t).expect("join"),
                Some(JoinOutcome::Done(i as u64))
            );
        }
    }

    #[test]
    fn duplicate_remote_wakes_coalesce_and_stale_remote_wakes_are_ignored() {
        let cfg = WorkerConfig::new(2, 2)
            .expect("2x2")
            .with_remote_queue_capacity(8)
            .expect("cap 8");
        let mut sim = WorkerSim::new(cfg, exec_cfg(2, 4));
        let runs_first = Rc::new(Cell::new(0u64));
        let first = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), {
                let runs = Rc::clone(&runs_first);
                move |_| {
                    runs.set(runs.get() + 1);
                    Step::Wait
                }
            })
            .expect("spawn first");
        let cancellable = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| Step::Wait)
            .expect("spawn cancellable");

        // Poll both to Waiting and sleep worker 0.
        sim.run_worker_cycle(WorkerId::new(0)).expect("cycle");
        assert_eq!(runs_first.get(), 1);

        // Two remote wakes while Sleeping coalesce to one IPI and one poll run.
        let r1 = sim
            .pool_mut()
            .wake_remote(CpuId::new(1), first)
            .expect("remote 1");
        let r2 = sim
            .pool_mut()
            .wake_remote(CpuId::new(1), first)
            .expect("remote 2");
        assert_eq!(
            r1,
            WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: true },
                signalled_worker: true,
            }
        );
        assert_eq!(
            r2,
            WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: false },
                signalled_worker: true,
            }
        );
        sim.pool_mut()
            .cancel_remote(CpuId::new(1), cancellable)
            .expect("remote cancel");

        assert_eq!(sim.deliver_ipis(), 1);
        let polled = sim.pool_mut().poll_worker(WorkerId::new(0)).expect("poll");
        assert_eq!(polled.remote.drained, 3);
        assert_eq!(polled.remote.tasks_to_poll, alloc::vec![first.task()]);
        assert_eq!(polled.remote.cancelled, 1);
        assert_eq!(polled.poll.ran, 1);
        assert_eq!(runs_first.get(), 2);

        // Cancel & reap `first` before `cancellable` so slot 0 is at the head of
        // the FIFO free list and is reused with a higher generation.
        sim.pool_mut()
            .cancel_on(WorkerId::new(0), first)
            .expect("cancel first");
        assert_eq!(
            sim.pool_mut()
                .join_on(WorkerId::new(0), first)
                .expect("join first"),
            Some(JoinOutcome::Cancelled)
        );
        assert_eq!(
            sim.pool_mut()
                .join_on(WorkerId::new(0), cancellable)
                .expect("join cancelled"),
            Some(JoinOutcome::Cancelled)
        );
        let runs_second = Rc::new(Cell::new(0u64));
        let second = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), {
                let runs = Rc::clone(&runs_second);
                move |_| {
                    runs.set(runs.get() + 1);
                    Step::Wait
                }
            })
            .expect("spawn second");
        assert_eq!(second.task().index(), first.task().index());
        assert_ne!(second.task().generation(), first.task().generation());
        sim.pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll second to wait");
        assert_eq!(runs_second.get(), 1);

        // A stale remote wake naming `first` is ignored without waking `second`.
        sim.pool_mut()
            .wake_remote(CpuId::new(1), first)
            .expect("stale remote wake queued");
        let polled = sim.pool_mut().poll_worker(WorkerId::new(0)).expect("poll");
        assert_eq!(polled.remote.drained, 1);
        assert_eq!(polled.remote.stale, 1);
        assert!(polled.remote.tasks_to_poll.is_empty());
        assert_eq!(polled.poll.ran, 0);
        assert_eq!(runs_second.get(), 1);
    }

    #[test]
    fn irq_waker_handles_enforce_bounds_pool_identity_and_stale_short_circuit() {
        let cfg = WorkerConfig::new(2, 2)
            .expect("2x2")
            .with_remote_queue_capacity(1)
            .expect("cap 1");
        let mut sim_a = WorkerSim::new(cfg, exec_cfg(1, 4));
        let mut sim_b = WorkerSim::new(cfg, exec_cfg(1, 4));

        let task_a = sim_a
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| Step::Wait)
            .expect("spawn a");
        sim_a
            .pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll a");

        // Checkout fills the 1-slot preallocated IRQ return capacity.
        let handle = sim_a
            .pool_mut()
            .checkout_irq_waker(task_a)
            .expect("checkout");
        assert_eq!(handle.worker(), WorkerId::new(0));
        assert_eq!(handle.cpu(), CpuId::new(0));
        assert_eq!(handle.task(), task_a);
        assert!(!handle.is_stale());
        assert_eq!(
            sim_a.pool_mut().checkout_irq_waker(task_a).unwrap_err(),
            WorkerError::WakerTableFull {
                worker: WorkerId::new(0),
                capacity: 1,
            }
        );

        // Wrong pool rejects wake and returns handle intact on hand_back without dropping it.
        assert_eq!(
            sim_b
                .pool_mut()
                .wake_with_irq_handle(CpuId::new(0), &handle),
            Err(WakeError::WrongPool)
        );
        let (err, handle) = sim_b
            .pool_mut()
            .hand_back_irq_waker(handle)
            .expect_err("wrong pool");
        assert_eq!(err, WorkerError::WrongPool);

        // Settle task_a: stale IRQ handle short-circuits even on the remote path
        // without consuming the 1-slot remote queue.
        sim_a
            .pool_mut()
            .cancel_on(WorkerId::new(0), task_a)
            .expect("cancel");
        assert!(handle.is_stale());
        assert_eq!(
            sim_a
                .pool_mut()
                .wake_with_irq_handle(CpuId::new(1), &handle),
            Ok(WakeOutcome::Stale)
        );
        assert_eq!(sim_a.pool().remote_queue_len(WorkerId::new(0)), Some(0));

        // Hand back to pool A and release in worker context before teardown.
        sim_a
            .pool_mut()
            .hand_back_irq_waker(handle)
            .expect("hand back");
        assert_eq!(
            sim_a
                .pool_mut()
                .release_returned_wakers(WorkerId::new(0))
                .expect("release"),
            1
        );
        sim_a
            .pool_mut()
            .try_teardown_worker(WorkerId::new(0))
            .expect("teardown");
    }

    #[test]
    fn waker_handles_are_released_in_worker_context_before_teardown() {
        let cfg = WorkerConfig::new(1, 2).expect("1 worker, 2 cpus");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let tracker = sim
            .pool()
            .lifecycle_tracker(WorkerId::new(0))
            .expect("tracker");
        let t0 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| Step::Wait)
            .expect("spawn");
        sim.pool_mut().poll_worker(WorkerId::new(0)).expect("poll");

        // Checkout handle for IRQ context.
        let irq_waker = sim.pool_mut().checkout_irq_waker(t0).expect("checkout");
        assert_eq!(sim.pool().outstanding_irq_wakers(WorkerId::new(0)), Some(1));

        // IRQ borrows handle to wake — no waker release, no notifier drop.
        assert!(
            sim.pool_mut()
                .wake_with_irq_handle(CpuId::new(0), &irq_waker)
                .is_ok()
        );
        assert_eq!(tracker.wakers_released(), 0);
        assert_eq!(tracker.notifier_drops(), 0);

        // Teardown refuses while an IRQ waker handle is still checked out.
        assert_eq!(
            sim.pool_mut().try_teardown_worker(WorkerId::new(0)),
            Err(TeardownError::OutstandingWakers {
                worker: WorkerId::new(0),
                count: 1,
            })
        );
        assert_eq!(tracker.notifier_drops(), 0);

        // IRQ hands handle back without dropping it.
        sim.pool_mut()
            .hand_back_irq_waker(irq_waker)
            .expect("hand back");
        assert_eq!(sim.pool().outstanding_irq_wakers(WorkerId::new(0)), Some(0));
        assert_eq!(tracker.wakers_released(), 0);
        assert_eq!(tracker.notifier_drops(), 0);

        // Teardown in worker context releases every waker strictly before dropping Executor/Notify.
        let outcome = sim
            .pool_mut()
            .try_teardown_worker(WorkerId::new(0))
            .expect("clean teardown");
        assert_eq!(outcome.released_returned_wakers, 1);
        assert_eq!(outcome.released_internal_wakers, 1);
        assert_eq!(tracker.notifier_drops(), 1);
        assert!(tracker.all_waker_releases_in_worker());
        assert!(tracker.notifier_dropped_in_worker());
        assert!(tracker.wakers_released() >= 2);
        assert!(
            tracker.last_waker_release_seq() < tracker.notifier_drop_seq(),
            "all wakers must be released in worker context before executor/notifier teardown"
        );
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(0)),
            Some(WorkerState::TornDown)
        );
        // Second teardown is rejected with a typed error.
        assert_eq!(
            sim.pool_mut().try_teardown_worker(WorkerId::new(0)),
            Err(TeardownError::AlreadyTornDown {
                worker: WorkerId::new(0)
            })
        );
    }

    #[test]
    fn try_teardown_all_is_atomic_and_implicit_drop_preserves_release_order() {
        let cfg = WorkerConfig::new(2, 2).expect("2x2");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let tracker0 = sim
            .pool()
            .lifecycle_tracker(WorkerId::new(0))
            .expect("tracker 0");
        let tracker1 = sim
            .pool()
            .lifecycle_tracker(WorkerId::new(1))
            .expect("tracker 1");
        let _t0 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| Step::Wait)
            .expect("spawn 0");
        let t1 = sim
            .pool_mut()
            .spawn_on(WorkerId::new(1), |_| Step::Wait)
            .expect("spawn 1");
        let held = sim.pool_mut().checkout_irq_waker(t1).expect("checkout 1");

        // Atomic refusal: worker 0 is NOT torn down while worker 1 has an outstanding waker.
        assert_eq!(
            sim.pool_mut().try_teardown_all(),
            Err(TeardownError::OutstandingWakers {
                worker: WorkerId::new(1),
                count: 1,
            })
        );
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(0)),
            Some(WorkerState::Runnable)
        );
        assert_eq!(tracker0.notifier_drops(), 0);
        assert_eq!(tracker1.notifier_drops(), 0);

        sim.pool_mut().hand_back_irq_waker(held).expect("hand back");
        // Implicit drop still releases every waker in worker context before dropping executors.
        drop(sim);
        for tracker in [&tracker0, &tracker1] {
            assert_eq!(tracker.notifier_drops(), 1);
            assert!(tracker.all_waker_releases_in_worker());
            assert!(tracker.notifier_dropped_in_worker());
            assert!(tracker.last_waker_release_seq() < tracker.notifier_drop_seq());
        }
    }

    #[test]
    fn panicking_task_body_restores_worker_state_to_runnable() {
        let cfg = WorkerConfig::new(1, 1).expect("1x1");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let bad = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| panic!("simulated task bug"))
            .expect("spawn bad");
        let good = sim
            .pool_mut()
            .spawn_on(WorkerId::new(0), |_| Step::Done { result: 55 })
            .expect("spawn good");

        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sim.pool_mut().poll_worker(WorkerId::new(0));
        }));
        assert!(panic_res.is_err());

        // Worker state must not stay wedged in Polling; sibling task still runs.
        assert_eq!(
            sim.pool().worker_state(WorkerId::new(0)),
            Some(WorkerState::Runnable)
        );
        assert_eq!(
            sim.pool_mut()
                .join_on(WorkerId::new(0), bad)
                .expect("join bad"),
            Some(JoinOutcome::Cancelled)
        );
        let outcome = sim
            .pool_mut()
            .poll_worker(WorkerId::new(0))
            .expect("poll sibling");
        assert_eq!(outcome.poll.ran, 1);
        assert_eq!(
            sim.pool_mut()
                .join_on(WorkerId::new(0), good)
                .expect("join good"),
            Some(JoinOutcome::Done(55))
        );
    }

    #[test]
    fn multi_worker_cross_cpu_wakes_settle_deterministically() {
        let cfg = WorkerConfig::new(2, 2).expect("2x2");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let w0 = WorkerId::new(0);
        let w1 = WorkerId::new(1);

        let t0 = sim
            .pool_mut()
            .spawn_on(w0, {
                let mut waited = false;
                move |_| {
                    if waited {
                        Step::Done { result: 10 }
                    } else {
                        waited = true;
                        Step::Wait
                    }
                }
            })
            .expect("spawn t0");
        let t1 = sim
            .pool_mut()
            .spawn_on(w1, {
                let mut waited = false;
                move |_| {
                    if waited {
                        Step::Done { result: 20 }
                    } else {
                        waited = true;
                        Step::Wait
                    }
                }
            })
            .expect("spawn t1");

        // Both workers run their tasks to Wait and go to sleep.
        sim.run_until_quiescent(16);
        assert_eq!(
            sim.pool().worker_state(w0),
            Some(WorkerState::Sleeping {
                next_deadline: None
            })
        );
        assert_eq!(
            sim.pool().worker_state(w1),
            Some(WorkerState::Sleeping {
                next_deadline: None
            })
        );

        // Cross-CPU wake each sleeping worker from the opposite CPU.
        assert!(matches!(
            sim.irq_wake(CpuId::new(1), t0).expect("cpu1 -> w0"),
            WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: true },
                signalled_worker: true,
            }
        ));
        assert!(matches!(
            sim.irq_wake(CpuId::new(0), t1).expect("cpu0 -> w1"),
            WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: true },
                signalled_worker: true,
            }
        ));

        sim.run_until_quiescent(16);
        assert_eq!(
            sim.pool_mut().join_on(w0, t0).expect("join t0"),
            Some(JoinOutcome::Done(10))
        );
        assert_eq!(
            sim.pool_mut().join_on(w1, t1).expect("join t1"),
            Some(JoinOutcome::Done(20))
        );
        assert_eq!(sim.cpu_state(CpuId::new(0)).unwrap().ipis_received, 1);
        assert_eq!(sim.cpu_state(CpuId::new(1)).unwrap().ipis_received, 1);
    }

    #[test]
    fn display_formatting_covers_ids_and_typed_errors() {
        assert_eq!(CpuId::new(2).to_string(), "cpu 2");
        assert_eq!(WorkerId::new(1).to_string(), "worker 1");
        assert_eq!(
            WorkerTaskId::new(WorkerId::new(1), TaskId::new(3, 5)).to_string(),
            "task 3@5 on worker 1"
        );
        assert!(
            WorkerConfigError::ZeroOnlineCpus
                .to_string()
                .contains("CPU")
        );
        assert!(
            WorkerConfigError::ZeroMaxWorkers
                .to_string()
                .contains("worker")
        );
        assert!(
            WakeError::RemoteQueueFull {
                worker: WorkerId::new(0),
                capacity: 4,
            }
            .to_string()
            .contains("capacity 4")
        );
        assert!(
            TeardownError::OutstandingWakers {
                worker: WorkerId::new(0),
                count: 2,
            }
            .to_string()
            .contains("2 outstanding")
        );
    }

    #[test]
    fn stale_drop_interest_after_slot_reuse_preserves_new_task_waker() {
        let cfg = WorkerConfig::new(2, 2).expect("2x2");
        let mut sim = WorkerSim::new(cfg, exec_cfg(1, 4));
        let w0 = WorkerId::new(0);

        // Spawn, complete, and reap `first` so slot 0 returns to the free list.
        let first = sim
            .pool_mut()
            .spawn_on(w0, |_| Step::Done { result: 1 })
            .expect("spawn first");
        sim.pool_mut().poll_worker(w0).expect("poll first");
        assert_eq!(
            sim.pool_mut().join_on(w0, first).expect("join first"),
            Some(JoinOutcome::Done(1))
        );

        // Reuse slot 0 with a new live task at a higher generation.
        let runs = Rc::new(Cell::new(0u64));
        let second = sim
            .pool_mut()
            .spawn_on(w0, {
                let runs = Rc::clone(&runs);
                move |_| {
                    runs.set(runs.get() + 1);
                    Step::Wait
                }
            })
            .expect("spawn second");
        assert_eq!(second.task().index(), first.task().index());
        assert_ne!(second.task().generation(), first.task().generation());

        sim.pool_mut().poll_worker(w0).expect("poll second to wait");
        assert_eq!(runs.get(), 1);
        assert_eq!(sim.pool().task_state(second), Some(TaskState::Waiting));

        // A stale drop_interest_on for `first` must NOT evict `second`'s waker.
        sim.pool_mut()
            .drop_interest_on(w0, first)
            .expect("stale drop_interest_on is a no-op");

        // Local wake must still reach `second`.
        assert_eq!(
            sim.pool_mut().wake_local(CpuId::new(0), second),
            Ok(WakeOutcome::Accepted {
                route: WakeRoute::Local,
                signalled_worker: false,
            })
        );
        let polled = sim.pool_mut().poll_worker(w0).expect("poll after local");
        assert_eq!(polled.poll.ran, 1);
        assert_eq!(runs.get(), 2);

        // Remote wake + drain_remote must still reach `second` (not treat as Stale).
        assert_eq!(
            sim.pool_mut().wake_remote(CpuId::new(1), second),
            Ok(WakeOutcome::Accepted {
                route: WakeRoute::Remote { ipi_sent: false },
                signalled_worker: false,
            })
        );
        let polled = sim.pool_mut().poll_worker(w0).expect("poll after remote");
        assert_eq!(polled.remote.drained, 1);
        assert_eq!(polled.remote.stale, 0);
        assert_eq!(polled.remote.tasks_to_poll, alloc::vec![second.task()]);
        assert_eq!(polled.poll.ran, 1);
        assert_eq!(runs.get(), 3);

        // Local cancel must still reach `second`.
        assert_eq!(
            sim.pool_mut().cancel_local(CpuId::new(0), second),
            Ok(WakeOutcome::Accepted {
                route: WakeRoute::Local,
                signalled_worker: false,
            })
        );
        let polled = sim.pool_mut().poll_worker(w0).expect("poll after cancel");
        assert_eq!(polled.poll.cancelled, 1);
        assert_eq!(
            sim.pool_mut().join_on(w0, second).expect("join second"),
            Some(JoinOutcome::Cancelled)
        );
    }

    #[test]
    fn armed_to_sleep_timer_expiry_is_one_shot() {
        let cfg = WorkerConfig::new(1, 1).expect("1x1");
        let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
        let w0 = WorkerId::new(0);
        let step = Rc::new(Cell::new(0u64));
        let t0 = sim
            .pool_mut()
            .spawn_on(w0, {
                let step = Rc::clone(&step);
                move |_| {
                    let n = step.get() + 1;
                    step.set(n);
                    match n {
                        1 => Step::WaitDeadline { deadline: 100 },
                        2 => Step::WaitDeadline { deadline: 200 },
                        3 => Step::WaitDeadline { deadline: 300 },
                        _ => Step::Done { result: 42 },
                    }
                }
            })
            .expect("spawn");

        // Case 1: ArmedToSleep expires via advance_time; repeated notify_timer_expiry,
        // fire_due_timers, and run_worker_cycle must NOT double-fire or double-count.
        sim.pool_mut().poll_worker(w0).expect("poll 1");
        assert_eq!(
            sim.pool_mut().prepare_sleep(w0).expect("prepare 1"),
            SleepDecision::Sleep {
                next_deadline: Some(100)
            }
        );
        assert_eq!(sim.advance_time(100), 1);
        assert_eq!(
            sim.pool().worker_state(w0),
            Some(WorkerState::ArmedToSleep {
                next_deadline: None
            })
        );
        assert_eq!(
            sim.cpu_state(CpuId::new(0))
                .expect("cpu 0")
                .armed_timer_deadline,
            None
        );
        assert_eq!(sim.pool_mut().notify_timer_expiry(w0), Ok(false));
        assert_eq!(sim.fire_due_timers(), 0);
        assert_eq!(sim.pool().worker_stats(w0).unwrap().timer_wakes, 1);
        assert_eq!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").timer_irqs, 1);

        // run_worker_cycle calls notify_timer_expiry then enter_sleep (must abort sleep
        // because the latch stayed signalled) and polls step 2 without double-counting.
        let cycle = sim.run_worker_cycle(w0).expect("cycle after armed expiry");
        assert!(matches!(
            cycle,
            WorkerCycleOutcome::Slept {
                next_deadline: Some(200),
                ..
            }
        ));
        assert_eq!(sim.pool().worker_stats(w0).unwrap().timer_wakes, 1);
        assert_eq!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").timer_irqs, 1);
        assert_eq!(step.get(), 2);

        // Wake from Sleeping at t=200 and arm sleep again for deadline t=300.
        assert_eq!(sim.advance_time(100), 1);
        assert_eq!(sim.pool().worker_stats(w0).unwrap().timer_wakes, 2);
        assert_eq!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").timer_irqs, 2);
        sim.pool_mut().poll_worker(w0).expect("poll 3");
        assert_eq!(
            sim.pool_mut().prepare_sleep(w0).expect("prepare 3"),
            SleepDecision::Sleep {
                next_deadline: Some(300)
            }
        );

        // Case 2: run_until_quiescent calls fire_due_timers then run_worker_cycle while
        // ArmedToSleep is already due; the one-shot timer must fire exactly once.
        sim.clock().advance(100);
        sim.run_until_quiescent(8);
        assert_eq!(sim.pool().worker_stats(w0).unwrap().timer_wakes, 3);
        assert_eq!(sim.cpu_state(CpuId::new(0)).expect("cpu 0").timer_irqs, 3);
        assert_eq!(
            sim.pool_mut().join_on(w0, t0).expect("join"),
            Some(JoinOutcome::Done(42))
        );
    }

    #[test]
    fn panicking_task_destructor_during_teardown_marks_worker_torn_down() {
        struct PanicOnDrop(u64);

        impl PanicOnDrop {
            fn tag(&self) -> u64 {
                self.0
            }
        }

        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("simulated task destructor panic ({})", self.0);
            }
        }

        for sleep_first in [false, true] {
            let cfg = WorkerConfig::new(2, 2).expect("2x2");
            let mut sim = WorkerSim::new(cfg, exec_cfg(4, 4));
            let w0 = WorkerId::new(0);
            let w1 = WorkerId::new(1);
            let tracker0 = sim.pool().lifecycle_tracker(w0).expect("tracker 0");
            let guard = PanicOnDrop(1);
            let task = sim
                .pool_mut()
                .spawn_on(w0, move |_| {
                    if guard.tag() == 0 {
                        Step::Done { result: 0 }
                    } else {
                        Step::Wait
                    }
                })
                .expect("spawn");

            if sleep_first {
                assert!(matches!(
                    sim.run_worker_cycle(w0).expect("sleep w0"),
                    WorkerCycleOutcome::Slept { .. }
                ));
                assert_eq!(
                    sim.pool().worker_state(w0),
                    Some(WorkerState::Sleeping {
                        next_deadline: None
                    })
                );
            } else {
                sim.pool_mut().poll_worker(w0).expect("poll w0");
                assert_eq!(sim.pool().worker_state(w0), Some(WorkerState::Runnable));
            }

            let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = sim.pool_mut().try_teardown_worker(w0);
            }));
            assert!(panic_res.is_err());

            // Worker 0 must already be TornDown so duplicate teardown and wakes fail.
            assert_eq!(sim.pool().worker_state(w0), Some(WorkerState::TornDown));
            assert_eq!(
                sim.pool_mut().try_teardown_worker(w0),
                Err(TeardownError::AlreadyTornDown { worker: w0 })
            );
            assert_eq!(
                sim.pool_mut().wake_remote(CpuId::new(1), task),
                Err(WakeError::WorkerTornDown { worker: w0 })
            );
            assert_eq!(sim.pool().remote_queue_len(w0), Some(0));
            assert_eq!(
                sim.pool_mut().wake_local(CpuId::new(0), task),
                Err(WakeError::WorkerTornDown { worker: w0 })
            );

            // Wakers and notifier still dropped in worker context in the right order.
            assert_eq!(tracker0.notifier_drops(), 1);
            assert!(tracker0.all_waker_releases_in_worker());
            assert!(tracker0.notifier_dropped_in_worker());
            assert!(tracker0.last_waker_release_seq() < tracker0.notifier_drop_seq());

            // Sibling worker remains healthy and try_teardown_all tears down only w1.
            assert_eq!(sim.pool().worker_state(w1), Some(WorkerState::Runnable));
            let outcomes = sim.pool_mut().try_teardown_all().expect("teardown w1");
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].worker, w1);
        }
    }
}
