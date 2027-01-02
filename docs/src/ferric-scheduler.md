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

**Status: design only beyond the bounded tickless-idle slice.** The periodic PIT
still schedules the kernel by default; the `kernel.time.tickless_idle` option
adds a first slice (deadline selection in `context/tickless.rs`, per-CPU local
APIC one-shot arming, idle tick suppression and one-shot busy-preemption
fairness deadlines in `context/tickless_kernel.rs`; see
[Scheduling](./scheduling.md#clock-and-one-shot-deadline-core)). Full
event-driven busy scheduling with a silenced PIT interrupt, the shared deadline
service, reservation classes, the kernel placement policy and in-guest
validation remain unimplemented. `crates/exec-core` holds the host-tested
executor state machine without a kernel binding ([#180], extended in [#501]), the
`crates/sched-core` topology snapshot is prepared in PR [#475] without kernel
discovery or placement wiring, and its `completion` module is wired into the
kernel's blocked scheme call path (`crates/kernel/src/scheme/completion.rs`);
nonblocking future waiters and ring teardown remain follow-up work. This page
claims no runtime, hardware or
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
topology snapshot; `crates/exec-core` provides the executor state machine
(task states, generation identity, waker vtable, cancellation requests, the
sleep handshake and deferred cleanup).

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

## Kernel preemption and interrupt latency bounds (S4)

**Status: audit and implementation plan for [#188]; no kernel code is changed
here.** The kernel still runs with maskable interrupts disabled outside user
mode and a few boot/idle sites, and the timer handlers still dispatch with
interrupts disabled. The proposed limits in [#188] (25 µs longest
interrupt/preemption-off section and 100 µs release/IRQ-to-dispatch for an
admitted 1 ms workload) remain targets to finalize from the baseline
characterization of [#179]/[#185], not measured or proven bounds. The open
tickless-idle slice in [#488] supplies earliest-deadline selection and
one-shot rearming; it does not make kernel contexts preemptible. This section
fixes terminology, lists the current nonpreemptible paths, defines the
contract later PRs must meet, and bounds the follow-up work.

### Current execution model

- **System calls clear IF for the whole kernel path.** `syscall::init` writes
  `IA32_FMASK` with `FLAGS_IF` set
  (`crates/kernel/src/arch/x86_64/interrupt/syscall.rs:92-93`, `:110-118`), so
  `SYSCALL` enters `__inner_syscall_instruction` with interrupts disabled
  (`:125-173`). The entry stub saves the user frame and, with KPTI, switches
  CR3 (`:183-190`); it dispatches the syscall, traces entry/exit, delivers
  pending Linux signals and returns through `enter_usermode` (`:155-172`,
  `:209-295`), restoring user RFLAGS (and therefore IF) with `SYSRETQ` or the
  `IRETQ` fallback (`:253-294`). A maskable interrupt cannot run anywhere
  inside a system call.
- **Interrupt and exception handlers also run with IF cleared.** Every IDT
  entry is an interrupt gate (`crates/kernel/src/trace/mod.rs:32-36`); the
  `interrupt_stack!`, `interrupt!` and `interrupt_error!` macros enter, call
  the Rust handler and return with `iretq` without enabling interrupts
  (`crates/kernel/src/arch/x86_64/interrupt/handler.rs:557-611`, `:616-657`,
  `:660-714`). `iretq` restores the interrupted context's RFLAGS, so a handler
  that interrupted user mode returns with IF set, while every handler that
  interrupted kernel code returns with IF still clear.
- **Explicit interrupt enables are few.** `arch::interrupt` has `disable`,
  `enable_and_nop` and `enable_and_halt`
  (`crates/kernel/src/arch/x86_shared/interrupt/mod.rs:10-36`). They bracket
  the idle loop's switch/halt (`crates/kernel/src/startup/mod.rs:279-315`),
  the one-shot boot selftests (`crates/kernel/src/arch/x86_shared/timer.rs:482-495`)
  and the profiling helper (`crates/kernel/src/profiling.rs:419`). `kmain` and
  `kmain_ap` run with interrupts off (`crates/kernel/src/startup/mod.rs:157-234`,
  `:238-277`); an AP waiting for the BSP serves TLB shootdowns by polling
  because it cannot take an IPI (`:242-247`).
- **Preemption guards are vestigial.** `Context::preempt_locks` and its
  comment state the assumption that interrupts are disabled everywhere except
  `kmain`, and call the field unnecessary
  (`crates/kernel/src/context/context.rs:220-226`); `is_preemptable` only
  checks that counter (`:533-535`). The only guard is `PreemptGuardL1`
  (`crates/kernel/src/context/mod.rs:385-406`), used at one scheme
  cancellation site (`crates/kernel/src/scheme/user.rs:390`), and the
  `is_preemptable` check in `schedule` is commented out
  (`crates/kernel/src/context/switch.rs:319-324`).
- **Scheduling happens only from an explicit call or a user-mode
  interrupt.** `switch::tick` counts three periodic PIT interrupts and calls
  `switch(Preempt)` (`crates/kernel/src/context/switch.rs:48`, `:116-127`);
  `schedule` and `switch_to` (`:298-564`, `:1471-1622`) select a context, take
  the per-CPU run-queue `SpinMutex` (`:1664`, with lock sites at `:336-338`,
  `:351-355`, `:374-379`, `:390-499`, `:641-720`, `:782-1052`, `:1075-1140`,
  `:1345`) and two context write locks plus an address-space read guard, then
  call the architecture switch
  (`crates/kernel/src/context/arch/x86_64.rs:529-587`). `switch_finish_hook`
  releases the retained `switch_result` guards after the stack switch
  (`crates/kernel/src/context/switch.rs:136-149`, `:1573-1579`, `:1619-1622`).
  The PIT, switch IPI and wake-up IPI handlers call `switch` directly
  (`crates/kernel/src/arch/x86_shared/interrupt/irq.rs:173-195`,
  `crates/kernel/src/arch/x86_shared/interrupt/ipi.rs:9-96`). A timer can
  therefore preempt a user context, but not kernel code in the middle of a
  syscall or exception.
- **Locks spin, never block, and rely on IF being clear.** `sync::Mutex` and
  `sync::RwLock` wrap `spin::Mutex` and `spin::RwLock`
  (`crates/kernel/src/sync/ordered.rs:194-197`, `:344-345`). Their lock loops
  spin and only call `PercpuBlock::maybe_handle_tlb_shootdown` between tries
  (`:246-275`, `:400-419`, `:437-460`, `:583-593`, `:214-231`;
  `crates/kernel/src/sync/spin_wait.rs:1-42`). They enforce a compile-time
  `L1`–`L6` order (`crates/kernel/src/sync/ordered.rs:6-15`, `:76-130`) but have no
  priority inheritance or ceiling, no timeout, and no notion of whether local
  interrupts may be enabled while held. Other spin locks bypass the levels
  (for example `KernelMapper`'s raw owner/count lock at
  `crates/kernel/src/memory/kernel_mapper.rs:37-71`, the heap `spin::Mutex` at
  `crates/kernel/src/allocator/linked_list.rs:13-15`, and the frame free lists
  at `crates/kernel/src/memory/mod.rs:766-777`, `:150-170`, `:243-260`).
- **Per-CPU state is unguarded by construction.** `ContextSwitchPercpu` holds
  `RefCell`/`Cell` fields (`current_ctxt`, `sched_ctxt`, `idle_ctxt`,
  `local_wakeup_list`, temporary vectors) and a `SpinMutex` run queue
  (`crates/kernel/src/context/switch.rs:1637-1672`); `switch_arch_hook`
  borrows `current_addrsp` reflectively while switching tables
  (`crates/kernel/src/percpu.rs:315-380`). These are safe only while no
  interrupt or second context on the same CPU can re-enter them.

### Nonpreemptible and lock-holding path inventory

Bound classes used below:

- **Short** — expected bounded by a small constant, still requires measurement.
- **Input-sized** — work scales with a request, page count, context count or
  number of registered handles/timeouts; needs an explicit cap/checkpoint.
- **Spin/blocking** — can wait on another CPU indefinitely or can block/switch
  while holding state, so it cannot be a documented bound as written.
- **Critical** — scheduler/context/address-space critical section or IRQ
  handler that must be restructured before any preemption point is enabled.

| Path | Current state (file:line) | Risk and bound class |
| --- | --- | --- |
| System call entry/exit | IF cleared by `IA32_FMASK` for the entire call: `crates/kernel/src/arch/x86_64/interrupt/syscall.rs:92-93`, `:110-118`, `:125-173`; exit `:209-295` restores user IF only at `SYSRETQ`/`IRETQ`. Voluntary switches at block/yield sites (`crates/kernel/src/syscall/fs.rs:420-435`, `crates/kernel/src/sync/wait_condition.rs:134-138`, `crates/kernel/src/syscall/time.rs:57`, `:84`). | No timer preemption inside a syscall; **Input-sized** work can run to completion. **Critical** for the preemption model because every return path must remain register/KPTI/CET correct. |
| Context switch and scheduler | `tick` `crates/kernel/src/context/switch.rs:48`, `:116-127`; `schedule` `:298-564`; `switch_to` `:1471-1622`; guards retained across the stack switch and released in `switch_finish_hook` `:136-149`, `:1573-1579`, `:1619-1622`; direct switches `:1386-1457`; reweight lock sites `:641-720`; work-steal try-lock held together with own run queue `:1054-1140`. | **Critical**; locks, per-CPU `RefCell`s and retained context/address-space guards span the physical handoff. Run-queue sections are **Input-sized** by runnable contexts and steal targets; context `write_arc` waits are **Spin/blocking** (`crates/kernel/src/sync/ordered.rs:583-593`, `crates/kernel/src/sync/spin_wait.rs:14-22`). |
| Run-queue lock | `SpinMutex<RunContextData>` `crates/kernel/src/context/switch.rs:1664`; held across timer extraction, wake admission, selection walks and work stealing (`:351-355`, `:390-499`, `:782-1052`, `:1075-1140`); `select_next_context` takes context `try_write_arc` while holding it (`:898-901`); `reweight_queued`/`reweight_running` (`:641`, `:705`). | **Input-sized** and **Critical**: queue traversal and context-lock acquisition under a spin lock with IF off; no lock hold budget exists. |
| IPC/scheme call and request preparation | `crates/kernel/src/syscall/fs.rs:314-435` copies metadata, drops the current-context lock (`:420-421`) and calls a scheme; `UserInner::call_inner` (`crates/kernel/src/scheme/user.rs:241-310`) records waiting state, enqueues the SQE, triggers the event and blocks/direct-switches to the handler (`:290-309`); cancellation loop takes `states`/`PreemptGuardL1` (`:329-430`, `:390`); kernel-owned payload path `crates/kernel/src/scheme/user.rs:2911-2970`; wait queue `crates/kernel/src/sync/wait_condition.rs:124-138`. | **Blocking** by design (not a hard-IRQ path), with user-controlled payload copy and scheme wake fan-out; **Input-sized** usercopy and **Critical** direct-switch handoff. Needs audited checkpoints before/after copy and in wait/cancel loops. |
| Usercopy | `UserSlice` calls `arch_copy_from_user`/`arch_copy_to_user` (`crates/kernel/src/syscall/usercopy.rs:95-108`, `:149-162`); x86-64 runs `rep movsb` over the whole slice (`crates/kernel/src/arch/x86_64/mod.rs:46-73`); page faults inside `__usercopy_start..__usercopy_end` are recovered as `EFAULT` (`crates/kernel/src/memory/mod.rs:1549-1594`). | **Input-sized** by user length, and each page may fault-and-block (next row). A single syscall can hold IF off for an arbitrarily large copy. |
| Page-fault and fault-in path | Page handler runs in the exception gate (`crates/kernel/src/arch/x86_shared/interrupt/exception.rs:245-296`, `crates/kernel/src/memory/mod.rs:1470-1514`, `:1542-1599`); correction takes the address-space write lock (`crates/kernel/src/context/memory.rs:3896-3914`) and may allocate frames/tables (`crates/kernel/src/memory/mod.rs:1613-1626`), flush TLBs (below), and for `FmapBorrowed` send a scheme request and call `context::switch(Block)` (`crates/kernel/src/context/memory.rs:4184-4249`, `:4221-4234`). | **Spin/blocking** and **Critical**: a kernel usercopy fault can block inside the exception handler; frame allocation and TLB flush run with IF off under the address-space lock. |
| Mapping and physmap | `MemoryScheme::physmap` takes the address-space write lock and installs up to `MAX_EAGER_PAGES = 4096` pages (`crates/kernel/src/scheme/memory.rs:135-189`; `crates/kernel/src/context/memory.rs:2195-2314`, `:2234`, `:2283-2299`); `Grant::zeroed` installs 16 (`:2364-2400`); `physmap_run::map_run` is a per-page loop (`crates/kernel/src/memory/physmap_run.rs:50-87`); `Flusher` may flush mid-batch at 32 queued entries (`crates/kernel/src/context/memory.rs:4591-4594`). | **Input-sized** by page count, with allocation and possible shootdowns while holding the address-space lock. Needs smaller/batched limits or checkpoints. |
| TLB shootdown | `Flusher::flush` documents that the caller's lock must be held (`crates/kernel/src/context/memory.rs:4471-4472`), posts targeted IPIs and spins in `wait_for_tlb_acks` (`:4493-4517`; `crates/kernel/src/percpu.rs:179-229`, `:237-260`); `maybe_handle_tlb_shootdown` runs in the IPI handler and in every lock spin (`crates/kernel/src/percpu.rs:272-294`; `crates/kernel/src/sync/ordered.rs:214-231`); a CPU in an IF-off syscall cannot answer until a lock spin or return to user. | **Spin/blocking** and **Critical**: wait time depends on another CPU's longest IF-off section and scheduling; the held address-space lock can in turn block that CPU. |
| Timer and IRQ handlers | PIT handler `crates/kernel/src/arch/x86_shared/interrupt/irq.rs:173-195` calls `timeout::trigger` (loops over due timeouts and event delivery, `crates/kernel/src/context/timeout.rs:114-122`; `crates/kernel/src/event.rs:337-374`) and `switch::tick`; LAPIC one-shot handler `irq.rs:314-322` calls `timer::handle_fire` (`crates/kernel/src/arch/x86_shared/timer.rs:333-380`); generic IRQ `irq.rs:336-346` calls `vector_trigger` before EOI; wake/switch/PIT IPIs `crates/kernel/src/arch/x86_shared/interrupt/ipi.rs:9-96` call `context::switch` directly; exception page handler above. | **Input-sized** by expired timeouts/events and **Critical**: scheduling, locks, wake fan-out and event delivery run in hard IRQ context with IF off; no allocation/callback rule is enforced. |
| IRQ delivery/completion | `irq_trigger`/`vector_trigger` (`crates/kernel/src/scheme/irq.rs:151-162`) → `deliver` (`:179-214`): takes the `HANDLES` read lock, allocates a `SmallVec` up to 8 handles (spills to heap), traces, and calls `event::trigger` per handle; the hardware line is masked in `crates/kernel/src/arch/x86_shared/interrupt/irq.rs:73-85`; LAPIC timer EOI at `:321`, generic EOI at `:345`. | **Input-sized** and currently allocates/locks in hard IRQ; late EOI delays same-or-lower-priority interrupts. Move wake fan-out to a scheduled context and EOI after capturing the cause. |
| Allocator | Global `HEAP` is a `spin::Mutex` (`crates/kernel/src/allocator/linked_list.rs:1-15`); growth maps a 1 MiB heap extension while holding it (`:46-79`; `crates/kernel/src/allocator/mod.rs:10-35`); frame free lists use per-node mutexes (`crates/kernel/src/memory/mod.rs:150-170`, `:243-260`). The allocator doc forbids hard-IRQ allocation because the lock owner could be preempted (`crates/kernel/src/allocator/linked_list.rs:4-5`). | **Spin/blocking** under fragmentation/growth; no priority protocol. For RT, preallocate/prefault the working set and keep allocation out of the RT execution and hard IRQ. |
| IOMMU invalidation | Register and queue waits poll up to `POLL_LIMIT` while holding unit state (`crates/kernel/src/arch/x86_64/iommu.rs:102-116`, `:137-161`, `:255-310`); unmap/protect invalidate and wait before returning (`crates/kernel/src/arch/x86_64/iommu/domain.rs:337-374`; `crates/kernel/src/scheme/regbuf.rs:33-36`). | **Short/input-sized** by timeout budget, but can hold a CPU with IF off for the poll; device/DMA latency is outside host measurement. Cannot be in an admitted RT step without its own bound. |
| Trace work | Tracepoints run with IF off; `emit` refuses with IF on and counts a lost record (`crates/kernel/src/trace/imp.rs:499-520`; `crates/kernel/src/trace/mod.rs:30-36`); per-CPU ring with static-key gate (`crates/kernel/src/trace/mod.rs:11-14`, `:55-66`). | **Short** fast path, but enabled tracing adds per-syscall/per-IRQ work and static-key patching is synchronized; measure overhead with tracing on/off and exclude it from RT profiles unless measured. |
| `kmain`/boot | BSP `kmain` and AP `kmain_ap` run IF off (`crates/kernel/src/startup/mod.rs:157-234`, `:238-277`); AP wait polls shootdowns (`:242-247`); idle loop enables interrupts around switch/halt (`:279-315`); one-shot selftests open IF for single instructions (`crates/kernel/src/arch/x86_shared/timer.rs:482-495`). | Boot/self-test is outside the RT profile; **Critical** for lock-free correctness during boot and for not holding locks/spinlocks when a boot interrupt is taken. |
| Shared ordered locks | `Mutex`/`RwLock` spin with TLB-shootdown service only (`crates/kernel/src/sync/ordered.rs:194-197`, `:246-275`, `:344-345`, `:400-460`, `:583-593`; `crates/kernel/src/sync/spin_wait.rs:1-42`); level ordering checked at compile time (`crates/kernel/src/sync/ordered.rs:6-15`, `:76-130`). | **Spin/blocking** with no timeout, priority ceiling or inheritance. Enabling IF in any section holding one of these needs an IRQ-save/preempt guard classification; RT sharing needs an explicit protocol. |

### Target contract

The end state for [#188] is not "interrupts on everywhere". It is a small set
of rules that make the longest nonpreemptible section and the longest lock
hold measurable constants, and make every admitted RT path pass through a
bounded checkpoint.

#### Preemptible paths and preemption points

- **Preemption is opt-in per region.** Kernel code remains IF-off by default.
  A region may enable interrupts only after proving: no `sync` lock or raw
  spin lock held; no per-CPU `RefCell` borrow or context/sched pointer borrow
  held; no context/address-space guard retained for the switch handoff; no
  partially updated register/FPU/CET/KPTI state; no call back into the scheme
  or scheduler while holding a guard. The mechanism is a typed
  `PreemptGuard`/`IrqSaveGuard` (see the plan): schedule checks the guard in
  debug/test builds and never switches with one held.
- **Required preemption points:**
  - syscall return, after the syscall body, `inside_syscall` clear, trace exit
    and pending-signal delivery, before the pop/KPTI/sysret sequence
    (`crates/kernel/src/arch/x86_64/interrupt/syscall.rs:155-172`, `:209-295`;
    `crates/kernel/src/syscall/mod.rs:285-321`);
  - existing voluntary switches (block, yield, direct scheme handoff), with
    budget/accounting charged through the same path
    (`crates/kernel/src/sync/wait_condition.rs:134-138`,
    `crates/kernel/src/scheme/user.rs:295-309`,
    `crates/kernel/src/syscall/time.rs:57`, `:84`,
    `crates/kernel/src/syscall/process.rs:98`);
  - interrupt return to user mode, where no kernel lock is held; for an
    interrupt that interrupted kernel code, the ISR records `need_resched` or
    budget expiry and defers the switch to a kernel preemption point (an
    IRQ-return switch inside a proven leaf region may be added later, gated by
    a region depth counter);
  - mandatory bounded checkpoints inside long kernel work: usercopy chunks,
    page-table/physical mapping batches, page-fault correction loops, TLB
    shootdown wait/progress loops, allocator growth, scheme/ring copy and wait
    loops, async worker poll boundaries, and the idle loop;
  - `preempt_check` consumes `need_resched`/RT-budget-expired only when no
    lock/guard is held, releases local temporary state, calls the scheduler,
    then re-reads the deadline service before continuing.
- **Which paths must become preemptible:** syscall-return and worker poll paths
  first; usercopy/page-fault/mapping batches and allocator growth next;
  scheme-call wait loops and IRQ deferred work after the scheduler/IRQ split;
  TLB shootdown and IOMMU waits only after their lock/wait restructure. Boot,
  panic, early bring-up, NMI/exception recovery and the hard-IRQ entry-to-EOI
  prologue stay nonpreemptible and are measured as blocking terms. Other
  architectures (aarch64/riscv64) and the PIT fallback are not covered by this
  x86-64 contract until separately audited and declared.
- **A checkpoint is not a yield.** Yield/block forfeits or preserves budget per
  the RT rules; a preemption checkpoint records a policy event and charges the
  elapsed interval to the running owner/reservation. A long non-checkpointed
  poll or syscall cannot be made safe by adding a timer alone.

#### Lock-hold and blocking-term bounds

Provisional design budgets (to be replaced by baseline-derived numbers before
candidate tuning):

- any single interrupt-off or preemption-disabled section <=25 µs total;
- a single shared spin-lock hold <=10 µs, and the per-CPU run-queue lock
  <=5 µs on the declared reference profile, with no context-lock acquisition
  while the run-queue lock is held;
- hard-IRQ handler work (entry to EOI, excluding deferred wake) bounded and
  allocation-free; IRQ entry-to-handler and release/IRQ-to-dispatch <=100 µs
  for an admitted 1 ms workload;
- every checkpoint interval <=25 µs measured (or the region is split until it
  is), so `need_resched` cannot wait longer than the blocking term;
- every TLB/IOMMU wait bounded by the target's own audited IRQ-off section plus
  the declared IPI/dispatch overhead; a wait must not hold a lock that the
  target needs to make progress.

Rules:

- **No lock across blocking or input-sized work.** No `sync`/spin lock,
  run-queue lock, context lock or address-space lock is held across usercopy,
  page-fault blocking, allocator growth, scheme request, IOMMU wait, or a
  context switch; temporary locks are dropped after the page-table state is
  published and revalidated after the wait.
- **Local IRQ protection is separate from SMP locking.** Locks reachable from
  hard IRQ contexts (event/timeout/trace/serial/scheme IRQ queues) take an
  IRQ-saving guard (record/disable local IF and restore on drop); sleeping or
  blocking mutexes are forbidden in IRQ and preempt-disabled regions. The
  `L1`–`L6` order remains the SMP order; the IRQ/preemption guard is not a
  lock level and must not be used to skip ordering.
- **Priority inversion has a protocol.** Shared locks used by admitted RT work
  need a declared priority ceiling, priority inheritance or bandwidth
  inheritance (choose one protocol per lock class; do not mix). Locks without
  such a protocol, or operations that touch unbounded paths, are listed as
  unsupported for RT admission rather than given a weaker bound.
- **Per-CPU state is guarded structurally.** Replace raw `RefCell`/`Cell`
  borrows with typed per-CPU guards that disable local preemption (and IRQ
  where needed) or atomics; audit `current`/`sched` context guards, register
  and FPU state, `switch_result` ownership, and nested-interrupt assumptions
  before enabling IF. A schedule with a guard, lock or borrow held is a bug
  (panic in debug/test, counted diagnostic in release).
- **One-shot deadline service interaction.** The deadline service
  ([#485] core, open [#488] kernel slice) stays the single owner of the
  earliest per-CPU deadline. Today [#488] selects the earliest run-queue wake,
  time-scheme deadline, idle state and (for a busy CPU) the periodic three-tick
  fairness deadline, and programs the per-CPU LAPIC one-shot; its handler
  services due tickless fires and re-arms on local/remote wake. S4 changes the
  dispatch boundary, not the deadline selection:
  - the ISR records due events (`need_resched`, RT budget expired/replenish,
    fairness event) and rearms; it does not run policy selection, a context
    switch, event callbacks or allocation unless the interrupted frame is user
    mode (or a later-proven leaf region);
  - every `preempt_check`, block, wake, yield, budget throttle/replenish and
    switch calls `reconsider(next_deadline)` and arms the next RT/fairness
    event; a deadline that expires while interrupts are off stays due and is
    served at the first safe point, never discarded;
  - an admitted RT CPU must have a live budget-expiry event even when it is
    the sole runnable entity, and a kernel RT step must reach a checkpoint
    within the declared bound; if it cannot, the operation is not admitted (or
    runs in a best-effort context and is reported unsupported);
  - the periodic three-tick fairness event is a fallback for the periodic mode
    only; tickless/event-driven mode arms fairness only when a competitor or
    eligibility boundary exists. S4 must not add a periodic heartbeat to make
    checkpoints work.

#### Unsupported paths and profiles

Unsupported paths and profiles are declared, not downgraded silently: any CPU
without a validated one-shot backend, the PIT fallback, `kernel.profiling`
with `kernel.time.one_shot`, non-x86-64 architectures, unmeasured topology
classes (P/E/SMT/NUMA/cache), virtualization or firmware profiles without an
interference bound, syscalls that perform unbounded usercopy/fault/physmap/
IOMMU work, user-scheme round trips without an audited chain, and any path
that still holds a lock across a block or wait. These may run best effort;
they receive no real-time guarantee. A measured maximum is labelled measured;
a proven worst-case bound requires the per-profile blocking-term argument and
remains separate.

### Prioritized implementation plan

Each item is sized for one pull request and ordered so preemption is not
enabled before its invariants and IRQ handlers are safe. Host verification is
named where it can run without booting; timing and hardware evidence is
in-guest and is listed under the host-only limits below.

1. **S4.1 Baseline instrumentation and characterization (prerequisite).**
   Add separate counters and tracepoints for IRQ-disabled versus
   preemption-disabled depth, IRQ entry-to-handler, IRQ-to-reschedule,
   reschedule-to-first-instruction/poll, lock wait and hold, and long
   syscall/usercopy/fault/mapping/TLB/IOMMU/allocator/trace/IRQ-completion
   intervals; publish baseline distributions and maxima under saturation,
   interrupt storms, faults and concurrent kernel work on declared profiles.
   *Acceptance:* no behavior change when disabled; counter state machine and
   transitions pass host model tests; kernel lint/unsafe ratchet unchanged;
   baseline distributions and reference-profile maxima reported. *Verification:*
   host model tests plus target trace capture; timing is not verifiable in a
   host-only environment.
2. **S4.2 Typed lock, IRQ and preemption guards.** Introduce
   `IrqSaveGuard`/`PreemptGuard` and per-CPU borrow guards with nesting checks;
   classify every `sync` lock, raw spin lock, per-CPU `RefCell` and scheduler
   guard as IRQ-reachable, preempt-disabled or sleepable; replace the
   commented `is_preemptable` check with an enforced debug/test assertion and
   typed schedule precondition; document lock/guard ordering. *Acceptance:*
   guard nesting, underflow and "schedule with lock/guard held" tests pass in
   the host model; kernel lint/unsafe ratchet unchanged; no IF change yet.
   *Verification:* host unit/model tests and static audit; target boot
   regression.
3. **S4.3 Hard-IRQ split and deferred work.** Move timeout expiry delivery,
   IRQ-scheme wake fan-out (including the `SmallVec`/event-trigger path) and
   any other unbounded handler work to a scheduled context or bounded flag;
   capture the interrupt cause and EOI early; enforce no allocation, arbitrary
   destructor or context switch in hard IRQ. *Acceptance:* host fake-IRQ tests
   prove bounded handler body, ordering and wake coalescing; interrupt-storm
   and timeout/IRQ-wake target tests pass; maximum handler duration measured.
   *Verification:* host model tests plus in-guest storm measurement.
4. **S4.4 Checkpoint mechanism and syscall/worker safe points.** Add
   `need_resched`/RT-budget-expired flags, a per-CPU `preempt_check` and safe
   points at syscall return, blocking/yield/direct handoff, idle loop and async
   worker polls; open IF only in audited leaf regions with no guard held; add
   a forced-reschedule test hook. *Acceptance:* fake-clock tests cover flag
   set/clear/race, dispatch ordering and refusal with a guard or lock; forced
   rescheduling at each audited boundary in guest preserves #55/#57,
   CET/KPTI/register state and lock order; no periodic tick is added.
   *Verification:* host model tests plus in-guest forced-reschedule and
   lock-order regressions.
5. **S4.5 Bound usercopy, page-fault and mapping/physmap paths.** Chunk
   usercopy with bounded chunks and checkpoints; replace blocking
   `FmapBorrowed` fault handling with staged/pre-faulted preparation or an
   explicit non-RT fallback; cap eager mapping/physmap batches and checkpoint
   per batch; ensure no address-space lock is held across a shootdown or
   blocking wait; add fault-outcome tests. *Acceptance:* host tests cover
   chunk/limit arithmetic, rollback and `EFAULT`/OOM outcomes; target large
   copy/fork/fault/physmap benchmarks stay under the blocking-section budget
   and preserve failure semantics. *Verification:* host tests plus in-guest
   measurement.
6. **S4.6 Scheduler critical-section and lock-hold reduction.** Shrink
   run-queue/unblock/selection/steal/reweight sections; never acquire context
   locks or sleep while holding the run queue; split timer extraction/wake
   admission from selection; separate local IRQ guards from SMP locks; add a
   priority ceiling or inheritance hook only after its protocol is specified.
   *Acceptance:* host model tests cover queue invariants and population
   observations; compile-time lock order is preserved; target contended
   create/close/migration/steal stress shows lock waits and holds within
   budget. *Verification:* host tests plus in-guest measurement.
7. **S4.7 TLB shootdown and IOMMU wait restructure.** Make shootdown
   acknowledgement reachable at every preemptible point and IRQ-enabled
   region; bound wait loops by the target section budget and report stalls;
   release or revalidate address-space ownership before waiting and freeing;
   move IOMMU poll waits out of RT paths or bound them; test deferred-free
   correctness. *Acceptance:* host protocol tests cover deferred frees and
   ticket acknowledgement; multi-CPU shootdown and IOMMU unmap stress in guest
   meets the wait bound with no use-after-free. *Verification:* host tests plus
   in-guest multi-CPU and emulated-IOMMU measurement.
8. **S4.8 One-shot deadline/preemption integration with [#488].** Connect
   `need_resched`, RT budget expiry and fairness events to the #488 deadline
   selection and LAPIC one-shot handler; ISR only records and rearms;
   checkpoints and the deadline service reconsider on every transition; remove
   the periodic three-tick dependency in tickless mode; handle already-due,
   stale and early fire. *Acceptance:* fake-clock race tests (due versus arm,
   cancel, stale IRQ, idle suppress, rearm on wake) pass; guest one-shot
   selftest and tickless idle/no-deadline window pass; target RT budget expiry
   and remote-wake dispatch meet the declared dispatch budget. *Verification:*
   host fake-clock tests plus in-guest tickless/RT measurement.
9. **S4.9 RT lock protocol, preallocation and admission blocking terms.**
   Preallocate and prefault the RT working set; keep allocation, arbitrary
   destructors and unbounded callbacks out of RT execution and hard IRQ;
   choose and implement priority ceiling, priority inheritance or bandwidth
   inheritance for shared RT-accessed locks and scheme queues; reject RT
   admission for a path or profile above the declared blocking term, in
   cooperation with [#189] and [#491]. *Acceptance:* host tests cover
   ceiling/inheritance calculations and admission rejection; guest RT workload
   reports misses, lateness and blocking terms; unsupported paths are
   explicitly refused. *Verification:* host model tests plus in-guest RT
   measurement; a true worst-case bound still needs hardware evidence.
10. **S4.10 Reference-profile bound publication and [#188] acceptance
    evidence.** Publish baseline versus candidate distributions and maxima
    under saturation, interrupt storms, faults and concurrent kernel work for
    each admitted topology/core/memory profile; separate measured maxima from
    proven bounds; document firmware/SMI/NMI, virtualization, cache/memory/DMA
    and power-state exit limits and the unsupported list; add measured numbers
    to this section only when reproducible. *Acceptance:* reproducible
    commands/images/hardware profiles; no bound claimed from a host run; the
    [#188] acceptance criteria are checked against the published evidence.
    *Verification:* documentation checks plus guest and hardware runs
    (impossible in a host-only environment).

### What cannot be verified in a host-only environment

Host checks can verify formatting, book links, host unit/model tests and
compile-time lock/precedence checks. They cannot verify:

- actual IRQ-disabled/preemption-disabled section durations, IRQ
  entry-to-handler, IRQ-to-reschedule, reschedule-to-first-instruction/poll,
  lock wait and hold times, or maxima under saturation, interrupt/timer
  storms, page faults, concurrent kernel work or cross-CPU shootdowns;
- real firmware and platform interference (SMI/NMI, virtualization or CPU
  stealing, cache/memory/DMA contention, frequency and idle/power-state exit)
  or topology/SMT/NUMA/cache-class differences;
- target boot and regression behavior of forced rescheduling, CET/KPTI/register
  state, one-shot timer selftests, tickless idle windows, RT budget expiry and
  RT miss/lateness;
- IOMMU hardware invalidation completion and device/DMA latency, or hardware
  interrupt storms;
- any hard real-time claim, which additionally needs a schedulability proof
  and a measured or analysed platform-interference bound.

Those require an image build and guest or hardware runs (`make all`/`make qemu`
or the harness on declared profiles). A missing reference profile is reported
as unsupported rather than inferred from host tests.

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

### Scheme completion and cancellation ownership

The first host-testable [#182] slice is `ferric_sched_core::completion`:
`SchemeRequest` is an allocation-free, `no_std`, safe-Rust state machine for
one scheme request shared between the kernel owner and a scheme handler. Its
states are `Pending` (created, not dispatched), `Dispatched` (handed to a
handler, which may run or block), `CancelRequested` (cancellation requested
after dispatch, awaiting handler acknowledgement), `Completed`, `Cancelled` and
`Released`.

- **Kernel ownership while the handler is blocked.** `owns_resources()` is true
  in every state except `Released`. While the request is `Pending`,
  `Dispatched` or `CancelRequested`, `release()` returns
  `CompletionError::Outstanding`: the handler may still reference caller
  mappings, buffers or descriptors, and dropping a waiting future does not free
  them.
- **Cancellation before dispatch settles immediately.** A `Pending` request
  has no handler, so `cancel()` moves it to `Cancelled`. After dispatch,
  `cancel()` moves to `CancelRequested`; the handler observes
  `cancel_requested()` and then calls `acknowledge_cancel()` (or
  `handler_cancel()` when it aborts). Only then is `Cancelled` committed and
  release allowed.
- **One winner for completion/cancellation races.** Serialized transitions
  commit `Completed` or `Cancelled` exactly once; after that, contradictory or
  duplicate actions return typed `CompletionError` values (`AlreadyCompleted`,
  `AlreadyCancelled`, `CancelPending`, `AlreadyReleased`, and so on). A late
  reply cannot replace the winning outcome.
- **Release exactly once; outcome stays observable.** `release()` succeeds once
  from `Completed` or `Cancelled`, moves to `Released`, and rejects later
  attempts with `AlreadyReleased`; every mutation after release is likewise
  rejected. `outcome()` remains readable after release so a wake/resume path
  observes the terminal outcome without touching released resources. The handle
  is deliberately not `Clone` or `Copy`, so one value carries the release
  right.

Host tests cover every transition, both race orders, duplicate actions and an
acceptance test mirroring #182's exactly-once completion and late-reply
cleanup. The kernel binds the state machine to the blocked scheme call path in
`crates/kernel/src/scheme/completion.rs`: `BlockedCall` wraps a dispatched
`SchemeRequest` in the waiting-request state. `UserInner::call_inner`
dispatches the request when it enters the scheme queue and moves it to
`CancelRequested` on a signal or spurious wake; `UserInner::respond` settles a
handler reply as `Completed`, or acknowledges `CancelRequested` as `Cancelled`,
then releases ownership exactly once. A stale wake or late reply on a settled
or released request returns a typed error instead of re-arming the old owner,
so a retained or blocked handler keeps ownership until its reply. Host tests in
`crates/kernel/tests/scheme_completion.rs` cover the blocked-ownership,
cancellation-with-reply, single-release and stale-wake transitions. Future
waiters, ring completion and cancellation messages and nonblocking teardown
remain follow-up [#182] work; legacy blocking caller behaviour is unchanged.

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
                 +-- work done and queue empty --> INACTIVE (q, d preserved until d)
```

- **Wake/reset.** When the reservation has no unexpired cycle, becoming active
  from inactive (work arrives at or after `d` with no backlog) starts a fresh
  cycle: remaining budget `q = Q` and absolute deadline `d = release_time + D`
  (with `D = P` initially). A wake before `d` after the queue emptied resumes
  the preserved cycle with its remaining `q` and `d`, provided the preserved
  budget does not exceed the reservation density; when
  `q * P > Q * (d - now)` the cycle resets to `q = Q` and `d = now + P`, so a
  mostly-unused old cycle cannot run at a density above its reservation and
  delay another admitted reservation; any deficit repaid by the discarded
  cycle stays owed and the fresh cycle repays it again. The same density check applies when a
  blocked reservation resumes before `d`, so back-to-back jobs in one period
  share the same budget cap and cannot exceed Q per period P. A wake that
  finds the reservation already active with backlog does not reset Q or move d
  earlier; it joins the current cycle. This prevents wake/reset loops from
  minting budget.
- **Replenish.** At absolute deadline d the reservation's budget is restored
  to Q, less any carried overrun deficit, and the next deadline is `d + P`,
  without carrying over unused budget (unused-budget reclaim is deferred). If
  work is pending it stays/becomes eligible with positive budget; if none is
  pending it becomes inactive so a later wake starts a fresh cycle. A cycle
  that finished before `d` is suspended inactive with its remaining `q` and
  `d` preserved until `d`, then expires. Only one replenishment is pending at
  a time initially; missed replenishments are reported and healed at
  admission/accounting rather than queued forever.
- **Throttle.** When q reaches zero with work remaining, the reservation is
  removed from the eligible set and a one-shot budget-expiry event is armed at
  d even if it is the only runnable entity. It cannot run again until
  replenishment. The running owner is tracked separately from eligibility, so
  a single long nonpreemptible poll or a delayed switch-out after the
  budget-expiry interrupt is still charged and recorded as overrun until the
  task yields, blocks or finishes. Overrun execution is added to a carried
  deficit that later replenishments repay before granting budget again, so
  repeating an overrunning slice cannot keep receiving a full Q each period.
  Budget arithmetic uses checked/saturating types; invalid or overflowing
  Q/D/P is rejected at admission.
- **Yield.** An explicit yield consumes no extra budget, does not reset q and
  does not move d; the reservation requeues for the same deadline. Yielding in
  a loop cannot create budget.
- **Block/await.** Blocking or waiting on I/O ends the current execution slice
  but preserves the remaining q and d. A block recorded after measured
  execution exhausted the budget (the reservation is already throttled) is
  still accepted and clears pending work, so replenishment does not make the
  blocked reservation runnable until an explicit wake. A block from a running
  owner is accepted even when a deferred replenishment returned it to `Active`. An early I/O wake
  before d on such an exhausted cycle marks the reservation `Throttled` with
  pending work, so it is ineligible and `dispatch` reports `Throttled` until
  replenishment at d restores Q. Blocked time does not
  manufacture budget and returning from IPC does not replenish it. The
  unfinished job keeps its own original deadline while blocked, so a wake
  after that deadline reports the miss and lateness even though the server
  became inactive at replenishment. Only replenishment at d restores Q; becoming
  inactive at replenishment lets the next release start a new cycle, so repeated
  block/wake I/O cannot amplify budget.
- **Overrun/missed deadline.** Actual execution is charged through kernel
  entry/exit, context switches, direct IPC handoffs and async worker steps.
  Measured charges are settled in the cycles where they actually ran, split at
  every deadline boundary the interval crosses, including boundaries a tick
  serviced while the running owner was still unaccounted, so an execution ending exactly
  at d stays in the cycle ending at d and an on-time completion is not reported
  as a miss. Overrun beyond Q is recorded, added to the carried deficit repaid
  by later replenishments and throttled; excess load is refused or throttled
  rather than silently violating another reservation. Deadline misses and
  maximum lateness are sampled against the unfinished job's original deadline,
  kept separately from the server replenishment deadline, so replenishment
  does not erase a late job's lateness and a delayed replenishment event
  reports dispatch delay from the reservation's continuous eligibility start
  (or the first due boundary with positive remaining budget after deficit
  repayment for a throttled reservation), not from an earlier still-throttled
  boundary or the last skipped boundary.

### Admission and limits

- Per-CPU initial ceiling: `sum(Q/P) <= 0.80`, leaving explicit allowance for
  kernel/IRQ interference and best-effort work. The ceiling is not a
  schedulability proof: the declared blocking term (IRQ/preemption-off, lock
  wait, dispatch/first-poll latency for the selected core class/profile) and
  execution overhead tighten admission where required. A minimum best-effort
  share is reserved; best-effort runs whenever no admitted RT reservation is
  eligible and RT throttling cannot consume the reserved share.
- Reject unsupported constrained deadlines, invalid/overflowing values,
  duplicate/conflicting ownership and oversubscription with typed errors. The
  ceiling comparison is exact with arbitrary-precision integer arithmetic, so
  ordinary pairwise-coprime periods do not overflow an intermediate
  denominator. Do not copy permissive oversubscription into a guaranteed path.
  Admission-table mutation exposes only state-machine events and read
  accessors, so changing parameters or ownership requires remove and re-admit
  against the ceiling.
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

### Host-testable propagation model

The first host-testable [#190] slice lives in `ferric_sched_core::propagation`
(behind the crate's `alloc` feature, alongside `ferric_sched_core::reservation`).
It provides a `no_std`, safe-Rust accounting and authority model without kernel
wiring:

- **Unforgeable request context.** `ReservationContext` carries the owning
  `ReservationId`, registered `OwnerId` and admitted `ReservationProfile`
  independently of the worker's `AmbientContext`. It has no public constructor
  and is neither `Clone` nor `Copy`; `PropagationTracker::acquire` and
  `acquire_nested` mint it only after checking `CpuAdmissions` so unadmitted,
  revoked or stale admissions are rejected with typed `PropagationError` values.
- **Multi-hop charge attribution.** `enter_hop`, `return_hop` and `charge`
  accumulate measured execution in `HopAccounting` across `Caller`,
  `KernelWorker`, `Scheme` and `DownstreamDriver` hops and attribute every
  charge directly to the owning admitted CBS `Reservation`.
- **Exactly-once settlement and late replies.** `settle`, `complete_reply` and
  `deliver_reply` (via a move-only `ReplyToken`) settle a request exactly once
  for `Completed`, `Cancelled`, `TimedOut` or `ServerDied`, restoring the
  ambient worker context without replenishing the reservation. Late replies
  after settlement return `PropagationError::LateReply` without charging or
  replenishing, including after bounded settled-history eviction
  (`MAX_SETTLED_HISTORY`) via monotonic request identifiers.
- **Serial same-owner nesting and fail-closed concurrency.** Nested calls by
  the same `(ReservationId, OwnerId)` on the pinned CPU are allowed serially up
  to `MAX_NESTING_DEPTH` against the same budget; different-owner nested
  acquires return `NestedOwnerMismatch`. Concurrent consumption is rejected
  fail-closed: cross-CPU operations return `CrossCpuNotAllowed`, and a second
  concurrent acquire on the pinned CPU while the reservation is held returns
  `AlreadyHeld`. Replenishment (`replenish`) delegates to `ReservationHandle::tick`
  only for the reservation's registered `OwnerId` and rejects non-owners with
  `NotReservationOwner`.

**Limits:** this module models the authority, hop-accounting, nesting,
exclusivity and settlement invariants on the host only. Kernel wiring for RT
async executor lanes, scheme request donation, serving-thread selection,
user-scheme ABI changes and in-guest latency validation remain follow-up
[#190] work.

### Host-testable priority and bandwidth inheritance model

The next host-testable [#190] slice lives in `ferric_sched_core::inherit`
(behind the crate's `alloc` feature, alongside `reservation` and `propagation`,
reusing `OwnerId`, `AmbientContext`, `CpuAdmissions` and `ReservationHandle`).
It models priority and bandwidth inheritance for RT-accessed locks and scheme
request queues on the host without touching kernel locks or scheme paths:

- **Explicit serving-owner registry.** `InheritanceRegistry` registers each
  serving thread by `OwnerId` with its pinned `LogicalCpuId` and pre-donation
  `AmbientContext` (`BestEffort` or an admitted `Reservation(ReservationId)`).
  Every `donate` call names the exact `serving_owner: OwnerId` and `WaitTarget`
  (`WaitTarget::Lock` or `WaitTarget::SchemeQueue`), boosting only the actual
  serving thread rather than an unrelated worker pool.
- **Bounded transitive donation and deterministic multi-donor resolution.**
  Transitive wait chains (`A -> B -> C`) propagate reservations up to the
  configured `InheritanceLimits` (`1..=MAX_DONATION_DEPTH` hops and
  `1..=MAX_DONORS_PER_OWNER` direct concurrent donors per owner, with a hard
  cap of `MAX_ACTIVE_DONATIONS` simultaneous edges) while rejecting
  self-donations and wait-for cycles (`CycleDetected`). Multiple competing
  donors (plus the serving owner's own ambient reservation, if any) resolve
  deterministically by the strict total key
  `(eligibility_tier, absolute_deadline, relative_deadline, reservation_id)`:
  eligible (`Active`/`Running` with budget) beats blocked-with-budget, which
  beats `Throttled`, which beats `Inactive`; within a tier, earliest absolute
  replenishment deadline wins, then shorter relative deadline `D`, then lowest
  `ReservationId`. A lower-urgency waiter never demotes a higher-urgency
  ambient reservation, and throttling falls back to the next eligible donor.
- **Exactly-once restoration without leaks.** `restore` (consuming a move-only,
  non-`Clone` `DonationToken` by reference), `release_target` (releasing all
  waiters for one lock or scheme queue without touching other targets held by
  the same server) and `owner_died` (tearing down every incoming and outgoing
  donation involving a deceased owner) restore each donation exactly once for
  `Released`, `Cancelled`, `TimedOut` or `OwnerDied`, returning every surviving
  owner to its next donor or pre-donation `AmbientContext`. Restored donations
  are recorded in a bounded cache (`MAX_RESTORED_HISTORY`) plus monotonic
  `DonationId` bounds so double-restores permanently return
  `InheritanceError::AlreadyRestored` without corrupting owner state.
- **Fail-closed concurrency and single-charge accounting.** Each reservation
  has at most one registered ambient owner and is pinned to one CPU; each owner
  has at most one outgoing wait edge, and blocked owners cannot charge
  execution (`OwnerBlocked`). Cross-CPU operations return
  `CrossCpuNotAllowed`, concurrent fan-out donations return
  `WaiterAlreadyBlocked`, and `charge_owner` debits the single winning
  reservation once through `ReservationHandle::account` without double-charging
  across transitive hops.

**Limits:** this module models the serving-owner registry, bounded transitive
donation, deterministic multi-donor resolution, fail-closed concurrency and
exactly-once restoration invariants on the host only. Wiring it into kernel
locks, scheme queues, context switching, user-scheme ABIs and in-guest
priority-inversion benchmarks remains follow-up [#190] work.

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
| `kernel.time.one_shot` (existing) | `time_one_shot` | off | Continuous clocksource, calibrated TSC and per-CPU one-shot hardware with boot selftests; cannot combine with `kernel.profiling` yet |
| `kernel.time.tickless_idle` (new) | `time_tickless_idle` | off | Bounded tickless-idle slice on x86-64 (requires `kernel.time.one_shot`): selects the next deadline from `sched-core` with far-future projection to a bounded checkpoint, arms the per-CPU LAPIC one-shot, suppresses the periodic scheduler tick on idle CPUs, uses the one-shot fairness deadline as the single busy-preemption owner and re-arms on wake; the periodic PIT remains the default and fallback, with PIT silencing, unified deadline wakeups and in-guest validation still pending |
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
  death. The CBS reservation state machine, per-CPU `sum(Q/P) <= 0.80`
  admission and service-claim accounting are host-tested in
  `crates/sched-core/src/reservation.rs`.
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
[#180]: https://github.com/rexlunae/ferric-oxide/issues/180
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
[#485]: https://github.com/rexlunae/ferric-oxide/pull/485
[#488]: https://github.com/rexlunae/ferric-oxide/pull/488
[#491]: https://github.com/rexlunae/ferric-oxide/pull/491
[#501]: https://github.com/rexlunae/ferric-oxide/pull/501
[Intel SDM]: https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
[FreeBSD eventtimer documentation]: https://man.freebsd.org/cgi/man.cgi?query=eventtimers&sektion=4
[CBS paper]: https://retis.santannapisa.it/~giorgio/paps/2004/rtsj04-cbs.pdf
[Linux `sched-deadline` documentation]: https://docs.kernel.org/scheduler/sched-deadline.html
[Fuchsia scheduler design]: https://fuchsia.dev/fuchsia-src/concepts/kernel/kernel_scheduling
[Zephyr timer-driver contracts]: https://docs.zephyrproject.org/latest/kernel/services/timing/system_timer_drivers.html
[seL4 MCS scheduling-context donation]: https://docs.sel4.systems/Tutorials/mcs.html
[QNX message priority inheritance]: https://www.qnx.com/developers/docs/8.0/com.qnx.doc.neutrino.sys_arch/topic/ipc_Priority_inheritance_messages.html
[bandwidth-inheritance research]: https://retis.santannapisa.it/~lipari/papers/lipari_lamastra_abeni_bwi.pdf
