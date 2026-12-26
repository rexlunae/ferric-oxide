//! Host-testable EEVDF entities and ordered run queues with live reweighting.
//!
//! [`FairEntity`] pairs a [`FairState`] with the [`Weight`] it currently
//! accounts at. [`FairRunQueue`] mirrors the kernel's run-queue shape over a
//! shared [`FairClock`]: queued entities are ordered by virtual deadline, then
//! the longer remaining slice, then entity id, and at most one entity is marked
//! running. Reweight events reuse the accounting math in [`FairState`] and
//! [`FairClock`] instead of duplicating it.
//!
//! Live reweighting preserves lag: the entity's weighted runtime and remaining
//! real service stay unchanged, so `runtime - clock.time()` is identical across
//! the weight change at a fixed clock observation. Only the virtual deadline is
//! recomputed from the new weight and remaining slice, and a queued entity is
//! removed from its old ordering key and reinserted under the new one. The
//! run-queue clock settles through the change timestamp at the old aggregate
//! weight before the new weight is installed.
//!
//! # Examples
//!
//! ```
//! use core::time::Duration;
//! use ferric_sched_core::{
//!     EntityId, FairEntity, FairRunQueue, ReweightOutcome, ScheduleReason, VirtualTime, Weight,
//! };
//!
//! let normal = Weight::for_priority(20).expect("normal priority exists");
//! let high = Weight::for_priority(10).expect("high priority exists");
//! let mut entity = FairEntity::new(normal);
//! entity.activate(VirtualTime::ZERO);
//! entity.account(Duration::from_millis(1), ScheduleReason::Preempt);
//!
//! let mut queue = FairRunQueue::new();
//! let id = EntityId::new(1);
//! queue.enqueue(id, entity, 0).expect("fresh entity id");
//! let lag = queue.entity(id).expect("tracked entity").lag(queue.clock().time());
//!
//! assert_eq!(
//!     queue.reweight(id, high, 0).expect("tracked entity"),
//!     ReweightOutcome::Changed
//! );
//! assert_eq!(
//!     queue.entity(id).expect("tracked entity").lag(queue.clock().time()),
//!     lag
//! );
//! ```

use alloc::collections::BTreeMap;
use core::{cmp::Reverse, fmt, time::Duration};

use crate::{CpuActivity, FairClock, FairState, ScheduleReason, VirtualLag, VirtualTime, Weight};

/// Stable identifier for an entity tracked by a [`FairRunQueue`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct EntityId(u64);

impl EntityId {
    /// Wraps a caller-assigned entity identifier.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the wrapped identifier.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Outcome of a live reweight request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReweightOutcome {
    /// The weight changed; the deadline, queue order and aggregate weight were updated.
    Changed,
    /// The requested weight already matched the entity; nothing changed.
    Unchanged,
}

/// Why a run-queue entity operation failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RunQueueError {
    /// No queued or running entity has this id.
    UnknownEntity(EntityId),
    /// A queued or running entity with this id already exists.
    DuplicateEntity(EntityId),
    /// A different entity is already marked as running on this queue.
    AnotherEntityRunning(EntityId),
}

impl fmt::Display for RunQueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownEntity(id) => write!(f, "unknown scheduling entity {}", id.get()),
            Self::DuplicateEntity(id) => {
                write!(f, "scheduling entity {} already exists", id.get())
            }
            Self::AnotherEntityRunning(id) => {
                write!(f, "scheduling entity {} is already running", id.get())
            }
        }
    }
}

impl core::error::Error for RunQueueError {}

/// A weighted EEVDF scheduling entity: [`FairState`] plus its current [`Weight`].
///
/// The methods mirror [`FairState`] while supplying the stored weight, so a
/// live reweight changes the weight used by later activation, accounting and
/// migration too.
#[derive(Clone, Copy, Debug)]
pub struct FairEntity {
    fair: FairState,
    weight: Weight,
}

impl FairEntity {
    /// Creates inactive accounting at the virtual origin with `weight`.
    ///
    /// Call [`Self::activate`] before accounting or queueing a fresh slice.
    pub const fn new(weight: Weight) -> Self {
        Self {
            fair: FairState::new(),
            weight,
        }
    }

    /// Returns the entity's current weight.
    pub const fn weight(&self) -> Weight {
        self.weight
    }

    /// Returns the owner's weighted execution time.
    pub const fn runtime(&self) -> VirtualTime {
        self.fair.runtime()
    }

    /// Returns its fairness deadline on the CPU's virtual timeline.
    pub const fn deadline(&self) -> VirtualTime {
        self.fair.deadline()
    }

    /// Returns unconsumed real execution time in this slice.
    pub const fn remaining(&self) -> Duration {
        self.fair.remaining()
    }

