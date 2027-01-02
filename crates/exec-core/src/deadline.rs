//! Single one-shot deadline service binding for [`Executor`].
//!
//! This module implements the first host-testable slice of Phase S S5 (#181):
//! binding per-task executor deadlines to one shared one-shot timer abstraction
//! by directly reusing [`ferric_sched_core::clock`]'s [`ClockSource`],
//! [`ClockEvent`], [`TimerAction`] and [`ferric_sched_core::program_next_deadline`].
//!
//! # Contract
//!
//! - **One-shot only.** [`DeadlineService`] arms at most one absolute one-shot
//!   deadline on its [`ClockEvent`] for the earliest pending task and never
//!   programs a periodic timer. When no pending deadlines remain, the event is
//!   disarmed.
//! - **Earliest-deadline arbitration.** Registering an earlier deadline re-arms
//!   the event immediately; registering a later or equal deadline leaves the
//!   currently armed event untouched without redundant hardware writes.
//! - **Exactly-once expiry delivery.** [`DeadlineService::on_expiry`] and
//!   [`DeadlineService::on_expiry_into`] deliver every task whose deadline is
//!   due (`deadline <= clock.now()`) exactly once in deterministic
//!   `(deadline, TaskId)` order, remove them from the pending set, and re-arm
//!   for the next earliest pending deadline (or disarm when empty).
//! - **Cancellation and stale-generation fencing.** Cancelling or retiring a
//!   task removes its pending deadline immediately and re-arms/disarms the
//!   event so no timer stays armed for a removed task. Per-slot generation
//!   fences reject stale generations and exhausted `u32::MAX` retired slots
//!   with typed [`DeadlineError`] values without touching the timer.
//! - **Bounded checkpointing for far-future deadlines.** `ferric_sched_core`
//!   interprets `deadline - now` as a signed `i64` (future half-range up to
//!   `i64::MAX` ns). Deadlines beyond `now + i64::MAX` keep their exact stored
//!   expiry timestamp and arm a bounded `now + i64::MAX` checkpoint instead of
//!   falsely firing early; already-due deadlines (`deadline <= now`) project to
//!   `now` so they always produce [`TimerAction::FireNow`].
//!
//! This module is `no_std` (requiring `alloc` via the opt-in `deadline`
//! feature), safe Rust only (`#![forbid(unsafe_code)]`), and host-tested with
//! fake clocks. Kernel worker contexts, LAPIC wiring and IPI routing remain
//! open on #181.
//!
//! # Examples
//!
//! ```
//! use ferric_exec_core::{DeadlineService, FakeClock, TaskId};
//! use ferric_exec_core::deadline::{ClockEvent, TimerAction};
//! use ferric_sched_core::clock::test_support::FakeClockEvent;
//!
//! let clock = FakeClock::new();
//! let mut event = FakeClockEvent::new();
//! let mut service = DeadlineService::new(16).expect("nonzero capacity");
//!
//! let slow = TaskId::new(0, 1);
//! let fast = TaskId::new(1, 1);
//!
//! assert_eq!(
//!     service.register(&clock, &mut event, slow, 500),
//!     Ok(TimerAction::Arm { deadline: 500 })
//! );
//! assert_eq!(
//!     service.register(&clock, &mut event, fast, 200),
//!     Ok(TimerAction::Arm { deadline: 200 })
//! );
//! assert_eq!(event.armed_deadline(), Some(200));
//!
//! clock.set(200);
//! let expired = service.on_expiry(&clock, &mut event);
//! assert_eq!(expired.due_tasks(), &[fast]);
//! assert_eq!(expired.next_action(), TimerAction::Arm { deadline: 500 });
//! assert_eq!(event.armed_deadline(), Some(500));
//!
//! clock.set(500);
//! let done = service.on_expiry(&clock, &mut event);
//! assert_eq!(done.due_tasks(), &[slow]);
//! assert_eq!(done.next_action(), TimerAction::Disarm);
//! assert_eq!(event.armed_deadline(), None);
//! ```

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::fmt;

use ferric_sched_core::program_next_deadline;
pub use ferric_sched_core::{ClockEvent, ClockSource, TimerAction};

use crate::clock::Clock;
use crate::exec::Executor;
use crate::task::TaskId;

/// Largest offset from `now` that `ferric_sched_core::deadline_action` treats
/// as a future deadline (`i64::MAX` ns, about 292 years).
const FAR_CHECKPOINT_OFFSET_NS: u64 = i64::MAX as u64;

/// Projects an absolute monotonic deadline onto the range `ferric_sched_core`
/// can evaluate without wraparound inversion.
///
/// - `deadline <= now` projects to `now`, guaranteeing [`TimerAction::FireNow`]
///   even if `now - deadline > i64::MAX`.
/// - Future deadlines within `i64::MAX` ns keep their exact value.
/// - Far-future deadlines beyond `now + i64::MAX` arm a bounded checkpoint
///   without altering the task's stored expiry timestamp.
const fn project_deadline(now: u64, deadline: u64) -> u64 {
    if deadline <= now {
        now
    } else {
        let delta = deadline - now;
        if delta <= FAR_CHECKPOINT_OFFSET_NS {
            deadline
        } else {
            now.wrapping_add(FAR_CHECKPOINT_OFFSET_NS)
        }
    }
}

/// Adapts any [`Clock`] reference to [`ClockSource`].
///
/// [`FakeClock`](crate::FakeClock) implements [`ClockSource`] directly when the
/// `deadline` feature is enabled; this zero-cost wrapper covers trait objects
/// (`&dyn Clock`) and custom [`Clock`] implementations.
#[derive(Clone, Copy)]
pub struct ExecutorClock<'a, C: Clock + ?Sized> {
    clock: &'a C,
}

impl<'a, C: Clock + ?Sized> ExecutorClock<'a, C> {
    /// Wraps `clock` so it can be passed wherever a [`ClockSource`] is expected.
    pub const fn new(clock: &'a C) -> Self {
        Self { clock }
    }
}

impl<C: Clock + ?Sized> ClockSource for ExecutorClock<'_, C> {
    fn now(&self) -> u64 {
        self.clock.now()
    }
}

/// Why a [`DeadlineService`] operation was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DeadlineError {
    /// A deadline service must allow at least one pending deadline.
    ZeroCapacity,
    /// The service already holds its configured capacity of pending deadlines.
    Full {
        /// Maximum simultaneous pending deadlines allowed.
        capacity: usize,
    },
    /// The task id carries a generation older than the slot's current fence.
    StaleGeneration {
        /// Rejected task id.
        task: TaskId,
        /// Minimum generation currently accepted for `task.index()`.
        min_generation: u32,
    },
    /// The slot exhausted `u32::MAX` generations and was permanently retired.
    SlotRetired {
        /// Rejected task id.
        task: TaskId,
    },
    /// No pending deadline is currently registered for this task id.
    NotRegistered {
        /// Task id without an active deadline.
        task: TaskId,
    },
}

