# ferric-sched-core

Allocation-free accounting primitives in safe Rust (`no_std`) used by the
kernel's EEVDF timeslice owners. `FairState` stores measured remaining execution
time and weighted virtual runtime/deadlines. `FairClock` advances a CPU's virtual
timeline using its timestamped population changes under the run-queue lock.
`set_weight` and `set_activity` settle the preceding interval first; `settle`
never rewinds for an older observation. Remote steals settle both queues at one
timestamp before moving weight and translating virtual lag. This shared clock
has its own observation time, independent of a timeslice owner's full elapsed
execution. Both clocks preserve division residue when weights are unchanged, so
frequent short observations do not erase service. Virtual times use `u128` and
saturate rather than wrap.

The host-testable `runqueue` module adds `FairEntity` (accounting plus its
current weight) and `FairRunQueue` (EEVDF ordering over a shared `FairClock`).
It sits behind the crate's optional `alloc` feature (off by default) and uses
`alloc` for its ordered maps, matching the kernel's existing run queue; the
accounting primitives themselves remain allocation-free.

The same `alloc` feature enables the `topology` module: an immutable,
epoch-stamped `TopologySnapshot` typed by logical CPU, physical core, package,
die, cluster, cache level/id, SMT sibling set, core class, NUMA proximity
domain and distance matrix, device and CPU/memory/device affinity edge. The
`TopologyBuilder` validator returns typed `TopologyError` values instead of
panicking and rejects empty topologies, duplicate ids, missing package/node
placement, unknown references, inconsistent SMT siblings, a physical core split
across packages and malformed or asymmetric distance matrices. Physical core
ids are machine-wide and SMT sibling lists must match physical-core membership;
repeated identical affinity edges are removed. NUMA membership is independent of
package, cache, core class and CPU-id order, so a node may span non-contiguous
CPUs and one socket may contain two nodes. The model is host-tested and not yet
wired into the kernel scheduler.

The same `alloc` feature enables the `placement` module, a stateless
capacity- and NUMA-aware policy over a `TopologySnapshot`. `PlacementPolicy::place`
takes a `PlacementRequest` (task identity, optional `CpuAffinity`, required or
preferred NUMA node, `SmtPolicy` avoid/allow, latency-sensitive flag) and
caller-supplied `CpuLoad` run-queue occupancy, applies hard constraints, and
returns a `PlacementDecision` with a deterministic `PlacementScore` breakdown
(core-class capacity, SMT sibling and shared-cache contention, NUMA locality,
capacity-normalized load and latency penalties) with ties resolved to the
lowest `LogicalCpuId`. `steal_domains` and `steal_domain` group CPUs by NUMA
node and shared last-level cache, keeping SMT siblings together. Errors are
typed `PlacementError` values. The policy keeps no global state and is not yet
wired into the kernel scheduler.

The same `alloc` feature also enables the `reservation` module, a host-testable
partitioned EDF constant bandwidth server (CBS) reservation state machine
(`Reservation`) and per-CPU admission table (`CpuAdmissions`). It validates
`ReservationParams` (`0 < Q <= D = P`) and `ServiceClaim` (`Soft` is rejected,
`Firm` is admitted, `Hard` downgrades to `Firm` without
`HardClaimSupport::Established`), enforces the exact per-CPU
`sum(Q/P) <= 0.80` ceiling with arbitrary-precision integer arithmetic, and
exposes a restricted `ReservationHandle` for state-machine events. `Reservation`
tracks `Inactive`, `Active`, `Running` and `Throttled` transitions, preserves
remaining budget within an open period with the CBS density check on resume,
charges measured execution in the cycles where it ran (including after budget
expiry until switch-out), carries overrun deficits into later replenishments,
tracks the unfinished job's deadline separately for lateness and dispatch-delay
accounting (starting throttled eligibility at the first replenished boundary
with positive remaining budget), and selects the eligible reservation with the
earliest absolute deadline. Errors are typed `ReservationError` values. The
module is host-tested and not yet wired into the kernel scheduler.

Only `ScheduleReason::Yield` forfeits unconsumed service. Wakeups, preemption,
blocking and internal reconsideration do not infer a yield from elapsed time.
Charge a blocked owner before deactivating it. Direct scheme execution remains
charged to the original timeslice owner. Migration translates virtual lag without
changing remaining real service. The requested base slice stays 20.25 ms; it is
independent of the periodic IRQ cadence and is not a dispatch-latency guarantee.

