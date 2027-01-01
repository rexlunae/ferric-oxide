# Scheduling

The kernel uses measured-time accounting from the host-tested `crates/sched-core`
crate: its accounting primitives are allocation-free, while the host-testable
run-queue model behind the crate's optional `alloc` feature uses `alloc` for
ordered maps. Runnable selection and architecture switching remain in
`crates/kernel/src/context/switch.rs`.

## The current scheduler: EEVDF

The kernel uses EEVDF, *earliest eligible virtual deadline first*, the same
family of algorithm Linux adopted in 6.6. Each runnable context (thread)
carries:

- a **weight**, taken from its priority through a table of 40 nice levels
  (`Weight::for_priority`, each step about 1.25 times the next);
- a **virtual time**, which advances as the context runs, more slowly for
  heavier weights;
- a **virtual deadline**, its virtual time plus its time slice divided by its
  weight.

The scheduler picks the eligible runnable context with the earliest virtual
deadline. `FairState` charges measured monotonic execution time, including the
last interval before a context blocks. Its remaining slice is real time;
weighted virtual time and deadlines use saturating `u128` arithmetic. Division
residue survives successive observations at the same weight, so short intervals
do not disappear through rounding. A waking context starts no earlier than the
run queue's virtual clock, so sleeping does not build up credit.

Every switch has an explicit reason. Only the `sched_yield` syscall forfeits
unused service; short wake, timer and blocking intervals do not count as voluntary
yields. Direct scheme execution consumes the original client's timeslice, and an
explicit yield on a borrowed slice goes through owner selection. CPU migration
preserves virtual lag and remaining real service.

The requested base slice is **20.25 ms**, independent of interrupt cadence. The
periodic path still calls `switch::tick` and reconsiders scheduling after three
timer interrupts. The x86 PIT interval is about **4.06 ms** (`pit::RATE`), not the
former accounting constant's 2.25 ms. One-shot hardware is optional and not the
default scheduler event source; the bounded `kernel.time.tickless_idle` slice
below arms it from `sched-core` deadlines and suppresses the periodic scheduler
tick on idle CPUs while the periodic path stays the default and fallback. These
intervals are not dispatch bounds: kernel interrupt masking and preemption
remain part of the Phase S audit.

`FairClock` charges each non-idle interval against the runnable population that
preceded incoming wakes and blocked-owner removal. The clock owns a separate
monotonic observation timestamp under the run-queue lock. Local weight changes
and remote steals settle the preceding population first; both queues observe one
migration timestamp before weight moves. This never resets the running owner's
separate elapsed execution charge. Idle queues do not charge virtual service,
even if contended work remains queued. A stolen context contributes
to the destination's active weight even when it is selected immediately, without
being inserted into that CPU's runnable tree. The host-testable `runqueue` model
implements coordinated live reweight events: the clock settles the preceding
interval at the old aggregate weight, the entity's weighted runtime and remaining
slice (and so its signed lag `runtime - clock.time()`) are preserved, the virtual
deadline is recomputed from the new weight, and queued order is restored; a
running entity stays running, the same weight is a no-op, and an unknown or
removed entity returns a typed error.

