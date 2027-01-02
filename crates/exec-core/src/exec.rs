//! The executor: the fixed task pool, the ready queue, the thread-safe wake
//! channel and the poll loop, with the sleep/readiness handshake.
//!
//! This is one implementation of the executor state machine described in
//! `docs/src/ferric-async.md`: fixed-pool task identity with generations, legal
//! state transitions, per-executor bounded ready queues, a waker vtable that
//! drops stale or duplicate wakes, the sleep/wake handshake, and cancellation and
//! drop ownership. It is an `alloc`-gated, `no_std` model with no kernel binding
//! and no timer or scheduler dependency: a [`Clock`] is injected and a
//! [`Notify`] callback models the binding's latched worker wake.
//!
//! ```text
//!             spawn
//! Pending ──────────► Ready ──► Running ◄──► Ready     (yield, or wake while running)
//!    │                  │            │
//!    │ cancel           │ cancel     │ WaitDeadline ──► Sleeping(deadline) ──► Ready (clock)
//!    ▼                  ▼            ▼                │
//! Cancelled ◄───────────┴────────────┴────────────────┘
//! Running ──► Completed ──► (reaped: id + generation released)      Wait ──► Ready (wake)
//! ```
//!
//! # Invariants
//!
//! - **Generation identity.** [`TaskId`] is a pool index plus a 32-bit
//!   generation. Reaping bumps the generation, and an exhausted slot retires
//!   instead of wrapping. Every task occupancy has a distinct atomic flag word,
//!   so a stale waker, even one paused mid-publication, cannot mutate a newer
//!   occupant of the same slot.
//! - **Bounded admission.** [`Executor::spawn`] returns
//!   [`AdmissionError::PoolFull`] instead of growing or panicking. Ready entries
//!   and notification hints are bounded by the pool capacity.
//! - **Coalesced wakes.** A task is enqueued at most once. Duplicate wakes set
//!   one flag; wake bits are re-checked at every step boundary, so a wake issued
//!   while a task is running and before it reaches [`Step::Wait`] is not lost.
//! - **Sleep handshake.** [`Executor::prepare_sleep`] arms a latch and rechecks
//!   ready work, notification hints, in-flight producers and due deadlines. A
//!   producer publishing after that check consumes the latch and calls
//!   [`Notify::notify`], so the worker cannot block past a late wake.
//! - **Exactly one outcome.** Completion and cancellation settle a task once.
//!   Late wakes, duplicates, or stale ids fail harmlessly with typed errors or
//!   dropped notifications. Dropping interest is not cancellation: detached
//!   tasks keep their storage until they settle, then release it once.
//!
//! # Examples
//!
//! ```
//! extern crate alloc;
//! use alloc::sync::Arc;
//! use ferric_exec_core::{Executor, FakeClock, JoinOutcome, Step};
//!
//! let clock = Arc::new(FakeClock::new());
//! let mut executor = Executor::new(clock, Default::default());
//! let task = executor.spawn(|_| Step::Done { result: 42 }).expect("admission");
//! executor.poll();
//! assert_eq!(executor.join(task), Some(JoinOutcome::Done(42)));
//! ```

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::clock::Clock;
use crate::task::{CANCEL, Step, TaskCtx, TaskId, WAKE};

/// Where a slot's flag word keeps its generation.
const GEN_SHIFT: u32 = 2;
/// The generation mask of a slot's flag word.
const GEN_MASK: u64 = (u32::MAX as u64) << GEN_SHIFT;
/// An exhausted slot retires instead of wrapping its generation.
const MAX_GENERATION: u32 = u32::MAX;

/// Builds a slot flag word: `generation << 2 | cancel | wake`.
const fn flag_word(generation: u32, wake: bool, cancel: bool) -> u64 {
    (generation as u64) << GEN_SHIFT | (wake as u64) | ((cancel as u64) << 1)
}

/// Lifecycle state of one task occupancy.
///
/// Transitions are legal only as described by [`Self::can_transition_to`].
/// `Free` is an unused slot; `Retired` is a slot whose generation was exhausted
/// and will never be reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TaskState {
    /// The slot has no occupant and can be admitted.
    Free,
    /// The slot was reserved for a new task that is not yet queued.
    Pending,
    /// The task is queued in the ready queue.
    Ready,
    /// A poll is executing the task body.
    Running,
    /// The task waits for a wake or cancellation.
    Waiting,
    /// The task waits for a deadline, a wake, or cancellation.
    Sleeping,
    /// The task completed and keeps its result until join or drop.
    Completed,
    /// The task was cancelled and keeps its slot until join or drop.
    Cancelled,
    /// The slot's generation was exhausted; it is never reused.
    Retired,
}

impl TaskState {
    /// Returns whether `self -> next` is a legal executor transition.
    pub const fn can_transition_to(self, next: Self) -> bool {
        match self {
            Self::Free => matches!(next, Self::Pending),
            Self::Pending => matches!(next, Self::Ready | Self::Cancelled),
            Self::Ready => matches!(next, Self::Running | Self::Cancelled),
            Self::Running => matches!(
                next,
                Self::Ready | Self::Waiting | Self::Sleeping | Self::Completed | Self::Cancelled
            ),
            Self::Waiting | Self::Sleeping => matches!(next, Self::Ready | Self::Cancelled),
            Self::Completed | Self::Cancelled => matches!(next, Self::Free | Self::Retired),
            Self::Retired => false,
        }
    }

    /// Applies one legal transition or returns [`TransitionError::Illegal`].
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError::Illegal`] when [`Self::can_transition_to`]
    /// rejects `next`.
    pub const fn transition(self, next: Self) -> Result<Self, TransitionError> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(TransitionError::Illegal {
                from: self,
                to: next,
            })
        }
    }

    /// Returns whether the state holds a live task that can be woken or cancelled.
    pub const fn is_live(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Ready | Self::Running | Self::Waiting | Self::Sleeping
        )
    }

    /// Returns whether the task has settled and awaits reaping.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }
}

/// Why a task state transition was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TransitionError {
    /// The requested transition is not part of the state machine.
    Illegal {
        /// State before the attempted transition.
        from: TaskState,
        /// Rejected target state.
        to: TaskState,
    },
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Illegal { from, to } => {
                write!(f, "illegal task transition from {from:?} to {to:?}")
            }
        }
    }
}

impl core::error::Error for TransitionError {}

/// Why an executor configuration was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ConfigError {
    /// A pool must have at least one task slot.
    ZeroCapacity,
    /// A poll batch must run at least one task when work is ready.
    ZeroBudget,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroCapacity => f.write_str("executor capacity must be at least one task"),
            Self::ZeroBudget => f.write_str("executor poll budget must be at least one task"),
        }
    }
}

impl core::error::Error for ConfigError {}

/// Bounded executor configuration.
///
/// The pool capacity bounds live tasks, ready entries and notification hints;
/// the poll budget bounds how many task bodies one [`Executor::poll`] may run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    capacity: u16,
    budget: u16,
}

impl Config {
    /// Creates a validated configuration.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ZeroCapacity`] or [`ConfigError::ZeroBudget`]
    /// when either bound is zero.
    pub const fn new(capacity: u16, budget: u16) -> Result<Self, ConfigError> {
        if capacity == 0 {
            return Err(ConfigError::ZeroCapacity);
        }
        if budget == 0 {
            return Err(ConfigError::ZeroBudget);
        }
        Ok(Self { capacity, budget })
    }

    /// Returns the task-slot bound as `usize`.
    pub const fn capacity(self) -> usize {
        self.capacity as usize
    }

    /// Returns the poll batch budget as `usize`.
    pub const fn budget(self) -> usize {
        self.budget as usize
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            capacity: 1024,
            budget: 64,
        }
    }
}

/// Why [`Executor::spawn`] refused a task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AdmissionError {
    /// Every slot is live or retained; nothing was spawned or changed.
    PoolFull,
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolFull => f.write_str("executor task pool is full"),
        }
    }
}

impl core::error::Error for AdmissionError {}

/// Why [`Executor::cancel`] refused a task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CancelError {
    /// The id is out of pool, stale, or names an unoccupied or retired slot.
    InvalidId,
    /// The task already completed or was already cancelled.
    NotLive,
}

impl fmt::Display for CancelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId => f.write_str("task id is stale or out of pool"),
            Self::NotLive => f.write_str("task is not live"),
        }
    }
}

impl core::error::Error for CancelError {}

/// The settled outcome of a task returned by [`Executor::join`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum JoinOutcome {
    /// The task completed with this result.
    Done(u64),
    /// The task was cancelled before completing.
    Cancelled,
}

/// The scheduler binding's latched notification for an armed worker.
///
/// An implementation used from interrupt context must be allocation-free,
/// nonblocking and must not run task destructors. The binding arms its wait
/// registration before [`Executor::prepare_sleep`]; a notification must remain
/// observable until the worker consumes it, even before it actually blocks.
pub trait Notify: Send + Sync {
    /// Signals the worker's armed wait registration.
    fn notify(&self);
}

/// Counters accumulated by one executor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    /// Tasks ever spawned.
    pub spawned: u64,
    /// Tasks that completed.
    pub completed: u64,
    /// Tasks that were cancelled.
    pub cancelled: u64,
    /// Settled slots that were released.
    pub reaped: u64,
    /// Notification hint bits drained from the channel.
    pub notifications: u64,
    /// Poll calls taken.
    pub polls: u64,
}

/// What one [`Executor::poll`] batch did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PollOutcome {
    /// Task bodies that ran.
    pub ran: u64,
    /// Tasks settled as cancelled during the batch.
    pub cancelled: u64,
    /// Waiting or sleeping tasks woken by the channel.
    pub woken: u64,
    /// Sleeping tasks whose deadline came due.
    pub due: u64,
    /// Tasks still in the ready queue after the batch.
    pub ready_after: u64,
}

