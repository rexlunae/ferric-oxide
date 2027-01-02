# Kernel async executor: design

Issue [#178] defines the kernel async runtime: futures run inside bounded,
appropriately scheduled kernel workers, on top of the tickless scheduler
and its shared deadline service ([#186], [#187]), with a separate admitted
real-time class ([#189], [#190]). This page records the architecture
decisions, the reuse audit, the task state machine and the invariants that
host tests must hold. The host-testable executor core exists in
`crates/exec-core`, the single executor crate decided below (started in [#180]
and extended in [#501] with typed task state transitions, cancellation
requests, a stale-safe waker vtable and deferred cleanup), but it has no
kernel binding yet: no async executor is running in the kernel, and no async
performance claim is made. The
scheduler-side contract this runtime binds to — clocksource/clockevent/deadline-
service/policy split, partitioned EDF/CBS reservations and topology/NUMA
placement — is in [Tickless scheduler, real-time reservations and topology:
design](./ferric-scheduler.md).

Completing this migration is now the
[next platform priority](./ferric-roadmap.md#completion-priority-and-order),
ahead of new Linux ABI implementation. The time-scheme registry has an ordered,
host-tested timeout queue and earliest-deadline diagnostics, but context waits,
hardware rearming and executor timers are not yet joined by one deadline
service. This groundwork does not link the executor into the kernel.

## Scope and goals

Today, each ring starts a kernel context and runs its chains sequentially
through blocking kernel operations; a scheme call or wait condition suspends
the context. The async design replaces waiting one-context-per-ring with a
bounded pool of kernel workers that poll futures. An executor worker waits
only with an explicit sleep handshake, never by poll loop; the scheduler
wakes it when a completion, timer or remote wake arrives. Goals, from [#177]:

- Fewer per-ring worker stacks and less scheduling jitter.
- A shared, measured deadline service (no per-executor heartbeat).
- Explicit CPU-budget and latency contracts for supported scheme chains.
- Best-effort EEVDF fairness and a separate admitted real-time class, never
  mixed: EEVDF virtual deadlines express fairness; only reservation-owned
  deadlines are real-time contracts ([#189]).

What this design does **not** do: no new public ABI, no change to the ring
FIFO/linked-chain contract, no default-on behavior change, no task
migration or work stealing (initially), no per-executor polling to discover
work, no hard real-time claim without a schedulability argument.

## Reuse audit

| In-tree code | What it offers | Verdict |
| --- | --- | --- |
| `userspace/base/drivers/executor` | Task spawning, ready queues, completion futures, event handling, `Hardware` trait for NVMe SQ/CQ | **Do not import.** It is `async`/await + `std::future::Future`-based, tied to user-space events, thread-local `LocalExecutor`, intrusive linked lists and driver hardware abstractions. Reuse its *ideas*: waker-vtable pattern, local ready queues with cross-thread notification, join/cancel handles. |
| `userspace/base/drivers/storage/nvmed/percore.rs` | Per-CPU workers on one executor | Model per-CPU worker ownership after this; the kernel version is pinned workers, not thread-locals. |
| `crates/kernel/src/scheme/ring/worker.rs` | Resolved file descriptions, caller credentials/address space, CQ reservation, cancel on close | Consumed as-is by the ring pilot ([#183]); the async backend reuses its request preparation, not its blocking waits. |
| `crates/kernel/src/scheme/user.rs`, `WaitCondition` | Blocking scheme calls and waits | The future path adds a separate waiter representation ([#182]); blocking callers keep the legacy path, its direct-switch optimizations, and owned completion tracking in `scheme/completion.rs`. |
| `crates/sched-core`, `crates/kernel/src/context/switch.rs` | Active measured-time EEVDF accounting, kernel selection and wakeup infrastructure | `sched-core` holds accounting separately from executor state. Event-driven selection and shared deadline rearming remain [#187] work. |
| `crates/ring`, `crates/iobench`, `crates/blkqueue` (A/B), `recipes/tests/ferric-ring-test`, `tools/ferric-trace` | Ring client, fio-style histograms, paired A/B, ring tests, trace tooling | Reused unchanged by the benchmarks ([#179], [#185]) and the pilot. |

Decision: one new small MIT crate, `crates/exec-core`, `no_std` with an
optional `alloc` feature, safe Rust only, host-tested, with the kernel's
futures and timer registration bound to it by [#181]. Scheduler policy
accounting (EEVDF) lives in a separate host-testable module from [#187];
`exec-core` does not know about weights or reservations. No dependency is
added for the core itself; allocatable containers come from `alloc` when the
`alloc` feature is on. [#501] extends this same crate with the full executor
state machine, waker vtable, cancellation requests and race tests; it remains
the only executor core, not a second copy in `crates/sched-core`.

## Task identity and state machine

A *task* is one unit of async work on an executor: a pollable head returning
a step. It is not a kernel context and has no stack.

- **Identity.** `TaskId = index + generation`. Storage is a fixed pool; an
  index is reused with an incremented generation, so stale ids (a Waker held
  past completion, a late response) fail harmlessly on the new occupant. The
  generation is 32-bit and an exhausted slot retires rather than wrapping.
  Each occupancy has a distinct flag identity, so a paused stale waker cannot
  mutate a new task. The occupancy's shared `WakeState` is created at spawn;
  `waker()` only clones it and `Waker::wake` borrows the handle, so the
  wake/cancel path never drops shared state. Reaping or tearing down a slot
  releases only the slot's share: a retained `Waker` keeps the wake state, the
  channel and its notifier alive. Interrupt-context registrations must hand
  their handles back to worker context, where `Executor::release_waker` drops
  them, so the final release and the notifier's destructor run on the worker
  before teardown. A handle that outlives the executor releases the shared
  state (and after teardown the channel and notifier) on whichever context
  drops it last, so interrupt-context code must not hold the final handle past
  teardown. Out-of-pool public ids are rejected without indexing panics.
- **States.**

```text
            spawn
Pending ──────────► Ready ──► Running ◄──► Ready     (yield, or wake while running)
   │                  │            │
   │ cancel           │ cancel     │ WaitDeadline ──► Sleeping(deadline) ──► Ready (clock)
   ▼                  ▼            ▼                │
Cancelled ◄───────────┴────────────┴────────────────┘
Running ──► Completed ──► (reaped: id + generation released)      Wait ──► Ready (wake)
```

  Every transition happens under the executor's own lock except
  `wake`/`next_deadline-triggered` moves, which only set bits and push into
  the bounded wake channel described below.
- **Wake coalescing.** A task is enqueued at most once. A `wake` on an
  already-queued or running task only sets its wake bit; the running task
  sees the bit at its next check and, if it had decided to wait, stays
  queued/ready instead of sleeping. A wake after `Completed` or on a stale
  generation is dropped. A wake *before* the task reaches `Wait` is not lost:
  the bit is set, and the task's first wait immediately re-reads it. A wake
  borrows its handle and never frees the shared wake state, channel or notifier
  on the remote or interrupt path.
- **Cancellation.** `cancel(id)` is a request, not a join termination:
  - `Pending`/`Ready`: the task moves to `Cancelled` and never runs.
  - `Running`: sets the task's cancel bit; the task's poll head observes it
    at its next check and returns a cancellation result. A single unbounded
    poll cannot be interrupted from inside the core.
  - `Waiting`/`Sleeping`: moves to `Cancelled` (races with `wake` resolve by
    whichever transition runs first; both settle to exactly one outcome).
  - Dropping a future does **not** cancel external I/O. The core's
    `drop(id)` only releases the join interest; the operation's external
    resources are owned by the caller's cancellation protocol until the
    scheme/device acknowledges ([#182]). The core keeps the task's storage
    and result until ack-driven cleanup.
- **Exactly-once results.** A task completes exactly once. `join` returns
  the result when reaped; the completion is stored until the joiner takes
  it, then the slot is released (generation bump). Detached tasks release slots
  on either completion or cancellation. Cancelling or waking a sleeper removes
  its deadline entry immediately; at most one live deadline per sleeping task
  remains.

## Ready queues, admission and polls

- **Per-executor ready queue**, FIFO, owned by the executor. Remote and IRQ
  wakes set per-task atomic flags and a hint in a preallocated slot bitmap.
  The bitmap cannot overflow or overwrite unread entries, even if a producer
  pauses. A producer count covers the flag-to-hint publication gap; if nonzero,
  the owner also scans flags. The wake/cancel path allocates nothing and takes
  no locks. A paused producer prevents the worker from sleeping until its
  publication finishes, while the scan lets other tasks keep making progress.
  Settled tasks invalidate their flags, so held wakers cannot enqueue new work.
  Remote cancellations and wakes remove their ready-queue and sleeper entries
  directly, so a burst of cancellations never rescans the queue per task; a
  direct `cancel` also removes its entry without a scan.
- **Admission.** `spawn` is fallible. Live tasks are bounded by pool
  capacity; notification hints and ready entries are also bounded by the pool.
  `Admission` errors are typed; a full pool or full queue never panics and
  never silently drops a wake.
- **Bounded polls.** `poll(budget)` runs at most `budget` ready tasks and
  returns; between tasks it drains the wake channel and dues sleepers. A
  batch budget does not interrupt a single unbounded poll: a task that
  never yields runs on.
- **Fairness.** Tasks re-enqueue at the tail on yield; the wake channel is
  drained before each batch so a waiting task woken during the batch runs
  in a later batch, not immediately (bounded poll work per batch).

## Sleep and wake handshake

A task that has nothing to do returns `Wait` or `WaitDeadline`. The core
rechecks its wake bit at the step boundary, so a concurrent wake requeues it.
A deadline set contains only live sleepers; `next_deadline()` exposes the
current minimum for the shared timer service. The injected clock advances only
when the caller enters the executor; there is no periodic clock polling.

Worker sleep is a separate protocol. The binding constructs the core with
`Executor::with_notifier` and an IRQ-safe `Notify`. Before sleeping it arms a
**latched** scheduler wait and the shared timer for `next_deadline`, then calls
`prepare_sleep`. The core arms an atomic wake latch and rechecks ready tasks,
bitmap hints, in-flight producers and due deadlines. False means disarm and
poll again. True permits blocking on the already-armed registration. A producer
publishing after that final check consumes the latch and signals `Notify`,
which must remain visible even if the worker has not actually blocked yet.
`Executor::new` has no notifier and supports polling only. The kernel binding
and timer registration remain #181/#187 work; this PR does not install them.

## Worker model

- Initially one kernel worker per executor, then pinned per-CPU workers
  ([#181]), scheduled as ordinary EEVDF contexts. Worker count is bounded
  by configuration and online CPUs, never by ring count.
- A worker polls its executor's tasks; when the executor is empty it sleeps
  with the handshake above. Local completion, timer expiry and remote
  wakeups all take the same wake path, so they cannot arrive between the
  empty-queue check and sleep and strand work.
- IRQ paths only call the wake channel and bits; they never allocate, free
  task storage or run destructors. They hand `Waker` handles back to worker
  context instead of dropping them; the worker releases the handles through
  `Executor::release_waker` before teardown, and task execution and cleanup
  happen on the worker. A handle dropped after teardown would free the channel
  and notifier on the dropping context, so release happens before teardown.
- **Host-testable CPU-pinned worker binding (`crates/exec-core/src/worker.rs`)**:
  the host-testable worker-binding slice of [#181] (`no_std`, safe Rust, zero
  new dependencies) implements `WorkerId`, `CpuId`, `WorkerTaskId`, validated
  `WorkerConfig` (`worker_count = min(max_workers, online_cpus) >= 1`, with
  typed `WorkerConfigError` for zero online CPUs, zero `max_workers`, or zero
  remote queue capacity), and under the default `alloc` feature:
  - `WorkerPool` with immutable worker-to-CPU pinning and exclusive per-worker
    task ownership (cross-worker cancel/join/drop-interest fail with
    `WorkerError::WrongWorker`; no task migration or work stealing).
  - Allocation-free, drop-free `wake_local` (same-CPU direct wake on
    preallocated slot wakers) and `wake_remote` (cross-CPU push of `Copy`
    `RemoteWakeEntry` values into a bounded preallocated `RemoteWakeQueue`,
    returning typed `WakeError::RemoteQueueFull` backpressure instead of
    silently losing wakes).
  - `drain_remote` and `poll_worker` running in worker context to move remote
    wakes into the worker's ready set and poll its `Executor`, paired with a
    latched `prepare_sleep` / `enter_sleep` handshake unifying local wakes,
    timer expiries and remote wakes so no wake can be stranded between the
    empty-queue check and sleep.
  - Move-only `IrqWaker` handles checked out in worker context, borrowed for
    IRQ-context wakes without dropping, handed back via a preallocated return
    queue, and released via `Executor::release_waker` in worker context
    strictly before executor and notifier teardown (`TeardownError::OutstandingWakers`
    blocks teardown while handles remain outside worker context).
  - `WorkerSim`, a deterministic single-threaded multi-CPU simulation harness
    modeling fake CPUs, cross-CPU IPIs, local one-shot timers and IRQ wake
    context without requiring OS threads.
  - **Remaining kernel binding work ([#181])**: spawning ordinary
    EEVDF-scheduled kernel worker contexts pinned to online CPUs, wiring
    hardware cross-CPU wake-up IPIs and the shared one-shot deadline service
    ([#187]), `features.toml` / `kernel.async` feature gating (default off),
    worker tracepoints/counters, and on-target 1- and 4-vCPU QEMU validation
    remain open on [#181].
- Latency limits: until [#188] enables safe kernel-worker preemption, the
  kernel cannot interrupt an executor's single unbounded poll with a timer;
  a limited cooperative demonstration (bounded polls, documented latency)
  may precede it. A budget that must hold regardless of a poll's length is
  a [#188]/[#190] deliverable, not an executor check between polls.

## Request-scoped ownership

Each future's request carries its own identity and resources: caller pid /
credentials, address-space access, resolved descriptors, buffer mappings and
borrowed syscall head/tail storage are scoped to the *request*, not to the
worker context, so suspend/resume never exposes one caller's identity or
buffers to another task. Preparation that can page-fault or block is not
done inside a poll; it is done before submission or on a bounded fallback
path ([#182]), and unsupported operations stay on the legacy blocking path.
Every accepted operation reaches exactly one terminal state; teardown has an
explicit owner even when a future is dropped. The first host-testable slice of
[#182] is `ferric_sched_core::completion`'s `SchemeRequest` state machine
(`Pending`, `Dispatched`, `CancelRequested`, `Completed`, `Cancelled`,
`Released`), which keeps kernel ownership while a handler is blocked, requires
handler acknowledgement for cancellation after dispatch, commits one winning
outcome for completion/cancellation races, and allows exactly one release; see
[Scheme completion and cancellation ownership](./ferric-scheduler.md#scheme-completion-and-cancellation-ownership).
The kernel's blocked scheme call path (`UserInner::call_inner` and its reply
handler in `crates/kernel/src/scheme/user.rs`) wraps each waiting request in
that state machine through `crates/kernel/src/scheme/completion.rs`'s
`BlockedCall`, including handler-acknowledged cancellation and single release;
nonblocking future waiters, ring completion messages and async teardown remain
[#182] work.

## Feature catalog and coexistence

- New catalog option `kernel.async` (Cargo feature `kernel_async`),
  **default off**; without a `ferric.toml` the kernel behaves exactly as
  upstream. The pilot ring backend ([#183]) gets its own catalog option
  defaulting to legacy. The scheduler-mode, RT and placement options are in
  [Feature catalog and coexistence](./ferric-scheduler.md#feature-catalog-and-coexistence).
- Backend choice is fixed at ring creation. Same-boot A/B of paired
  backends is not assumed safe; the benchmark matrix ([#185]) uses
  interleaved boots where pairing is unsafe, and marks psync/thread numbers
  as a separate baseline.
- Tracing of worker counts, live/queued tasks, polls, local/remote wakes,
  timers and wake-to-poll latency rides the existing `kernel.trace` events
  ([#181]); diagnostics are compiled out when their feature is off.

## Tickless and real-time contract

- Executor tasks consume readiness and deadlines from the shared deadline
  service ([#187]) via the binding in [#181]. An executor never starts work
  on its own and never adds a periodic timer.
- Best-effort futures work without any real-time metadata. Extensible
  per-task scheduling metadata (if needed) is defined once with typed
  authority and ownership; a caller-supplied deadline is *not* authorization
  for real-time execution. RT lanes are separate admitted executors whose
  workers are bound to reservations ([#189], [#190]); a long best-effort
  poll cannot delay an urgent future queued behind it.
- The core accepts a stable executor home/placement descriptor from
  [#191]/[#192] without tying the state machine to Intel labels or firmware
  parsing; the host-tested `TopologySnapshot` model is prepared in PR [#475].
  An epoch/capacity hint does not authorize migrating a pinned or non-`Send`
  future. The full scheduler-side contract, including placement policy, is in
  [Tickless scheduler, real-time reservations and topology:
  design](./ferric-scheduler.md).

## Failure semantics

Admission failures return typed errors. Allocation uses the configured allocator;
out-of-memory handling remains that allocator's policy. There
is no panic on a full queue or on wake loss (wake loss is prevented). A task
that panics is a kernel bug and is handled by the kernel's panic path, not
by the executor. Resource accounting: worker stacks, task slots, completion
objects, wait queues, temporary mappings and peak memory are counted and
validated to return to baseline after acknowledged teardown ([#183],
[#184]).

## Testing seams

- Deterministic single-threaded tests of every state transition and race
  pairing (wake×poll, sleep×notify, cancel×complete, timer expiry×removal,
  stale generation, duplicate events, admission saturation) with a fake
  clock.
- Threaded stress tests of the wake channel (many wakers, one executor) with
  a seedable harness where feasible; Miri-compatible tests where supported
  (the core is safe Rust).
- On-target: interrupt/timer storms, cross-CPU wake bursts, repeated
  create/close cycles, exactly-once CQEs and resource-baseline checks
  ([#184]).
- Benchmarks: the executor microbenchmarks, idle/compiled-in-overhead and
  waiting-ring scale runs of [#179]/[#185]; microbench speed alone is not an
  adoption gate.

### Validation

- **Host-validated (`crates/exec-core`)**: deterministic host unit tests and
  the fault-injection integration suite
  (`crates/exec-core/tests/fault_injection.rs`, no wall-clock sleeps) cover the
  host-testable slice of [#184]:
  - **Fault isolation**: panicking task bodies, panicking task destructors on
    completion or cancellation, and peer-worker crashes settle the faulting
    slot without leaving it wedged in `Running`, invalidate its wakers, and
    leave sibling tasks and pool capacity intact while still propagating the
    panic to the caller.
  - **Teardown**: dropping the executor or cancelling tasks across every state
    (`Ready`, `Waiting`, `Sleeping`, `Completed`, `Cancelled`, detached)
    disarms the sleep latch and invalidates all wakers before running task
    destructors, drops live bodies exactly once, and returns pool capacity and
    deadline state to baseline across repeated create/cancel/reap cycles.
  - **Races**: wake-after-drop (task or executor teardown never notifies an
    armed worker), double-wake coalescing, wake-before-poll, wake-during-poll,
    concurrent local (`TaskCtx::wake`) and remote (`Waker`) routing, and
    seeded interleaving tests checked against a reference oracle.
  - **Capacity**: zero-bound configurations and saturated pools (including
    multi-word hint-bitmap boundaries) return typed `ConfigError` /
    `AdmissionError::PoolFull` errors without panicking or blocking, and
    recover cleanly as slots are reaped.
- **Remaining on-target / kernel validation**: interrupt and timer storms,
  cross-CPU wake bursts, kernel-worker preemption, scheme/ring cancellation and
  exactly-once CQEs, delayed DMA/grant revocation, multi-vCPU boot matrices
  (KPTI, CET, IOMMU, tracing), and RT/topology soak runs remain open on [#184];
  beyond the bounded tickless-idle slice ([#488]), they remain gated on
  full tickless scheduler/deadline integration ([#187]) and the kernel async
  binding ([#181], [#182], [#183]).

## Deferrals

Explicitly out of the first implementation: task migration and work
stealing, cross-CPU future delegation, global EDF, unused-budget reclaim,
automatic page migration, cluster-wide placement, per-executor heartbeats.

[#177]: https://github.com/rexlunae/ferric-oxide/issues/177
[#178]: https://github.com/rexlunae/ferric-oxide/issues/178
[#179]: https://github.com/rexlunae/ferric-oxide/issues/179
[#180]: https://github.com/rexlunae/ferric-oxide/issues/180
[#181]: https://github.com/rexlunae/ferric-oxide/issues/181
[#182]: https://github.com/rexlunae/ferric-oxide/issues/182
[#183]: https://github.com/rexlunae/ferric-oxide/issues/183
[#184]: https://github.com/rexlunae/ferric-oxide/issues/184
[#185]: https://github.com/rexlunae/ferric-oxide/issues/185
[#186]: https://github.com/rexlunae/ferric-oxide/issues/186
[#187]: https://github.com/rexlunae/ferric-oxide/issues/187
[#188]: https://github.com/rexlunae/ferric-oxide/issues/188
[#189]: https://github.com/rexlunae/ferric-oxide/issues/189
[#190]: https://github.com/rexlunae/ferric-oxide/issues/190
[#191]: https://github.com/rexlunae/ferric-oxide/issues/191
[#192]: https://github.com/rexlunae/ferric-oxide/issues/192
[#475]: https://github.com/rexlunae/ferric-oxide/pull/475
[#488]: https://github.com/rexlunae/ferric-oxide/pull/488
[#501]: https://github.com/rexlunae/ferric-oxide/pull/501