impl fmt::Display for DeadlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroCapacity => f.write_str("deadline service capacity must be at least one"),
            Self::Full { capacity } => {
                write!(
                    f,
                    "deadline service is full at capacity {capacity} pending deadlines"
                )
            }
            Self::StaleGeneration {
                task,
                min_generation,
            } => write!(
                f,
                "stale task id {task}: slot requires generation >= {min_generation}"
            ),
            Self::SlotRetired { task } => {
                write!(f, "slot for {task} is retired after exhausting generations")
            }
            Self::NotRegistered { task } => {
                write!(f, "no pending deadline registered for {task}")
            }
        }
    }
}

impl core::error::Error for DeadlineError {}

/// Diagnostic counters accumulated by a [`DeadlineService`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeadlineStats {
    /// Total accepted deadline registrations (including in-place updates).
    pub registered: u64,
    /// Pending deadlines removed before expiry by cancel, retire or sync.
    pub cancelled: u64,
    /// Deadlines delivered on expiry.
    pub expired: u64,
    /// Operations rejected for a stale generation or retired slot.
    pub stale_rejected: u64,
    /// Calls that programmed or reprogrammed the one-shot [`ClockEvent`].
    pub timer_arms: u64,
    /// Calls that disarmed the one-shot [`ClockEvent`].
    pub timer_disarms: u64,
    /// Rearm evaluations that reported an immediately due deadline.
    pub fire_now: u64,
}

/// Result of servicing expired deadlines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpiryOutcome {
    due: Vec<TaskId>,
    next_action: TimerAction,
}

impl ExpiryOutcome {
    /// Returns the tasks whose deadlines were due, each exactly once.
    pub fn due_tasks(&self) -> &[TaskId] {
        &self.due
    }

    /// Consumes this outcome and returns the due tasks vector.
    pub fn into_due_tasks(self) -> Vec<TaskId> {
        self.due
    }

    /// Returns the one-shot timer action applied after draining due tasks.
    pub const fn next_action(&self) -> TimerAction {
        self.next_action
    }
}

/// Active deadline record for one task slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ActiveDeadline {
    task: TaskId,
    deadline: u64,
}

/// Monotonic generation fence for one slot index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SlotFence {
    /// Generations strictly below `min` are stale and rejected.
    MinGeneration(u32),
    /// The slot exhausted `u32::MAX` generations and is permanently retired.
    Retired,
}

impl SlotFence {
    const fn after(generation: u32) -> Self {
        match generation.checked_add(1) {
            Some(next) => Self::MinGeneration(next),
            None => Self::Retired,
        }
    }

    const fn from_slot_status(generation: u32, retired: bool, terminal: bool) -> Self {
        if retired {
            Self::Retired
        } else if terminal {
            Self::after(generation)
        } else {
            Self::MinGeneration(generation)
        }
    }

    const fn check(self, task: TaskId) -> Result<(), DeadlineError> {
        match self {
            Self::Retired => Err(DeadlineError::SlotRetired { task }),
            Self::MinGeneration(min_generation) if task.generation() < min_generation => {
                Err(DeadlineError::StaleGeneration {
                    task,
                    min_generation,
                })
            }
            Self::MinGeneration(_) => Ok(()),
        }
    }

    const fn advance_to(self, other: Self) -> Self {
        match (self, other) {
            (Self::Retired, _) | (_, Self::Retired) => Self::Retired,
            (Self::MinGeneration(a), Self::MinGeneration(b)) => {
                if a >= b {
                    Self::MinGeneration(a)
                } else {
                    Self::MinGeneration(b)
                }
            }
        }
    }
}

/// Bounded single-timer one-shot deadline service for executor tasks.
///
/// Tracks at most one pending absolute deadline per task slot, orders pending
/// tasks by earliest deadline first, and programs a single [`ClockEvent`]
/// through [`ferric_sched_core::program_next_deadline`]. Never arms a periodic
/// timer and never panics on empty or saturated state.
#[derive(Debug)]
pub struct DeadlineService {
    capacity: usize,
    /// Active per-slot deadline records keyed by `TaskId::index()`.
    active: BTreeMap<usize, ActiveDeadline>,
    /// Earliest-deadline ordered queue, always 1-to-1 with `active`.
    queue: BTreeSet<(u64, TaskId)>,
    /// Per-slot monotonic generation fences keyed by `TaskId::index()`.
    fences: BTreeMap<usize, SlotFence>,
    stats: DeadlineStats,
}

impl DeadlineService {
    /// Creates a new deadline service bounded to `capacity` active deadlines.
    ///
    /// # Errors
    ///
    /// Returns [`DeadlineError::ZeroCapacity`] when `capacity == 0`.
    pub fn new(capacity: usize) -> Result<Self, DeadlineError> {
        if capacity == 0 {
            return Err(DeadlineError::ZeroCapacity);
        }
        Ok(Self {
            capacity,
            active: BTreeMap::new(),
            queue: BTreeSet::new(),
            fences: BTreeMap::new(),
            stats: DeadlineStats::default(),
        })
    }

    /// Returns the maximum number of simultaneous pending deadlines allowed.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns how many tasks currently have a pending deadline.
    pub fn pending_len(&self) -> usize {
        self.active.len()
    }

    /// Returns whether no deadlines are currently pending.
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Returns the earliest pending absolute deadline in nanoseconds, if any.
    pub fn earliest_deadline(&self) -> Option<u64> {
        self.queue.first().map(|&(deadline, _)| deadline)
    }

    /// Returns the active deadline registered for `task`, if present.
    pub fn task_deadline(&self, task: TaskId) -> Option<u64> {
        let entry = self.active.get(&task.index())?;
        if entry.task == task {
            Some(entry.deadline)
        } else {
            None
        }
    }

    /// Returns accumulated diagnostic counters.
    pub const fn stats(&self) -> DeadlineStats {
        self.stats
    }