/// A task's pollable head: how a task asks for its next step.
type TaskBody = Box<dyn FnMut(&mut TaskCtx<'_>) -> Step>;

/// Preallocated slot hints plus the producer/worker publication handshake.
struct Channel {
    pending: Box<[AtomicU64]>,
    hints: AtomicUsize,
    writers: AtomicUsize,
    armed: AtomicBool,
    notifier: Arc<dyn Notify>,
}

impl Channel {
    fn new(capacity: usize, notifier: Arc<dyn Notify>) -> Self {
        Self {
            pending: (0..capacity.div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect(),
            hints: AtomicUsize::new(0),
            writers: AtomicUsize::new(0),
            armed: AtomicBool::new(false),
            notifier,
        }
    }

    fn push(&self, index: usize) {
        // Reserve the count first. A consumer may observe a reservation before
        // its bit; `writers` keeps the flag-scan fallback and sleep check active.
        self.hints.fetch_add(1, Ordering::SeqCst);
        let mask = 1u64 << (index % 64);
        if self.pending[index / 64].fetch_or(mask, Ordering::SeqCst) & mask != 0 {
            self.hints.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn signal(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.notifier.notify();
        }
    }

    fn take(&self, word: usize) -> u64 {
        let bits = self.pending[word].swap(0, Ordering::SeqCst);
        self.hints
            .fetch_sub(bits.count_ones() as usize, Ordering::SeqCst);
        bits
    }

    fn requeue(&self, word: usize, bits: u64) {
        let count = bits.count_ones() as usize;
        if count == 0 {
            return;
        }
        // Reserve the count before publishing the bits so `hints` never
        // undercounts live pending bits while racing with concurrent `push`es.
        self.hints.fetch_add(count, Ordering::SeqCst);
        let prev = self.pending[word].fetch_or(bits, Ordering::SeqCst);
        let already_set = (prev & bits).count_ones() as usize;
        if already_set != 0 {
            self.hints.fetch_sub(already_set, Ordering::SeqCst);
        }
    }

    fn has_pending(&self) -> bool {
        self.writers.load(Ordering::SeqCst) != 0 || self.hints.load(Ordering::SeqCst) != 0
    }
}

/// No-op notification for polling-only executors.
struct PollOnly;

impl Notify for PollOnly {
    fn notify(&self) {}
}

/// One pool slot.
struct Slot {
    generation: u32,
    state: TaskState,
    /// The shared handle state for this occupancy, containing the occupancy's
    /// flag word, created at spawn. Reap or teardown releases only this slot's
    /// share; a retained `Waker` keeps the state, its channel and the notifier
    /// alive until it is handed back and released in worker context through
    /// [`Executor::release_waker`].
    wake: Option<Arc<WakeState>>,
    /// Key of this task's entry in the ready map, when queued.
    ready_key: Option<u64>,
    deadline: Option<u64>,
    join_interest: bool,
    result: Option<u64>,
    body: Option<TaskBody>,
}

impl Slot {
    fn free(generation: u32) -> Self {
        Self {
            generation,
            state: TaskState::Free,
            wake: None,
            ready_key: None,
            deadline: None,
            join_interest: false,
            result: None,
            body: None,
        }
    }

    /// Returns the live occupancy's flag word.
    fn flags(&self) -> &AtomicU64 {
        &self
            .wake
            .as_ref()
            .expect("a live task keeps its wake state")
            .flags
    }

    fn transition(&mut self, next: TaskState) {
        debug_assert!(
            self.state.can_transition_to(next),
            "illegal task transition from {:?} to {next:?}",
            self.state
        );
        self.state = next;
    }
}

/// The shared wake target behind a [`Waker`].
///
/// One value is created per task occupancy at [`Executor::spawn`] and kept by
/// the slot until reap or teardown, so [`Executor::waker`] only clones an
/// existing `Arc`. The occupancy's atomic flag word lives inside this value:
/// each occupancy has exactly one `WakeState` allocation, shared by the slot
/// and every waker. Stale targets fail the generation comparison and drop
/// their notification without touching any newer occupant of the same slot.
/// A retained [`Waker`] keeps this state, its channel and the notifier alive;
/// interrupt-context registrations hand handles back to worker context so
/// [`Executor::release_waker`] performs the final release there.
pub struct WakeState {
    channel: Arc<Channel>,
    flags: AtomicU64,
    id: TaskId,
}

impl WakeState {
    fn generation(&self) -> u32 {
        ((self.flags.load(Ordering::SeqCst) & GEN_MASK) >> GEN_SHIFT) as u32
    }

    fn is_stale(&self) -> bool {
        self.generation() != self.id.generation()
    }

    fn notify(&self, flag: u64) {
        self.notify_with(flag, || {});
    }

    // The producer count precedes the flag, covering every publication gap.
    // `after_flag` is an empty inlined closure except in deterministic tests.
    fn notify_with(&self, flag: u64, after_flag: impl FnOnce()) {
        self.channel.writers.fetch_add(1, Ordering::SeqCst);
        let mut now = self.flags.load(Ordering::SeqCst);
        loop {
            if (now & GEN_MASK) >> GEN_SHIFT != u64::from(self.id.generation()) {
                self.channel.writers.fetch_sub(1, Ordering::SeqCst);
                return;
            }
            if now & flag != 0 {
                self.channel.writers.fetch_sub(1, Ordering::SeqCst);
                self.channel.signal();
                return;
            }
            match self.flags.compare_exchange_weak(
                now,
                now | flag,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => now = actual,
            }
        }
        after_flag();
        self.channel.push(self.id.index());
        self.channel.writers.fetch_sub(1, Ordering::SeqCst);
        self.channel.signal();
    }
}

fn vtable_wake(state: &WakeState) {
    state.notify(WAKE);
}

fn vtable_wake_by_ref(state: &WakeState) {
    state.notify(WAKE);
}

fn vtable_cancel(state: &WakeState) {
    state.notify(CANCEL);
}

fn vtable_is_stale(state: &WakeState) -> bool {
    state.is_stale()
}

/// The vtable dispatched by [`Waker`].
///
/// The core uses one static vtable; every operation rejects stale generations
/// and coalesces duplicate wake or cancel flags through the slot flag word.
pub struct WakerVTable {
    wake: fn(&WakeState),
    wake_by_ref: fn(&WakeState),
    cancel: fn(&WakeState),
    is_stale: fn(&WakeState) -> bool,
}

impl WakerVTable {
    const CORE: Self = Self {
        wake: vtable_wake,
        wake_by_ref: vtable_wake_by_ref,
        cancel: vtable_cancel,
        is_stale: vtable_is_stale,
    };

    /// Dispatches a consuming wake through the vtable.
    pub fn wake(&self, state: &WakeState) {
        (self.wake)(state);
    }

    /// Dispatches a by-reference wake through the vtable.
    pub fn wake_by_ref(&self, state: &WakeState) {
        (self.wake_by_ref)(state);
    }

    /// Dispatches a cancel request through the vtable.
    pub fn cancel(&self, state: &WakeState) {
        (self.cancel)(state);
    }

    /// Reports whether `state` no longer names its original occupancy.
    pub fn is_stale(&self, state: &WakeState) -> bool {
        (self.is_stale)(state)
    }
}

static CORE_WAKER_VTABLE: WakerVTable = WakerVTable::CORE;

/// A thread-safe handle to one task for waking or cancelling it remotely.
///
/// Waking and cancelling allocate nothing, take no locks and run no task
/// destructors: they set the occupancy's atomic flag and publish a preallocated
/// bitmap hint. Stale or duplicate operations are dropped harmlessly. The
/// executor owner applies state changes when it next drains the channel.
///
/// Dropping the last handle of an occupancy releases its shared wake state;
/// after executor teardown that drop also frees the channel and runs the
/// notifier's destructor on the dropping context. Interrupt-context
/// registrations must hand their handles back to worker context and release
/// them through [`Executor::release_waker`].
#[derive(Clone)]
pub struct Waker {
    state: Arc<WakeState>,
    vtable: &'static WakerVTable,
}

impl fmt::Debug for Waker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waker")
            .field("id", &self.id())
            .field("stale", &self.is_stale())
            .finish()
    }
}

impl Waker {
    /// Returns the task id this handle names.
    pub fn id(&self) -> TaskId {
        self.state.id
    }

    /// Returns whether the slot no longer holds this handle's generation.
    pub fn is_stale(&self) -> bool {
        self.vtable.is_stale(&self.state)
    }

    /// Returns the vtable this handle dispatches through.
    pub fn vtable(&self) -> &'static WakerVTable {
        self.vtable
    }

    /// Returns the shared state this handle dispatches through.
    ///
    /// The exported [`WakerVTable`] hooks accept this state, so callers can
    /// invoke [`vtable`](Self::vtable) directly without consuming the handle.
    pub fn state(&self) -> &WakeState {
        &self.state
    }

    /// Wakes the task once, coalescing duplicates; wakes after settle are dropped.
    ///
    /// The handle is borrowed: no shared wake state is released on the
    /// notifying thread.
    pub fn wake(&self) {
        self.vtable.wake(&self.state);
    }

    /// Wakes the task once without consuming the handle.
    pub fn wake_by_ref(&self) {
        self.vtable.wake_by_ref(&self.state);
    }

    /// Requests cancellation, coalescing duplicates; cancels after settle drop.
    pub fn cancel(&self) {
        self.vtable.cancel(&self.state);
    }
}

/// The executor core. Owned by one worker; only [`Waker`] handles are shared.
///
/// The executor does not run on its own. The caller spawns tasks, calls
/// [`poll`](Self::poll) to run bounded batches, and uses
/// [`prepare_sleep`](Self::prepare_sleep) with a latched [`Notify`]
/// registration for worker sleep. No kernel binding is installed here.
pub struct Executor {
    config: Config,
    clock: Arc<dyn Clock>,
    slots: Vec<Slot>,
    /// Free slots, by index.
    free: VecDeque<u16>,
    /// Ready tasks, FIFO by monotonic sequence key.
    ready: BTreeMap<u64, TaskId>,
    /// Next ready-queue sequence key.
    next_ready_key: u64,
    /// Sleeping tasks ordered by earliest deadline first.
    sleepers: BTreeSet<(u64, TaskId)>,
    /// Cross-thread wake and cancel notification channel.
    channel: Arc<Channel>,
    stats: Stats,
}

impl Executor {
    /// Creates a polling-only executor with `config` and `clock`.
    ///
    /// Use [`with_notifier`](Self::with_notifier) for a blocking worker whose
    /// scheduler wait registration must be signalled after a late wake.
    pub fn new(clock: Arc<dyn Clock>, config: Config) -> Self {
        Self::with_notifier(clock, config, Arc::new(PollOnly))
    }

    /// Creates an executor with the binding's latched worker notification.
    ///
    /// The binding arms its scheduler wait before calling
    /// [`prepare_sleep`](Self::prepare_sleep).
    pub fn with_notifier(clock: Arc<dyn Clock>, config: Config, notifier: Arc<dyn Notify>) -> Self {
        let capacity = config.capacity();
        let slots = (0..capacity)
            .map(|index| Slot::free(index as u32 + 1))
            .collect();
        let free = (0..capacity).map(|index| index as u16).collect();
        Self {
            config,
            clock,
            slots,
            free,
            ready: BTreeMap::new(),
            next_ready_key: 0,
            sleepers: BTreeSet::new(),
            channel: Arc::new(Channel::new(capacity, notifier)),
            stats: Stats::default(),
        }
    }

    /// Returns the configuration this executor was built with.
    pub fn config(&self) -> Config {
        self.config
    }