    /// Returns the signed virtual lag `runtime - clock_time`.
    pub fn lag(&self, clock_time: VirtualTime) -> VirtualLag {
        self.fair.lag(clock_time)
    }

    /// Starts a full slice, clamping a waking owner's runtime to the CPU clock.
    pub fn activate(&mut self, floor: VirtualTime) {
        self.fair.activate(floor, self.weight);
    }

    /// Charges measured execution, renewing a completed or yielded slice.
    pub fn account(&mut self, elapsed: Duration, reason: ScheduleReason) {
        self.fair.account(elapsed, self.weight, reason);
    }

    /// Ends a blocked owner's slice after its last execution is accounted.
    pub fn deactivate(&mut self) {
        self.fair.deactivate();
    }

    /// Moves accounting between CPU clocks while preserving signed virtual lag.
    pub fn migrate(&mut self, source: VirtualTime, destination: VirtualTime) {
        self.fair.migrate(source, destination, self.weight);
    }

    /// Changes the weight while preserving runtime, remaining service and lag.
    ///
    /// See [`FairState::reweight`] for the exact lag-preservation rule: runtime
    /// and remaining service are unchanged, so `runtime - clock.time()` is
    /// preserved across the change, and only the virtual deadline is recomputed
    /// from the new weight and remaining slice. Returns `true` when the weight
    /// changed and `false` when `weight` matched the current weight (a no-op).
    pub fn reweight(&mut self, weight: Weight) -> bool {
        if self.weight == weight {
            return false;
        }
        self.weight = weight;
        self.fair.reweight(weight);
        true
    }
}

/// Ordering key matching the kernel's EEVDF run-queue ordering.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct QueueKey {
    deadline: VirtualTime,
    remaining: Reverse<Duration>,
    id: EntityId,
}