    /// Registers or updates `task`'s absolute deadline (in nanoseconds) and
    /// updates the single one-shot `event`.
    ///
    /// - Re-registering the same `task` replaces its previous deadline without
    ///   leaving a duplicate queue entry.
    /// - Registering a newer generation for a slot supersedes any older
    ///   occupant's pending deadline and advances the slot's fence.
    /// - If `deadline <= clock.now()`, the entry stays pending for immediate
    ///   delivery by [`Self::on_expiry`] and [`TimerAction::FireNow`] is
    ///   returned without arming a future timer.
    ///
    /// # Errors
    ///
    /// Returns [`DeadlineError::StaleGeneration`] or
    /// [`DeadlineError::SlotRetired`] when `task` carries a stale generation,
    /// or [`DeadlineError::Full`] when adding a new slot would exceed
    /// [`Self::capacity`]. Refused operations leave both the queue and `event`
    /// unchanged.
    pub fn register<C, E>(
        &mut self,
        clock: &C,
        event: &mut E,
        task: TaskId,
        deadline: u64,
    ) -> Result<TimerAction, DeadlineError>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        self.check_fence(task)?;
        let slot = task.index();
        let existing = self.active.get(&slot).copied();
        if existing.is_none() && self.active.len() >= self.capacity {
            return Err(DeadlineError::Full {
                capacity: self.capacity,
            });
        }
        if let Some(prev) = existing {
            self.queue.remove(&(prev.deadline, prev.task));
        }
        self.active.insert(slot, ActiveDeadline { task, deadline });
        self.queue.insert((deadline, task));
        self.raise_fence(slot, SlotFence::MinGeneration(task.generation()));
        self.stats.registered += 1;
        Ok(self.rearm(clock, event))
    }

    /// Cancels `task`'s pending deadline and re-arms or disarms `event`.
    ///
    /// Removing the earliest pending deadline immediately reprograms `event` to
    /// the next earliest deadline, or disarms it when no deadlines remain, so
    /// no timer stays armed for a removed task.
    ///
    /// # Errors
    ///
    /// Returns [`DeadlineError::StaleGeneration`] or
    /// [`DeadlineError::SlotRetired`] for a stale generation, or
    /// [`DeadlineError::NotRegistered`] when `task` has no active deadline.
    pub fn cancel<C, E>(
        &mut self,
        clock: &C,
        event: &mut E,
        task: TaskId,
    ) -> Result<TimerAction, DeadlineError>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        self.check_fence(task)?;
        let slot = task.index();
        let Some(&entry) = self.active.get(&slot) else {
            return Err(DeadlineError::NotRegistered { task });
        };
        if entry.task != task {
            return Err(DeadlineError::NotRegistered { task });
        }
        self.active.remove(&slot);
        self.queue.remove(&(entry.deadline, entry.task));
        self.stats.cancelled += 1;
        Ok(self.rearm(clock, event))
    }

    /// Retires `task`'s generation, removing any pending deadline at or before
    /// `task.generation()` and fencing older generations from future arming.
    ///
    /// Retiring `u32::MAX` permanently marks the slot as retired without
    /// wrapping.
    ///
    /// # Errors
    ///
    /// Returns [`DeadlineError::StaleGeneration`] or
    /// [`DeadlineError::SlotRetired`] when `task` is already older than the
    /// slot's fence.
    pub fn retire_task<C, E>(
        &mut self,
        clock: &C,
        event: &mut E,
        task: TaskId,
    ) -> Result<TimerAction, DeadlineError>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        self.check_fence(task)?;
        let slot = task.index();
        self.raise_fence(slot, SlotFence::after(task.generation()));
        if let Some(&entry) = self.active.get(&slot)
            && entry.task.generation() <= task.generation()
        {
            self.active.remove(&slot);
            self.queue.remove(&(entry.deadline, entry.task));
            self.stats.cancelled += 1;
        }
        Ok(self.rearm(clock, event))
    }

    /// Drains every task due at `clock.now()` into `out` (once each, in
    /// deterministic `(deadline, TaskId)` order) and re-arms `event` for the
    /// next earliest pending deadline, or disarms it when empty.
    pub fn on_expiry_into<C, E>(
        &mut self,
        clock: &C,
        event: &mut E,
        out: &mut Vec<TaskId>,
    ) -> TimerAction
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        let now = clock.now();
        while let Some(&(deadline, task)) = self.queue.first() {
            if deadline > now {
                break;
            }
            self.queue.remove(&(deadline, task));
            if let Some(&entry) = self.active.get(&task.index())
                && entry.task == task
                && entry.deadline == deadline
            {
                self.active.remove(&task.index());
                out.push(task);
                self.stats.expired += 1;
            }
        }
        self.rearm(clock, event)
    }

    /// Drains every task due at `clock.now()` and re-arms or disarms `event`.
    pub fn on_expiry<C, E>(&mut self, clock: &C, event: &mut E) -> ExpiryOutcome
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        let mut due = Vec::new();
        let next_action = self.on_expiry_into(clock, event, &mut due);
        ExpiryOutcome { due, next_action }
    }

    /// Synchronizes all sleeping task deadlines from `executor` and updates the
    /// single one-shot `event` once for the resulting earliest deadline.
    ///
    /// Tasks that are no longer sleeping in `executor` (cancelled, completed,
    /// woken early, reaped or retired) are removed before rearming, and their
    /// slot fences advance to match the executor's current generation/terminal
    /// state so stale ids cannot re-arm a timer.
    ///
    /// # Errors
    ///
    /// Returns [`DeadlineError::Full`] if `executor` currently has more
    /// sleeping tasks than [`Self::capacity`], or
    /// [`DeadlineError::StaleGeneration`] / [`DeadlineError::SlotRetired`] if
    /// an incoming sleeping task violates an existing slot fence. Refused
    /// syncs leave both the queue and `event` unchanged.
    pub fn sync_executor<C, E>(
        &mut self,
        executor: &Executor,
        clock: &C,
        event: &mut E,
    ) -> Result<TimerAction, DeadlineError>
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        if executor.sleeping_count() > self.capacity {
            return Err(DeadlineError::Full {
                capacity: self.capacity,
            });
        }
        for (task, _) in executor.sleeping_deadlines() {
            self.check_fence(task)?;
        }

        let mut stale_entries = Vec::new();
        for (&slot, &entry) in &self.active {
            let status = executor.slot_deadline_status(slot);
            let unchanged = matches!(
                status,
                Some((generation, false, false, Some(deadline)))
                    if generation == entry.task.generation() && deadline == entry.deadline
            );
            if !unchanged {
                let same_live_updated = matches!(
                    status,
                    Some((generation, false, false, Some(_)))
                        if generation == entry.task.generation()
                );
                stale_entries.push((slot, entry, same_live_updated));
            }
        }

        for (slot, entry, same_live_updated) in stale_entries {
            self.active.remove(&slot);
            self.queue.remove(&(entry.deadline, entry.task));
            if !same_live_updated {
                self.stats.cancelled += 1;
            }
        }

        // Refresh fences for all tracked slots, not only those still in
        // `self.active`: slots previously removed by expiry or cancellation may
        // have since settled, reaped or retired in `executor`.
        for (&slot, fence) in &mut self.fences {
            if let Some((generation, retired, terminal, _)) = executor.slot_deadline_status(slot) {
                *fence =
                    fence.advance_to(SlotFence::from_slot_status(generation, retired, terminal));
            }
        }

        for (task, deadline) in executor.sleeping_deadlines() {
            let slot = task.index();
            let already_synced = self
                .active
                .get(&slot)
                .is_some_and(|entry| entry.task == task && entry.deadline == deadline);
            if already_synced {
                continue;
            }
            self.active.insert(slot, ActiveDeadline { task, deadline });
            self.queue.insert((deadline, task));
            self.raise_fence(slot, SlotFence::MinGeneration(task.generation()));
            self.stats.registered += 1;
        }

        Ok(self.rearm(clock, event))
    }

    /// Drains due tasks via [`Self::on_expiry`] and wakes each still-live due
    /// task through [`Executor::waker`].
    ///
    /// Intended for worker context where `executor` is borrowed: each temporary
    /// `Waker` clone is dropped while `executor` retains the slot's primary
    /// wake handle, and tasks that already settled or became stale return
    /// `None` from [`Executor::waker`] and are skipped harmlessly.
    pub fn expire_and_wake<C, E>(
        &mut self,
        executor: &Executor,
        clock: &C,
        event: &mut E,
    ) -> ExpiryOutcome
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        let outcome = self.on_expiry(clock, event);
        for &task in outcome.due_tasks() {
            if let Some(waker) = executor.waker(task) {
                waker.wake();
            }
        }
        outcome
    }

    fn check_fence(&mut self, task: TaskId) -> Result<(), DeadlineError> {
        if let Some(&fence) = self.fences.get(&task.index())
            && let Err(err) = fence.check(task)
        {
            self.stats.stale_rejected += 1;
            return Err(err);
        }
        Ok(())
    }

    fn raise_fence(&mut self, slot: usize, next: SlotFence) {
        let updated = match self.fences.get(&slot).copied() {
            Some(current) => current.advance_to(next),
            None => next,
        };
        self.fences.insert(slot, updated);
    }

    fn rearm<C, E>(&mut self, clock: &C, event: &mut E) -> TimerAction
    where
        C: ClockSource + ?Sized,
        E: ClockEvent + ?Sized,
    {
        let before = event.armed_deadline();
        let projected = self
            .earliest_deadline()
            .map(|deadline| project_deadline(clock.now(), deadline));
        let mut action = program_next_deadline(clock, event, projected);
        match action {
            TimerAction::Arm { deadline } => {
                if before != Some(deadline) {
                    self.stats.timer_arms += 1;
                    if event.arm_fired() {
                        self.stats.fire_now += 1;
                        action = TimerAction::FireNow;
                    }
                }
            }
            TimerAction::Disarm => {
                if before.is_some() {
                    self.stats.timer_disarms += 1;
                }
            }
            TimerAction::FireNow => {
                self.stats.fire_now += 1;
                if before.is_some() {
                    self.stats.timer_disarms += 1;
                }
            }
            _ => {}
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, FakeClock as ExecFakeClock, JoinOutcome, Notify, Step};
    use alloc::string::ToString;
    use alloc::sync::Arc;
    use alloc::vec;
    use core::cell::Cell;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use ferric_sched_core::clock::test_support::{FakeClock as SchedFakeClock, FakeClockEvent};

    #[derive(Default)]
    struct CountingNotify {
        count: AtomicUsize,
    }

    impl Notify for CountingNotify {
        fn notify(&self) {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Models a backend like the kernel LAPIC adapter whose `arm_absolute`
    /// detects that the clock already reached the deadline and fires
    /// immediately (`ClockEvent::arm_fired() == true`) without leaving a timer
    /// armed.
    struct ImmediateFireEvent<'a> {
        clock: &'a SchedFakeClock,
        armed: Cell<Option<u64>>,
        fired: Cell<bool>,
    }

    impl<'a> ImmediateFireEvent<'a> {
        fn new(clock: &'a SchedFakeClock) -> Self {
            Self {
                clock,
                armed: Cell::new(None),
                fired: Cell::new(false),
            }
        }
    }

    impl ClockEvent for ImmediateFireEvent<'_> {
        fn arm_absolute(&mut self, deadline: u64) {
            self.clock.set(deadline);
            self.armed.set(None);
            self.fired.set(true);
        }

        fn disarm(&mut self) {
            self.armed.set(None);
            self.fired.set(false);
        }

        fn armed_deadline(&self) -> Option<u64> {
            self.armed.get()
        }

        fn arm_fired(&self) -> bool {
            self.fired.get()
        }
    }

    #[test]
    fn single_arm_for_earliest_deadline() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(8).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        let t3 = TaskId::new(2, 1);

        assert_eq!(
            svc.register(&clock, &mut event, t1, 500),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 1);

        // Later deadlines do not reprogram the single one-shot timer.
        assert_eq!(
            svc.register(&clock, &mut event, t2, 1_000),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(
            svc.register(&clock, &mut event, t3, 2_000),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 1);
        assert_eq!(event.disarm_count(), 0);
        assert_eq!(svc.pending_len(), 3);
        assert_eq!(svc.earliest_deadline(), Some(500));
        assert_eq!(svc.task_deadline(t1), Some(500));
        assert_eq!(svc.task_deadline(t2), Some(1_000));
        assert_eq!(svc.task_deadline(t3), Some(2_000));
    }

    #[test]
    fn rearms_when_earlier_deadline_registered() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(8).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        let t3 = TaskId::new(2, 1);
        let t4 = TaskId::new(3, 1);

        assert_eq!(
            svc.register(&clock, &mut event, t1, 1_000),
            Ok(TimerAction::Arm { deadline: 1_000 })
        );
        assert_eq!(event.arm_count(), 1);

        assert_eq!(
            svc.register(&clock, &mut event, t2, 300),
            Ok(TimerAction::Arm { deadline: 300 })
        );
        assert_eq!(event.armed_deadline(), Some(300));
        assert_eq!(event.arm_count(), 2);

        // A middle deadline (500 > 300) leaves 300 armed with no write.
        assert_eq!(
            svc.register(&clock, &mut event, t3, 500),
            Ok(TimerAction::Arm { deadline: 300 })
        );
        assert_eq!(event.arm_count(), 2);

        // A still-earlier deadline re-arms again.
        assert_eq!(
            svc.register(&clock, &mut event, t4, 150),
            Ok(TimerAction::Arm { deadline: 150 })
        );
        assert_eq!(event.armed_deadline(), Some(150));
        assert_eq!(event.arm_count(), 3);
    }

    #[test]
    fn disarms_when_empty() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        // Expiry on an initially empty service does not panic or touch event.
        let empty = svc.on_expiry(&clock, &mut event);
        assert!(empty.due_tasks().is_empty());
        assert_eq!(empty.next_action(), TimerAction::Disarm);
        assert_eq!(event.arm_count(), 0);
        assert_eq!(event.disarm_count(), 0);

        let t1 = TaskId::new(0, 1);
        svc.register(&clock, &mut event, t1, 500).expect("register");
        assert_eq!(event.armed_deadline(), Some(500));

        // Cancelling the sole task disarms the event.
        assert_eq!(svc.cancel(&clock, &mut event, t1), Ok(TimerAction::Disarm));
        assert!(svc.is_empty());
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.disarm_count(), 1);

        // Expiring the sole task also disarms the event.
        let t2 = TaskId::new(1, 1);
        svc.register(&clock, &mut event, t2, 600).expect("register");
        assert_eq!(event.armed_deadline(), Some(600));
        clock.set(600);
        let out = svc.on_expiry(&clock, &mut event);
        assert_eq!(out.due_tasks(), &[t2]);
        assert_eq!(out.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.disarm_count(), 2);
    }

    #[test]
    fn expiry_wakes_exactly_due_tasks_once_and_rearms_next() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(8).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        let t3 = TaskId::new(2, 1);

        svc.register(&clock, &mut event, t1, 200).expect("register");
        svc.register(&clock, &mut event, t2, 400).expect("register");
        svc.register(&clock, &mut event, t3, 600).expect("register");
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), 1);

        // Early interrupt before 200 wakes nothing and preserves the arm.
        clock.set(199);
        let early = svc.on_expiry(&clock, &mut event);
        assert!(early.due_tasks().is_empty());
        assert_eq!(early.next_action(), TimerAction::Arm { deadline: 200 });
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), 1);

        // Jumping past both 200 and 400 delivers both in deadline order and
        // re-arms for 600.
        clock.set(450);
        let batch = svc.on_expiry(&clock, &mut event);
        assert_eq!(batch.due_tasks(), &[t1, t2]);
        assert_eq!(batch.next_action(), TimerAction::Arm { deadline: 600 });
        assert_eq!(event.armed_deadline(), Some(600));
        assert_eq!(event.arm_count(), 2);
        assert_eq!(svc.pending_len(), 1);

        // A duplicate expiry at the same timestamp delivers nothing.
        let dup = svc.on_expiry(&clock, &mut event);
        assert!(dup.due_tasks().is_empty());
        assert_eq!(dup.next_action(), TimerAction::Arm { deadline: 600 });
        assert_eq!(event.arm_count(), 2);

        // Reaching 600 delivers t3 once and disarms.
        clock.set(600);
        let last = svc.on_expiry(&clock, &mut event);
        assert_eq!(last.due_tasks(), &[t3]);
        assert_eq!(last.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
        assert!(svc.is_empty());
        assert_eq!(svc.stats().expired, 3);
    }

    #[test]
    fn no_periodic_rearm_after_idle_or_expiry() {
        let clock = SchedFakeClock::new(0);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        svc.register(&clock, &mut event, t1, 500).expect("register");
        assert_eq!(event.arm_count(), 1);

        clock.set(500);
        let out = svc.on_expiry(&clock, &mut event);
        assert_eq!(out.due_tasks(), &[t1]);
        assert_eq!(out.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
        let arms_after_expiry = event.arm_count();
        let disarms_after_expiry = event.disarm_count();

        // Advancing time across arbitrarily long quiescent intervals never
        // re-arms a periodic timer or wakes anything.
        for delta in [1, 100, 10_000, 1_000_000, 10_000_000_000] {
            clock.advance(delta);
            let idle = svc.on_expiry(&clock, &mut event);
            assert!(idle.due_tasks().is_empty());
            assert_eq!(idle.next_action(), TimerAction::Disarm);
            assert_eq!(event.armed_deadline(), None);
            assert_eq!(event.arm_count(), arms_after_expiry);
            assert_eq!(event.disarm_count(), disarms_after_expiry);
        }
    }

    #[test]
    fn cancel_before_expiry_removes_task_and_rearms_next() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(8).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        let t3 = TaskId::new(2, 1);

        svc.register(&clock, &mut event, t1, 200).expect("register");
        svc.register(&clock, &mut event, t2, 500).expect("register");
        svc.register(&clock, &mut event, t3, 800).expect("register");
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), 1);

        // Cancelling the earliest deadline immediately reprograms to 500.
        assert_eq!(
            svc.cancel(&clock, &mut event, t1),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 2);
        assert_eq!(svc.task_deadline(t1), None);

        // Cancelling a non-earliest deadline leaves 500 armed without a write.
        assert_eq!(
            svc.cancel(&clock, &mut event, t3),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 2);

        // Double cancel returns a typed error and changes nothing.
        assert_eq!(
            svc.cancel(&clock, &mut event, t1),
            Err(DeadlineError::NotRegistered { task: t1 })
        );

        // Passing t1's former deadline wakes nothing.
        clock.set(250);
        let mid = svc.on_expiry(&clock, &mut event);
        assert!(mid.due_tasks().is_empty());
        assert_eq!(event.armed_deadline(), Some(500));

        // Reaching 500 wakes only t2 and disarms (t3 was cancelled).
        clock.set(500);
        let end = svc.on_expiry(&clock, &mut event);
        assert_eq!(end.due_tasks(), &[t2]);
        assert_eq!(end.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn stale_generation_ignored_and_never_arms_timer() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(8).expect("valid capacity");

        // Case 1: newer generation already active; older generation rejected.
        let slot0_gen2 = TaskId::new(0, 2);
        let slot0_gen1 = TaskId::new(0, 1);
        svc.register(&clock, &mut event, slot0_gen2, 500)
            .expect("register gen 2");
        let arms_before = event.arm_count();

        assert_eq!(
            svc.register(&clock, &mut event, slot0_gen1, 150),
            Err(DeadlineError::StaleGeneration {
                task: slot0_gen1,
                min_generation: 2,
            })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), arms_before);

        assert_eq!(
            svc.cancel(&clock, &mut event, slot0_gen1),
            Err(DeadlineError::StaleGeneration {
                task: slot0_gen1,
                min_generation: 2,
            })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(svc.task_deadline(slot0_gen2), Some(500));

        // Case 2: retiring a task removes its deadline, disarms if empty, and
        // rejects subsequent stale registrations without arming.
        assert_eq!(
            svc.retire_task(&clock, &mut event, slot0_gen2),
            Ok(TimerAction::Disarm)
        );
        assert_eq!(event.armed_deadline(), None);
        let arms_while_disarmed = event.arm_count();
        assert_eq!(
            svc.register(&clock, &mut event, slot0_gen2, 200),
            Err(DeadlineError::StaleGeneration {
                task: slot0_gen2,
                min_generation: 3,
            })
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.arm_count(), arms_while_disarmed);

        // Case 3: registering a newer generation supersedes an older occupant.
        let slot1_gen1 = TaskId::new(1, 1);
        let slot1_gen2 = TaskId::new(1, 2);
        svc.register(&clock, &mut event, slot1_gen1, 200)
            .expect("register old");
        assert_eq!(event.armed_deadline(), Some(200));
        svc.register(&clock, &mut event, slot1_gen2, 800)
            .expect("supersede with newer generation");
        assert_eq!(event.armed_deadline(), Some(800));
        assert_eq!(svc.pending_len(), 1);
        assert_eq!(svc.task_deadline(slot1_gen1), None);
        assert_eq!(svc.task_deadline(slot1_gen2), Some(800));

        clock.set(300);
        assert!(svc.on_expiry(&clock, &mut event).due_tasks().is_empty());
        clock.set(800);
        assert_eq!(svc.on_expiry(&clock, &mut event).due_tasks(), &[slot1_gen2]);
        assert_eq!(event.armed_deadline(), None);

        // Case 4: retiring u32::MAX permanently retires the slot without overflow.
        let max_gen = TaskId::new(2, u32::MAX);
        svc.register(&clock, &mut event, max_gen, 900)
            .expect("register max gen");
        assert_eq!(
            svc.retire_task(&clock, &mut event, max_gen),
            Ok(TimerAction::Disarm)
        );
        assert_eq!(
            svc.register(&clock, &mut event, max_gen, 950),
            Err(DeadlineError::SlotRetired { task: max_gen })
        );
        assert_eq!(event.armed_deadline(), None);
        assert!(svc.stats().stale_rejected >= 4);
    }

    #[test]
    fn two_tasks_sharing_same_deadline() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(8).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        let t3 = TaskId::new(2, 1);

        svc.register(&clock, &mut event, t1, 500).expect("register");
        svc.register(&clock, &mut event, t2, 500).expect("register");
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 1);

        // Cancelling one of the two keeps the timer armed for the other.
        assert_eq!(
            svc.cancel(&clock, &mut event, t1),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.disarm_count(), 0);

        // Register a second task sharing deadline 500 again, then expire both.
        svc.register(&clock, &mut event, t3, 500).expect("register");
        assert_eq!(event.arm_count(), 1);

        clock.set(500);
        let out = svc.on_expiry(&clock, &mut event);
        assert_eq!(out.due_tasks(), &[t2, t3]);
        assert_eq!(out.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
        assert!(svc.is_empty());

        // No duplicate wakeup on subsequent expiry.
        assert!(svc.on_expiry(&clock, &mut event).due_tasks().is_empty());
    }

    #[test]
    fn zero_and_full_capacity_return_typed_errors_without_panicking() {
        assert_eq!(
            DeadlineService::new(0).err(),
            Some(DeadlineError::ZeroCapacity)
        );
        assert_eq!(
            DeadlineError::ZeroCapacity.to_string(),
            "deadline service capacity must be at least one"
        );
        assert_eq!(
            DeadlineError::Full { capacity: 2 }.to_string(),
            "deadline service is full at capacity 2 pending deadlines"
        );

        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(2).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        let t3 = TaskId::new(2, 1);

        svc.register(&clock, &mut event, t1, 200).expect("slot 1");
        svc.register(&clock, &mut event, t2, 300).expect("slot 2");
        assert_eq!(event.armed_deadline(), Some(200));

        // Refusing a third task changes nothing and does NOT arm for 150.
        assert_eq!(
            svc.register(&clock, &mut event, t3, 150),
            Err(DeadlineError::Full { capacity: 2 })
        );
        assert_eq!(svc.pending_len(), 2);
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), 1);

        // Updating an already-registered task while full succeeds.
        assert_eq!(
            svc.register(&clock, &mut event, t1, 150),
            Ok(TimerAction::Arm { deadline: 150 })
        );
        assert_eq!(event.armed_deadline(), Some(150));

        // Freeing one slot allows admitting t3.
        svc.cancel(&clock, &mut event, t2).expect("cancel t2");
        assert_eq!(
            svc.register(&clock, &mut event, t3, 120),
            Ok(TimerAction::Arm { deadline: 120 })
        );
        assert_eq!(event.armed_deadline(), Some(120));
    }

    #[test]
    fn same_task_deadline_update_replaces_without_duplicate() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        svc.register(&clock, &mut event, t1, 200).expect("first");
        assert_eq!(event.armed_deadline(), Some(200));

        // Push deadline later: old deadline must not remain armed or wake.
        assert_eq!(
            svc.register(&clock, &mut event, t1, 500),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(svc.pending_len(), 1);
        assert_eq!(event.armed_deadline(), Some(500));

        clock.set(250);
        assert!(svc.on_expiry(&clock, &mut event).due_tasks().is_empty());

        // Pull deadline earlier: timer shortens and delivers once.
        assert_eq!(
            svc.register(&clock, &mut event, t1, 300),
            Ok(TimerAction::Arm { deadline: 300 })
        );
        clock.set(300);
        assert_eq!(svc.on_expiry(&clock, &mut event).due_tasks(), &[t1]);
        clock.set(500);
        assert!(svc.on_expiry(&clock, &mut event).due_tasks().is_empty());
    }

    #[test]
    fn already_due_and_past_deadlines_fire_now_and_deliver_once() {
        let clock = SchedFakeClock::new(500);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);

        assert_eq!(
            svc.register(&clock, &mut event, t1, 500),
            Ok(TimerAction::FireNow)
        );
        assert_eq!(
            svc.register(&clock, &mut event, t2, 100),
            Ok(TimerAction::FireNow)
        );
        assert_eq!(event.armed_deadline(), None);

        let out = svc.on_expiry(&clock, &mut event);
        assert_eq!(out.due_tasks(), &[t2, t1]);
        assert_eq!(out.next_action(), TimerAction::Disarm);

        // Overdue by more than i64::MAX must still fire now, never wrap into future.
        clock.set(u64::MAX);
        let t3 = TaskId::new(2, 1);
        assert_eq!(
            svc.register(&clock, &mut event, t3, 0),
            Ok(TimerAction::FireNow)
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(svc.on_expiry(&clock, &mut event).due_tasks(), &[t3]);
    }

    #[test]
    fn far_future_deadline_checkpoints_without_premature_wakeup() {
        let clock = SchedFakeClock::new(0);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let half = i64::MAX as u64;

        assert_eq!(
            svc.register(&clock, &mut event, t1, u64::MAX),
            Ok(TimerAction::Arm { deadline: half })
        );
        assert_eq!(event.armed_deadline(), Some(half));
        assert_eq!(svc.earliest_deadline(), Some(u64::MAX));

        // First checkpoint arrives: not yet due, re-arms next bounded checkpoint.
        clock.set(half);
        let first = svc.on_expiry(&clock, &mut event);
        assert!(first.due_tasks().is_empty());
        assert_eq!(
            first.next_action(),
            TimerAction::Arm {
                deadline: u64::MAX - 1
            }
        );

        // Second checkpoint arrives: arms the exact remaining deadline.
        clock.set(u64::MAX - 1);
        let second = svc.on_expiry(&clock, &mut event);
        assert!(second.due_tasks().is_empty());
        assert_eq!(
            second.next_action(),
            TimerAction::Arm { deadline: u64::MAX }
        );

        // Exact deadline arrives: delivers t1 once and disarms.
        clock.set(u64::MAX);
        let final_out = svc.on_expiry(&clock, &mut event);
        assert_eq!(final_out.due_tasks(), &[t1]);
        assert_eq!(final_out.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn arm_fired_backend_reports_fire_now_without_losing_wakeup() {
        let clock = SchedFakeClock::new(100);
        let mut event = ImmediateFireEvent::new(&clock);
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        assert_eq!(
            svc.register(&clock, &mut event, t1, 200),
            Ok(TimerAction::FireNow)
        );
        assert_eq!(event.armed_deadline(), None);
        // The task stayed pending so the immediate expiry pass delivers it.
        let out = svc.on_expiry(&clock, &mut event);
        assert_eq!(out.due_tasks(), &[t1]);
        assert_eq!(out.next_action(), TimerAction::Disarm);
    }

    #[test]
    fn on_expiry_into_reuses_caller_buffer() {
        let clock = SchedFakeClock::new(0);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        let t2 = TaskId::new(1, 1);
        svc.register(&clock, &mut event, t1, 100).expect("register");
        svc.register(&clock, &mut event, t2, 300).expect("register");

        let mut buf = Vec::with_capacity(4);
        clock.set(100);
        assert_eq!(
            svc.on_expiry_into(&clock, &mut event, &mut buf),
            TimerAction::Arm { deadline: 300 }
        );
        assert_eq!(buf, vec![t1]);

        buf.clear();
        clock.set(300);
        assert_eq!(
            svc.on_expiry_into(&clock, &mut event, &mut buf),
            TimerAction::Disarm
        );
        assert_eq!(buf, vec![t2]);
    }

    #[test]
    fn executor_binding_sync_sleep_expiry_cancel_and_generation_reuse() {
        let clock = Arc::new(ExecFakeClock::new());
        let notifier = Arc::new(CountingNotify::default());
        let mut exec = Executor::with_notifier(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Config::new(4, 16).expect("valid config"),
            Arc::clone(&notifier) as Arc<dyn Notify>,
        );
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(exec.config().capacity()).expect("valid capacity");

        let make_sleeper = |deadline: u64, value: u64| {
            let mut slept = false;
            move |_: &mut crate::TaskCtx<'_>| {
                if !slept {
                    slept = true;
                    Step::WaitDeadline { deadline }
                } else {
                    Step::Done { result: value }
                }
            }
        };

        let a = exec.spawn(make_sleeper(500, 1)).expect("spawn a");
        let b = exec.spawn(make_sleeper(200, 2)).expect("spawn b");
        let c = exec.spawn(make_sleeper(200, 3)).expect("spawn c");
        let d = exec.spawn(make_sleeper(150, 4)).expect("spawn d");

        exec.poll();
        // Sync arms the hardware timer ONCE at 150 (earliest of all 4).
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 150 })
        );
        assert_eq!(event.armed_deadline(), Some(150));
        assert_eq!(event.arm_count(), 1);

        // Cancel d in the executor, sync: timer reprograms to 200 and d is fenced.
        exec.cancel(d).expect("cancel d");
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 200 })
        );
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), 2);
        assert!(matches!(
            svc.register(&*clock, &mut event, d, 160),
            Err(DeadlineError::StaleGeneration { task, .. }) if task == d
        ));
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(exec.join(d), Some(JoinOutcome::Cancelled));

        // Worker prepares to sleep while waiting for 200.
        assert!(exec.prepare_sleep());

        // Clock reaches 200: expire_and_wake wakes both b and c, signals the
        // armed sleep latch, and re-arms the one-shot timer for a at 500.
        clock.set(200);
        let first = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(first.due_tasks(), &[b, c]);
        assert_eq!(first.next_action(), TimerAction::Arm { deadline: 500 });
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(notifier.count.load(Ordering::SeqCst), 1);

        let poll_out = exec.poll();
        assert_eq!(poll_out.ran, 2);
        assert_eq!(exec.join(b), Some(JoinOutcome::Done(2)));
        assert_eq!(exec.join(c), Some(JoinOutcome::Done(3)));

        // Syncing after b and c complete keeps 500 armed with zero extra writes
        // and fences both expired-then-reaped ids against stale re-arming.
        let arms_before_sync = event.arm_count();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.arm_count(), arms_before_sync);
        assert_eq!(
            svc.register(&*clock, &mut event, b, 250),
            Err(DeadlineError::StaleGeneration {
                task: b,
                min_generation: b.generation() + 1,
            })
        );
        assert_eq!(
            svc.register(&*clock, &mut event, c, 250),
            Err(DeadlineError::StaleGeneration {
                task: c,
                min_generation: c.generation() + 1,
            })
        );
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), arms_before_sync);

        // Respawn in a freed slot (newer generation) and verify ExecutorClock adapter.
        let reused = exec.spawn(make_sleeper(350, 5)).expect("spawn reused");
        exec.poll();
        let adapter = ExecutorClock::new(clock.as_ref());
        assert_eq!(
            svc.sync_executor(&exec, &adapter, &mut event),
            Ok(TimerAction::Arm { deadline: 350 })
        );
        assert_eq!(event.armed_deadline(), Some(350));

        // Expire reused, then expire a; timer disarms when empty.
        clock.set(350);
        let mid = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(mid.due_tasks(), &[reused]);
        assert_eq!(mid.next_action(), TimerAction::Arm { deadline: 500 });
        exec.poll();
        assert_eq!(exec.join(reused), Some(JoinOutcome::Done(5)));

        clock.set(500);
        let last = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(last.due_tasks(), &[a]);
        assert_eq!(last.next_action(), TimerAction::Disarm);
        assert_eq!(event.armed_deadline(), None);
        exec.poll();
        assert_eq!(exec.join(a), Some(JoinOutcome::Done(1)));

        // Quiescent sync leaves timer disarmed with zero periodic re-arms and
        // fences expired-then-reaped `a` against stale re-arming.
        let final_arms = event.arm_count();
        clock.advance(1_000_000);
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Disarm)
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.arm_count(), final_arms);
        assert_eq!(
            svc.register(&*clock, &mut event, a, 2_000_000),
            Err(DeadlineError::StaleGeneration {
                task: a,
                min_generation: a.generation() + 1,
            })
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.arm_count(), final_arms);
    }

    #[test]
    fn sync_executor_refuses_overflow_and_updates_re_sleeping_task() {
        let clock = Arc::new(ExecFakeClock::new());
        let mut exec = Executor::new(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Config::new(4, 16).expect("valid config"),
        );
        let mut event = FakeClockEvent::new();
        let mut small = DeadlineService::new(1).expect("valid capacity");

        let mut step_a = 0u64;
        let a = exec
            .spawn(move |_| {
                step_a += 1;
                match step_a {
                    1 => Step::WaitDeadline { deadline: 300 },
                    2 => Step::WaitDeadline { deadline: 700 },
                    _ => Step::Done { result: 1 },
                }
            })
            .expect("spawn a");
        let b = exec
            .spawn(|_| Step::WaitDeadline { deadline: 400 })
            .expect("spawn b");
        exec.poll();

        // Two sleepers exceed capacity 1: refused atomically without arming.
        assert_eq!(
            small.sync_executor(&exec, &*clock, &mut event),
            Err(DeadlineError::Full { capacity: 1 })
        );
        assert!(small.is_empty());
        assert_eq!(event.armed_deadline(), None);

        // Cancel b so only a sleeps, sync succeeds at 300.
        exec.cancel(b).expect("cancel b");
        assert_eq!(
            small.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 300 })
        );
        assert_eq!(event.armed_deadline(), Some(300));

        // Early wake of a causes it to re-sleep at 700 on the same TaskId;
        // sync updates its deadline in place without cancelling or fencing it.
        let waker = exec.waker(a).expect("live waker");
        waker.wake();
        exec.poll();
        assert_eq!(
            small.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 700 })
        );
        assert_eq!(small.task_deadline(a), Some(700));
        assert_eq!(event.armed_deadline(), Some(700));
        assert_eq!(small.stats().cancelled, 0);
    }

    #[test]
    fn early_spurious_hardware_fire_rearms_without_waking_future_task() {
        let clock = SchedFakeClock::new(100);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        svc.register(&clock, &mut event, t1, 500).expect("register");
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 1);

        // Simulate a one-shot timer backend whose hardware cleared its armed
        // state on an early spurious interrupt at t = 250.
        clock.set(250);
        event.disarm();
        assert_eq!(event.armed_deadline(), None);

        let out = svc.on_expiry(&clock, &mut event);
        assert!(out.due_tasks().is_empty());
        assert_eq!(out.next_action(), TimerAction::Arm { deadline: 500 });
        assert_eq!(event.armed_deadline(), Some(500));
        assert_eq!(event.arm_count(), 2);

        // Once 500 arrives, t1 still wakes exactly once.
        clock.set(500);
        assert_eq!(svc.on_expiry(&clock, &mut event).into_due_tasks(), vec![t1]);
        assert_eq!(event.armed_deadline(), None);
    }

    #[test]
    fn live_task_can_reregister_after_expiry_and_error_display_is_typed() {
        let clock = SchedFakeClock::new(0);
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(4).expect("valid capacity");

        let t1 = TaskId::new(0, 1);
        svc.register(&clock, &mut event, t1, 100).expect("first");
        clock.set(100);
        assert_eq!(svc.on_expiry(&clock, &mut event).due_tasks(), &[t1]);

        // Cancelling after expiry returns NotRegistered without touching event.
        let not_reg = DeadlineError::NotRegistered { task: t1 };
        assert_eq!(svc.cancel(&clock, &mut event, t1), Err(not_reg));
        assert_eq!(
            not_reg.to_string(),
            "no pending deadline registered for task 0@1"
        );

        // Same live task sleeps a second time at 400.
        assert_eq!(
            svc.register(&clock, &mut event, t1, 400),
            Ok(TimerAction::Arm { deadline: 400 })
        );
        assert_eq!(event.armed_deadline(), Some(400));

        // Verify remaining typed error displays.
        assert_eq!(
            DeadlineError::StaleGeneration {
                task: t1,
                min_generation: 2,
            }
            .to_string(),
            "stale task id task 0@1: slot requires generation >= 2"
        );
        assert_eq!(
            DeadlineError::SlotRetired { task: t1 }.to_string(),
            "slot for task 0@1 is retired after exhausting generations"
        );
    }

    #[test]
    fn sync_executor_fences_expired_slots_after_settle_and_reap() {
        let clock = Arc::new(ExecFakeClock::new());
        let mut exec = Executor::new(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Config::new(4, 16).expect("valid config"),
        );
        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(exec.config().capacity()).expect("valid capacity");

        let make_sleeper = |deadline: u64, value: u64| {
            let mut slept = false;
            move |_: &mut crate::TaskCtx<'_>| {
                if !slept {
                    slept = true;
                    Step::WaitDeadline { deadline }
                } else {
                    Step::Done { result: value }
                }
            }
        };

        let settled = exec.spawn(make_sleeper(100, 1)).expect("spawn settled");
        let reaped = exec.spawn(make_sleeper(200, 2)).expect("spawn reaped");
        let detached = exec.spawn(make_sleeper(300, 3)).expect("spawn detached");
        exec.drop_interest(detached);
        let mut live_slept = false;
        let still_live = exec
            .spawn(move |_| {
                if !live_slept {
                    live_slept = true;
                    Step::WaitDeadline { deadline: 400 }
                } else {
                    Step::Wait
                }
            })
            .expect("spawn still_live");

        exec.poll();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 100 })
        );

        // 1. Expired -> polled -> Completed (settled, not yet joined) -> sync_executor.
        clock.set(100);
        let out = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(out.due_tasks(), &[settled]);
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(exec.poll().ran, 1);

        let arms = event.arm_count();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 200 })
        );
        assert_eq!(
            svc.register(&*clock, &mut event, settled, 150),
            Err(DeadlineError::StaleGeneration {
                task: settled,
                min_generation: settled.generation() + 1,
            })
        );
        assert_eq!(event.armed_deadline(), Some(200));
        assert_eq!(event.arm_count(), arms);
        assert_eq!(exec.join(settled), Some(JoinOutcome::Done(1)));

        // 2. Expired -> polled -> Completed -> joined (reaped to Free) -> sync_executor.
        clock.set(200);
        let out = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(out.due_tasks(), &[reaped]);
        assert_eq!(event.armed_deadline(), Some(300));
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.join(reaped), Some(JoinOutcome::Done(2)));

        let arms = event.arm_count();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 300 })
        );
        assert_eq!(
            svc.register(&*clock, &mut event, reaped, 250),
            Err(DeadlineError::StaleGeneration {
                task: reaped,
                min_generation: reaped.generation() + 1,
            })
        );
        assert_eq!(event.armed_deadline(), Some(300));
        assert_eq!(event.arm_count(), arms);

        // 3. Expired -> polled -> detached auto-reap -> sync_executor.
        clock.set(300);
        let out = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(out.due_tasks(), &[detached]);
        assert_eq!(event.armed_deadline(), Some(400));
        assert_eq!(exec.poll().ran, 1);

        let arms = event.arm_count();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 400 })
        );
        assert_eq!(
            svc.register(&*clock, &mut event, detached, 350),
            Err(DeadlineError::StaleGeneration {
                task: detached,
                min_generation: detached.generation() + 1,
            })
        );
        assert_eq!(event.armed_deadline(), Some(400));
        assert_eq!(event.arm_count(), arms);

        // 4. Expired -> polled -> still live (Waiting) -> sync_executor must NOT
        // falsely fence the live generation; it can still register again.
        clock.set(400);
        let out = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(out.due_tasks(), &[still_live]);
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Disarm)
        );
        assert_eq!(
            svc.register(&*clock, &mut event, still_live, 500),
            Ok(TimerAction::Arm { deadline: 500 })
        );
        assert_eq!(event.armed_deadline(), Some(500));
    }

    #[test]
    fn sync_executor_retires_fence_for_expired_max_generation_slot() {
        let clock = Arc::new(ExecFakeClock::new());
        let mut exec = Executor::new(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Config::new(2, 8).expect("valid config"),
        );
        exec.set_free_slot_generation_for_test(0, u32::MAX);
        exec.set_free_slot_generation_for_test(1, u32::MAX);

        let mut event = FakeClockEvent::new();
        let mut svc = DeadlineService::new(exec.config().capacity()).expect("valid capacity");

        let make_sleeper = |deadline: u64, value: u64| {
            let mut slept = false;
            move |_: &mut crate::TaskCtx<'_>| {
                if !slept {
                    slept = true;
                    Step::WaitDeadline { deadline }
                } else {
                    Step::Done { result: value }
                }
            }
        };

        let retired_after_join = exec
            .spawn(make_sleeper(200, 1))
            .expect("spawn max-gen slot 0");
        let terminal_before_join = exec
            .spawn(make_sleeper(400, 2))
            .expect("spawn max-gen slot 1");
        assert_eq!(retired_after_join.generation(), u32::MAX);
        assert_eq!(terminal_before_join.generation(), u32::MAX);

        exec.poll();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 200 })
        );

        // Slot 0: expire -> poll -> complete -> join (TaskState::Retired) -> sync_executor.
        clock.set(200);
        let out = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(out.due_tasks(), &[retired_after_join]);
        assert_eq!(event.armed_deadline(), Some(400));
        assert_eq!(exec.poll().ran, 1);
        assert_eq!(exec.join(retired_after_join), Some(JoinOutcome::Done(1)));

        let arms = event.arm_count();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Arm { deadline: 400 })
        );
        assert_eq!(
            svc.register(&*clock, &mut event, retired_after_join, 250),
            Err(DeadlineError::SlotRetired {
                task: retired_after_join,
            })
        );
        assert_eq!(event.armed_deadline(), Some(400));
        assert_eq!(event.arm_count(), arms);

        // Slot 1: expire -> poll -> complete (terminal at u32::MAX, before join) -> sync_executor.
        clock.set(400);
        let out = svc.expire_and_wake(&exec, &*clock, &mut event);
        assert_eq!(out.due_tasks(), &[terminal_before_join]);
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(exec.poll().ran, 1);

        let arms = event.arm_count();
        assert_eq!(
            svc.sync_executor(&exec, &*clock, &mut event),
            Ok(TimerAction::Disarm)
        );
        assert_eq!(
            svc.register(&*clock, &mut event, terminal_before_join, 500),
            Err(DeadlineError::SlotRetired {
                task: terminal_before_join,
            })
        );
        assert_eq!(event.armed_deadline(), None);
        assert_eq!(event.arm_count(), arms);
    }
}