Kernel priority writes use that live reweight path. The proc scheme's
`proc:<id>/attrs` priority write clamps to `0..=39` and maps through
`Weight::for_priority` before `context/switch.rs` applies it while the target
context is write-locked. A queued context is removed from its old run-queue key,
reweighted, and reinserted under the new key with the owning CPU's queue-length
and aggregate-weight atomics updated; a running context charges its unaccounted
owner execution at the old weight before recomputing its deadline at the new
weight, so earlier service is never repriced, and updates the owning CPU's
aggregate weight; a blocked context keeps the new weight for its next
activation. The clock settles the preceding interval at the old aggregate
weight before installing the new one, preserving virtual lag. The reweight
timestamp is sampled inside the owning run-queue critical section, after its
lock is held, so an intervening clock observation cannot backdate the weight
change; the running owner's accounting timestamp is tracked separately from
periodic scheduling and CPU statistics. That accounting boundary is monotonic:
a scheduling pass whose sampled time predates a live reweight's charge charges
zero additional service and keeps the later boundary, and the incoming owner
starts its accounting at the boundary actually charged. The owning queue is
taken one at a time—never while another queue is held—and the context's
`cpu_id` is tried first, with the other CPUs searched for a queue that still
holds the context's key after work stealing. The pure clamp, placement,
queue-key and reweight decisions live in `context/reweight.rs` and are covered
by the kernel host
tests; native fairness and SMP timing remain
[#187](https://github.com/rexlunae/ferric-oxide/issues/187) integration work.

### Run queues and CPUs

Each CPU has its own run queue. A context that wakes up goes back to the CPU it
last ran on, or to another CPU its affinity allows. A CPU whose queue is empty
steals up to two contexts from a CPU with at least two more queued than it.
Periodic balancing between busy CPUs exists in the code but is disabled,
because it caused a livelock in WebKit.

### Direct switches

When a process makes a request to a user-space scheme, the kernel can switch
straight to the scheme's daemon, and back to the caller when the daemon
replies, without going through the run queue. Timed waits keep their deadlines
across these switches (the per-CPU context-timer registry in `context/switch.rs`),
so a blocked scheme handler still wakes on time.

## Topology and capacity model

The host-tested `topology` module in `crates/sched-core` (behind the crate's
`alloc` feature) defines the vendor-neutral local model that topology-aware
placement will use. A `TopologySnapshot` is an immutable record stamped with a
`TopologyEpoch`: it maps each `LogicalCpuId` to its physical core, package,
optional die and cluster, cache instances with a level and id, its SMT sibling
set, and a descriptive `CoreClass` (`Performance`, `Efficiency`, `Unknown` or a
vendor/firmware `Other` code). Separately, it holds NUMA proximity domains with
a dense symmetric distance matrix, devices, and typed CPU/memory/device affinity
edges. Lookups and package, node, core-class and sibling iteration allocate
nothing after the snapshot is built.

The relations stay independent: a NUMA node is not a socket, LLC, core class or
contiguous CPU-id range. Nodes may span non-contiguous logical CPUs, and one
package may contain several nodes. `TopologyBuilder::build` validates a
description and returns typed `TopologyError` values instead of panicking. It
rejects an empty CPU set, duplicate CPU/cache/node/device ids, a CPU without a
package or node, unknown CPU/node/cache/device references, self-referential or
non-reciprocal SMT siblings, SMT sibling lists that disagree with physical-core
membership, a physical core split across packages, and a distance matrix that
is not square, symmetric or sized to the declared nodes. Physical core ids are
machine-wide, and the snapshot sorts and de-duplicates its records, including
repeated affinity edges, for deterministic diagnostics and tests.

Host tests cover single-socket SMT2, Intel hybrid P-core/E-core, AMD multi-CCX
with two NUMA nodes, ARM big.LITTLE, non-contiguous NUMA membership, a socket
containing two NUMA nodes, more than two core classes, and every validation
error. The model is not yet wired into the kernel scheduler; discovery from
CPUID/ACPI and kernel placement wiring remain Phase S work
([#191](https://github.com/rexlunae/ferric-oxide/issues/191),
[#192](https://github.com/rexlunae/ferric-oxide/issues/192)).

### Placement policy and steal domains

The host-tested `placement` module (also behind `alloc`) turns a
`TopologySnapshot` into a placement decision and steal domains. It is stateless:
the inputs are the snapshot, a `PlacementRequest` and caller-supplied `CpuLoad`
run-queue occupancy, with no global scheduler state.

- **Hard constraints.** The request carries a task identity
  (`PlacementTaskId`), an optional allowed-CPU `CpuAffinity` set, an optional
  required NUMA node, an optional preferred NUMA node, an `SmtPolicy`
  (`AvoidSiblings` or `Allow`) and an optional latency-sensitive flag. Unknown
  CPU ids, unknown NUMA nodes, duplicate load entries, an empty affinity set and
  constraints that leave no candidate return typed `PlacementError` values
  instead of panicking.
- **Scoring.** Eligible CPUs get a signed, higher-is-better score with a
  `PlacementScore` breakdown recorded on `PlacementDecision`: core-class
  capacity (`Performance` 4, `Other` 3, `Unknown` 2, `Efficiency` 1, scaled by
  1000), SMT busy-sibling contention under `AvoidSiblings` (`-600` per busy
  sibling), shared-cache contention (`-100` per busy sharer per shared cache
  record), NUMA locality (`+500` on the locality node, or `-50` per distance
  unit from the snapshot matrix; node identity equality is the documented
  fallback when a distance is unavailable), capacity-normalized run-queue
  occupancy (`-150 * runnable * 4 / capacity_weight`), and extra latency
  contention penalties (`-400` per busy sibling, `-50` per busy cache sharer).
  Ties resolve to the lowest `LogicalCpuId`. The required node takes precedence
  over a preferred node as the locality target.
- **Steal domains.** `steal_domains` groups CPUs by NUMA node and shared
  last-level cache; CPUs without cache data group at NUMA-node granularity, and
  SMT siblings always stay in the same domain under the lowest-numbered
  sibling's node and cache key. `steal_domain` returns the domain containing one
  CPU. Domains are sorted by their lowest CPU id.
- **Current limits.** The policy is host-tested only and not wired into the
  kernel scheduler; topology discovery, kernel placement, migration hysteresis,
  measured wake/idle costs, device affinity and the `kernel.sched.placement`
  feature option remain follow-up work ([#191], [#192]).

### Watching the scheduler

With [kernel tracing](./ferric-tracing.md) enabled, the `sched.switch`,
`sched.context_*` and `sched.futex_*` tracepoints record every switch, context
lifecycle event and futex wait and wake, and `ferric-trace` can turn a capture
into a Perfetto timeline.

## Clock and one-shot deadline core

The portable half of Phase S timekeeping lives in `crates/sched-core/src/clock.rs`
and is host-tested without hardware. `ClockSource` exposes a continuous
monotonic `now()` in nanoseconds, and `ClockEvent` is the per-CPU absolute
one-shot timer with `arm_absolute(deadline)`, `disarm()`, `armed_deadline()`
and `arm_fired()`. An arm that finds its deadline already due clears the armed
deadline and reports `arm_fired()`, so the tickless plan treats it as an
immediate fire instead of an armed hardware timer. Neither trait depends on the
kernel or a timer backend.

`deadline_action(now, next_deadline)` computes the timer action from the
scheduler's earliest pending deadline:

- no pending deadline disarms the event;
- a future deadline arms at that exact absolute value;
- a deadline equal to or before `now` fires immediately instead of programming
  a stale timer.

Comparisons use the wrapping signed distance `deadline - now`, so deadlines up
to `i64::MAX` nanoseconds ahead remain exact across the `u64` counter boundary,
while a deadline in the far half-range is conservatively treated as due rather
than armed as a far-future or wrapped timer; no arithmetic panics.
`earliest_deadline` orders several pending deadlines the same way, and
`program_next_deadline` applies the action while skipping redundant writes and
disarming on immediate fire. `clock::test_support` provides allocation-free
`FakeClock` and `FakeClockEvent` doubles.

The kernel consumes this through the bounded tickless-idle slice behind
`kernel.time.tickless_idle` (off by default; x86-64 and requires
`kernel.time.one_shot`). The pure deadline selection lives in
`crates/kernel/src/context/tickless.rs`: given monotonic `now`, the earliest
pending run-queue wake deadline, active time-scheme timer deadline and the CPU's
idle state, it selects the next deadline (adding a fairness preemption deadline
matching the periodic three-tick cadence on a busy CPU) and returns the
`sched-core` timer action. Source deadlines beyond `sched-core`'s future
half-range (or above `u64`) are projected to a bounded future checkpoint for
arming, while the queues keep their original expiry timestamps, so a far-future
timer still sleeps instead of reporting an immediate fire. `context/tickless_kernel.rs`
supplies the continuous monotonic clock as a `ClockSource`, the per-CPU local
APIC one-shot timer as a `ClockEvent`, and programs the timer with
`program_next_deadline`. An idle CPU with no deadline disarms its one-shot timer
and suppresses its periodic scheduler tick; a wake clears the suppression and
the next scheduling refresh or idle exit re-arms the one-shot with a timestamp
sampled outside the switch guards. When tickless operation is active with a
one-shot backend, the one-shot fairness deadline is the single busy-preemption
owner and the periodic tick only refreshes it; a due armed event is preserved
until its interrupt or scheduling pass consumes it. Rearming reads only the
timeout queue heads under the registry lock. A due deadline is served
synchronously with the scheduling and signal pass before the plan is refreshed,
and a tickless timer interrupt delivers timeouts, reconsiders scheduling, runs
the signal pass and re-arms. Its local APIC timer handler uses the full
`interrupt_stack!` frame, so Linux signal delivery copies and restores the
complete `InterruptStack`; the signal pass runs when the preempted context
resumes on its own frame, before it returns to user space.

The periodic PIT path remains the default and the fallback when the option is
off. This slice does not yet silence the PIT interrupt or its broadcast, remove
time-scheme delivery from the BSP's periodic handler, provide a unified deadline
registration that wakes an idle CPU for a newly registered timer, or convert the
ARM generic timer and riscv64 timer. The shared deadline service, event-driven
busy scheduling, safe preemption and in-guest QEMU validation of the tickless
path remain [#186](https://github.com/rexlunae/ferric-oxide/issues/186) and
[#187](https://github.com/rexlunae/ferric-oxide/issues/187) work.

## Planned: tickless, asynchronous and real-time scheduling

Issue [#177](https://github.com/rexlunae/ferric-oxide/issues/177) proposes the
remaining migration; the scheduler and async runtime architecture is specified
in [Tickless scheduler, real-time reservations and topology: design](./ferric-scheduler.md)
and [Kernel async executor design](./ferric-async.md). Measured accounting is
active; the continuous-clock and one-shot hardware groundwork, ordered
time-scheme queue and portable executor core also exist. Context waits and time-scheme/async timers still lack unified
rearming, and the executor is not bound to kernel workers. The remaining plan
has these parts, each tracked in its own issue:

- **Tickless operation.** The bounded `kernel.time.tickless_idle` slice arms
  per-CPU one-shot timers from `sched-core` deadlines and suppresses the
  periodic scheduler tick on idle CPUs; completing event-driven busy
  preemption, PIT silencing and unified deadline registration remains (#186,
  #187).
- **An asynchronous kernel core.** A host-testable `no_std` executor, bound
  to the tickless scheduler, so scheme requests and `kernel.ring` operations can
  complete without holding a blocked kernel stack per request (#180 to #183).
- **Real-time reservations.** Bounded kernel preemption, interrupt and lock
  latency first (#188), then admitted per-CPU deadline reservations, so a
  real-time task gets a guaranteed share of a CPU and cannot exceed it (#189),
  carried through async work and scheme IPC (#190).
- **Topology-aware placement.** Placement that knows about SMT siblings,
  NUMA nodes and core classes such as performance and efficiency cores (#191,
  #192). The host-tested topology model and placement policy exist; discovery
  and kernel wiring remain.
- **Measurement first.** An architecture document (#178), baseline benchmarks
  (#179), fault-injection tests (#184), and a benchmark-based decision on
  rolling each part out (#185).

[Roadmap](./ferric-roadmap.md) has the wider context.

## Further reading

- [Scheduling algorithms on the OSDev wiki](https://wiki.osdev.org/Scheduling_Algorithms)
- [EEVDF in the Linux kernel documentation](https://docs.kernel.org/scheduler/sched-eevdf.html)
