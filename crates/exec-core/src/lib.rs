//! The portable executor core for Ferric Oxide kernel async work ([issue #178] and
//! [#180]): task identity, state transitions, bounded ready queues, thread-safe
//! allocation-free wake and cancel notification, fake-clock deadlines, and the
//! sleep/readiness handshake that keeps a wake from stranding a task between its
//! empty-queue check and its sleep.
//!
//! The kernel binds this core to its scheduler in [#181] (workers, wake routing,
//! timers): this crate itself has no clock of its own (a [`Clock`] is injected, so
//! host tests run a [`FakeClock`]), no periodic polling, no stack for tasks, and no
//! kernel types. Everything here is host-testable and runs under Miri: the crate is
//! `forbid(unsafe_code)`.
//!
//! The model, from the design ([ferric-async.md]);
//!
//! - A *task* is one unit of async work with no stack of its own. Its pollable head
//!   is a `FnMut(&mut TaskCtx) -> Step` closure stored in a fixed pool slot; the
//!   pool bounds live tasks (`Executor::spawn` is fallible) and never panics.
//! - A task moves through the checked `TaskState` transitions: `Pending`,
//!   `Ready`, `Running`, `Waiting`, `Sleeping`, `Completed` or `Cancelled`; a
//!   reaped slot is `Free`, or `Retired` once its generation is exhausted. Task
//!   ids carry a generation, so a stale `Waker` handle (from before a completion,
//!   a reap or a reuse) cannot act on a new occupant.
//! - `Executor::poll` runs at most a configured budget of ready tasks, draining
//!   due deadlines and the wake channel between tasks. A budget does not interrupt
//!   a single unbounded poll, and a cancel that lands during one applies at the
//!   task's next step boundary, where the body can observe it through
//!   [`TaskCtx::cancel_requested`] and return [`Step::Cancelled`].
//! - Wakes and cancellations from another thread or an interrupt context only set
//!   an atomic flag on the task's slot and publish a preallocated bitmap hint: no allocation, no lock, no destructor runs on the
//!   notifying path. The owner (the worker) performs state changes and drops task
//!   bodies. Dropping a `Waker` handle can release shared wake state, and after
//!   executor teardown the channel and notifier, so interrupt-context
//!   registrations hand handles back to worker context for release through
//!   `Executor::release_waker`. `Waker` dispatches through a `WakerVTable`
//!   whose hooks reject stale generations and coalesce duplicate wake or cancel
//!   requests.
//! - The executor exposes `Executor::next_deadline`,
//!   `Executor::sleeping_deadlines` and `Executor::schedulable`: blocking
//!   workers use `with_notifier` and `prepare_sleep` with an armed, latched
//!   scheduler wait. `new` is polling-only.
//! - With the opt-in `deadline` feature enabled (default-off so the core stays
//!   zero-dependency), the `deadline` module provides `DeadlineService`, which
//!   binds per-task executor deadlines to one absolute one-shot timer by
//!   reusing `ferric-sched-core`'s portable `ClockSource`/`ClockEvent` core:
//!   earliest-deadline single arming, earlier-deadline re-arming, disarm when
//!   empty, exactly-once expiry delivery, cancellation, stale-generation
//!   fencing, and no periodic re-arm. Kernel worker contexts and hardware
//!   timer wiring remain open on [#181].
//!
//! # Examples
//!
//! ```
//! # #[cfg(feature = "alloc")] {
//! use alloc::sync::Arc;
//! use ferric_exec_core::{Executor, FakeClock, JoinOutcome, Step};
//! # extern crate alloc;
//! let mut executor = Executor::new(Arc::new(FakeClock::new()), Default::default());
//! let task = executor.spawn(|_| Step::Done { result: 42 }).unwrap();
//! executor.poll();
//! assert_eq!(executor.join(task), Some(JoinOutcome::Done(42)));
//! # }
//! ```
//!
//! Work that this core deliberately does not do (see the design): task migration,
//! work stealing, real-time metadata or reservation authority, and any blocking
//! poll. Dropping a task does not cancel external I/O: the request-scoped
//! resources are owned by the kernel's cancellation protocol ([#182]) until the
//! device or scheme acknowledges.
//!
//! [issue #178]: https://github.com/rexlunae/ferric-oxide/issues/178
//! [#180]: https://github.com/rexlunae/ferric-oxide/issues/180
//! [#181]: https://github.com/rexlunae/ferric-oxide/issues/181
//! [#182]: https://github.com/rexlunae/ferric-oxide/issues/182
//! [ferric-async.md]: https://ferric-oxide.rexlunae.dev/ferric-async.html

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "alloc")]
extern crate alloc;

mod clock;
mod task;

#[cfg(feature = "deadline")]
pub mod deadline;
#[cfg(feature = "alloc")]
pub mod exec;
#[cfg(all(test, feature = "alloc"))]
mod exec_tests;
#[cfg(feature = "placement")]
pub mod worker_placement;

pub use clock::{Clock, FakeClock};
pub use task::{Step, TaskCtx, TaskId};

#[cfg(feature = "deadline")]
pub use deadline::{DeadlineError, DeadlineService, DeadlineStats, ExecutorClock, ExpiryOutcome};
#[cfg(feature = "alloc")]
pub use exec::{
    AdmissionError, CancelError, Config, ConfigError, Executor, JoinOutcome, Notify, PollOutcome,
    Stats, TaskState, TransitionError, WakeState, Waker, WakerVTable,
};
#[cfg(feature = "placement")]
pub use worker_placement::{
    NumaPlacementSummary, NumaPolicy, PlacementError, PlacementSummary, WorkerAssignment,
    WorkerCount, WorkerPlacementPlan, WorkerPlacementPolicy, plan_workers,
};