    /// Spawns `body` as a task, returning its id or [`AdmissionError::PoolFull`].
    ///
    /// A refused spawn changes nothing: no slot, queue entry or counter moves.
    /// A successful spawn starts in [`TaskState::Ready`] at the tail of the
    /// ready queue.
    ///
    /// # Errors
    ///
    /// Returns [`AdmissionError::PoolFull`] when every slot is live or retained.
    pub fn spawn(
        &mut self,
        body: impl FnMut(&mut TaskCtx<'_>) -> Step + 'static,
    ) -> Result<TaskId, AdmissionError> {
        let Some(index) = self.free.pop_front() else {
            return Err(AdmissionError::PoolFull);
        };
        let channel = Arc::clone(&self.channel);
        let slot = &mut self.slots[usize::from(index)];
        debug_assert_eq!(slot.state, TaskState::Free);
        let generation = slot.generation;
        let id = TaskId::new(index, generation);
        slot.transition(TaskState::Pending);
        // A fresh WakeState identity keeps a paused stale waker's CAS away from
        // this occupancy. One allocation happens at spawn, never on a wake
        // path, and the slot and its wakers share it.
        slot.wake = Some(Arc::new(WakeState {
            channel,
            flags: AtomicU64::new(flag_word(generation, false, false)),
            id,
        }));
        slot.deadline = None;
        slot.join_interest = true;
        slot.result = None;
        slot.body = Some(Box::new(body));
        slot.transition(TaskState::Ready);
        self.push_ready(id);
        self.stats.spawned += 1;
        Ok(id)
    }

    /// Returns a [`Waker`] for `id`, or `None` when the id is stale or settled.
    ///
    /// Only the occupancy's shared wake handle is cloned; this allocates
    /// nothing.
    pub fn waker(&self, id: TaskId) -> Option<Waker> {
        let slot = self.slots.get(id.index())?;
        if slot.generation != id.generation() || !slot.state.is_live() {
            return None;
        }
        let state = slot.wake.as_ref()?;
        Some(Waker {
            state: Arc::clone(state),
            vtable: &CORE_WAKER_VTABLE,
        })
    }

    /// Releases a [`Waker`] handle in worker context.
    ///
    /// [`Waker::wake`], [`Waker::wake_by_ref`] and [`Waker::cancel`] borrow
    /// their handle and never release shared state, but dropping the last
    /// handle of an occupancy frees its wake state; after executor teardown
    /// that drop also frees the channel and runs the notifier's destructor.
    /// Interrupt-context registrations must hand their handles back to the
    /// worker instead of dropping them, and the worker calls this method before
    /// executor teardown so the final release runs here. A handle that is not
    /// handed back frees the shared state (and the channel and notifier once
    /// the executor is gone) on whichever context drops it last.
    pub fn release_waker(&mut self, waker: Waker) {
        drop(waker);
    }

    /// Returns the current state for `id`, or `None` for a stale or out-of-pool id.
    pub fn state(&self, id: TaskId) -> Option<TaskState> {
        let slot = self.slots.get(id.index())?;
        if slot.generation != id.generation()
            || matches!(slot.state, TaskState::Free | TaskState::Retired)
        {
            return None;
        }
        Some(slot.state)
    }

    /// Runs up to `config.budget` ready task bodies.
    ///
    /// Due sleepers and the wake channel are drained before the batch and
    /// between tasks. A batch budget never interrupts a single poll body: a
    /// task that never returns keeps the worker. Yielded and woken tasks
    /// requeue at the tail, so ordering is deterministic FIFO.
    pub fn poll(&mut self) -> PollOutcome {
        let mut outcome = PollOutcome::default();
        self.stats.polls += 1;
        let now = self.clock.now();
        self.wake_due(now, &mut outcome);
        self.drain(&mut outcome);
        let mut budget = self.config.budget();
        while budget > 0 {
            let now = self.clock.now();
            self.wake_due(now, &mut outcome);
            let Some(id) = self.pop_ready() else {
                break;
            };
            self.drain(&mut outcome);
            let Some(slot) = self.slots.get_mut(id.index()) else {
                continue;
            };
            if slot.generation != id.generation() {
                continue;
            }
            if slot.state == TaskState::Cancelled {
                // A cancel applied by the drain above already counted this task.
                continue;
            }
            if slot.state != TaskState::Ready {
                continue;
            }
            let Some(mut body) = slot.body.take() else {
                continue;
            };
            slot.flags().fetch_and(!WAKE, Ordering::SeqCst);
            slot.transition(TaskState::Running);
            // A cancel published after the drain above sets CANCEL without
            // changing the slot state. Settle it before dispatching the body,
            // so a Done step cannot clear the request.
            if slot.flags().load(Ordering::SeqCst) & CANCEL != 0 {
                slot.transition(TaskState::Cancelled);
                slot.deadline = None;
                slot.flags().store(0, Ordering::SeqCst);
                self.stats.cancelled += 1;
                let detached = !slot.join_interest;
                if detached {
                    self.reap(id);
                }
                outcome.cancelled += 1;
                budget -= 1;
                drop(body);
                self.drain(&mut outcome);
                continue;
            }
            let wake = slot.wake.take().expect("a live task keeps its wake state");
            let step = {
                let mut guard = PollGuard {
                    exec: self,
                    id,
                    wake: &wake,
                    active: true,
                };
                let mut ctx = TaskCtx { flags: &wake.flags };
                let step = body(&mut ctx);
                guard.active = false;
                step
            };
            self.slots[id.index()].wake = Some(wake);
            let slot = &mut self.slots[id.index()];
            match step {
                Step::Done { result } => {
                    slot.transition(TaskState::Completed);
                    slot.result = Some(result);
                    slot.deadline = None;
                    slot.flags().store(0, Ordering::SeqCst);
                    self.stats.completed += 1;
                    let detached = !slot.join_interest;
                    if detached {
                        self.reap(id);
                    }
                    outcome.ran += 1;
                    budget -= 1;
                    drop(body);
                }
                Step::Cancelled => {
                    slot.transition(TaskState::Cancelled);
                    slot.deadline = None;
                    slot.flags().store(0, Ordering::SeqCst);
                    self.stats.cancelled += 1;
                    let detached = !slot.join_interest;
                    if detached {
                        self.reap(id);
                    }
                    outcome.ran += 1;
                    outcome.cancelled += 1;
                    budget -= 1;
                    drop(body);
                }
                Step::Wait | Step::WaitDeadline { .. } | Step::Yield => {
                    let flags = slot.flags().load(Ordering::SeqCst);
                    let woken_early = flags & WAKE != 0;
                    let cancel_requested = flags & CANCEL != 0;
                    if cancel_requested {
                        slot.transition(TaskState::Cancelled);
                        slot.deadline = None;
                        slot.flags().store(0, Ordering::SeqCst);
                        self.stats.cancelled += 1;
                        let detached = !slot.join_interest;
                        if detached {
                            self.reap(id);
                        }
                        outcome.cancelled += 1;
                        drop(body);
                    } else {
                        match step {
                            Step::Wait => {
                                if woken_early {
                                    slot.transition(TaskState::Ready);
                                    slot.body = Some(body);
                                    Self::enqueue_ready(
                                        slot,
                                        &mut self.ready,
                                        &mut self.next_ready_key,
                                        id,
                                    );
                                } else {
                                    slot.transition(TaskState::Waiting);
                                    slot.body = Some(body);
                                }
                            }
                            Step::WaitDeadline { deadline } => {
                                if woken_early || deadline <= now {
                                    // A wake beats the sleep; an already-due
                                    // deadline is never discarded.
                                    slot.transition(TaskState::Ready);
                                    slot.body = Some(body);
                                    Self::enqueue_ready(
                                        slot,
                                        &mut self.ready,
                                        &mut self.next_ready_key,
                                        id,
                                    );
                                } else {
                                    slot.transition(TaskState::Sleeping);
                                    slot.deadline = Some(deadline);
                                    slot.body = Some(body);
                                    Self::sleep_until(&mut self.sleepers, id, deadline);
                                }
                            }
                            Step::Yield => {
                                slot.transition(TaskState::Ready);
                                slot.body = Some(body);
                                Self::enqueue_ready(
                                    slot,
                                    &mut self.ready,
                                    &mut self.next_ready_key,
                                    id,
                                );
                            }
                            _ => {}
                        }
                    }
                    outcome.ran += 1;
                    budget -= 1;
                }
            }
            // The step-boundary drain settles a wake or cancel that landed
            // while the body ran, before the next task.
            self.drain(&mut outcome);
        }
        outcome.ready_after = self.ready.len() as u64;
        outcome
    }

    /// Moves sleepers whose deadline is due or past into the ready queue.
    fn wake_due(&mut self, now: u64, outcome: &mut PollOutcome) {
        while let Some(&(deadline, id)) = self.sleepers.first() {
            if deadline > now {
                break;
            }
            self.sleepers.remove(&(deadline, id));
            let Some(slot) = self.slots.get_mut(id.index()) else {
                continue;
            };
            if slot.generation != id.generation() {
                continue;
            }
            if slot.state != TaskState::Sleeping || slot.deadline != Some(deadline) {
                continue;
            }
            slot.deadline = None;
            slot.transition(TaskState::Ready);
            Self::enqueue_ready(slot, &mut self.ready, &mut self.next_ready_key, id);
            outcome.due += 1;
        }
    }

    /// Queues `id` at the tail of the ready map.
    fn push_ready(&mut self, id: TaskId) {
        let slot = &mut self.slots[id.index()];
        Self::enqueue_ready(slot, &mut self.ready, &mut self.next_ready_key, id);
    }

    fn enqueue_ready(
        slot: &mut Slot,
        ready: &mut BTreeMap<u64, TaskId>,
        next_key: &mut u64,
        id: TaskId,
    ) {
        debug_assert!(slot.ready_key.is_none(), "a task is queued at most once");
        let key = *next_key;
        *next_key += 1;
        slot.ready_key = Some(key);
        ready.insert(key, id);
    }

    /// Pops the head of the FIFO ready map.
    fn pop_ready(&mut self) -> Option<TaskId> {
        let (key, id) = self.ready.pop_first()?;
        if let Some(slot) = self.slots.get_mut(id.index())
            && slot.ready_key == Some(key)
        {
            slot.ready_key = None;
        }
        Some(id)
    }

    /// Removes `id` from the ready map if it is queued there.
    fn remove_ready(&mut self, id: TaskId) {
        let key = {
            let Some(slot) = self.slots.get_mut(id.index()) else {
                return;
            };
            if slot.generation != id.generation() {
                return;
            }
            slot.ready_key.take()
        };
        if let Some(key) = key {
            self.ready.remove(&key);
        }
    }

    fn sleep_until(sleepers: &mut BTreeSet<(u64, TaskId)>, id: TaskId, deadline: u64) {
        sleepers.insert((deadline, id));
    }

    /// Consumes bitmap hints, with a flag scan while producers are in flight.
    ///
    /// Cancellation and wake application remove affected ready-queue and
    /// sleeper entries directly, so a cancellation burst is never rescanned
    /// per task.
    fn drain(&mut self, outcome: &mut PollOutcome) {
        if self.channel.hints.load(Ordering::SeqCst) != 0 {
            // Snapshot each word once: repeated low-index wakes cannot starve
            // the other bits, and each drain applies at most capacity hints.
            for word in 0..self.channel.pending.len() {
                let bits = self.channel.take(word);
                if bits == 0 {
                    continue;
                }
                let mut guard = DrainWordGuard {
                    exec: self,
                    word,
                    bits,
                };
                while guard.bits != 0 {
                    let bit = guard.bits.trailing_zeros() as usize;
                    guard.bits &= guard.bits - 1;
                    guard.exec.stats.notifications += 1;
                    guard.exec.apply(word * 64 + bit, outcome);
                }
            }
        }
        if self.channel.writers.load(Ordering::SeqCst) != 0 {
            for index in 0..self.slots.len() {
                self.apply(index, outcome);
            }
        }
    }

    /// Applies the recorded wake or cancel flags of one slot.
    fn apply(&mut self, index: usize, outcome: &mut PollOutcome) {
        if index >= self.slots.len() {
            return;
        }
        let (word, id, state, deadline) = {
            let slot = &mut self.slots[index];
            let Some(wake) = &slot.wake else {
                return;
            };
            let word = wake.flags.fetch_and(GEN_MASK, Ordering::SeqCst);
            let generation = ((word & GEN_MASK) >> GEN_SHIFT) as u32;
            if generation == 0 || generation != slot.generation {
                return;
            }
            (
                word,
                TaskId::new(index as u16, slot.generation),
                slot.state,
                slot.deadline,
            )
        };
        if word & CANCEL != 0 {
            if matches!(
                state,
                TaskState::Pending | TaskState::Ready | TaskState::Waiting | TaskState::Sleeping
            ) && self.settle_cancel(id).is_some()
            {
                outcome.cancelled += 1;
            }
        } else if word & WAKE != 0 && matches!(state, TaskState::Waiting | TaskState::Sleeping) {
            if let Some(deadline) = deadline {
                self.sleepers.remove(&(deadline, id));
            }
            {
                let slot = &mut self.slots[index];
                slot.deadline = None;
                slot.transition(TaskState::Ready);
            }
            self.push_ready(id);
            outcome.woken += 1;
        }
    }

    /// Settles a non-running live task as cancelled.
    ///
    /// Returns whether the task was ready and whether it held a deadline, or
    /// `None` when it did not settle.
    fn settle_cancel(&mut self, id: TaskId) -> Option<(bool, Option<u64>)> {
        let (was_ready, deadline, detached, body) = {
            let slot = self.slots.get_mut(id.index())?;
            if slot.generation != id.generation() {
                return None;
            }
            if !matches!(
                slot.state,
                TaskState::Pending | TaskState::Ready | TaskState::Waiting | TaskState::Sleeping
            ) {
                return None;
            }
            let was_ready = slot.state == TaskState::Ready;
            let deadline = slot.deadline.take();
            let detached = !slot.join_interest;
            slot.transition(TaskState::Cancelled);
            let body = slot.body.take();
            if let Some(wake) = &slot.wake {
                wake.flags.store(0, Ordering::SeqCst);
            }
            (was_ready, deadline, detached, body)
        };
        if was_ready {
            self.remove_ready(id);
        }
        if let Some(deadline) = deadline {
            self.sleepers.remove(&(deadline, id));
        }
        self.stats.cancelled += 1;
        if detached {
            self.reap(id);
        }
        drop(body);
        Some((was_ready, deadline))
    }

    /// Cancels a live task.
    ///
    /// Pending, ready, waiting and sleeping tasks settle as cancelled
    /// immediately, with their ready entry or deadline removed. A running task
    /// has its cancel flag set and observes it through
    /// [`TaskCtx::cancel_requested`]; cancellation then settles at the next step
    /// boundary unless the task returns [`Step::Done`] first.
    ///
    /// # Errors
    ///
    /// Returns [`CancelError::InvalidId`] for a stale or out-of-pool id and
    /// [`CancelError::NotLive`] when the task already settled.
    pub fn cancel(&mut self, id: TaskId) -> Result<(), CancelError> {
        let state = {
            let Some(slot) = self.slots.get(id.index()) else {
                return Err(CancelError::InvalidId);
            };
            if slot.generation != id.generation()
                || matches!(slot.state, TaskState::Free | TaskState::Retired)
            {
                return Err(CancelError::InvalidId);
            }
            slot.state
        };
        match state {
            TaskState::Pending | TaskState::Ready | TaskState::Waiting | TaskState::Sleeping => {
                if self.settle_cancel(id).is_some() {
                    Ok(())
                } else {
                    Err(CancelError::InvalidId)
                }
            }
            TaskState::Running => {
                self.slots[id.index()]
                    .flags()
                    .fetch_or(CANCEL, Ordering::SeqCst);
                Ok(())
            }
            TaskState::Completed | TaskState::Cancelled => Err(CancelError::NotLive),
            TaskState::Free | TaskState::Retired => Err(CancelError::InvalidId),
        }
    }

    /// Reaps `id` and returns its settled outcome, or `None` while it is live.
    ///
    /// A completed result is taken exactly once; the slot is released on the
    /// same call, bumping generation and letting later ids fail as stale.
    pub fn join(&mut self, id: TaskId) -> Option<JoinOutcome> {
        let outcome = {
            let slot = self.slots.get_mut(id.index())?;
            if slot.generation != id.generation() {
                return None;
            }
            match slot.state {
                TaskState::Completed => JoinOutcome::Done(
                    slot.result
                        .take()
                        .expect("a completed task keeps its result until join"),
                ),
                TaskState::Cancelled => JoinOutcome::Cancelled,
                _ => return None,
            }
        };
        self.reap(id);
        Some(outcome)
    }

    /// Releases join interest in `id`; a stale id is ignored.
    ///
    /// This does not cancel the task or its external I/O. If the task is
    /// already settled, its slot is released immediately. If it is still live,
    /// cleanup is deferred until it completes or is cancelled, then its storage
    /// is released without a join.
    pub fn drop_interest(&mut self, id: TaskId) {
        let settled = {
            let Some(slot) = self.slots.get_mut(id.index()) else {
                return;
            };
            if slot.generation != id.generation()
                || matches!(slot.state, TaskState::Free | TaskState::Retired)
            {
                return;
            }
            slot.join_interest = false;
            matches!(slot.state, TaskState::Completed | TaskState::Cancelled)
        };
        if settled {
            self.reap(id);
        }
    }

    /// Releases a settled task's storage; an exhausted generation retires.
    fn reap(&mut self, id: TaskId) {
        self.remove_ready(id);
        if let Some(deadline) = self.slots[id.index()].deadline.take() {
            self.sleepers.remove(&(deadline, id));
        }
        let slot = &mut self.slots[id.index()];
        debug_assert!(matches!(
            slot.state,
            TaskState::Completed | TaskState::Cancelled
        ));
        if let Some(wake) = &slot.wake {
            wake.flags.store(0, Ordering::SeqCst);
        }
        slot.wake = None;
        slot.ready_key = None;
        slot.deadline = None;
        slot.join_interest = false;
        slot.result = None;
        slot.body = None;
        if slot.generation == MAX_GENERATION {
            slot.transition(TaskState::Retired);
        } else {
            slot.generation += 1;
            slot.transition(TaskState::Free);
            self.free.push_back(id.index() as u16);
        }
        self.stats.reaped += 1;
    }

    /// Returns the earliest sleeping deadline, or `None` when no task sleeps.
    ///
    /// The caller passes this value to the shared timer service; the executor
    /// never programs a timer or polls the clock by itself.
    pub fn next_deadline(&self) -> Option<u64> {
        self.sleepers.first().map(|&(deadline, _)| deadline)
    }

    /// Iterates over every currently sleeping task and its absolute deadline
    /// in earliest-deadline order.
    ///
    /// Deadline bindings use this read-only view to synchronize per-task
    /// sleeping deadlines with a single one-shot timer service.
    pub fn sleeping_deadlines(&self) -> impl Iterator<Item = (TaskId, u64)> + '_ {
        self.sleepers.iter().map(|&(deadline, id)| (id, deadline))
    }