`FairRunQueue::reweight` implements a coordinated live weight event. At the
change timestamp the clock settles the preceding interval at the old aggregate
weight, then receives the new total weight. The entity's weighted runtime and
remaining real service stay unchanged, so its signed lag `runtime - clock.time()`
is preserved at a fixed clock observation; future accounting uses the new weight.
The virtual deadline is recomputed from the new weight and remaining slice, and a
queued entity is removed from its old ordering key and reinserted in EEVDF order.
A running entity stays running and out of the queue. Reweighting to the same
weight is a no-op, and an unknown or removed id returns a typed
`RunQueueError::UnknownEntity`.

The allocation-free `completion` module models the scheme request completion
and cancellation ownership protocol for issue
[#182](https://github.com/rexlunae/ferric-oxide/issues/182). `SchemeRequest`
tracks `Pending`, `Dispatched`, `CancelRequested`, `Completed`, `Cancelled` and
`Released` with typed `CompletionError` transitions. The kernel keeps resource
ownership (`owns_resources`) while a handler is blocked; cancellation before
dispatch settles immediately, while cancellation after dispatch waits for the
handler to observe `cancel_requested` and acknowledge it before release is
allowed. Completion and cancellation races produce exactly one outcome, the
first accepted transition wins, duplicate or contradictory transitions return
typed errors, and `release` succeeds exactly once after a terminal outcome.
`outcome` stays readable after release for a wake/resume path. The handle is
deliberately not `Clone` or `Copy`, so one value carries the release right. The
module is host-tested, and the kernel's blocked scheme call path binds it in
`crates/kernel/src/scheme/completion.rs`; future waiters and ring teardown
remain follow-up work.

Building on `reservation` behind the same `alloc` feature, the `propagation`
module implements the first host-testable slice of issue
[#190](https://github.com/rexlunae/ferric-oxide/issues/190): `PropagationTracker`
mints move-only, unforgeable `ReservationContext` handles solely from admitted
reservations in `CpuAdmissions` independently of any `AmbientContext`,
accumulates per-hop execution charges (`HopAccounting`) across
`Caller -> KernelWorker -> Scheme -> DownstreamDriver` and back into the
owning reservation, settles each request exactly once for `Completed`,
`Cancelled`, `TimedOut` and `ServerDied` (rejecting late replies via
`complete_reply`/`deliver_reply` with typed `PropagationError::LateReply`
without charging or replenishing), permits serial LIFO same-owner nesting up
to `MAX_NESTING_DEPTH` while rejecting different-owner nested acquires,
enforces a fail-closed single-holder exclusive-lease policy (rejecting
cross-CPU execution with `CrossCpuNotAllowed` and concurrent same-CPU fan-out
with `AlreadyHeld`), and restricts CBS replenishment (`replenish`) strictly to
the reservation's registered `OwnerId`. The module is host-tested and not yet
wired into the kernel scheduler, async workers or scheme IPC.

Building on `reservation` and `propagation` behind the same `alloc` feature,
the `inherit` module implements the next host-testable slice of issue
[#190](https://github.com/rexlunae/ferric-oxide/issues/190):
`InheritanceRegistry` tracks explicit serving-thread principals keyed by
`OwnerId` with pinned `LogicalCpuId` and pre-donation `AmbientContext`,
mediates move-only `DonationToken` donations on `WaitTarget::Lock` and
`WaitTarget::SchemeQueue` targets with configurable bounds
(`InheritanceLimits`, capped by `MAX_DONATION_DEPTH`, `MAX_DONORS_PER_OWNER`
and `MAX_ACTIVE_DONATIONS`), resolves competing donors deterministically by
`(eligibility_tier, absolute_deadline, relative_deadline, reservation_id)`
without demoting a higher-urgency ambient reservation (falling back to the next
eligible donor on throttling), rejects cross-CPU operations, cycles and
concurrent fan-out fail-closed with typed `InheritanceError` values, charges
execution through `ReservationHandle::account` only for the single unblocked
terminal owner, and restores every donation exactly once on `Released`,
`Cancelled`, `TimedOut` or `OwnerDied` (including bulk `release_target` and
`owner_died` cleanup). The module is host-tested and not yet wired into the
kernel scheduler, async workers, locks or scheme IPC.

The kernel still owns runnable selection, affinity, locks, direct handoffs and
architecture switching. Its wake-up lists remain lock-protected per-CPU state,
and the kernel performs IPI delivery and run-queue admission; `wakeup` holds the
pure decisions around them: `wakeup_route` chooses local versus targeted remote
delivery, `forward_wakeups` enqueues every forwarded context before one IPI per
distinct online target, and `drain_remote` moves a CPU's cross-CPU list into its
local list as the schedule fallback when an IPI was suppressed or not yet
handled. Kernel priority writes are not wired to the reweight event yet. This
crate does not suppress periodic interrupts, implement a unified deadline/rearm
protocol, make the scheduler IRQ-safe, bind async workers or wire reservations
into the kernel scheduler, scheme IPC donation or lock priority/bandwidth
inheritance. Those remain Phase S kernel work.

```sh
cargo test --locked -p ferric-sched-core
cargo test --locked -p ferric-sched-core --features alloc
cargo miri test --locked -p ferric-sched-core --features alloc
cargo clippy --locked --all-targets -p ferric-sched-core --features alloc -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p ferric-sched-core --features alloc
cargo run --locked --release -p ferric-sched-core --example accounting_bench
```

Tests cover event granularity, explicit yields, overruns, blocked-owner charging,
fractional progress, migration, wide timestamps and a competing-task model with
irregular event intervals. Regressions cover remote population changes, a stale
local timestamp after a steal, idle/zero-weight intervals, migration observations
and full-width timestamp deltas. The `runqueue` tests cover live weight increase
and decrease for queued entities, numeric lag preservation, deadline
recomputation and queue-order restoration, running-entity reweight, same-weight
no-ops, typed unknown/removed errors and clock settlement at the old weight. A
fake-CPU wake-up model checks that a targeted
wake-up reaches only its target CPU's remote list and run queue, a suppressed IPI
still drains on the target's next schedule while idle or blocked, forwarded
contexts enqueue before one IPI per distinct target, and missing/current/offline
targets fall back locally. These tests use the same routing, forwarding and drain
functions as the kernel, but do not execute its locks, IPI handlers, run queues or
timer path. The `completion` tests cover kernel ownership across a blocked
handler, cancellation before dispatch, cancellation after dispatch with handler
observation and acknowledgement, handler-side cancellation, the completion vs.
cancellation race with a single winner and single release, typed errors for
every duplicate or contradictory transition (including double complete and
double release), wake/resume outcome observation before and after release, and
an acceptance test for #182's exactly-once completion and late-reply cleanup.
They exercise the shared state machine; the kernel wrapper's blocked-call,
cancellation-reply, single-release and stale-wake transitions are host-tested
under `crates/kernel/tests/scheme_completion.rs`. The `reservation` tests cover
parameter validation, CBS budget expiry and replenishment, CBS density checks on
idle and blocked resume, yield/block/finish semantics, overrun deficit repayment
(including multi-boundary eligibility timing), deferred exact-boundary ticks,
unfinished-job deadline tracking, service-claim handling, exact per-CPU
admission ceilings and EDF selection. The `propagation` tests cover
unforgeable admission-backed acquisition, ambient-worker isolation and
restoration, multi-hop forward/return charge accumulation matching owning
reservation counters, exactly-once settlement across completion, cancellation,
timeout and server death, late-reply rejection (including after bounded history
eviction), same-owner vs. different-owner nested calls, fail-closed rejection of
same-CPU and cross-CPU concurrent acquires without double-charging, overrun
deficit repayment and owner-only replenishment, plus red-green regressions for
late-reply double-settlement and concurrent fan-out double-charging. The
`inherit` tests cover single donation and ambient restoration, explicit
serving-thread boosting on scheme queues without boosting unrelated workers,
bottom-up and top-down nested donation chains with cycle and depth-limit
rejection, deterministic multi-donor resolution across all four eligibility
tiers and throttle fallback, ambient non-demotion, cancellation, timeout,
bulk per-target release, mid-chain and waiter `owner_died` cleanup, fail-closed
cross-CPU and concurrent fan-out rejection, configured and default depth/donor/
active caps, admission revocation/change checks and bounded history eviction,
plus red-green regressions verifying that double-restore never corrupts an
owner's ambient context and a cancelled waiter never leaks its donation onto
direct or transitive serving owners. The
competing-task model selects independently of the kernel: it does not validate
`select_next_context`, queue-key maintenance, direct physical handoffs or native
fairness. Kernel priority writes still need wiring to the reweight event under
[#187](https://github.com/rexlunae/ferric-oxide/issues/187).

The example compares the old runnable-owner arithmetic with the new accounting
at identical event inputs, then the preceding relative CPU clock with timestamped
settling at fixed weight. It measures host arithmetic cost, not clock-source
reads, lock contention or kernel scheduling speed/fairness; the old yield
heuristic and the new explicit reasons intentionally have different behavior.
Native image/boot and controlled baseline/adoption validation remain separate
requirements.
