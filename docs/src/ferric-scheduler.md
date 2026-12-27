# Tickless scheduler, real-time reservations and topology: design

Issue [#178] asks for the Phase S scheduler and kernel async architecture, part of
the plan in [#177]. The async runtime half is in the
[Kernel async executor design](./ferric-async.md): task identity and state
transitions, ready queues and admission, the worker sleep/wake handshake,
request-scoped ownership, feature-catalog coexistence, failure semantics and
testing seams. This page specifies the scheduler-side half that [#186]–[#190]
and [#191]/[#192] depend on: the clocksource/clockevent/deadline-service/policy
split, the tickless event-driven scheduler around the existing EEVDF policy,
partitioned EDF/CBS real-time reservations, and topology/NUMA-aware placement.

**Status: design only.** No tickless scheduler, reservation class or kernel
placement policy is implemented beyond what [Scheduling](./scheduling.md) and
[Timers and timekeeping](./ferric-architecture.md#timers-and-timekeeping)
describe. The periodic PIT still schedules the kernel; `kernel.time.one_shot`
provides continuous clocks and per-CPU one-shot hardware but nothing schedules
from it, `crates/exec-core` is host-tested without a kernel binding, and the
`crates/sched-core` topology snapshot is prepared in PR [#475] without kernel
discovery or placement wiring. This page claims no runtime, hardware or
benchmark result; the proposed latency profiles below are finalized after the
baseline characterization of [#179]/[#185], before candidate tuning.

## Goals, constraints and non-goals

Goals:

- **Event-driven, not periodic.** A CPU arms its one-shot clockevent only for
  the next event it needs: a blocked-context or async deadline, a fairness
  preemption or eligibility transition, an RT budget expiry/replenishment or an
  explicitly owned maintenance event. An idle CPU with no deadline receives no
  scheduler timer interrupt. A sole runnable best-effort task receives no
  fairness timer; a sole RT reservation still receives its budget expiry.
- **One deadline service.** Blocked contexts, the time scheme, futex/event/
  nanosleep waits and async executor timers present their earliest deadline to
  one arbitration point that owns hardware rearming. Separate internal queues
  are allowed; separate timer owners and per-executor heartbeats are not.
- **Separate fairness from real-time contracts.** EEVDF virtual deadlines
  express weighted fairness only. An admitted reservation owns a physical-time
  budget Q, relative deadline D and period P; a caller-supplied urgency value or
  EEVDF virtual deadline is never authorization for real-time execution.
- **Explicit service classes.** Service claims are soft, firm or hard. Hard
  real-time requires a separate schedulability argument and a bounded
  platform-interference model; the initial admission path targets measured
  soft/firm service on a declared x86-64 profile. Unsupported paths report that
  they are unsupported rather than presenting a weaker bound as a guarantee.
- **Topology is an input, not a label.** Logical CPUs, physical cores/SMT
  siblings, caches/clusters/packages, descriptive core classes, measured
  capacity and NUMA proximity are separate records. A NUMA node is not a core
  class or socket; a P/E label is not a capacity or deadline guarantee.
- **Keep upstream boundaries.** Policy/accounting logic lives in host-testable
  `no_std` crates (`crates/sched-core`, `crates/timed`, `crates/exec-core`).
  Architecture register/address-space switching stays in the kernel's imported
  subtree with small hooks. x86-64 remains supported; 32-bit x86/i586 is not a
  constraint. No new public ABI is assumed.

Non-goals for the first implementation: task migration or work stealing in the
async runtime, unused-budget reclaim, global EDF or cross-CPU delegation,
automatic page migration, cluster-wide placement, per-executor periodic
heartbeats, or rewriting the ring FIFO and linked-chain contract. Timekeeping
and CBS design use published specifications and documentation ([Intel SDM],
[FreeBSD eventtimer documentation], the [CBS paper],
[Linux `sched-deadline` documentation], [Fuchsia scheduler design] and
[Zephyr timer-driver contracts]), not Linux implementation source or GPL code.

## Runtime contract and coverage of #178

This page and [Kernel async executor design](./ferric-async.md) together cover
every deliverable in [#178]. The split keeps the executor state machine out of
scheduler policy code:

| #178 topic | Specification | Scheduler-side binding defined here |
| --- | --- | --- |
| Task IDs/generations, states, wake coalescing, bounded admission, fallible allocation, queue saturation | [Task identity and state machine](./ferric-async.md#task-identity-and-state-machine), [Ready queues, admission and polls](./ferric-async.md#ready-queues-admission-and-polls) | Worker context scheduling class and CPU-time attribution; initial CPU home; ready-to-run notification exercises the wake path, not a poll loop |
| Worker sleep/wake handshake, initial CPU ownership, remote wake routing, timer cancellation, budgets, attribution | [Sleep and wake handshake](./ferric-async.md#sleep-and-wake-handshake), [Worker model](./ferric-async.md#worker-model) | Latched scheduler wait is the same wait a blocked context uses; the shared timer arms `next_deadline`; remote wake routing reuses `sched_core::wakeup`; cancellation reconsiders the armed event |
| Poll returns promptly without blocking; usercopy/page-fault/preparation audit; legacy fallback | [Request-scoped ownership](./ferric-async.md#request-scoped-ownership) | A poll that could block, fault or allocate unboundedly is an S4 preemption/blocking-term violation; the worker's scheduling budget cannot bound a non-yielding poll until safe preemption exists |
| Request-scoped ownership of credentials, address spaces, descriptors, mappings and syscall head/tail buffers | [Request-scoped ownership](./ferric-async.md#request-scoped-ownership) | Suspension boundaries release every lock token, spinlock and preemption guard; teardown ownership persists across worker reschedule and RT budget throttling |
| Lock-token, spinlock and preemption-guard rules at suspension boundaries | [Worker model](./ferric-async.md#worker-model), [Failure semantics](./ferric-async.md#failure-semantics) | Local IRQ protection is separated from SMP locking; RT-accessed locks need a priority/bandwidth protocol; a timer can enforce an RT budget only at an audited safe preemption point |
| Feature catalog options, Cargo features, default-off behavior, paired-backend coexistence | [Feature catalog and coexistence](./ferric-async.md#feature-catalog-and-coexistence) | Full scheduler/RT/topology option set and rollout modes in [Feature catalog and coexistence](#feature-catalog-and-coexistence) |
| Supported ring operations and explicit fallback | [Batched asynchronous system calls (design)](./ferric-async-syscalls.md), [Rings](./ferric-io.md#submissioncompletion-rings) | RT lanes preserve ring FIFO; separate lanes prevent head-of-line blocking; unconverted chains remain best effort |
| Tickless clocksource/clockevent/deadline service/policy split | This page, [#186]/[#187] | [Timekeeping](#timekeeping-clocksource-and-clockevent), [Shared deadline service](#shared-deadline-service), [Event-driven scheduler core](#event-driven-scheduler-core) |
| Partitioned EDF/CBS reservations and IPC propagation | This page, [#189]/[#190] | [Real-time class](#real-time-class-partitioned-edf-with-cbs-reservations), [RT IPC and service chains](#rt-ipc-service-chains-and-authority-propagation) |
| Core classes, SMT/cache/NUMA model and placement | This page, [#191]/[#192], PR [#475] | [Topology, NUMA and capacity](#topology-numa-and-capacity-model), [Placement policy](#placement-policy-and-integration) |
| Validation, failure semantics, resource limits, test seams | This page, [#184] | [Resource limits and failure semantics](#resource-limits-and-failure-semantics), [Test seams and validation](#test-seams-and-validation) |

The initial supported ring operations are the implemented opcode set: `Nop`,
`Read`, `Write`, `Fsize`, `Fstat` and `Fsync` behind `kernel.rings`. An async
backend ([#183]) must keep that FIFO/linked-chain contract; an operation not
supported by the async path completes through the legacy blocking path or
reports `EOPNOTSUPP` where the path has no nonblocking implementation. No
opcode is made asynchronous by marking it so: each added operation needs
durable request ownership, prompt-poll semantics, cancellation and teardown.

## Architecture split

The scheduler is decomposed into five pieces, matching the boundary named in
[#186] and [#187]:

```text
        +--------------------------- policy core (host-tested) --------------------------+
        |  EEVDF best effort: FairState/FairClock/FairRunQueue (sched-core)             |
        |  Admitted RT class: reservation + CBS budget/deadline state                   |
        |  Placement input: TopologySnapshot epoch, affinity, capacity (sched-core)     |
        +------------------+------------------------------+-----------------------------+
                           | select next / account        | earliest policy event
                           v                              v
  +-------------------+   +------------------------------+   +--------------------------+
  | kernel switch     |   | shared deadline service      |   | one-shot clockevent      |
  | context/switch.rs |<--| earliest deadline + rearm    |-->| arm_absolute/cancel      |
  | arch switch hooks |   | arbitration (context, time,  |   | per-CPU local APIC timer |
  +-------------------+   | futex/event, async, RT)      |   +--------------------------+
                          +--------------+---------------+
                                         | reads
                                         v
                          +------------------------------+
                          | ClockSource (continuous)     |
                          | pvclock / invariant TSC /    |
                          | HPET / PIT fallback          |
                          +------------------------------+
```

- **ClockSource** answers "what is monotonic time now?" with typed monotonic
  instants and durations; it never depends on an interrupt to advance when a
  continuous source is validated.
- **ClockEvent** answers "wake this CPU at this absolute deadline, at most one
  armed deadline, recheck after programming"; it is CPU-local and arch-facing.
- **Deadline service** collects every deadline source, exposes one earliest
  monotonic deadline per CPU (and projected realtime deadlines), and owns the
  rearm/coalesce/IPI protocol. It never runs futures and never adds a periodic
  tick.
- **Policy core** decides which context/reservation runs now and what policy
  event is next (fairness preemption/eligibility, RT budget/replenishment).
  EEVDF and RT reservation logic are separate; neither lives in an IRQ
  handler's hot path.
- **Kernel switch hooks** keep address-space and register switching, direct
  scheme handoff and context lifecycle in `context/switch.rs`, calling the
  policy core and deadline service through small typed interfaces.

The existing host-tested foundations are consumed rather than duplicated:
`crates/timed` provides `Nanos`, `Duration`, `Deadline`, rate conversions,
calibration and `ArmedDeadline`; `crates/sched-core` provides EEVDF accounting,
the `alloc`-feature run-queue model, wake-up routing and the PR [#475]
topology snapshot; `crates/exec-core` provides the executor state machine.

## Timekeeping: clocksource and clockevent

### ClockSource

A clocksource must be monotonic, comparable across every online CPU (or
explicitly declared non-comparable and rejected for scheduler use), and keep
advancing while the timer interrupt is masked. Selection and validation reuse
`arch/x86_shared/time/continuous.rs` rules and `ferric_timed` arithmetic:

1. KVM paravirtual clock when built in and the vCPU offers it;
2. calibrated invariant TSC;
3. HPET main counter (its capabilities report the period);
4. PIT fallback: the upstream `OFFSET`-plus-interpolation path, reported at
   boot; on it the clock still depends on the periodic interrupt, so tickless
   operation is unavailable rather than silently degraded.

The typed interface carries monotonic nanoseconds with checked conversion to
and from the source's ticks; a conversion that would overflow saturates or is
rejected at admission (a very distant deadline is clamped with a reported
bound, never wrapped to an earlier time). The monotonic clock must not step
backward; the existing watermark publication and KVM-clock re-base handover
remain part of the contract. Cross-CPU calibration error is documented as a
bound and tested against an independent reference; a calibration spread above
the configured threshold leaves the PIT fallback active.

Realtime is a separately offset view (`realtime = START + monotonic`). Changing
the realtime offset reconsiders realtime timers' projected monotonic deadline
without moving any monotonic deadline or touching uptime accounting. Idle CPUs
do not advance time twice: monotonic time is the continuous source reading, not
a sum of per-CPU ticks.

### ClockEvent

The per-CPU one-shot hardware already exists in `arch/x86_shared/timer.rs`:
TSC-deadline mode when CPUID reports it, otherwise a calibrated local APIC
countdown re-armed when its 32-bit count ends early, with an HPET/broadcast
alternative where a supported x86-64 platform requires it. The scheduler-facing
contract is:

- `arm_absolute(cpu, deadline)` is idempotent and only shortens the armed
  deadline. `cancel` disarms only if the cancelled deadline is still the armed
  one. `next_deadline` exposes the armed value for diagnostics and rearm
  coalescing.
- Minimum lead time and maximum interval are backend properties: a deadline
  closer than the minimum programs the minimum lead (the handler treats it as
  due), and a countdown whose 32-bit range is shorter than the requested
  interval arms the maximum and re-arms on early fire. Reprogramming cost is
  measured per backend (one MSR write for TSC-deadline) and included in the
  blocking/latency profile.
- **Never discard an already-due event.** If now is at or past the deadline,
  the event is recorded and served immediately rather than waiting for a future
  interrupt. A stale interrupt (nothing armed, or a covered deadline) changes
  nothing. After programming, time is rechecked; if a new deadline became due
  or earlier during programming, the caller re-arms or fires it in bounded
  retry.
- Deep idle: a non-stop invariant TSC or always-running timer keeps the
  clocksource alive; a platform that stops it needs a broadcast or explicit
  fallback, and otherwise reports one-shot/tickless as unsupported. Timer
  maintenance that must remain periodic (profiling, watchdog, boot checks) is
  owned separately and counted, not folded into the scheduler. The existing
  catalog rule that `kernel.time.one_shot` cannot combine with
  `kernel.profiling` stays until the profiler supports the one-shot path.

### Periodic-consumer inventory

| Current periodic consumer | Replacement or owner |
| --- | --- |
| Time-scheme timeouts (`context/timeout.rs`, `ferric_timed::timeout`) | Register its earliest projected deadline with the service; preserve exactly-once expiry and final-close cancellation |
| Context wait/nanosleep deadlines (`context/switch.rs` `run_queue.timers`, `context::block` wake times) | Served by the deadline service with the original wake-time identity; signal/cancel races keep existing semantics |
| Futex/event/nanosleep waits (`scheme/linux_ipc.rs`, futex, `WaitCondition`) | Same deadline registration; direct scheme handoff keeps timed waits' absolute deadlines |
| Scheduler preemption/accounting (`switch::tick`, PIT IPI broadcast) | Measured monotonic elapsed time plus one-shot fairness event only when needed; sole best-effort task does not arm one |
| Profiling, watchdog and boot selftests | Remain explicitly owned periodic/maintenance users until converted; counted and reported, never hidden in scheduler ticks |
| Boot IOMMU timer-remapping checks and other boot timers | Explicit boot-time one-shot/gate owned by their subsystem; not a scheduler tick |
| Trace timestamps / `sched.tick` | Trace uses the clock directly; `sched.tick` remains for the periodic fallback only |

A consumer moves only when its replacement has equal-or-better semantics and a
test seam; the periodic fallback remains the default until then.

## Shared deadline service

The service is the single owner of "what time event is next on this CPU and who
rearms the hardware". It arbitrates (not necessarily in one data structure):

- blocked-context wake deadlines from `context/switch.rs` (including direct
  scheme handoff's preserved per-CPU context timers);
- time-scheme registrations from `context/timeout.rs` (monotonic and realtime
  queues kept separate, realtime projected into monotonic only for ordering);
- futex, event and nanosleep waits;
- async executor `next_deadline()` values for sleeping tasks;
- the scheduler's own fairness event (preemption or eligibility transition);
- RT budget-expiry and replenishment events, per admitted reservation;
- explicit maintenance events with an owner and a bound.

### Invariants

1. **One rearm owner per CPU.** Only the service (or its arch hook on that CPU)
   programs the clockevent. Sources register/cancel deadlines and request a
   reconsideration; they never write the timer directly.
2. **Earliest wins.** The armed hardware deadline is always no later than the
   minimum live event deadline required for that CPU. Equal deadlines may
   coalesce; an earlier insertion always shortens the armed deadline.
3. **Exactly-once delivery.** An expired registration is claimed once under the
   registry lock and delivered once; late duplicate interrupts or stale
   generation ids are no-ops. Delivery callbacks run after releasing the
   registry lock, preserving the existing time/event lock order.
4. **No lost due event.** Past-due insertions fire immediately; a timer fired
   before its programmed value is re-examined; a race between arming and a
   producer publishing work is closed by the latched wake handshake below.
5. **No periodic heartbeat.** An executor, reservation or policy has no timer
   unless it has a live deadline that requires one. A sole best-effort runnable
   context with no other event leaves the fairness timer disarmed.
6. **Bounded IRQ work.** The timer ISR claims due entries, records any policy
   event (`need_resched`, budget expiry) and requests a rearm; it does not run
   futures, free task storage, call arbitrary destructors or allocate.
7. **Clock-domain separation.** A realtime-offset change re-projects realtime
   registrations; monotonic deadlines, elapsed accounting and uptime do not
   move.

### Rearm state machine and protocol

```text
          register/cancel/wake/policy event
                    |
                    v
              +-----------+   earlier deadline    +-----------+
   idle ----->| REARMING  |---------------------->|  ARMED    |
              +-----------+<----------------------+-----------+
                    | program + recheck                   |
                    | (due now?)                          | fires
                    v                                     v
              +-----------+                         +-----------+
              |  FIRED    |<------------------------|  SERVING  |
              +-----------+   stale IRQ is no-op    +-----------+
                    |
                    +--> reconsider earliest event (loop while due)
```

- Every trigger that can change eligibility or a deadline calls
  `reconsider(next_event)` while the per-CPU state is serialized: enqueue,
  dequeue, wake (local or remote), block, yield, migration/steal, earlier timer
  insertion, timer cancel, expiry, RT budget start/throttle/replenish/release,
  and topology/capacity change.
- `reconsider` compares the new minimum with the armed deadline. If it is not
  earlier, no programming happens (coalescing redundant work). If it is
  earlier, program it, then recheck the clock/source state after programming;
  do not rely on the timer interrupt or the program write ordering. If the
  recheck finds an already-due or still-earlier event, serve/rearm in a
  bounded loop rather than leaving the CPU idle. A bounded retry that still
  cannot settle falls back to a short explicit retry deadline and records a
  diagnostic; it never silently leaves a required event unarmed.
- A remote CPU that inserts an earlier deadline or wakes higher-urgency work
  sends one targeted rearm/wake IPI to the owning CPU (coalesced through a
  per-CPU pending flag; one IPI per distinct target). The receiver drains its
  remote wake list on return to a preemptible context — not only in `schedule`,
  and not relying on a later periodic tick. A timer interrupt that sets
  `need_resched` preempts only at an audited safe point (see [Preemption and
  blocking terms](#preemption-and-blocking-terms)).
- Cancellation removes a registration and reconsiders the earliest event; if
  the cancelled deadline was armed, the hardware is disarmed or reprogrammed to
  the new earliest. Cancellation racing expiry resolves to exactly one
  terminal outcome (claimed-then-delivered or cancelled-before-claim).
- The async worker sleep handshake is the same registration path: the binding
  arms a latched scheduler wait and the service for `next_deadline`, calls
  `Executor::prepare_sleep`, and blocks only when the core confirms nothing is
  ready. A producer that publishes after the final check consumes the latch and
  signals the IRQ-safe `Notify`, which becomes visible even before the worker
  actually blocks. This closes the empty-queue-check/sleep race without a
  polling loop. Cancelling a task removes its heap entry and reconsiders the
  earliest event; at most one live deadline exists per sleeping task.

## Event-driven scheduler core

### Policy and switching boundary

The host-testable policy keeps what already exists in `crates/sched-core`:
measured-time `FairState`, the `FairClock` population/activity timeline, and
the ordered `FairRunQueue` with live reweighting. `context/switch.rs` keeps
context locking, address-space switching, direct scheme handoff, affinity and
CPU selection hooks. The new event-driven implementation:

- charges measured elapsed monotonic nanoseconds (never `pit_ticks` or a
  converted tick constant); the requested best-effort slice stays 20.25 ms
  independent of interrupt cadence;
- keeps explicit `ScheduleReason` accounting (yield forfeits unconsumed service;
  wake, preempt and block intervals do not); a blocked owner is charged through
  its last running interval before deactivation;
- preserves direct scheme execution on the client's timeslice (borrowed owner),
  explicit-yield owner selection, blocking-owner removal, affinity, contention
  retry and the immediate physical handoff path;
- reports the next policy event: a fairness preemption or eligibility transition
  only when a runnable competitor or eligibility boundary requires it, plus
  RT budget/replenishment events; a single best-effort runnable context arms
  nothing for fairness;
- runs the selection/accounting model on fake clocks in host tests; boot and
  hardware timing remain validation work, not design claims.

### Scheduling pass

```text
trap/wake/block/yield/IRQ return
        |
        v
  drain remote wake list, settle monotonic elapsed for owner, account reason
        |
        v
  serve due deadline-service entries (context wakes, time/futex/event, async, RT)
        |
        v
  reconsider policy events (RT budgets, replenishment, fairness eligibility)
        |
        v
  select: admitted eligible RT reservation first (earliest absolute deadline)
          else best-effort EEVDF (earliest virtual deadline among eligible)
          else idle
        |
        v
  switch context/address space if needed; otherwise retain current owner
        |
        v
  compute next required event and arm/coalesce one-shot via deadline service
```

RT selection is separate from EEVDF selection, and an RT reservation's absolute
physical-time deadline never enters EEVDF's virtual-time ordering. EEVDF
selection still follows the existing rule: eligible runnable entity with
earliest virtual deadline, ties broken by longer remaining slice then id; a
waking owner starts no earlier than the run queue's virtual clock. Run-queue
locks are taken one at a time, never while another queue is held, and remote
steal settles both queues' population observations consistently.

### Reweight event integration

The live reweight path landed in `crates/sched-core` ([#430]) and the kernel's
priority write ([#434]) is the model for any dynamic policy parameter change,
including an RT reservation parameter change during admission (where
re-admission is required rather than a silent in-place reweight):

- the run-queue clock settles the preceding interval at the old aggregate
  weight before installing the new weight; the reweight timestamp is sampled
  inside the owning run-queue critical section so an observation cannot
  backdate it;
- weighted runtime, remaining real slice and signed virtual lag
  (`runtime - clock.time()`) are preserved; only the virtual deadline is
  recomputed from the new weight and remaining slice; a queued entity moves to
  its new ordering key, a running entity stays running, and the same weight is
  a no-op; unknown or removed entities return typed errors;
- the running owner's unaccounted execution is charged at the old weight, and
  its accounting boundary is monotonic: a scheduling pass whose sampled time
  predates a live reweight charges zero additional service and keeps the later
  boundary;
- the scheduler's event-driven pass must keep this rule when it replaces the
  periodic sample: a reweight is another event trigger that reconsiders the
  earliest policy deadline (the deadline may become earlier or later) and
  restores queue order. RT state never uses EEVDF virtual weight; changing an
  RT reservation's budget/period/cost requires re-admission against the CPU's
  current topology/epoch and capacity profile.

### Preemption and blocking terms

The scheduler can arm a one-shot event only for a CPU that can take an
interrupt. The following are explicit blocking terms, not hidden in a "tick":

- **Interrupt-disabled sections**, measured separately from
  **preemption-disabled sections**. A timer interrupt that arrives with IF
  cleared becomes pending and cannot preempt until interrupts are restored;
  timer preemption of kernel futures is not claimed until the [#188] audit
  proves the affected entry and return paths.
- **The syscall entry path with interrupts cleared** and the kernel's return
  path are audited before claiming timer preemption: a one-shot fires when
  interrupts are enabled at an audited boundary, not merely because a deadline
  is due.
- **Spinlocks and lock tokens** bound dispatch and priority inversion. Local IRQ
  protection is separate from SMP locking. RT-accessed locks and scheme request
  queues need a specified priority-inheritance, priority-ceiling or
  bandwidth-inheritance protocol; an existing lock order alone does not bound
  inversion. Long lock-holding paths that block RT are shortened or moved to a
  scheduled context.
- **Usercopy, page faults and request preparation**: copying to/from user
  memory, resolving pages and preparing a request are audited for bounded
  duration; work that can block or take an unbounded fault is not inside a
  poll or an admitted RT execution step.
- **Mappings/TLB shootdowns, IOMMU invalidations, allocator paths, trace work
  and IRQ completion** are audited for long nonpreemptible sections, with bulk
  work deferred.
- **Firmware and platform interference** (SMI, NMI, virtualization, cache/
  memory/DMA contention, idle/power-state exit) is documented per hardware
  profile; a measured maximum is kept distinct from a proven worst-case bound.

The preemption model is phased: `need_resched` and budget-expiry flags are set
at the event and checked at safe return points; kernel workers exposed to
preemption run with interrupts enabled where the audit proves the invariants
and have mandatory bounded checkpoints. A budget between polls or a cooperative
yield is not a dispatch bound. The proposed reference-profile targets of
[#188] (nonpreemptible sections of at most 25 µs and release/IRQ-to-dispatch
of at most 100 µs for an admitted 1 ms workload) are proposed targets finalized
after baseline characterization; an unsupported profile/path is declared and
receives no guarantee. Initial async demonstrations may run bounded cooperative
polls with explicitly limited latency claims.

### Worker and async integration

Async workers are ordinary kernel contexts scheduled by this scheduler, not a
separate scheduler. Initial worker homes are chosen once at creation from the
topology snapshot and fixed; worker count is bounded by configuration and
online CPUs, never by ring count. One worker per executor is the first step,
then pinned per-CPU workers. No per-executor poll timer or heartbeat exists:

- A worker with no ready work sleeps through the latched handshake in [Shared
  deadline service](#shared-deadline-service) using `Executor::next_deadline()`
  as the only timer.
- Local completion, timer expiry and remote wake all route to the same wake
  path. Remote wakes use `sched_core::wakeup` (`wakeup_route`,
  `forward_wakeups`, `drain_remote`) with targeted IPIs and a safe
  return-to-preemptible check.
- Interrupt paths only set flags/bitmap hints and call the wake channel; they
  never allocate, free task storage or run destructors.
- Best-effort futures run in ordinary EEVDF workers. Admitted RT lanes are
  separate executors whose workers are bound to reservations; a long
  best-effort poll cannot delay an urgent future queued behind it because the
  two never share an executor/lane.
- CPU-time attribution charges the running worker context (or its reservation)
  for execution, and request/chain accounting carries the per-operation share
  for diagnostics. A future's caller-supplied deadline is a timer hint only;
  it does not grant RT authority, budget or admission.
- Task migration/work stealing remains deferred; a `TopologyEpoch`/capacity
  hint cannot move a pinned or non-`Send` future. The sole exception is
  existing best-effort context migration, which must keep the same fairness
  accounting (lag preserved across CPU clocks) and reconsider target deadlines.

### State diagrams for the async runtime (reference)

Task identity and state transitions are specified in full in [Kernel async
executor design](./ferric-async.md#task-identity-and-state-machine). The
invariants the scheduler relies on are:

- `TaskId = index + generation` from a fixed pool; an exhausted generation
  retires a slot instead of wrapping; stale wakers are dropped without
  indexing panics.
- States `Pending`, `Ready`, `Running`, `Waiting`, `Sleeping(deadline)`,
  `Completed`, `Cancelled`. Every transition happens under the executor lock
  except wake/cancel from another CPU or IRQ, which set per-task atomic flags
  and a preallocated bitmap hint under no lock.
- Duplicate wakes coalesce: a task is enqueued at most once; a wake on a queued
  or running task only sets its wake bit, and a wake before `Wait` is not lost.
  Cancellation is a request; `Running` observes it at its next step boundary,
  and dropping a future does not cancel external I/O.
- Admission is fallible and bounded by pool capacity and ready-queue hints;
  queue saturation returns a typed error and never silently drops a wake or
  panics. Exactly-once results are stored until reaped; a detached task's slot
  is released on completion or cancellation.

## Request-scoped ownership and suspension boundaries

The rule from [#178] is that caller identity and resources belong to the
*request*, never to the worker context that happens to poll it. A future may
suspend between any two polls, be resumed on a later worker execution or be
cancelled/throttled while a scheme or device still holds its buffers. The
following are hard invariants:

- **Owned by the request** (captured at admission, dropped only by the request
  lifecycle): caller pid and credentials (`CallerCtx`), a reference to the
  caller's address space (weak as the ring worker uses today, or pinned while a
  mapping is borrowed), resolved file descriptions with no descriptor table
  retained by the worker, the ring/queue reference and CQ reservation, buffer
  mappings/grants, and the syscall head/tail storage (SQE/CQE or batch
  head/tail buffers). Identity is installed only around a step that needs it
  and restored/cleared before returning `Pending`/`Wait`; no `Context` lock,
  address-space switch guard or register state from one request may remain
  attached to a worker across suspension.
- **No request sees another's identity or buffers.** A worker switching from
  request A to request B installs B's credentials/address space only for B's
  execution, and A's borrowed buffers are no longer referenced by the worker.
  Resuming A later revalidates its request identity and mapping; a gone
  address space or closed file completes A with the defined error
  (`ECANCELED`/`EBADF`), not with another caller's state.
- **Polling is prompt and nonblocking.** `poll` must not wait on a lock,
  perform a blocking scheme call, sleep, or run user copy/page-fault preparation
  that can block. Preparation that may fault or block is audited and moved to
  admission, to a pre-faulted/bounded helper, or to the legacy blocking path
  (explicit `EOPNOTSUPP`/fallback where the async path cannot do it). A page
  fault that would sleep is surfaced as a staged preparation step, never hidden
  inside an unbounded poll. This audit covers explicit `WaitCondition` waits
  *and* usercopy, fault-in, mapping and request preparation.
- **Suspension boundary lock rules.** At every point a future returns
  `Pending`/`Wait` or the worker blocks/switches:
  - no spinlock, no kernel lock token (`L1`–`L4`/`CleanLockToken`), no per-CPU
    `RefCell` borrow, no preemption/IRQ-disable guard and no address-space
    guard may be held;
  - locks are acquired only in bounded non-suspending sections and released
    before yielding; lock order follows the existing token levels;
  - an IRQ-context wake path takes no lock that a worker could hold while
    suspended (atomic flag/bitmap/wake channel only, or a try-lock that can
    defer);
  - `WaitCondition`/wait-queue registration drops the caller's guard before the
    context switch (as `WaitCondition::wait` already does), so wake and block
    cannot deadlock.
- **Cancellation and teardown have an owner.** Dropping a future or
  cancelling a task releases only the executor's join interest and task slot;
  external I/O, borrowed mappings and buffers stay owned by the request until
  the scheme/device acknowledges completion or cancellation. Cancellation must
  not unmap or release buffers still visible to a scheme or device; teardown is
  driven by an explicit request/ring owner (worker or close path) and runs
  exactly once. A later reply, timeout or close that races cancellation settles
  to one terminal result; release is idempotent and generation-checked.
- **RT throttling and suspension don't break ownership.** A suspended request
  retains its ownership while its reservation is throttled or its worker is
  descheduled; resumption cannot observe half-released resources, and resource
  accounting returns to baseline only after acknowledged teardown.

The async runtime's full ownership contract, including the ring worker's
existing `Job` fields (files, weak address space, caller credentials) and the
planned nonblocking scheme-completion representation ([#182]), is in [Request-
scoped ownership](./ferric-async.md#request-scoped-ownership).

## Real-time class: partitioned EDF with CBS reservations

### Separation and authority

Real-time work is a separate scheduling class beside best-effort EEVDF. An
admitted reservation is the scheduling authority; a task priority, nice value,
ring notification option or caller-supplied deadline is not. EEVDF virtual
deadlines cannot serve as real-time contracts. The initial class is
**partitioned EDF with a specified CBS reservation variant**; all reservations
are pinned to one CPU, and fixed-priority sporadic servers are the compared
alternative. Replenishment rules from the two algorithms are never mixed.

A reservation carries:

- budget Q (execution time on the selected CPU/profile),
- relative deadline D and period P, initially constrained with
  `0 < Q <= D = P` (unsupported D/P forms are rejected),
- CPU ownership (pinned logical CPU / admitted lane) and authority/limits,
- the profile: core class, memory/cache/SMT configuration, capacity
  assumptions and `TopologyEpoch` it was admitted under,
- requested/consumed CPU time, deadline misses, maximum lateness and dispatch
  delay counters.

### Reservation state machine (CBS)

```text
          backlog/activation at release r (inactive)
                    |
                    v
              +------------+   q == 0, work pending    +------------+
              |  ACTIVE    |-------------------------->| THROTTLED  |
              | q > 0, d   |<--------------------------| q == 0     |
              +------------+   replenish at d: q = Q   +------------+
                 |   ^            (d advances by P)
      dispatch   |   | yield/block (q, d preserved)
                 v   |
              +------------+
              |  RUNNING   |--- budget overrun: charge whole interval, throttle
              +------------+
                 |
                 +-- work done and queue empty --> INACTIVE (no budget carried)
```

- **Wake/reset.** When the reservation becomes active from inactive (work
  arrives with no backlog) it starts a fresh cycle: remaining budget `q = Q`
  and absolute deadline `d = release_time + D` (with `D = P` initially). A
  wake that finds the reservation already active with backlog does not reset Q
  or move d earlier; it joins the current cycle. This prevents wake/reset
  loops from minting budget.
- **Replenish.** At absolute deadline d the reservation's budget is restored
  to Q and the next deadline is `d + P`, without carrying over unused budget
  (unused-budget reclaim is deferred). If work is pending it stays/becomes
  eligible; if none is pending it becomes inactive so a later wake starts a
  fresh cycle. Only one replenishment is pending at a time initially; missed
  replenishments are reported and healed at admission/accounting rather than
  queued forever.
- **Throttle.** When q reaches zero with work remaining, the reservation is
  removed from the eligible set and a one-shot budget-expiry event is armed at
  d even if it is the only runnable entity. It cannot run again until
  replenishment. A single long nonpreemptible poll may overrun Q by at most the
  measured blocking term; the scheduler charges the whole elapsed interval to
  the reservation and throttles afterwards. Budget arithmetic uses checked/
  saturating types; invalid or overflowing Q/D/P is rejected at admission.
- **Yield.** An explicit yield consumes no extra budget, does not reset q and
  does not move d; the reservation requeues for the same deadline. Yielding in
  a loop cannot create budget.
- **Block/await.** Blocking or waiting on I/O ends the current execution slice
  but preserves the remaining q and d. Blocked time does not manufacture
  budget and returning from IPC does not replenish it. Only replenishment at d
  restores Q; becoming inactive at replenishment lets the next release start a
  new cycle, so repeated block/wake I/O cannot amplify budget.
- **Overrun/missed deadline.** Actual execution is charged through kernel
  entry/exit, context switches, direct IPC handoffs and async worker steps;
  overrun beyond Q is recorded and throttled. A completed-or-pending job whose
  completion passes d is reported as a missed deadline/lateness sample; excess
  load is refused or throttled rather than silently violating another
  reservation.

### Admission and limits

- Per-CPU initial ceiling: `sum(Q/P) <= 0.80`, leaving explicit allowance for
  kernel/IRQ interference and best-effort work. The ceiling is not a
  schedulability proof: the declared blocking term (IRQ/preemption-off, lock
  wait, dispatch/first-poll latency for the selected core class/profile) and
  execution overhead tighten admission where required. A minimum best-effort
  share is reserved; best-effort runs whenever no admitted RT reservation is
  eligible and RT throttling cannot consume the reserved share.
- Reject unsupported constrained deadlines, invalid/overflowing values,
  duplicate/conflicting ownership and oversubscription with typed errors. Do
  not copy permissive oversubscription into a guaranteed path.
- Enrollment is privileged/capability-controlled and audited through an
  approved interface (evaluate the existing proc scheme first; no new public ABI
  is assumed). Unprivileged clients cannot create unrestricted RT load.
  Fork/exec, affinity changes, exit, CPU lifecycle and capacity/frequency
  changes are audited: RT authority is not silently inherited into a new image
  and a pinned reservation rejects affinity moves it cannot satisfy.
- Dedicated RT executors/lanes are separate from best-effort executors. Their
  workers are configured for safe preemption by [#188]; executor metadata or a
  check between polls alone cannot enforce Q.

### Service claims

- **Soft:** best-effort performance expectation only; no reservation or
  completeness claim.
- **Firm:** admitted under a declared profile with measured/analysed blocking
  and interference terms; a late job may fail but causes no correctness
  violation. Zero observed misses over a million releases is strong test
  evidence, not a hard proof.
- **Hard:** requires a separate schedulability argument plus a proven WCET and
  bounded platform interference (firmware/SMI/NMI, virtualization, cache/
  memory/DMA interference, idle/power-state exit). This design does not claim
  hard real-time by default; an unsupported core class, profile or chain is
  declared as such and gets no hard claim.

## RT IPC, service chains and authority propagation

### Propagation and conservation

Scheduling authority attaches to the admitted reservation, not to a priority
label carried in a request. Propagation through synchronous and asynchronous
IPC follows these rules:

- **Donation/borrowing is bounded and explicit.** When a reservation's thread
  makes a synchronous scheme request to a server (or wakes a server thread), the
  server executes under the caller's reservation/priority ceiling only for the
  request's execution and only to the declared limit. The server's own
  best-effort share is restored on reply, error, timeout, cancellation, caller
  exit or server death; restoration settles exactly once. A plain IPC return
  does not replenish the reservation and a nested call cannot multiply its
  budget.
- **Identify the serving thread, not a pool.** Boosting an unrelated server
  thread pool does not establish a bound; the exact thread serving the request
  owns the donated slice, and a shared reservation cannot execute concurrently
  on multiple CPUs or be charged twice. Initial RT fan-out serializes under one
  owner; cross-CPU delegation requires a separate capacity/admission argument.
- **Priority inversion is bounded explicitly.** RT-accessed locks and scheme
  request queues use a specified priority-inheritance, priority-ceiling or
  bandwidth-inheritance protocol (informed by [seL4 MCS scheduling-context donation],
  [QNX message priority inheritance] and [bandwidth-inheritance research], without
  inheriting their verification). An existing spinlock order alone does not
  bound inversion. User-scheme ABI integration is explicit: no assumed
  existing ABI carries scheduling authority.
- **Budget is conserved end to end.** Client release-to-completion, dispatch
  delay, server execution, lock wait and reply path are charged/disclosed; a
  deadline label cannot grant budget to a server that was not admitted. Excess
  work is throttled or refused.
- **Rings keep their contract.** The ring FIFO/linked-chain ordering is
  unchanged. An RT request uses a separate admitted stream/lane where FIFO
  queue order would otherwise cause head-of-line blocking; legacy requests are
  never silently reordered. A request that cannot be served through an
  admitted lane is best effort. Device queueing and DMA latency remain part of
  the end-to-end bound where applicable.

### Supported service chains and fallback

| Chain | Initial service contract |
| --- | --- |
| Pinned RT thread or RT-bound async worker doing CPU-bound work and direct kernel calls with audited blocking terms | Firm/soft candidate on the declared profile; Q enforced by one-shot budget expiry |
| RT request to a kernel scheme operation whose completion path is prompt/nonblocking | Firm/soft candidate; charged to the admission owner; unsupported operations fall back to the legacy blocking path |
| RT request to a user-scheme daemon whose serving thread is enrolled and propagation is audited, on one CPU and one topology profile | Firm/soft candidate only after controlled-chain tests; nested/fallback cases weaken or reject |
| RT request across CPUs, NUMA nodes, an unelected server pool, an unconverted scheme/driver or a ring chain on a best-effort worker | **Not** a guaranteed chain: best effort or explicit rejection/weaker advertised contract |
| RT async future sharing an executor with best-effort futures | **Not allowed**: separate admitted executor/lane required |

The initial ring/async support is the existing `Nop`, `Read`, `Write`,
`Fsize`, `Fstat` and `Fsync` set; every other operation stays on the explicit
legacy fallback until implemented with prompt-poll, cancellation and teardown
ownership. Unsupported paths report their weaker contract rather than letting a
deadline label imply a guarantee.

## Topology, NUMA and capacity model

The S6 model ([#191]) is the host-tested `topology` module in
`crates/sched-core` (behind `alloc`), prepared in PR [#475]. The scheduler,
admission and async worker placement consume an immutable, versioned
`TopologySnapshot`; they never read untrusted remote topology or wait for a
cluster daemon.

### Records and invariants

The snapshot exposes typed identifiers and records: `LogicalCpuId`,
`PhysicalCoreId`, `PackageId`, `DieId`, `ClusterId`, `NumaNodeId`, `CacheId`,
`DeviceId`, `TopologyEpoch` and `CacheLevel`; `CoreClass` (`Performance`,
`Efficiency`, `Unknown`, or a vendor/firmware `Other(u16)`); `CacheKind`;
`CpuSpec`, `CacheSpec`, `NumaDomainSpec`, `DeviceSpec`, `AffinityEdge` and
`AffinityEndpoint`; and `TopologyBuilder` returning typed `TopologyError`
values. Lookups (`cpu`, `smt_siblings`, `physical_core_cpus`,
`package_cpus`, `numa_node_cpus`, `cpus_with_class`, `cache`, `numa_nodes`,
`numa_distance`, `device`, `affinity_edges`) allocate nothing after build and
are bounded for scheduler/IRQ reads.

Invariants enforced by the builder and required by consumers:

- **Independent relations.** A NUMA node is not a socket, an LLC, a core class
  or a contiguous CPU-id range. A package may contain multiple NUMA nodes; a
  node may span sparse logical CPUs. SMT siblings are reciprocal and share one
  physical core; a CPU has both a package and a declared NUMA node.
- **Builder validation.** Reject empty CPU sets, duplicate CPU/cache/node/device
  ids, unknown references, self/non-reciprocal SMT siblings, and distance
  matrices that are not square, symmetric or sized to the declared nodes.
  Deterministic sorted/de-duplicated records make fixtures stable.
- **Discovery provenance.** x86-64 enumeration uses vendor-documented CPUID
  leaves (basic topology, extended topology, deterministic cache) per online
  CPU and firmware ACPI SRAT/SLIT where present. On hybrid parts, core type is
  read on each CPU rather than inferred from the BSP; layouts need not share
  one SMT/cache shape. Raw vendor type/model and an extensible classification
  are preserved (more than two classes).
- **NUMA extension.** Reuse the existing SRAT/SLIT parser in
  `crates/kernel/src/numa.rs` and validate firmware-domain/logical-ID mapping,
  directional distances, sparse APIC/proximity ids, CPU-only and memory-only
  nodes and memory holes. SLIT distances are relative costs, not nanoseconds;
  optional HMAT latency/bandwidth and memory-tier hints carry explicit units
  and unknown/unreachable states. Missing/contradictory firmware and
  unsupported CPUID leaves fall back conservatively and are reported.
- **Capacity is separate from labels.** Keep descriptive core class, static
  compute-capacity estimate, dynamic available capacity and energy/performance
  hints distinct, each with provenance/confidence, normalization units and
  calibration conditions. P/E labels and GHz are not quantitative guarantees.
  Optional CPPC/HFI/Thread Director refinements may guide best-effort placement
  only; they cannot weaken an admitted RT bound or serve as a prerequisite.
- **Eligibility is separate from capacity.** Hard eligibility checks the
  configured x86-64 baseline and the task's required ISA/extended-state
  contract ([#175] shared records); a v4/feature-requiring task is never
  placed on an incompatible core because it looks idle.
- **Snapshot epochs.** A snapshot is immutable with a monotonic `TopologyEpoch`.
  Controlled updates (online/offline, capacity/frequency changes) install a new
  snapshot; reads in scheduler/IRQ paths are allocation-free and never parse
  user data. A stale epoch is rejected or re-read at a defined boundary; full
  CPU/memory hotplug is not implied. When `kernel.numa` is disabled or NUMA
  discovery is absent, placement uses the documented flat policy; missing
  capacity data does not justify a heterogeneous RT guarantee.

### Placement policy and integration

Placement chooses homes and schedule decisions from the snapshot plus affinity,
current load and measured costs, never from logical CPU order alone:

- **Homes for pinned work.** Best-effort async workers, RT reservation workers,
  ring jobs, completion queues, request processing, memory allocation under
  supported NUMA policies, DMA/bounce buffers, device queues and IRQ vectors
  are co-located where the model and allocator/steering support it. Reuse
  `ferric-irq`/pcid vector steering and NUMA allocators; report device affinity
  as unknown if firmware/provider data is absent. Grant/DMA buffers are never
  moved implicitly while pinned/in use.
- **Domains and locality.** Scheduling domains derive from physical cores/SMT
  siblings, shared caches, NUMA nodes and package boundaries. Prefer idle
  physical-core capacity before treating SMT siblings as independent capacity.
  Prefer local NUMA memory/cache and local steals before more distant domains,
  subject to affinity, capacity and starvation bounds. A faster remote core is
  permitted when its measured compute/queueing benefit exceeds the documented
  migration/memory/cache cost; record the cost inputs and apply migration
  hysteresis/minimum residency to prevent P/E and cross-node oscillation.
  Static validated topology works before optional HFI/CPPC refinements.
- **Events, not heartbeats.** Balancing/reacting uses wake, idle, overload and
  topology-change events with targeted IPIs; an unconditional periodic all-CPU
  balancing tick and cluster-daemon calls are excluded from the scheduling
  critical path. Any bounded maintenance has an explicit owner and cost.
  Generic equal-capacity/flat-NUMA behavior remains a tested fallback.
- **Async and I/O.** Pinned executors and the RT lanes above take their homes
  from this model; future ownership is preserved (no non-`Send` migration or
  work stealing). Keep submission/completion on one CPU/node versus cross-CPU
  handoffs evaluated against measured locality; this is not permission to
  bypass the IOMMU, alter ring FIFO order or claim NUMA-local DMA from IRQ
  affinity alone. The current `nvmed` queue policy passes no preferred node to
  `alloc_spread`; eliminating that gap is #192 work, not an assumed benefit.
- **RT admission response to topology.** Admission selects an eligible core and
  declares its core-class, memory/cache/SMT and capacity profile first; Q is
  execution time on that profile, never copied from a P-core bound to an E-core.
  Do not count two SMT siblings as two independent full-capacity RT CPUs;
  initially require an exclusive physical core/sibling or reject unless sibling
  interference is explicitly modelled and validated. A dedicated E-core may be
  preferable when it meets the deadline with less interference; labels alone do
  not decide eligibility. RT reservations stay pinned; a capacity reduction,
  topology change or proposed move requires a defined rejection, re-admission or
  explicitly degraded-service response, tied to the new epoch. A best-effort
  placement hint cannot invalidate an admitted bound, and HFI/CPPC telemetry
  cannot silently weaken a guaranteed bound.

## Feature catalog and coexistence

Every optional behavior is a `features.toml` option and a matching kernel
Cargo feature; without `ferric.toml` the kernel behaves as upstream. New names below other than the three existing options are proposed
design names, fixed when their implementing PR adds them to the catalog and
kernel manifest; no implementation is claimed here.

| Catalog option | Cargo feature | Default | Contract |
| --- | --- | --- | --- |
| `kernel.time.one_shot` (existing) | `time_one_shot` | off | Continuous clocksource, calibrated TSC and per-CPU one-shot hardware with boot selftests; still does not schedule. Cannot combine with `kernel.profiling` yet |
| `kernel.numa` (existing) | `numa` | off | SRAT/SLIT memory/nodes; extended by the topology model when enabled; disabled means flat placement |
| `kernel.rings` (existing) | `rings` | off | `kernel.ring` scheme and legacy blocking/worker-based async chains |
| `kernel.sched.mode` (proposed) | `sched_tickless_idle`, `sched_tickless` | `periodic` | Rollout modes: `periodic` (upstream PIT, default), `tickless-idle` (idle CPUs suppress ticks; busy CPUs keep a preemption fallback), `tickless` (event-driven idle and busy preemption). Requires validated one-shot hardware; unsupported modes fail closed/report and stay periodic |
| `kernel.sched.rt` (proposed) | `sched_rt` | off | Admitted partitioned EDF/CBS class and capability-controlled enrollment; requires a tickless mode with safe preemption; off means no RT reservations and best-effort only |
| `kernel.sched.placement` (proposed) | value-mapped | `flat` | Policy choice among `flat`, `capacity`, `locality` and `combined` (plus diagnostics); `flat` preserves equal-capacity/flat-NUMA behavior, `combined` enables capacity/NUMA/hysteresis placement |
| `kernel.async` (from [ferric-async.md](./ferric-async.md#feature-catalog-and-coexistence)) | `kernel_async` | off | Kernel async executor core bound to workers, wake/timer integration and nonblocking scheme completion; without it no executor is linked |
| ring async backend (proposed, [#183]) | value-mapped | legacy | Per-ring/per-boot choice fixed at ring creation; legacy worker path is the default and always available |

Rules:

- **Default-off behavior is identical to upstream.** With no option selected
  the PIT drives timeouts/preemption, EEVDF remains as today, no executor
  exists and no RT reservation can be created. The periodic fallback stays
  explicit until measured evidence supports changing a default.
- **Single backend selection, no assumed same-boot A/B pairing.** Scheduler
  mode (`periodic`, `tickless-idle`, `tickless`) is fixed at build/boot, not
  switched live; ring backend choice is fixed at ring creation (legacy vs
  async). Paired backends in one boot are **not** assumed safe for
  benchmarking: they share timers, worker pools and scheduler state, and
  measuring them side by side would change the thing being measured without a
  new public ABI or isolation proof. The benchmark matrix ([#185]) uses
  interleaved boots of single-backend images where pairing is unsafe and marks
  psync/thread numbers as a separate baseline. Best-effort EEVDF and the
  admitted RT class coexisting in one image is the designed class split, not a
  paired-backend benchmark mode.
- **Independent toggles fail closed.** Tickless modes without a validated
  one-shot backend, RT without safe preemption/tickless, topology placement
  without a validated snapshot, or async ring backend without `kernel.async`
  are rejected at configuration/boot with a clear report, not silently
  downgraded into a guarantee. `kernel.time.one_shot` with `kernel.profiling`
  remains rejected by the catalog rule until the profiler supports one-shot.
- **Tracing/diagnostics are gated.** Worker counts, live/queued tasks, polls,
  local/remote wakes, timers, wake-to-poll latency, rearm decisions, admission
  results, deadline misses/overruns and placement reasons ride existing
  `kernel.trace`/`sched.*` events (`sched.timer_*`, `sched.wake_run`,
  `sched.switch`, `sched.tick` only in the periodic mode); they are compiled
  out when their option is off and never become a scheduler requirement.

## Resource limits and failure semantics

- **Bounded queues and pools.** Executor task slots, ready-queue hints,
  per-CPU run-queue entries, deadline-service registrations, worker count and
  reservation tables have fixed or admission-bounded capacities. A full pool or
  queue returns a typed `Admission`/`Resource` error; no path panics on
  saturation, allocation failure or overflow. Allocation uses the configured
  allocator; out-of-memory handling remains that allocator's policy, and IRQ
  paths never allocate.
- **No silent wake/event loss.** Duplicate wake coalescing, exactly-once timer
  delivery, stale-IRQ tolerance, due-event preservation and the latched
  sleep/wake handshake prevent lost work; a bounded retry that cannot settle
  records a diagnostic and keeps an explicit retry deadline rather than idling.
- **Typed rejection.** Invalid/overflowing reservation parameters, unsupported
  constrained deadlines, oversubscription, incompatible core eligibility,
  stale/unsupported topology and unavailable one-shot hardware produce typed
  errors or explicit unsupported reports. No caller-supplied label expands
  authority or capacity.
- **Explicit degradation and revocation.** Capacity reduction or topology-epoch
  change flags affected RT reservations for re-admission or declared degraded
  service; dropping a capability or closing/executing a process tears down its
  reservations and restores donated authority exactly once. A server crash or
  late reply restores caller authority without leaking budget.
- **Observability.** Diagnostics expose requested/consumed CPU time, deadline
  misses, maximum lateness, dispatch delay, rearm/coalescing counters,
  admission decisions and placement/topology provenance so failures are visible
  without claiming a bound that tests did not observe.

## Test seams and validation

The design is only accepted with the seams below; the implementing PRs add the
tests and publish actual results, never this document.

- **Host, fake-clock model tests.** Deterministic single-threaded tests for
  every state transition and race pairing: empty/one/weighted/competing
  best-effort queues, EEVDF eligibility transitions and budget boundaries,
  direct-callee/contended deadlines and borrow-across-switch regressions
  ([#55], [#57]), reweight while queued/running/blocked and across observations, local
  and remote earlier insertions, cancel/rearm/stale-IRQ/past-deadline races,
  contended expired timers, no missed wake between rearm and sleep, and
  exactly-once delivery. Executor state/race pairs (wake×poll, sleep×notify,
  cancel×complete, expiry×removal, stale generation, duplicate events,
  admission saturation) run under Miri where supported.
- **CBS/admission fixtures.** EDF order, wake/reset, replenish, throttle,
  yield and block semantics, overrun charging, wake/yield abuse, arithmetic
  overflow, admission boundaries, best-effort progress and authority
  conservation/restoration on nested calls, cancellation, exit and server
  death.
- **Topology/placement fixtures.** Homogeneous, P/E/multiple-class, SMT on/off,
  shared caches, sparse ids, asymmetric NUMA distances, memory-only nodes,
  socket-with-two-nodes, malformed tables and absent HMAT/CPPC/hybrid leaves;
  hard constraints, unequal capacities, local-slow versus remote-fast,
  SMT contention, stale epochs and bounded migration/steal behavior. On-target
  comparisons hold clocks/CPU sets/memory/queue settings identical across
  topology-blind, capacity-only, locality-only and combined policies.
- **Target/boot evidence.** 1- and 4-vCPU boots for periodic and both tickless
  stages; monotonic time through long IRQ-free intervals against an independent
  reference within the calibration bound; a controlled 10-second no-deadline
  window with zero scheduler timer IRQs/PIT broadcasts on the validated backend
  (maintenance/device interrupts reported separately); a remote urgent wake
  preempting a busy CPU without a periodic tick; a sole best-effort CPU with no
  gratuitous scheduler interrupt; preserved ring, futex, time, signal and
  affinity tests; forced rescheduling at audited safe points; interrupt/timer
  storms, cross-CPU wake bursts, repeated create/close cycles and
  resource-baseline checks; admitted workload runs reporting misses/lateness
  and zero observed misses over a million releases as test evidence (not a
  hard proof). [#184] adds deterministic interleaving, fault injection and
  teardown stress.
- **Baselines before tuning.** [#179]/[#185] refresh baseline measurements and
  finalize reference latency profiles after characterization and before
  candidate tuning. Proposed targets (for example [#188]'s 25 µs blocking
  section / 100 µs dispatch for a 1 ms workload) are not claims until measured
  on the declared hardware. Missing reference hardware leaves the corresponding
  performance/RT decision pending.

## Alternatives, deferrals and limits

- **Partitioned EDF/CBS vs fixed-priority sporadic servers.** CBS on a
  partitioned per-CPU EDF class gives a simple per-reservation budget/deadline
  contract with dynamic-priority EDF selection and no global migration;
  fixed-priority sporadic servers are simpler to reason about for static
  priorities but need a separate priority assignment and utilization argument.
  CBS is chosen initially; replenishment rules are never mixed. Global EDF,
  reservation migration and cross-CPU delegation are deferred until a separate
  capacity/admission argument exists.
- **EEVDF is not real-time.** Keeping EEVDF as the initial best-effort policy
  preserves weighted fairness and measured accounting; its virtual deadline
  cannot express a wall-clock contract. Real-time uses separate admitted
  reservations and physical-time budgets.
- **Clock/time alternatives.** KVM pvclock, invariant TSC and HPET are
  candidates with validation; PIT remains the explicit fallback. TSC-deadline
  is preferred over countdown for reprogramming cost/races, with calibrated
  LAPIC countdown and HPET/broadcast alternatives where required. A clock
  source that stops in deep idle or cannot calibrate is reported, not assumed.
- **Topology alternatives.** A vendor-neutral record model separate from
  vendor labels and capacity estimates is chosen so unsupported/missing
  firmware falls back to flat placement instead of manufacturing a guarantee;
  HFI/CPPC/Thread Director are optional best-effort refinements, not
  prerequisites. Cluster-wide topology stays user-space work ([#175]); the
  kernel consumes only a trusted local subset.
- **Deferred:** task migration/work stealing, unused-budget reclaim, automatic
  page migration, cluster-wide placement, per-executor heartbeats, a new public
  ABI (existing proc/scheme interfaces are evaluated first), hard real-time
  claims without a schedulability proof, and any behavior change to the ring
  FIFO/linked-chain ABI.

[#55]: https://github.com/rexlunae/ferric-oxide/issues/55
[#57]: https://github.com/rexlunae/ferric-oxide/issues/57
[#175]: https://github.com/rexlunae/ferric-oxide/issues/175
[#177]: https://github.com/rexlunae/ferric-oxide/issues/177
[#178]: https://github.com/rexlunae/ferric-oxide/issues/178
[#179]: https://github.com/rexlunae/ferric-oxide/issues/179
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
[#430]: https://github.com/rexlunae/ferric-oxide/pull/430
[#434]: https://github.com/rexlunae/ferric-oxide/pull/434
[#475]: https://github.com/rexlunae/ferric-oxide/pull/475
[Intel SDM]: https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
[FreeBSD eventtimer documentation]: https://man.freebsd.org/cgi/man.cgi?query=eventtimers&sektion=4
[CBS paper]: https://retis.santannapisa.it/~giorgio/paps/2004/rtsj04-cbs.pdf
[Linux `sched-deadline` documentation]: https://docs.kernel.org/scheduler/sched-deadline.html
[Fuchsia scheduler design]: https://fuchsia.dev/fuchsia-src/concepts/kernel/kernel_scheduling
[Zephyr timer-driver contracts]: https://docs.zephyrproject.org/latest/kernel/services/timing/system_timer_drivers.html
[seL4 MCS scheduling-context donation]: https://docs.sel4.systems/Tutorials/mcs.html
[QNX message priority inheritance]: https://www.qnx.com/developers/docs/8.0/com.qnx.doc.neutrino.sys_arch/topic/ipc_Priority_inheritance_messages.html
[bandwidth-inheritance research]: https://retis.santannapisa.it/~lipari/papers/lipari_lamastra_abeni_bwi.pdf