    #[cfg(feature = "deadline")]
    pub(crate) fn sleeping_count(&self) -> usize {
        self.sleepers.len()
    }

    #[cfg(feature = "deadline")]
    pub(crate) fn slot_deadline_status(
        &self,
        index: usize,
    ) -> Option<(u32, bool, bool, Option<u64>)> {
        let slot = self.slots.get(index)?;
        let sleeping = if slot.state == TaskState::Sleeping {
            slot.deadline
        } else {
            None
        };
        Some((
            slot.generation,
            slot.state == TaskState::Retired,
            slot.state.is_terminal(),
            sleeping,
        ))
    }

    /// Returns whether the worker has work it must not sleep past.
    ///
    /// True when a task is ready, a notification is pending or a producer is in
    /// flight, or a sleeping deadline is already due.
    pub fn schedulable(&self) -> bool {
        if !self.ready.is_empty() {
            return true;
        }
        if self.channel.has_pending() {
            return true;
        }
        match self.next_deadline() {
            Some(deadline) => self.clock.now() >= deadline,
            None => false,
        }
    }

    /// Arms the core's wake latch and rechecks pending work before blocking.
    ///
    /// The binding must first arm its latched notification wait and timer for
    /// [`next_deadline`](Self::next_deadline). If this returns `false`, disarm
    /// that wait and poll again. If it returns `true`, block on the armed
    /// registration: a concurrent producer signals it even between this check
    /// and blocking. [`new`](Self::new) is polling-only; a blocking worker must
    /// use [`with_notifier`](Self::with_notifier).
    pub fn prepare_sleep(&self) -> bool {
        self.channel.armed.store(true, Ordering::SeqCst);
        if self.schedulable() {
            self.channel.armed.store(false, Ordering::SeqCst);
            return false;
        }
        self.channel.armed.load(Ordering::SeqCst)
    }

    /// Returns the executor's counters.
    pub fn stats(&self) -> Stats {
        self.stats
    }
}

/// Settles a `Running` slot as `Cancelled` if its poll body unwinds, keeping
/// the executor consistent for remaining tasks and callers catching panics.
struct PollGuard<'a> {
    exec: &'a mut Executor,
    id: TaskId,
    wake: &'a WakeState,
    active: bool,
}

impl Drop for PollGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.wake.flags.store(0, Ordering::SeqCst);
        let slot = &mut self.exec.slots[self.id.index()];
        slot.transition(TaskState::Cancelled);
        slot.deadline = None;
        self.exec.stats.cancelled += 1;
        if !slot.join_interest {
            self.exec.reap(self.id);
        }
    }
}

/// Restores unconsumed hint bits to the channel if draining a word unwinds,
/// keeping later siblings in the same 64-slot word observable.
struct DrainWordGuard<'a> {
    exec: &'a mut Executor,
    word: usize,
    bits: u64,
}

