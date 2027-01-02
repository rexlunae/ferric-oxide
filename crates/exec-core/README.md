# ferric-exec-core

Host-testable, `no_std`, safe Rust (`#![forbid(unsafe_code)]`) async executor
core for Ferric Oxide kernel async work ([issue #178], [#180], [#181]).

## Crate structure and features

- **No default external dependencies.** With the default `alloc` feature, the
  crate provides the fixed-pool `Executor`, generational `TaskId`, checked
  `TaskState` transitions, bounded FIFO ready queue, lock-free/allocation-free
  `Waker`/`WakerVTable` wake and cancel channel, `FakeClock`, and the
  `prepare_sleep`/`Notify` sleep-wake handshake. Turning off default features
  (`--no-default-features`) leaves the heap-free `Clock`, `FakeClock`,
  `TaskId`, `Step` and `TaskCtx` primitives.
- **Opt-in `deadline` feature (default-off).** Enables the `deadline` module
  (`DeadlineService`, `DeadlineError`, `ExpiryOutcome`, `DeadlineStats`,
  `ExecutorClock`), adding a path dependency on `ferric-sched-core` (with its
  default features disabled, `no_std` and allocation-free) so executor timers
  reuse the shared `ClockSource`, `ClockEvent`, `TimerAction` and
  `program_next_deadline` core rather than defining a second timer abstraction.
  `FakeClock` implements `ferric_sched_core::ClockSource` when `deadline` is
  enabled.

## One-shot deadline binding contract (`deadline::DeadlineService`)

`DeadlineService` implements the first host-testable slice of [#181] for
binding executor task deadlines to one shared one-shot timer:

- **One-shot only.** Arms at most one absolute one-shot deadline on its
  `ClockEvent` for the earliest pending task and never programs a periodic
  timer. Disarms the event as soon as no pending deadlines remain.
- **Earliest-deadline arbitration.** Registering an earlier deadline re-arms
  the one-shot timer immediately; registering a later or equal deadline skips
  redundant hardware writes. Updating an existing task's deadline replaces its
  previous entry without duplicates.
- **Exactly-once expiry delivery.** `on_expiry` and `on_expiry_into` deliver
  every task due at `clock.now()` (`deadline <= now`) exactly once in
  deterministic `(deadline, TaskId)` order, remove them from the pending set,
  and re-arm for the next earliest pending deadline (or disarm when empty).
  `expire_and_wake` drains due tasks and wakes still-live tasks in worker
  context through `Executor::waker`.
- **Cancellation and stale-generation fencing.** `cancel`, `retire_task` and
  `sync_executor` remove cancelled, woken, completed or reaped tasks
  immediately and re-arm/disarm the timer so no timer stays armed for a removed
  task. Monotonic per-slot generation fences reject stale generations and
  permanently retired `u32::MAX` slots with typed `DeadlineError` values
  without touching the timer.
- **Bounded capacity and far-future checkpoints.** Capacity is validated
  (`DeadlineError::ZeroCapacity`, `DeadlineError::Full`) with atomic refusal
  and no panics on empty or full state. Deadlines more than `i64::MAX` ns ahead
  keep their exact stored expiry timestamp and arm bounded `now + i64::MAX`
  checkpoints compatible with `ferric_sched_core::deadline_action`, never
  waking early; already-due deadlines (`deadline <= now`) project to `now` so
  they always report `TimerAction::FireNow`. Backends whose `arm_absolute`
  fires immediately (`ClockEvent::arm_fired() == true`) report
  `TimerAction::FireNow` while retaining pending tasks for delivery.

## Verification

```sh
cargo test --locked -p ferric-exec-core --no-default-features
cargo test --locked -p ferric-exec-core
cargo test --locked -p ferric-exec-core --all-features
cargo miri test --locked -p ferric-exec-core --all-features
cargo clippy --locked -p ferric-exec-core --all-targets --all-features --no-deps -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p ferric-exec-core --all-features
```

Host tests cover the executor state machine, threaded wake channel, fault
injection/isolation (`tests/fault_injection.rs`) and the one-shot deadline
binding (`src/deadline.rs`, including single earliest-deadline arming, earlier
re-arming, empty disarm, exactly-once expiry delivery, zero periodic re-arm,
cancellation, stale-generation/retired-slot rejection, shared deadlines,
capacity bounds, far-future checkpoints, immediate-fire backends and end-to-end
`Executor` sync/sleep/wake cycles).

## Scope limits

This crate is host-tested only: kernel worker contexts, local APIC timer
wiring, cross-CPU IPI wake routing, `features.toml` options and on-target QEMU
validation remain open on [#181] and [#184].

[issue #178]: https://github.com/rexlunae/ferric-oxide/issues/178
[#180]: https://github.com/rexlunae/ferric-oxide/issues/180
[#181]: https://github.com/rexlunae/ferric-oxide/issues/181
[#184]: https://github.com/rexlunae/ferric-oxide/issues/184