impl QueueKey {
    fn new(id: EntityId, entity: &FairEntity) -> Self {
        Self {
            deadline: entity.deadline(),
            remaining: Reverse(entity.remaining()),
            id,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Placement {
    Queued(QueueKey),
    Running,
}

#[derive(Clone, Copy, Debug)]
struct EntitySlot {
    entity: FairEntity,
    placement: Placement,
}

/// Per-CPU EEVDF run-queue model with live entity reweighting.
///
/// The queue owns a [`FairClock`], its queued entities in EEVDF order and at
/// most one running entity. It models the ordering and accounting side of a
/// kernel run queue; locking, context lookup, physical switching and work
/// stealing stay in the kernel.
#[derive(Debug)]
pub struct FairRunQueue {
    clock: FairClock,
    running: Option<EntityId>,
    queue: BTreeMap<QueueKey, EntityId>,
    entities: BTreeMap<EntityId, EntitySlot>,
}

impl Default for FairRunQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl FairRunQueue {
    /// Creates an empty, idle run queue with its virtual clock at the origin.
    pub const fn new() -> Self {
        Self {
            clock: FairClock::new(),
            running: None,
            queue: BTreeMap::new(),
            entities: BTreeMap::new(),
        }
    }

    /// Returns the run queue's virtual clock.
    pub const fn clock(&self) -> &FairClock {
        &self.clock
    }

    /// Returns the id of the currently running entity, if any.
    pub const fn running(&self) -> Option<EntityId> {
        self.running
    }

    /// Returns the queued entities in run-queue order.
    ///
    /// Ordering is earliest virtual deadline first, then the longer remaining
    /// slice, then ascending entity id, matching the kernel's queue key.
    pub fn queued(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.queue.values().copied()
    }

    /// Returns a tracked entity's accounting, whether queued or running.
    pub fn entity(&self, id: EntityId) -> Option<&FairEntity> {
        self.entities.get(&id).map(|slot| &slot.entity)
    }

    /// Settles the run-queue clock through `now_nanos`.
    pub fn settle(&mut self, now_nanos: u128) {
        self.clock.settle(now_nanos);
    }

    /// Settles the clock, then records whether this CPU is running or idle.
    pub fn set_activity(&mut self, now_nanos: u128, activity: CpuActivity) {
        self.clock.set_activity(now_nanos, activity);
    }

    /// Adds a queued entity, settling the preceding population first.
    ///
    /// The entity's weight joins the run queue's aggregate runnable weight
    /// through [`FairClock::set_weight`], which settles the preceding interval
    /// at the old population.
    ///
    /// # Errors
    /// Returns [`RunQueueError::DuplicateEntity`] when `id` is already queued or
    /// running; the queue, clock and entity state are unchanged.
    pub fn enqueue(
        &mut self,
        id: EntityId,
        entity: FairEntity,
        now_nanos: u128,
    ) -> Result<(), RunQueueError> {
        if self.entities.contains_key(&id) {
            return Err(RunQueueError::DuplicateEntity(id));
        }
        let key = QueueKey::new(id, &entity);
        let total_weight = self
            .clock
            .total_weight()
            .saturating_add(entity.weight().get());
        self.queue.insert(key, id);
        self.entities.insert(
            id,
            EntitySlot {
                entity,
                placement: Placement::Queued(key),
            },
        );
        self.clock.set_weight(now_nanos, total_weight);
        Ok(())
    }

    /// Marks a queued entity as the CPU's currently running entity.
    ///
    /// Its queue key is removed, but its slice, deadline, weight and the clock's
    /// aggregate runnable weight are unchanged because a running entity remains
    /// part of the active population.
    ///
    /// # Errors
    /// Returns [`RunQueueError::UnknownEntity`] when `id` is not tracked, or
    /// [`RunQueueError::AnotherEntityRunning`] when a different entity is
    /// already running.
    pub fn set_running(&mut self, id: EntityId) -> Result<(), RunQueueError> {
        if let Some(current) = self.running {
            if current == id {
                return Ok(());
            }
            return Err(RunQueueError::AnotherEntityRunning(current));
        }
        let Some(slot) = self.entities.get_mut(&id) else {
            return Err(RunQueueError::UnknownEntity(id));
        };
        if let Placement::Queued(key) = slot.placement {
            self.queue.remove(&key);
        }
        slot.placement = Placement::Running;
        self.running = Some(id);
        Ok(())
    }

    /// Removes a queued or running entity and subtracts its weight from the clock.
    ///
    /// The clock settles the preceding interval at the old aggregate weight
    /// through `now_nanos` before the new total weight is installed. Returns the
    /// removed entity, or `None` when `id` is not tracked.
    pub fn remove(&mut self, id: EntityId, now_nanos: u128) -> Option<FairEntity> {
        let slot = self.entities.remove(&id)?;
        if let Placement::Queued(key) = slot.placement {
            self.queue.remove(&key);
        }
        if self.running == Some(id) {
            self.running = None;
        }
        let total_weight = self
            .clock
            .total_weight()
            .saturating_sub(slot.entity.weight().get());
        self.clock.set_weight(now_nanos, total_weight);
        Some(slot.entity)
    }

    /// Applies a live weight change to a queued or running entity.
    ///
    /// The exact lag-preservation rule is that the entity's weighted
    /// [`FairEntity::runtime`] and unconsumed [`FairEntity::remaining`] service
    /// are unchanged, so the signed virtual lag `runtime - clock.time()` is
    /// identical before and after the weight update at the same clock
    /// observation. Past virtual runtime is not rescaled retroactively; future
    /// accounting uses the new weight. The deadline is recomputed from the new
    /// weight and remaining slice as `runtime + remaining * NORMAL_WEIGHT /
    /// weight` via [`FairState::reweight`].
    ///
    /// The run-queue clock first settles through `now_nanos` at the old
    /// aggregate weight and then receives the new total weight, matching
    /// [`FairClock::set_weight`]. A queued entity is removed from its old
    /// ordering key and reinserted with its new deadline so run-queue order is
    /// restored; a running entity stays running and out of the queue.
    ///
    /// Reweighting to the same weight is a complete no-op: the clock is not
    /// settled, the deadline and queue order are unchanged, and
    /// [`ReweightOutcome::Unchanged`] is returned.
    ///
    /// # Errors
    /// Returns [`RunQueueError::UnknownEntity`] when `id` is not queued or
    /// running, including after [`Self::remove`]; it never panics.
    pub fn reweight(
        &mut self,
        id: EntityId,
        new_weight: Weight,
        now_nanos: u128,
    ) -> Result<ReweightOutcome, RunQueueError> {
        let Some(slot) = self.entities.get_mut(&id) else {
            return Err(RunQueueError::UnknownEntity(id));
        };
        let old_weight = slot.entity.weight();
        if old_weight == new_weight {
            return Ok(ReweightOutcome::Unchanged);
        }
        if let Placement::Queued(key) = slot.placement {
            self.queue.remove(&key);
        }
        let changed = slot.entity.reweight(new_weight);
        debug_assert!(changed);
        slot.placement = match slot.placement {
            Placement::Queued(_) => {
                let key = QueueKey::new(id, &slot.entity);
                self.queue.insert(key, id);
                Placement::Queued(key)
            }
            Placement::Running => Placement::Running,
        };
        let total_weight = self
            .clock
            .total_weight()
            .saturating_sub(old_weight.get())
            .saturating_add(new_weight.get());
        self.clock.set_weight(now_nanos, total_weight);
        Ok(ReweightOutcome::Changed)
    }
}