impl Drop for DrainWordGuard<'_> {
    fn drop(&mut self) {
        if self.bits != 0 {
            self.exec.channel.requeue(self.word, self.bits);
        }
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        // Disarm the sleep latch and invalidate every slot before running any
        // task body destructor, so a destructor holding another task's waker
        // cannot mutate a live slot or signal a torn-down notifier. Handles
        // that were not handed back through `release_waker` still keep their
        // wake state, the channel and the notifier alive past this teardown.
        self.channel.armed.store(false, Ordering::SeqCst);
        for slot in &mut self.slots {
            if let Some(wake) = &slot.wake {
                wake.flags.store(0, Ordering::SeqCst);
            }
            slot.wake = None;
        }
        self.ready.clear();
        self.sleepers.clear();
        for slot in &mut self.slots {
            slot.body.take();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::FakeClock;
    use alloc::format;
    use alloc::rc::Rc;
    use alloc::string::ToString;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct DropGuard(Rc<Cell<u64>>);

    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[derive(Default)]
    struct CountingNotify {
        count: AtomicUsize,
    }

    impl Notify for CountingNotify {
        fn notify(&self) {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn executor(capacity: u16, budget: u16) -> Executor {
        Executor::new(
            Arc::new(FakeClock::new()),
            Config::new(capacity, budget).expect("valid test config"),
        )
    }

    fn executor_with(capacity: u16, budget: u16, clock: &Arc<FakeClock>) -> Executor {
        Executor::new(
            Arc::clone(clock) as Arc<dyn Clock>,
            Config::new(capacity, budget).expect("valid test config"),
        )
    }

    fn record_body(
        order: Rc<RefCell<Vec<u64>>>,
        value: u64,
    ) -> impl FnMut(&mut TaskCtx<'_>) -> Step {
        move |_| {
            order.borrow_mut().push(value);
            Step::Done { result: value }
        }
    }

    fn deadline_body(
        order: Rc<RefCell<Vec<u64>>>,
        value: u64,
        deadline: u64,
    ) -> impl FnMut(&mut TaskCtx<'_>) -> Step {
        let mut first = true;
        move |_| {
            order.borrow_mut().push(value);
            if first {
                first = false;
                Step::WaitDeadline { deadline }
            } else {
                Step::Done { result: value }
            }
        }
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn task_state_machine_accepts_only_legal_transitions() {
        let all = [
            TaskState::Free,
            TaskState::Pending,
            TaskState::Ready,
            TaskState::Running,
            TaskState::Waiting,
            TaskState::Sleeping,
            TaskState::Completed,
            TaskState::Cancelled,
            TaskState::Retired,
        ];
        let legal = [
            (TaskState::Free, TaskState::Pending),
            (TaskState::Pending, TaskState::Ready),
            (TaskState::Pending, TaskState::Cancelled),
            (TaskState::Ready, TaskState::Running),
            (TaskState::Ready, TaskState::Cancelled),
            (TaskState::Running, TaskState::Ready),
            (TaskState::Running, TaskState::Waiting),
            (TaskState::Running, TaskState::Sleeping),
            (TaskState::Running, TaskState::Completed),
            (TaskState::Running, TaskState::Cancelled),
            (TaskState::Waiting, TaskState::Ready),
            (TaskState::Waiting, TaskState::Cancelled),
            (TaskState::Sleeping, TaskState::Ready),
            (TaskState::Sleeping, TaskState::Cancelled),
            (TaskState::Completed, TaskState::Free),
            (TaskState::Completed, TaskState::Retired),
            (TaskState::Cancelled, TaskState::Free),
            (TaskState::Cancelled, TaskState::Retired),
        ];
        for from in all {
            for to in all {
                let expected = legal.contains(&(from, to));
                assert_eq!(from.can_transition_to(to), expected, "{from:?} -> {to:?}");
                assert_eq!(
                    from.transition(to),
                    if expected {
                        Ok(to)
                    } else {
                        Err(TransitionError::Illegal { from, to })
                    }
                );
            }
        }
        for state in [
            TaskState::Pending,
            TaskState::Ready,
            TaskState::Running,
            TaskState::Waiting,
            TaskState::Sleeping,
        ] {
            assert!(state.is_live());
        }
        for state in [
            TaskState::Free,
            TaskState::Completed,
            TaskState::Cancelled,
            TaskState::Retired,
        ] {
            assert!(!state.is_live());
        }
        assert!(TaskState::Completed.is_terminal());
        assert!(TaskState::Cancelled.is_terminal());
        assert!(!TaskState::Running.is_terminal());
    }

    #[test]
    fn configuration_and_errors_are_typed() {
        assert_eq!(Config::new(0, 1), Err(ConfigError::ZeroCapacity));
        assert_eq!(Config::new(1, 0), Err(ConfigError::ZeroBudget));
        let config = Config::new(3, 4).expect("valid config");
        assert_eq!(config.capacity(), 3);
        assert_eq!(config.budget(), 4);
        assert_eq!(Config::default().capacity(), 1024);
        assert_eq!(Config::default().budget(), 64);
        assert_eq!(
            AdmissionError::PoolFull.to_string(),
            "executor task pool is full"
        );
        assert_eq!(
            CancelError::InvalidId.to_string(),
            "task id is stale or out of pool"
        );
        assert_eq!(CancelError::NotLive.to_string(), "task is not live");
    }

    #[test]
    fn task_id_displays_and_reports_its_parts() {
        let id = TaskId::new(7, 3);
        assert_eq!(id.index(), 7);
        assert_eq!(id.generation(), 3);
        assert_eq!(id.to_string(), "task 7@3");
    }

    #[test]
    fn spawn_is_fifo_bounded_and_deterministic() {
        let mut exec = executor(2, 1);
        let order = Rc::new(RefCell::new(Vec::new()));
        let a = exec
            .spawn(record_body(Rc::clone(&order), 1))
            .expect("first task admitted");
        let b = exec
            .spawn(record_body(Rc::clone(&order), 2))
            .expect("second task admitted");
        assert_eq!(
            exec.spawn(record_body(Rc::clone(&order), 3)),
            Err(AdmissionError::PoolFull)
        );
        assert_eq!(exec.stats().spawned, 2, "a full pool changes nothing");
        assert_eq!(exec.state(a), Some(TaskState::Ready));
        assert_eq!(exec.state(b), Some(TaskState::Ready));

        let first = exec.poll();
        assert_eq!(first.ran, 1);
        assert_eq!(first.ready_after, 1);
        assert_eq!(order.borrow().as_slice(), &[1]);
        let second = exec.poll();
        assert_eq!(second.ran, 1);
        assert_eq!(second.ready_after, 0);
        assert_eq!(order.borrow().as_slice(), &[1, 2]);
        assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
        assert_eq!(exec.join(b), Some(JoinOutcome::Done(2)));
        assert_eq!(exec.stats().completed, 2);
    }

    #[test]
    fn completion_keeps_result_until_join_and_drops_body_once() {
        let drops = Rc::new(Cell::new(0));
        let mut exec = executor(1, 4);
        let guard = DropGuard(Rc::clone(&drops));
        let id = exec
            .spawn(move |_| {
                let _ = &guard;
                Step::Done { result: 9 }
            })
            .expect("spawn");
        assert_eq!(exec.join(id), None, "nothing settled yet");
        exec.poll();
        assert_eq!(drops.get(), 1, "the body is dropped at completion");
        assert_eq!(exec.state(id), Some(TaskState::Completed));
        assert_eq!(
            exec.spawn(|_| Step::Wait),
            Err(AdmissionError::PoolFull),
            "the result retains the slot until join"
        );
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(9)));
        assert_eq!(drops.get(), 1);
        assert_eq!(exec.state(id), None);
        assert_eq!(exec.join(id), None, "the slot was released");
        assert!(exec.spawn(|_| Step::Wait).is_ok());
    }

    #[test]
    fn late_wake_after_completion_is_dropped() {
        let mut exec = executor(1, 4);
        let id = exec.spawn(|_| Step::Done { result: 11 }).expect("spawn");
        let waker = exec.waker(id).expect("live waker");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Completed));
        assert!(waker.is_stale(), "settled occupancies invalidate flags");
        waker.wake_by_ref();
        waker.cancel();
        assert_eq!(exec.poll().ran, 0);
        assert_eq!(exec.state(id), Some(TaskState::Completed));
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(11)));
    }

    #[test]
    fn out_of_pool_and_wrong_generation_ids_are_rejected_without_panics() {
        let mut exec = executor(2, 4);
        let live = exec.spawn(|_| Step::Wait).expect("spawn");
        for id in [
            TaskId::new(2, 1),
            TaskId::new(u16::MAX, 1),
            TaskId::new(0, 99),
            TaskId::new(0, 0),
        ] {
            assert_eq!(exec.state(id), None);
            assert!(exec.waker(id).is_none());
            assert_eq!(exec.cancel(id), Err(CancelError::InvalidId));
            assert_eq!(exec.join(id), None);
            exec.drop_interest(id);
        }
        assert_eq!(exec.state(live), Some(TaskState::Ready));
    }

    #[test]
    fn stale_waker_cannot_touch_a_reused_slot() {
        let mut exec = executor(1, 4);
        let first = exec.spawn(|_| Step::Wait).expect("spawn");
        let old_waker = exec.waker(first).expect("waker");
        let old_state = Arc::clone(&old_waker.state);
        exec.cancel(first).expect("cancel");
        assert_eq!(exec.join(first), Some(JoinOutcome::Cancelled));
        assert!(old_waker.is_stale());

        let second = exec.spawn(|_| Step::Wait).expect("reused slot");
        assert_eq!(second.index(), first.index());
        assert_ne!(second.generation(), first.generation());
        let new_state = exec.slots[0]
            .wake
            .as_ref()
            .expect("spawn installed the slot wake state");
        assert!(
            !Arc::ptr_eq(&old_state, new_state),
            "each occupancy owns a distinct WakeState and flag word"
        );
        assert_eq!(
            old_state.flags.load(Ordering::SeqCst) & GEN_MASK,
            0,
            "the old occupancy's flag word was invalidated at reap"
        );
        assert_ne!(
            new_state.flags.load(Ordering::SeqCst) & GEN_MASK,
            0,
            "the new occupancy has its own valid generation"
        );
        exec.poll();
        assert_eq!(exec.state(second), Some(TaskState::Waiting));

        old_waker.wake_by_ref();
        old_waker.cancel();
        assert_eq!(
            exec.poll().ran,
            0,
            "old handles act on the old occupancy only"
        );
        assert_eq!(exec.state(second), Some(TaskState::Waiting));

        let new_waker = exec.waker(second).expect("new waker");
        new_waker.wake();
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.state(second), Some(TaskState::Waiting));
        exec.cancel(second).expect("cancel second");
        assert_eq!(exec.join(second), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn waker_vtable_coalesces_duplicates_and_rejects_stale_handles() {
        assert_send_sync::<Waker>();
        let mut exec = executor(1, 4);
        let runs = Rc::new(Cell::new(0));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |_| {
                    runs.set(runs.get() + 1);
                    Step::Wait
                }
            })
            .expect("spawn");
        exec.poll();
        assert_eq!(runs.get(), 1);

        let waker = exec.waker(id).expect("waker");
        assert_eq!(waker.id(), id);
        assert!(format!("{waker:?}").contains("Waker"));
        let vtable = waker.vtable();
        for _ in 0..100 {
            waker.wake_by_ref();
        }
        waker.clone().wake();
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1, "duplicate wakes coalesce into one run");
        assert_eq!(outcome.woken, 1);
        assert_eq!(runs.get(), 2);
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        assert_eq!(exec.poll().ran, 0, "no wake remains after the run");

        exec.cancel(id).expect("cancel");
        assert!(waker.is_stale());
        assert!(vtable.is_stale(waker.state()));
        vtable.wake_by_ref(waker.state());
        waker.wake();
        assert_eq!(exec.poll().ran, 0);
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn waker_lookups_share_one_state_per_occupancy() {
        let mut exec = executor(2, 4);
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        let slot_state = Arc::clone(
            exec.slots[id.index()]
                .wake
                .as_ref()
                .expect("spawn installed the slot wake state"),
        );
        let first = exec.waker(id).expect("waker");
        let second = exec.waker(id).expect("waker");
        assert!(
            core::ptr::eq(first.state(), second.state()),
            "lookups clone the occupancy's shared wake state"
        );
        assert!(
            Arc::ptr_eq(&first.state, &slot_state),
            "the slot and its wakers share one WakeState allocation"
        );
        first.wake();
        assert!(
            core::ptr::eq(first.state(), second.state()),
            "a borrowed wake keeps the shared state alive"
        );
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
    }

    #[test]
    fn remote_cancellations_compact_ready_and_sleeping_entries_once() {
        let clock = Arc::new(FakeClock::new());
        let mut exec = executor_with(256, 256, &clock);
        let mut ids = Vec::new();
        let mut wakers = Vec::new();
        for _ in 0..128 {
            let id = exec
                .spawn(|_| Step::WaitDeadline { deadline: 1_000 })
                .expect("spawn");
            wakers.push(exec.waker(id).expect("waker"));
            ids.push(id);
        }
        assert_eq!(exec.poll().ran, 128);
        for waker in &wakers {
            waker.cancel();
        }
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 0);
        assert_eq!(outcome.cancelled, 128);
        assert_eq!(outcome.ready_after, 0);
        assert_eq!(exec.next_deadline(), None);
        assert!(exec.sleepers.is_empty());
        for id in ids {
            assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        }

        let mut exec = executor_with(256, 256, &clock);
        let mut ids = Vec::new();
        let mut wakers = Vec::new();
        for _ in 0..256 {
            let id = exec.spawn(|_| Step::Wait).expect("spawn");
            wakers.push(exec.waker(id).expect("waker"));
            ids.push(id);
        }
        for waker in &wakers {
            waker.cancel();
        }
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 0);
        assert_eq!(outcome.cancelled, 256);
        assert_eq!(outcome.ready_after, 0);
        assert!(exec.ready.is_empty());
        for id in ids {
            assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        }
    }

    #[test]
    fn budget_bounds_a_batch_and_yield_requeues_at_the_tail() {
        let mut exec = executor(4, 2);
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut ids = Vec::new();
        for value in 1..=4 {
            let order = Rc::clone(&order);
            let mut first = true;
            ids.push(
                exec.spawn(move |_| {
                    order.borrow_mut().push(value);
                    if first {
                        first = false;
                        Step::Yield
                    } else {
                        Step::Done { result: value }
                    }
                })
                .expect("spawn"),
            );
        }
        let first = exec.poll();
        assert_eq!(first.ran, 2);
        assert_eq!(
            first.ready_after, 4,
            "yielded tasks requeue behind the rest"
        );
        assert_eq!(order.borrow().as_slice(), &[1, 2]);
        let second = exec.poll();
        assert_eq!(second.ran, 2);
        assert_eq!(second.ready_after, 4);
        assert_eq!(order.borrow().as_slice(), &[1, 2, 3, 4]);
        let third = exec.poll();
        assert_eq!(third.ran, 2);
        assert_eq!(third.ready_after, 2);
        assert_eq!(order.borrow().as_slice(), &[1, 2, 3, 4, 1, 2]);
        let fourth = exec.poll();
        assert_eq!(fourth.ran, 2);
        assert_eq!(fourth.ready_after, 0);
        assert_eq!(order.borrow().as_slice(), &[1, 2, 3, 4, 1, 2, 3, 4]);
        for (index, id) in ids.into_iter().enumerate() {
            assert_eq!(exec.join(id), Some(JoinOutcome::Done(index as u64 + 1)));
        }
    }

    #[test]
    fn wake_while_ready_coalesces_with_the_queued_run() {
        let mut exec = executor(1, 4);
        let runs = Rc::new(Cell::new(0));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |_| {
                    runs.set(runs.get() + 1);
                    Step::Done { result: runs.get() }
                }
            })
            .expect("spawn");
        let waker = exec.waker(id).expect("waker");
        waker.wake_by_ref();
        waker.wake_by_ref();
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.ready_after, 0);
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(1)));
    }

    #[test]
    fn wake_during_poll_before_wait_requeues_instead_of_sleeping() {
        let mut exec = executor(1, 1);
        let runs = Rc::new(Cell::new(0));
        let slot: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                let slot = Rc::clone(&slot);
                move |_| {
                    let n = runs.get() + 1;
                    runs.set(n);
                    if n == 1 {
                        let waker = slot.borrow().clone().expect("waker installed");
                        waker.wake();
                        Step::Wait
                    } else {
                        Step::Done { result: n }
                    }
                }
            })
            .expect("spawn");
        *slot.borrow_mut() = Some(exec.waker(id).expect("waker"));
        let first = exec.poll();
        assert_eq!(first.ran, 1);
        assert_eq!(first.woken, 0, "not a sleep-to-wake transition");
        assert_eq!(
            exec.state(id),
            Some(TaskState::Ready),
            "early wake requeues instead of sleeping"
        );
        assert_eq!(first.ready_after, 1);
        let second = exec.poll();
        assert_eq!(second.ran, 1);
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(2)));
    }

    #[test]
    fn self_wake_storm_is_bounded_and_a_single_wake_is_not_permanent() {
        let mut exec = executor(1, 4);
        let runs = Rc::new(Cell::new(0));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |ctx| {
                    runs.set(runs.get() + 1);
                    ctx.wake();
                    Step::Wait
                }
            })
            .expect("spawn");
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 4, "exactly the budget ran in one batch");
        assert_eq!(runs.get(), 4);
        assert_eq!(outcome.ready_after, 1);
        assert!(exec.schedulable());
        exec.cancel(id).expect("cancel");
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));

        let runs = Rc::new(Cell::new(0));
        let mut exec = executor(1, 4);
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |ctx| {
                    let n = runs.get() + 1;
                    runs.set(n);
                    if n == 1 {
                        ctx.wake();
                    }
                    Step::Wait
                }
            })
            .expect("spawn");
        assert_eq!(exec.poll().ran, 2);
        assert_eq!(runs.get(), 2);
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        assert_eq!(exec.poll().ran, 0);
    }

    #[test]
    fn deadlines_order_earliest_first_and_wake_removes_the_entry() {
        let clock = Arc::new(FakeClock::new());
        let mut exec = executor_with(3, 4, &clock);
        let order = Rc::new(RefCell::new(Vec::new()));
        let a = exec
            .spawn(deadline_body(Rc::clone(&order), 1, 200))
            .expect("spawn a");
        let b = exec
            .spawn(deadline_body(Rc::clone(&order), 2, 100))
            .expect("spawn b");
        let first = exec.poll();
        assert_eq!(first.ran, 2);
        assert_eq!(first.due, 0);
        assert_eq!(order.borrow().as_slice(), &[1, 2]);
        assert_eq!(exec.state(a), Some(TaskState::Sleeping));
        assert_eq!(exec.state(b), Some(TaskState::Sleeping));
        assert_eq!(exec.next_deadline(), Some(100));

        clock.advance(99);
        let quiet = exec.poll();
        assert_eq!(quiet.ran, 0);
        assert_eq!(quiet.due, 0);
        assert_eq!(exec.next_deadline(), Some(100));

        clock.advance(1);
        let due = exec.poll();
        assert_eq!(due.due, 1);
        assert_eq!(due.ran, 1);
        assert_eq!(order.borrow().as_slice(), &[1, 2, 2]);
        assert_eq!(exec.state(b), Some(TaskState::Completed));
        assert_eq!(exec.state(a), Some(TaskState::Sleeping));
        assert_eq!(exec.next_deadline(), Some(200));

        let waker = exec.waker(a).expect("waker");
        waker.wake();
        let woken = exec.poll();
        assert_eq!(woken.woken, 1);
        assert_eq!(woken.ran, 1);
        assert_eq!(order.borrow().as_slice(), &[1, 2, 2, 1]);
        assert_eq!(exec.state(a), Some(TaskState::Completed));
        assert_eq!(exec.next_deadline(), None);
        assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
        assert_eq!(exec.join(b), Some(JoinOutcome::Done(2)));
    }

    #[test]
    fn already_due_deadline_runs_again_without_sleeping() {
        let mut exec = executor(1, 4);
        let runs = Rc::new(Cell::new(0));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |_| {
                    let n = runs.get() + 1;
                    runs.set(n);
                    if n >= 2 {
                        Step::Done { result: n }
                    } else {
                        Step::WaitDeadline { deadline: 0 }
                    }
                }
            })
            .expect("spawn");
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 2);
        assert_eq!(runs.get(), 2);
        assert_eq!(exec.next_deadline(), None);
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(2)));
    }

    #[test]
    fn deadline_reached_during_a_task_runs_later_in_the_same_batch() {
        let clock = Arc::new(FakeClock::new());
        let mut exec = executor_with(2, 4, &clock);
        let sleeper_runs = Rc::new(Cell::new(0));
        let sleeper = exec
            .spawn({
                let runs = Rc::clone(&sleeper_runs);
                move |_| {
                    runs.set(runs.get() + 1);
                    if runs.get() == 1 {
                        Step::WaitDeadline { deadline: 100 }
                    } else {
                        Step::Done { result: 9 }
                    }
                }
            })
            .expect("spawn sleeper");
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.state(sleeper), Some(TaskState::Sleeping));
        assert_eq!(exec.next_deadline(), Some(100));

        let driver = exec
            .spawn({
                let clock = Arc::clone(&clock);
                move |_| {
                    clock.set(100);
                    Step::Done { result: 1 }
                }
            })
            .expect("spawn driver");
        let outcome = exec.poll();
        assert_eq!(outcome.due, 1, "the deadline became due during the batch");
        assert_eq!(outcome.ran, 2, "the due sleeper ran in the same batch");
        assert_eq!(exec.join(driver), Some(JoinOutcome::Done(1)));
        assert_eq!(exec.join(sleeper), Some(JoinOutcome::Done(9)));
    }

    #[test]
    fn waking_a_sleeper_removes_its_deadline_entry_immediately() {
        let mut exec = executor(1, 4);
        let id = exec
            .spawn(|_| Step::WaitDeadline { deadline: u64::MAX })
            .expect("spawn");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Sleeping));
        assert_eq!(exec.next_deadline(), Some(u64::MAX));
        let waker = exec.waker(id).expect("waker");
        for _ in 0..1000 {
            waker.wake_by_ref();
            let outcome = exec.poll();
            assert_eq!(outcome.woken, 1);
            assert_eq!(outcome.due, 0);
            assert_eq!(exec.state(id), Some(TaskState::Sleeping));
            assert_eq!(exec.sleepers.len(), 1, "at most one live deadline");
            assert_eq!(exec.next_deadline(), Some(u64::MAX));
        }
        exec.cancel(id).expect("cancel");
        assert_eq!(exec.next_deadline(), None);
        assert!(exec.sleepers.is_empty());
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn deadline_and_wake_race_requeues_once() {
        let clock = Arc::new(FakeClock::new());
        let mut exec = executor_with(1, 4, &clock);
        let runs = Rc::new(Cell::new(0));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |_| {
                    let n = runs.get() + 1;
                    runs.set(n);
                    if n == 1 {
                        Step::WaitDeadline { deadline: 100 }
                    } else {
                        Step::Done { result: n }
                    }
                }
            })
            .expect("spawn");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Sleeping));
        let waker = exec.waker(id).expect("waker");
        clock.advance(100);
        waker.wake_by_ref();
        let outcome = exec.poll();
        assert_eq!(outcome.due, 1);
        assert_eq!(outcome.woken, 0, "wake coalesced with the due sleeper");
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.ready_after, 0);
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(2)));
    }

    #[test]
    fn woken_task_requeues_behind_ready_work_and_respects_budget() {
        let mut exec = executor(3, 2);
        let order = Rc::new(RefCell::new(Vec::new()));
        let c_id = exec.spawn(|_| Step::Wait).expect("spawn c");
        let c_waker = exec.waker(c_id).expect("c waker");
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.state(c_id), Some(TaskState::Waiting));
        let a = exec
            .spawn({
                let order = Rc::clone(&order);
                let c_waker = c_waker.clone();
                move |_| {
                    order.borrow_mut().push(1);
                    c_waker.wake_by_ref();
                    Step::Done { result: 1 }
                }
            })
            .expect("spawn a");
        let b = exec
            .spawn({
                let order = Rc::clone(&order);
                move |_| {
                    order.borrow_mut().push(2);
                    Step::Done { result: 2 }
                }
            })
            .expect("spawn b");
        let first = exec.poll();
        assert_eq!(first.ran, 2);
        assert_eq!(first.ready_after, 1);
        assert_eq!(order.borrow().as_slice(), &[1, 2]);
        assert_eq!(exec.state(a), Some(TaskState::Completed));
        assert_eq!(exec.state(b), Some(TaskState::Completed));
        assert_eq!(exec.state(c_id), Some(TaskState::Ready));
        let second = exec.poll();
        assert_eq!(second.ran, 1);
        assert_eq!(second.ready_after, 0);
        assert_eq!(exec.state(c_id), Some(TaskState::Waiting));
        assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
        assert_eq!(exec.join(b), Some(JoinOutcome::Done(2)));
    }

    #[test]
    fn cancel_ready_task_never_runs_and_drops_body_once() {
        let drops = Rc::new(Cell::new(0));
        let mut exec = executor(2, 4);
        let guard = DropGuard(Rc::clone(&drops));
        let id = exec
            .spawn(move |_| {
                let _ = &guard;
                panic!("a cancelled ready task must not run")
            })
            .expect("spawn");
        exec.cancel(id).expect("cancel ready");
        assert_eq!(drops.get(), 1, "the body drops at cancellation");
        assert_eq!(exec.state(id), Some(TaskState::Cancelled));
        assert!(exec.ready.is_empty());
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 0);
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        assert_eq!(drops.get(), 1);
        assert_eq!(exec.state(id), None);
    }

    #[test]
    fn cancelling_many_queued_tasks_scales_before_poll() {
        const TASKS: usize = 20_000;
        let mut exec = executor(TASKS as u16, 64);
        let mut ids = Vec::with_capacity(TASKS);
        for _ in 0..TASKS {
            ids.push(exec.spawn(|_| Step::Done { result: 1 }).expect("spawn"));
        }
        for id in &ids {
            exec.cancel(*id).expect("cancel queued task");
        }
        assert!(
            exec.ready.is_empty(),
            "cancelled entries are removed without a queue scan"
        );
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 0);
        assert_eq!(outcome.ready_after, 0);
        for id in ids {
            assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        }
    }

    /// Calls a registered waker's cancel once when dropped, modelling a remote
    /// producer publishing cancellation during another task's cleanup.
    struct CancelOnDrop {
        waker: Rc<RefCell<Option<Waker>>>,
        drops: Rc<Cell<u64>>,
    }

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
            if let Some(waker) = self.waker.borrow_mut().take() {
                waker.cancel();
            }
        }
    }

    #[test]
    fn cancel_after_drain_before_dispatch_settles_without_running_body() {
        let mut exec = executor(4, 4);
        let drops_c = Rc::new(Cell::new(0));
        let drops_d = Rc::new(Cell::new(0));
        let drops_b = Rc::new(Cell::new(0));
        let waker_b_for_c: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));

        // C waits; when C is cancelled, dropping its body cancels B.
        let c = exec
            .spawn({
                let guard = CancelOnDrop {
                    waker: Rc::clone(&waker_b_for_c),
                    drops: Rc::clone(&drops_c),
                };
                let mut started = false;
                move |_| {
                    let _ = &guard;
                    assert!(!started, "cancelled C body must not run again");
                    started = true;
                    Step::Wait
                }
            })
            .expect("spawn c");
        let waker_c = exec.waker(c).expect("c waker");

        // D waits; when D is cancelled by A, dropping its body cancels C.
        let d = exec
            .spawn({
                let guard = CancelOnDrop {
                    waker: Rc::new(RefCell::new(Some(waker_c))),
                    drops: Rc::clone(&drops_d),
                };
                let mut started = false;
                move |_| {
                    let _ = &guard;
                    assert!(!started, "cancelled D body must not run again");
                    started = true;
                    Step::Wait
                }
            })
            .expect("spawn d");
        let waker_d = exec.waker(d).expect("d waker");
        assert_eq!(exec.poll().ran, 2, "C and D enter Waiting");
        assert_eq!(exec.state(c), Some(TaskState::Waiting));
        assert_eq!(exec.state(d), Some(TaskState::Waiting));

        // A cancels D during its body. The step-boundary drain drops D's body,
        // which publishes C's cancel after that drain snapshotted its bits. The
        // next iteration pops B first, then its drain drops C's body, which
        // publishes B's cancel after that drain snapshotted too. B is therefore
        // Ready+CANCEL at dispatch with its hint still pending.
        let a = exec
            .spawn(move |_| {
                waker_d.cancel();
                Step::Done { result: 1 }
            })
            .expect("spawn a");
        let b = exec
            .spawn({
                let guard = DropGuard(Rc::clone(&drops_b));
                move |_| {
                    let _ = &guard;
                    panic!("cancelled B body must not run");
                }
            })
            .expect("spawn b");
        *waker_b_for_c.borrow_mut() = Some(exec.waker(b).expect("b waker"));

        let outcome = exec.poll();
        assert_eq!(
            outcome.ran, 1,
            "only A ran; B was cancelled before dispatch"
        );
        assert_eq!(outcome.cancelled, 3, "D, C and B each settled once");
        assert_eq!(exec.stats().cancelled, 3);
        assert_eq!(drops_c.get(), 1);
        assert_eq!(drops_d.get(), 1);
        assert_eq!(drops_b.get(), 1);
        assert_eq!(exec.state(b), Some(TaskState::Cancelled));
        assert_eq!(exec.join(b), Some(JoinOutcome::Cancelled));
        assert_eq!(exec.stats().cancelled, 3, "B's cancel is counted once");
        assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
    }

    #[test]
    fn cancel_waiting_and_sleeping_tasks_removes_queue_and_deadline() {
        let mut exec = executor(2, 4);
        let waiting = exec.spawn(|_| Step::Wait).expect("spawn waiting");
        let sleeping = exec
            .spawn(|_| Step::WaitDeadline { deadline: 50 })
            .expect("spawn sleeping");
        exec.poll();
        assert_eq!(exec.state(waiting), Some(TaskState::Waiting));
        assert_eq!(exec.state(sleeping), Some(TaskState::Sleeping));
        assert_eq!(exec.next_deadline(), Some(50));
        exec.cancel(waiting).expect("cancel waiting");
        exec.cancel(sleeping).expect("cancel sleeping");
        assert_eq!(exec.next_deadline(), None);
        assert!(exec.sleepers.is_empty());
        assert_eq!(exec.state(waiting), Some(TaskState::Cancelled));
        assert_eq!(exec.state(sleeping), Some(TaskState::Cancelled));
        assert_eq!(exec.cancel(waiting), Err(CancelError::NotLive));
        assert_eq!(exec.cancel(sleeping), Err(CancelError::NotLive));
        assert_eq!(exec.join(waiting), Some(JoinOutcome::Cancelled));
        assert_eq!(exec.join(sleeping), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn cancel_running_task_observes_the_flag_and_settles_once() {
        let mut exec = executor(2, 4);
        let slot: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let drops = Rc::new(Cell::new(0));
        let guard = DropGuard(Rc::clone(&drops));
        let id = exec
            .spawn({
                let slot = Rc::clone(&slot);
                move |ctx| {
                    let _ = &guard;
                    let waker = slot.borrow().clone().expect("waker installed");
                    waker.cancel();
                    assert!(ctx.cancel_requested());
                    Step::Cancelled
                }
            })
            .expect("spawn");
        *slot.borrow_mut() = Some(exec.waker(id).expect("waker"));
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.cancelled, 1);
        assert_eq!(drops.get(), 1);
        assert_eq!(exec.state(id), Some(TaskState::Cancelled));
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        assert_eq!(exec.cancel(id), Err(CancelError::InvalidId));
    }

    #[test]
    fn completion_wins_when_running_task_returns_done_after_cancel_request() {
        let mut exec = executor(1, 4);
        let slot: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let id = exec
            .spawn({
                let slot = Rc::clone(&slot);
                move |_| {
                    let waker = slot.borrow().clone().expect("waker installed");
                    waker.cancel();
                    Step::Done { result: 7 }
                }
            })
            .expect("spawn");
        *slot.borrow_mut() = Some(exec.waker(id).expect("waker"));
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.cancelled, 0);
        assert_eq!(
            exec.state(id),
            Some(TaskState::Completed),
            "completion wins over a pending cancel request"
        );
        assert_eq!(exec.cancel(id), Err(CancelError::NotLive));
        assert!(exec.waker(id).is_none());
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(7)));
    }

    #[test]
    fn running_cancel_request_settles_at_step_boundary_when_task_waits() {
        let mut exec = executor(1, 4);
        let slot: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let drops = Rc::new(Cell::new(0));
        let guard = DropGuard(Rc::clone(&drops));
        let id = exec
            .spawn({
                let slot = Rc::clone(&slot);
                move |_| {
                    let _ = &guard;
                    let waker = slot.borrow().clone().expect("waker installed");
                    waker.cancel();
                    Step::Wait
                }
            })
            .expect("spawn");
        *slot.borrow_mut() = Some(exec.waker(id).expect("waker"));
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.cancelled, 1);
        assert_eq!(drops.get(), 1);
        assert_eq!(exec.state(id), Some(TaskState::Cancelled));
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn executor_cancel_on_running_sets_flag_without_settling() {
        let mut exec = executor(1, 4);
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        // Reach Running directly to exercise the running branch; a
        // single-threaded poll cannot reenter Executor::cancel.
        exec.slots[0].state = TaskState::Running;
        assert_eq!(exec.cancel(id), Ok(()));
        assert_eq!(exec.state(id), Some(TaskState::Running));
        assert_ne!(
            exec.slots[0]
                .wake
                .as_ref()
                .expect("live wake state")
                .flags
                .load(Ordering::SeqCst)
                & CANCEL,
            0
        );
        assert!(exec.ready.is_empty());
    }

    #[test]
    fn drop_interest_defers_cleanup_until_settle_and_drops_late_wakes() {
        let drops = Rc::new(Cell::new(0));
        let mut exec = executor(1, 4);
        let runs = Rc::new(Cell::new(0));
        let guard = DropGuard(Rc::clone(&drops));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |_| {
                    let _ = &guard;
                    let n = runs.get() + 1;
                    runs.set(n);
                    if n == 1 {
                        Step::Wait
                    } else {
                        Step::Done { result: 5 }
                    }
                }
            })
            .expect("spawn");
        let waker = exec.waker(id).expect("waker");
        exec.drop_interest(id);
        assert_eq!(exec.state(id), Some(TaskState::Ready));
        assert_eq!(
            exec.spawn(|_| Step::Wait),
            Err(AdmissionError::PoolFull),
            "a detached live task still owns its slot"
        );
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        assert_eq!(drops.get(), 0, "drop interest does not cancel the task");
        waker.wake_by_ref();
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1);
        assert_eq!(drops.get(), 1);
        assert_eq!(exec.state(id), None, "detached settle released the slot");
        assert!(waker.is_stale());
        assert_eq!(exec.join(id), None);
        let replacement = exec
            .spawn(|_| Step::Done { result: 1 })
            .expect("replacement spawn");
        assert_eq!(replacement.index(), id.index());
        assert_ne!(replacement.generation(), id.generation());
        waker.wake();
        exec.poll();
        assert_eq!(exec.join(replacement), Some(JoinOutcome::Done(1)));
    }

    #[test]
    fn drop_interest_on_settled_task_releases_slot_immediately() {
        let mut exec = executor(1, 4);
        let id = exec.spawn(|_| Step::Done { result: 1 }).expect("spawn");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Completed));
        assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));
        exec.drop_interest(id);
        assert_eq!(exec.state(id), None);
        assert_eq!(exec.join(id), None, "the result was dropped with interest");
        assert!(exec.spawn(|_| Step::Wait).is_ok());
    }

    #[test]
    fn detached_cancellation_reaps_immediately_and_frees_capacity() {
        let drops = Rc::new(Cell::new(0));
        let mut exec = executor(1, 4);
        let guard = DropGuard(Rc::clone(&drops));
        let id = exec
            .spawn(move |_| {
                let _ = &guard;
                Step::WaitDeadline { deadline: 99 }
            })
            .expect("spawn");
        exec.poll();
        assert_eq!(exec.next_deadline(), Some(99));
        exec.drop_interest(id);
        assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));
        exec.cancel(id).expect("cancel detached sleeper");
        assert_eq!(drops.get(), 1);
        assert_eq!(exec.state(id), None);
        assert_eq!(exec.next_deadline(), None);
        assert!(exec.spawn(|_| Step::Wait).is_ok());
    }

    #[test]
    fn executor_drop_releases_live_bodies_once_and_stales_wakers() {
        let drops = Rc::new(Cell::new(0));
        let wakers = {
            let mut exec = executor(3, 4);
            let mut wakers = Vec::new();
            for _ in 0..3 {
                let guard = DropGuard(Rc::clone(&drops));
                let id = exec
                    .spawn(move |_| {
                        let _ = &guard;
                        Step::Wait
                    })
                    .expect("spawn");
                wakers.push(exec.waker(id).expect("waker"));
            }
            assert_eq!(exec.poll().ran, 3);
            wakers
        };
        assert_eq!(drops.get(), 3);
        for waker in &wakers {
            assert!(waker.is_stale());
            waker.wake_by_ref();
            waker.cancel();
        }
        assert_eq!(drops.get(), 3);
    }

    /// Notifier whose destructor count and dropping thread are observable.
    struct DropNotify {
        drops: Arc<AtomicUsize>,
        drop_thread: Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
    }

    impl Notify for DropNotify {
        fn notify(&self) {}
    }

    impl Drop for DropNotify {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
            *self.drop_thread.lock().expect("drop thread record") =
                Some(std::thread::current().id());
        }
    }

    #[test]
    fn interrupt_registration_hands_wakers_back_for_worker_release() {
        use std::sync::mpsc;

        let drops = Arc::new(AtomicUsize::new(0));
        let drop_thread: Arc<std::sync::Mutex<Option<std::thread::ThreadId>>> =
            Arc::new(std::sync::Mutex::new(None));
        let notifier: Arc<dyn Notify> = Arc::new(DropNotify {
            drops: Arc::clone(&drops),
            drop_thread: Arc::clone(&drop_thread),
        });
        let mut exec = Executor::with_notifier(
            Arc::new(FakeClock::new()),
            Config::new(1, 4).expect("valid config"),
            notifier,
        );
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        exec.poll();
        let waker = exec.waker(id).expect("waker");

        // Reaping releases only the slot's share; the retained handle keeps
        // the wake state, the channel and the notifier alive.
        exec.cancel(id).expect("cancel");
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // A simulated interrupt registration owns the handle and hands it back
        // to worker context instead of dropping it.
        let (handoff, handed_back) = mpsc::channel::<Waker>();
        let (release, released) = mpsc::channel::<()>();
        let worker = std::thread::current().id();
        let interrupt_drops = Arc::clone(&drops);
        let interrupt_thread = Arc::clone(&drop_thread);
        let interrupt = std::thread::spawn(move || {
            let interrupt_id = std::thread::current().id();
            handoff.send(waker).expect("hand off the waker");
            released.recv().expect("wait for the worker release");
            assert_eq!(interrupt_drops.load(Ordering::SeqCst), 1);
            let record = *interrupt_thread.lock().expect("record");
            assert_ne!(
                record,
                Some(interrupt_id),
                "the notifier destructor did not run in interrupt context"
            );
        });
        let handed_back = handed_back.recv().expect("worker receives the waker");
        exec.release_waker(handed_back);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // With every handle handed back, executor teardown on the worker drops
        // the channel and runs the notifier destructor there.
        drop(exec);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(
            *drop_thread.lock().expect("record"),
            Some(worker),
            "the notifier destructor ran on the worker"
        );
        release.send(()).expect("release the interrupt thread");
        interrupt.join().expect("interrupt thread joined");
    }

    #[test]
    fn retained_waker_keeps_the_notifier_alive_past_executor_teardown() {
        let drops = Arc::new(AtomicUsize::new(0));
        let drop_thread: Arc<std::sync::Mutex<Option<std::thread::ThreadId>>> =
            Arc::new(std::sync::Mutex::new(None));
        let notifier: Arc<dyn Notify> = Arc::new(DropNotify {
            drops: Arc::clone(&drops),
            drop_thread: Arc::clone(&drop_thread),
        });
        let mut exec = Executor::with_notifier(
            Arc::new(FakeClock::new()),
            Config::new(1, 4).expect("valid config"),
            notifier,
        );
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        exec.poll();
        let waker = exec.waker(id).expect("waker");
        exec.cancel(id).expect("cancel");
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));

        // Teardown does not free the channel or the notifier while a handle is
        // retained; the last handle owns the release, so interrupt-context
        // registrations must hand handles back before teardown.
        drop(exec);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(drop_thread.lock().expect("record").is_none());
        drop(waker);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(
            *drop_thread.lock().expect("record"),
            Some(std::thread::current().id()),
            "the retained handle releases the notifier on its final drop"
        );
    }

    #[test]
    fn generation_exhaustion_retires_slot_instead_of_wrapping() {
        let mut exec = executor(1, 4);
        exec.slots[0].generation = MAX_GENERATION;
        let id = exec.spawn(|_| Step::Wait).expect("spawn at max generation");
        assert_eq!(id.generation(), MAX_GENERATION);
        let waker = exec.waker(id).expect("waker");
        exec.cancel(id).expect("cancel");
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
        assert!(waker.is_stale());
        assert_eq!(exec.state(id), None);
        assert!(exec.free.is_empty());
        assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));
        assert_eq!(exec.stats().reaped, 1);
    }

    #[test]
    fn wake_and_cancel_race_settles_once_with_cancel_winning_coalesced_flags() {
        let mut exec = executor(1, 4);
        let runs = Rc::new(Cell::new(0));
        let id = exec
            .spawn({
                let runs = Rc::clone(&runs);
                move |_| {
                    runs.set(runs.get() + 1);
                    Step::Wait
                }
            })
            .expect("spawn");
        exec.poll();
        let waker = exec.waker(id).expect("waker");
        waker.wake_by_ref();
        waker.cancel();
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 0);
        assert_eq!(outcome.cancelled, 1, "cancel wins a same-drain race");
        assert_eq!(runs.get(), 1);
        assert_eq!(exec.state(id), Some(TaskState::Cancelled));
        assert!(waker.is_stale());
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn cancellations_after_settle_are_typed_and_late_wakes_dropped() {
        let mut exec = executor(2, 4);
        let completed = exec
            .spawn(|_| Step::Done { result: 3 })
            .expect("spawn completed");
        let completed_waker = exec.waker(completed).expect("waker");
        let cancelled = exec.spawn(|_| Step::Wait).expect("spawn cancelled");
        exec.cancel(cancelled).expect("cancel");
        exec.poll();
        assert_eq!(exec.cancel(completed), Err(CancelError::NotLive));
        assert_eq!(exec.cancel(cancelled), Err(CancelError::NotLive));
        completed_waker.wake();
        assert_eq!(exec.poll().ran, 0);
        assert_eq!(exec.join(completed), Some(JoinOutcome::Done(3)));
        assert_eq!(exec.join(cancelled), Some(JoinOutcome::Cancelled));
        assert_eq!(exec.cancel(completed), Err(CancelError::InvalidId));
    }

    #[test]
    fn prepare_sleep_rechecks_work_and_arms_the_latch() {
        let clock = Arc::new(FakeClock::new());
        let notify = Arc::new(CountingNotify::default());
        let notifier: Arc<dyn Notify> = notify.clone();
        let mut exec = Executor::with_notifier(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Config::new(1, 4).expect("valid config"),
            notifier,
        );
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        assert!(exec.schedulable(), "ready work blocks sleep");
        assert!(!exec.prepare_sleep());
        assert_eq!(notify.count.load(Ordering::SeqCst), 0);
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        assert!(!exec.schedulable());
        assert!(exec.prepare_sleep(), "idle worker arms the latch");

        let waker = exec.waker(id).expect("waker");
        waker.wake_by_ref();
        assert_eq!(
            notify.count.load(Ordering::SeqCst),
            1,
            "a late wake consumes the armed latch"
        );
        assert!(exec.schedulable());
        assert!(!exec.prepare_sleep());
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));

        // An unarmed wake publishes a hint without calling the notifier, but
        // the pending hint still prevents sleeping.
        waker.wake_by_ref();
        assert_eq!(notify.count.load(Ordering::SeqCst), 1);
        assert!(exec.schedulable());
        assert!(!exec.prepare_sleep());
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        exec.cancel(id).expect("cancel");
        exec.join(id);
        assert!(!exec.schedulable());
    }

    #[test]
    fn prepare_sleep_respects_due_deadlines() {
        let clock = Arc::new(FakeClock::new());
        let notify = Arc::new(CountingNotify::default());
        let notifier: Arc<dyn Notify> = notify.clone();
        let mut exec = Executor::with_notifier(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Config::new(1, 4).expect("valid config"),
            notifier,
        );
        clock.set(1000);
        let id = exec
            .spawn({
                let mut first = true;
                move |_| {
                    if first {
                        first = false;
                        Step::WaitDeadline { deadline: 1500 }
                    } else {
                        Step::Done { result: 3 }
                    }
                }
            })
            .expect("spawn");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Sleeping));
        assert_eq!(exec.next_deadline(), Some(1500));
        assert!(!exec.schedulable());
        assert!(exec.prepare_sleep());
        assert_eq!(notify.count.load(Ordering::SeqCst), 0);
        clock.set(1500);
        assert!(
            exec.schedulable(),
            "a due deadline prevents sleeping past it"
        );
        assert!(!exec.prepare_sleep());
        exec.poll();
        assert_eq!(exec.join(id), Some(JoinOutcome::Done(3)));
    }

    #[test]
    fn publication_gap_blocks_sleep_and_flag_scan_reaches_task() {
        use std::sync::mpsc;

        let mut exec = executor(1, 4);
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        let waker = exec.waker(id).expect("waker");
        let (published, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            waker.state.notify_with(WAKE, || {
                published.send(()).unwrap();
                resumed.recv().unwrap();
            });
        });
        observed.recv().unwrap();
        assert!(exec.schedulable(), "in-flight producer blocks sleep");
        assert!(!exec.prepare_sleep());
        let outcome = exec.poll();
        assert_eq!(
            outcome.ran, 1,
            "flag scan reaches the task before hint publication"
        );
        assert_eq!(outcome.woken, 1, "scan applies the wake from the flags");
        resume.send(()).unwrap();
        producer.join().unwrap();
        exec.poll();
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
    }

    #[test]
    fn stalled_cancel_producer_does_not_overwrite_other_notifications() {
        use std::sync::mpsc;

        let mut exec = executor(2, 2);
        let a = exec.spawn(|_| Step::Wait).expect("spawn a");
        let b = exec.spawn(|_| Step::Wait).expect("spawn b");
        exec.poll();
        let cancel = exec.waker(a).expect("a waker");
        let repeated = cancel.clone();
        let wake = exec.waker(b).expect("b waker");
        let (published, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            cancel.state.notify_with(CANCEL, || {
                published.send(()).unwrap();
                resumed.recv().unwrap();
            });
        });
        observed.recv().unwrap();
        for _ in 0..100 {
            repeated.cancel();
            wake.wake_by_ref();
            let outcome = exec.poll();
            assert_eq!(
                outcome.ran, 1,
                "other tasks make progress while a producer is paused"
            );
        }
        assert_eq!(exec.join(a), Some(JoinOutcome::Cancelled));
        resume.send(()).unwrap();
        producer.join().unwrap();
        exec.poll();
        assert_eq!(exec.state(b), Some(TaskState::Waiting));
        assert!(exec.channel.pending.len() <= 1);
    }

    #[test]
    fn many_wakers_one_executor_coalesce_without_loss() {
        let mut exec = executor(1, 4);
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        let waker = exec.waker(id).expect("waker");
        let mut handles = Vec::new();
        for _ in 0..4 {
            let waker = waker.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..1000 {
                    waker.wake_by_ref();
                    std::thread::yield_now();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 1);
        assert_eq!(exec.state(id), Some(TaskState::Waiting));
        assert_eq!(exec.poll().ran, 0);
        exec.cancel(id).expect("cancel");
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn remote_waker_cancel_settles_waiting_task_without_running_it() {
        let mut exec = executor(1, 4);
        let id = exec.spawn(|_| Step::Wait).expect("spawn");
        exec.poll();
        let waker = exec.waker(id).expect("waker");
        waker.cancel();
        let outcome = exec.poll();
        assert_eq!(outcome.ran, 0);
        assert_eq!(outcome.cancelled, 1);
        assert_eq!(exec.state(id), Some(TaskState::Cancelled));
        assert!(waker.is_stale());
        assert_eq!(exec.join(id), Some(JoinOutcome::Cancelled));
    }

    #[test]
    fn saturated_admission_and_stale_operations_never_panic() {
        let mut exec = executor(2, 2);
        let order = Rc::new(RefCell::new(Vec::new()));
        let a = exec
            .spawn(record_body(Rc::clone(&order), 1))
            .expect("spawn a");
        let b = exec
            .spawn(record_body(Rc::clone(&order), 2))
            .expect("spawn b");
        let stale_waker = exec.waker(a).expect("waker");
        for _ in 0..1000 {
            assert_eq!(
                exec.spawn(record_body(Rc::clone(&order), 9)),
                Err(AdmissionError::PoolFull)
            );
        }
        exec.poll();
        assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));
        assert_eq!(exec.join(b), Some(JoinOutcome::Done(2)));
        for _ in 0..1000 {
            stale_waker.wake_by_ref();
            stale_waker.cancel();
            assert_eq!(exec.poll().ran, 0);
            assert_eq!(exec.join(a), None);
            assert_eq!(exec.cancel(a), Err(CancelError::InvalidId));
            exec.drop_interest(a);
            assert_eq!(exec.state(a), None);
        }
        assert_eq!(exec.stats().spawned, 2);
        assert_eq!(exec.stats().completed, 2);
    }

    // --- regressions carried over from the original executor core module ---

    fn single() -> Executor {
        Executor::new(
            Arc::new(FakeClock::new()),
            Config::new(1, 1).expect("single config"),
        )
    }

    struct Signal(std::sync::mpsc::Sender<()>);

    impl Notify for Signal {
        fn notify(&self) {
            self.0.send(()).unwrap();
        }
    }

    #[test]
    fn publication_gap_prevents_sleep_and_pending_wake_is_scanned() {
        use std::sync::mpsc;

        let mut exec = single();
        let id = exec.spawn(|_| Step::Wait).unwrap();
        exec.poll();
        let waker = exec.waker(id).unwrap();
        let (published, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            waker.state.notify_with(WAKE, || {
                published.send(()).unwrap();
                resumed.recv().unwrap();
            });
        });
        observed.recv().unwrap();
        assert!(exec.schedulable());
        assert!(!exec.prepare_sleep());
        assert_eq!(
            exec.poll().ran,
            1,
            "scan reaches the task before hint publication"
        );
        resume.send(()).unwrap();
        producer.join().unwrap();
        exec.poll();
    }

    #[test]
    fn armed_worker_is_signalled_after_the_final_empty_check() {
        use std::sync::mpsc;

        let (signal, received) = mpsc::channel();
        let mut exec = Executor::with_notifier(
            Arc::new(FakeClock::new()),
            Config::new(1, 1).expect("valid config"),
            Arc::new(Signal(signal)),
        );
        let id = exec.spawn(|_| Step::Wait).unwrap();
        exec.poll();
        // The receiver models a wait registration armed before prepare_sleep.
        assert!(exec.prepare_sleep());
        exec.waker(id).unwrap().wake();
        received.recv().unwrap();
        assert_eq!(exec.poll().ran, 1);
    }

    #[test]
    fn detached_cancellations_reuse_the_slot_from_either_path() {
        for remote in [false, true] {
            let mut exec = single();
            for _ in 0..100 {
                let id = exec
                    .spawn(|_| Step::WaitDeadline { deadline: u64::MAX })
                    .unwrap();
                let waker = exec.waker(id).unwrap();
                exec.poll();
                exec.drop_interest(id);
                if remote {
                    waker.cancel();
                    exec.poll();
                } else {
                    exec.cancel(id).unwrap();
                }
                assert!(exec.sleepers.is_empty());
                assert!(exec.ready.is_empty());
                assert!(waker.is_stale());
            }
        }
        let mut exec = single();
        let id = exec.spawn(|_| Step::Wait).unwrap();
        exec.cancel(id).unwrap();
        exec.drop_interest(id);
        assert!(exec.spawn(|_| Step::Wait).is_ok());
    }

    #[test]
    fn early_wakes_never_accumulate_stale_deadlines() {
        let mut exec = single();
        let id = exec
            .spawn(|_| Step::WaitDeadline { deadline: u64::MAX })
            .unwrap();
        let waker = exec.waker(id).unwrap();
        exec.poll();
        for _ in 0..1000 {
            waker.wake_by_ref();
            exec.poll();
            assert_eq!(exec.sleepers.len(), 1);
        }
        exec.cancel(id).unwrap();
        assert_eq!(exec.next_deadline(), None);
        assert!(exec.sleepers.is_empty());
        exec.join(id);
        assert_eq!(exec.next_deadline(), None);
    }

    #[test]
    fn stale_wakers_do_not_revive_after_the_old_16_bit_wrap() {
        let mut exec = single();
        // Start just below the old 16-bit generation boundary so crossing it
        // needs only a few reuses; a 16-bit generation would now collide with
        // the first id.
        exec.slots[0].generation = u32::from(u16::MAX) - 1;
        let first = exec.spawn(|_| Step::Wait).unwrap();
        let stale = exec.waker(first).unwrap();
        exec.cancel(first).unwrap();
        exec.join(first);
        for _ in 0..4 {
            let id = exec.spawn(|_| Step::Wait).unwrap();
            exec.cancel(id).unwrap();
            exec.join(id);
        }
        let current = exec.spawn(|_| Step::Done { result: 7 }).unwrap();
        assert_eq!(current.generation(), u32::from(u16::MAX) + 4);
        assert_ne!(first, current);
        stale.cancel();
        exec.poll();
        assert_eq!(exec.join(current), Some(JoinOutcome::Done(7)));
    }

    #[test]
    fn generation_exhaustion_retires_the_slot_instead_of_wrapping() {
        let mut exec = single();
        exec.slots[0].generation = MAX_GENERATION;
        let id = exec.spawn(|_| Step::Wait).unwrap();
        let old = exec.waker(id).unwrap();
        exec.cancel(id).unwrap();
        exec.join(id);
        assert!(old.is_stale());
        assert_eq!(exec.spawn(|_| Step::Wait), Err(AdmissionError::PoolFull));
    }

    #[test]
    fn stalled_cancel_producer_cannot_overwrite_other_notifications() {
        use std::sync::mpsc;

        let mut exec = executor(2, 2);
        let a = exec.spawn(|_| Step::Wait).unwrap();
        let b = exec.spawn(|_| Step::Wait).unwrap();
        exec.poll();
        let cancel = exec.waker(a).unwrap();
        let repeated = cancel.clone();
        let wake = exec.waker(b).unwrap();
        let (published, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            cancel.state.notify_with(CANCEL, || {
                published.send(()).unwrap();
                resumed.recv().unwrap();
            });
        });
        observed.recv().unwrap();
        for _ in 0..100 {
            repeated.cancel();
            wake.wake_by_ref();
            assert_eq!(exec.poll().ran, 1, "other tasks still make progress");
        }
        assert_eq!(exec.join(a), Some(JoinOutcome::Cancelled));
        resume.send(()).unwrap();
        producer.join().unwrap();
        exec.poll();
        assert_eq!(exec.join(b), None);
        assert!(exec.channel.pending.len() <= exec.config.capacity().div_ceil(64));
    }

    #[test]
    fn invalid_public_ids_are_rejected_without_panics() {
        let mut exec = single();
        for index in [1, u16::MAX] {
            let id = TaskId::new(index, 1);
            assert!(exec.waker(id).is_none());
            assert_eq!(exec.cancel(id), Err(CancelError::InvalidId));
            assert_eq!(exec.join(id), None);
            exec.drop_interest(id);
        }
    }

    #[test]
    fn a_single_self_wake_does_not_become_a_permanent_wake_bit() {
        let mut exec = single();
        let mut first = true;
        exec.spawn(move |cx| {
            if core::mem::take(&mut first) {
                cx.wake();
            }
            Step::Wait
        })
        .unwrap();
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.poll().ran, 0);
    }

    #[test]
    fn sleeping_deadlines_lists_live_sleepers_in_earliest_order() {
        let mut exec = executor(4, 8);
        let late = exec
            .spawn(|_| Step::WaitDeadline { deadline: 500 })
            .unwrap();
        let early = exec
            .spawn(|_| Step::WaitDeadline { deadline: 200 })
            .unwrap();
        let tied = exec
            .spawn(|_| Step::WaitDeadline { deadline: 200 })
            .unwrap();
        let waiter = exec.spawn(|_| Step::Wait).unwrap();
        exec.poll();

        let listed: Vec<(TaskId, u64)> = exec.sleeping_deadlines().collect();
        assert_eq!(listed, alloc::vec![(early, 200), (tied, 200), (late, 500)]);

        exec.cancel(early).unwrap();
        let after_cancel: Vec<(TaskId, u64)> = exec.sleeping_deadlines().collect();
        assert_eq!(after_cancel, alloc::vec![(tied, 200), (late, 500)]);
        assert_eq!(exec.state(waiter), Some(TaskState::Waiting));
    }

    #[cfg(feature = "deadline")]
    impl Executor {
        pub(crate) fn set_free_slot_generation_for_test(&mut self, index: usize, generation: u32) {
            let slot = &mut self.slots[index];
            assert_eq!(slot.state, TaskState::Free);
            slot.generation = generation;
        }
    }
}
