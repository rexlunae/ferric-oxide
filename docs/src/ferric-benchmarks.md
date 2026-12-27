# Baseline benchmarks

This chapter defines the reproducible baseline benchmark protocol for Phase S
(timers, tickless scheduling and kernel async; issues
[#177](https://github.com/rexlunae/ferric-oxide/issues/177) and
[#179](https://github.com/rexlunae/ferric-oxide/issues/179)). It freezes the
metrics, scenarios, measurement procedure and success thresholds used to decide
whether a scheduler or ring change is an improvement, before candidate tuning
starts. It does not add a second benchmark harness: the existing
[`ferric-harness`](ferric-harness.md), the
[scheduler and timer baseline](ferric-tracing.md#scheduler-and-timer-baseline),
the [`ferric-trace`](ferric-tracing.md) analysis commands, the
[disk benchmark](ferric-io.md#disk-benchmark-ferric-iobench) and the
[process and IPC benchmarks](ferric-testing.md#process-and-ipc-benchmarks) are
the instruments. This page says which records to collect, how to pair runs and
what counts as passing.

## Reference profile

The initial profile is a single-host QEMU/KVM profile, not a hardware claim.
Absolute numbers from QEMU/KVM say little about real hardware; its run-to-run
noise is several percent, so gates use paired boots and report the pairs. A
result from another host CPU, accelerator, QEMU version or guest shape is a
different profile and must record its own reference run.

| Item | Initial x86-64 QEMU profile |
| --- | --- |
| Host | Linux x86-64 with read-write `/dev/kvm`; KVM is mandatory (`--accel kvm`, the harness default when available). `tcg` runs are functional checks only. Record the host CPU model, kernel release, QEMU version and checkout commit from `report.json`'s `environment`. |
| Machine | The harness q35 profile: NVMe root (`snapshot=on`), `--display none`, user network with its private TFTP root, no extra disks, no background host work. |
| Guest | `--smp 4`, `--mem 2048` unless a scenario names another shape (the 1-vCPU periodic baseline is recorded separately). |
| Image | Fresh `config/ferric-sched-bench.toml` or `config/ferric-perf.toml` image built from the pinned commit with explicit feature options; the same catalog settings for both sides of a pair, except the option under test. |
| Tracing | Throughput and application latency use the normal kernel (`--mode normal` with `kernel.trace` off; `config/ferric-perf.toml` has no tracing feature). The `ferric-sched-bench` guest script gates every window on `/scheme/kernel.trace`, so it runs with `--mode trace` on the trace-mode kernel (`kernel.trace_mode = true`), which includes `sched.switch`, `sched.wake_run`, the timer events and host-visible rings; see [Trace mode](ferric-tracing.md#trace-mode). Scheduler counters and wake-to-run latency use the same trace-mode run. Never compare a trace-mode run against a normal-mode run. |

The baseline image and its host check already exist:

```sh
cargo run -p ferric-config -- set \
    image.config=ferric-sched-bench \
    kernel.rings=true \
    kernel.time.one_shot=false \
    kernel.trace_mode=true \
    bootloader.fw_cfg_env=true
cargo xtask --arch x86_64 build
```

`kernel.trace_mode=true` leaves the normal kernel without tracing and adds the
trace-mode kernel, which always includes `kernel.trace` and `kernel.trace_sched`
(and `kernel.trace_host`). The `ferric-sched-bench` image's guest script needs
that trace-mode kernel (`--mode trace`) for `/scheme/kernel.trace`,
`ferric-ring-test --scale` and the `FERRIC_BENCH ring-scale` lines; the normal
image keeps `kernel.rings=true` for the ring jobs, and `image.config=ferric-perf`
selects the process/IPC jobs without requiring any tracing feature. A candidate
tickless configuration adds `kernel.time.one_shot=true` (once scheduling uses
the one-shot timer; until then the option only adds the boot selftest and clock
selection). Record the full `ferric.toml` or the generated feature list with the
run; `build/` and `ferric.toml` are not committed.

## Baseline metrics

Collect these metrics for every profile and scenario. The harness report's
`metrics` flattening turns structured values into stable names for paired
comparison ([Measurement and A/B](ferric-harness.md#measurement-and-ab)).

| Metric | Definition | Where it comes from |
| --- | --- | --- |
| Throughput | Work completed per second for a fixed workload: MiB/s (`mib_s`) or IOPS (`iops`). Jobs: `perf-pipe-throughput`, `perf-write-null`, `perf-mmap-map`/`mmap-touch`, `iobench-randread-4k-qd1` and `-qd32`, and the ring-versus-syscall timings. | `FERRIC_BENCH perf-*` lines (`mib_s`, `iops`, `bytes`), `FERRIC_BENCH iobench-*` lines (`iops`, `mib_s`), `ferric-ring-test` lines in the serial log; harness metrics `bench.<series>.mib_s` / `.iops`. |
| Application latency percentiles | Per-operation latency distributions in nanoseconds: p50 (median), p90 and p99. | `FERRIC_BENCH perf-*` gives `median_ns` (p50), `p99_ns`, `min_ns`, `mean_ns`, `max_ns`; `iobench-*` gives `lat_p50_ns`, `lat_p99_ns`, `lat_p999_ns`; `ring-scale` gives `wake_ns_p50`, `wake_ns_p99`, `wake_ns_p999`; `ferric-trace latency` gives `p50_ns`, `p90_ns`, `p99_ns` for system calls, scheme requests, `wake_run` and interrupts. |
| Scheduler wake-to-run latency | Cumulative time from `unblock` making a blocked context runnable to the context running, in nanoseconds: p50, p90, p99. | Trace-mode `sched.wake_run` records, summarized by `ferric-harness` into `scheduler.wake_p50_ns`, `scheduler.wake_p90_ns`, `scheduler.wake_p99_ns` (`report.json`'s `scheduler.wake_latency`), or `ferric-trace latency ... wake_run`. |
| Context switches | Count of `sched.switch` records over a run or a guest capture window. Normalize comparisons to the same completed work or the same fixed window (the baseline windows are 10 s; `report.json` records the whole capture interval). Also record `/scheme/sys/stat`'s cumulative `context_switches` and `/scheme/sys/tlb`'s per-CPU `context_switches` when a non-trace count is needed. | Trace-mode harness `scheduler.context_switches` (report and table metric), `counts sched.switch` in guest captures, `/scheme/sys/stat`, `/scheme/sys/tlb`. |
| Timer activity | Periodic timer interrupts and broadcasts per window: `sched.tick` on the PIT owner and `sched.ipi_pit` on every other CPU, with gap jitter; plus `sched.timer_fire` lateness when `kernel.time.one_shot` is on. | `ferric-trace counts ... --gap sched.tick --gap sched.ipi_pit`, checked by `scripts/ferric-ci/check-sched-bench-log.sh`. |
| Memory | Guest memory attributable to the workload: system `used_frames`/`free_frames` from `/scheme/memory`'s `statvfs`, per-context `memory` (private, shared, kernel) from `/scheme/sys/context` or `/scheme/sys/proc`, and specifically the execution-overhead memory of the waiting-ring workers at 1, 16, 64 and 256 rings. Record the values as raw bytes and as a ratio to the matching baseline. | Guest snapshots captured around the workload in the serial log. The harness does not yet parse guest memory into `report.json`; record the raw snapshot with the run until a structured marker exists (see [Known gaps](#known-gaps)). |

Throughout, a "frozen gate" is on the median of paired percentage differences,
not on a single boot's value. A percentile reported by the fio-layout
`ferric_iobench::latency::Histogram` (used by `ferric-trace`, `ferric-perf`,
`ferric-iobench` and the harness scheduler summary) is the middle of the bucket
holding the nearest-rank sample, within 1/64 of the true value; the minimum,
maximum and mean are exact.

## Scenarios

Each candidate is measured against the frozen baseline image (`A`) and the
candidate image (`B`) on the same profile. The scenarios below are the Phase S
matrix; a scenario that needs a feature not implemented yet is recorded as a
blocked gate, never skipped silently.

### Periodic baseline and tickless scheduling

The recurring tickless scenario is the four-window
[scheduler baseline](ferric-tracing.md#scheduler-and-timer-baseline) image
(`config/ferric-sched-bench.toml`):

1. `idle`: 10 s with no runnable user workload.
2. `burn`: `ferric-sched-burn --seconds 10`, one CPU-bound best-effort context.
3. `ring-scale`: `ferric-ring-test --scale N --quiet-seconds 8` for N in
   1, 16, 64 and 256; each ring has one pending asynchronous read and the
   window covers setup, the quiet hold and the wake of every ring.
4. `bench`: `ferric-ring-test`, `ferric-trace-bench` and `ferric-iobench` with
   tracing on.

Periodic (`kernel.time.one_shot=false`) is the frozen `A` baseline and stays in
the matrix for comparison. The tickless candidate sets
`kernel.time.one_shot=true` and, when the event-driven scheduler lands, the
same scenario is evaluated with the periodic PIT no longer driving scheduling.
The 1-vCPU (`BOOT_SMP=1` or harness `--smp 1`) and 4-vCPU boots are separate
rows of the reference report; a 4-vCPU result does not stand in for the 1-vCPU
one.

Windowed results come from the guest's `ferric-trace capture` directories and
the `counts`/`FERRIC_BENCH` lines validated by
`scripts/ferric-ci/check-sched-bench-log.sh`. Both those guest windows and the
host-captured whole-run scheduler metrics come from a harness trace-mode run
(`--mode trace`) of the `ferric-sched-bench` image and its `report.json`; a
harness scenario can wrap a single workload with `trace-start` and `trace-stop`
to bound its capture. The two views answer different questions: timestamps and
per-window counts are guest-windowed, while the harness summary is the host's
aggregate of all complete, lossless captures in the run whose record windows do
not overlap. A `trace-stop` followed by `trace-start` starts a new follower at
the ring's oldest retained record, so it re-reads records an earlier capture
already summarized even when no records were lost; the harness detects that
overlap and omits the summary rather than double-counting the retained records.

### Ring configurations

Ring scenarios toggle `kernel.rings` off and on and vary the
number of waiting rings and queue policy using the existing workloads:

- waiting rings `N` in 1, 16, 64 and 256 (`ferric-ring-test --scale N`);
- ring operations against the matching system calls (`ferric-ring-test`'s
  null-write, file-read and fixed-file lines);
- disk jobs with `iobench`'s per-CPU queue policy versus one queue
  ([Disk benchmark](ferric-io.md#disk-benchmark-ferric-iobench));
- with the optional async ring backend, the same jobs through `Enter` and the
  worker lines.

For each ring count record throughput, `wake_ns_p50`/`wake_ns_p99`/
`wake_ns_p999`, the harness scheduler wake percentiles and context-switch
count, and the waiting-ring worker memory. The execution-overhead memory at
256 rings is the sum of the ring worker contexts' private/kernel memory above
an idle snapshot (`/scheme/sys/context`), not the user buffers. Keep the
buffer sizes and scheduler settings identical between `A` and `B`; the ring
memory gate compares the same ring count and workload.

### Real-time reservations

Real-time scheduling (admitted per-CPU EDF/CBS reservations, S8) is measured
when that path exists. The frozen scenario is an admitted reservation workload
of 1,000,000 periodic releases per CPU on the 4-vCPU profile, with a
controlled CPU-bound background load on the other CPUs, recording:

- deadline misses (the gate is zero observed misses);
- dispatch latency (release to first instruction of the reserved context) as
  p50/p90/p99 and maximum, per release and per CPU;
- interference with the best-effort `burn` and `ring-scale` scenarios.

Until S8 is implemented, record the scenario as blocked in the reference report
and do not claim a real-time result. Real-time service claims remain soft/firm
unless a separate schedulability and platform-interference argument supports
them.

### Heterogeneous-core and NUMA placement

The initial QEMU profile can express NUMA nodes and SMT siblings, but not
big.LITTLE-style heterogeneous core classes. Freeze two sub-scenarios:

- **NUMA**: `--smp 4 --mem 2048` with QEMU's two-node layout
  (`--qemu-arg -numa --qemu-arg node,cpus=0-1,nodeid=0 --qemu-arg -numa
  --qemu-arg node,cpus=2-3,nodeid=1`) and `kernel.numa=true`. Run the
  `ferric-perf` ping-pong/pipe jobs and `ferric-ring-test --scale 64`, plus a
  cross-node wake test, and record the same throughput, latency, switch and
  memory metrics with their node placement.
- **SMT**: the same 4-vCPU profile with a two-core, two-thread topology
  (`threads=2`), comparing placement and steal behavior on the default
  scheduler and the S7 placement candidate.

The harness currently emits a plain `-smp N`; passing a conflicting `-smp`
through `--qemu-arg` is not part of the frozen profile until the launcher
exposes the topology shape, so record the SMT sub-scenario as blocked until
either the launcher grows a topology option or the S7 snapshot harness supplies
the same geometry. Core-class heterogeneity is likewise blocked on the S6
topology model and real hardware. `sched.wake_run` currently has no source-CPU
or NUMA-node field, so cross-node attribution uses the aggregate wake latency
and the remaining kernel counters until that event gains those fields (see
[Known gaps](#known-gaps)).

## Measurement procedure

### 1. Pin the inputs and record the environment

Start from a clean checkout of the commit under test. Build both sides
separately and keep their images and `ferric.toml` copies beside the reports.
The harness records the checkout commit, dirty bit, QEMU version, accelerator,
CPU model and full QEMU command line in `report.json`; for guest-windowed
images also record the generated image configuration and the commit the image
was built from. Do not mix image and test-tool commits in one pair.

For normal-mode throughput and application latency:

```sh
# Baseline image (A) and candidate image (B), same feature options except the change.
ferric-harness run build/x86_64/ferric-perf/harddrive.img \
    --display none --accel kvm --smp 4 --mem 2048 --name a1
```

The `ferric-sched-bench` image's guest script gates every window on
`/scheme/kernel.trace`; with `kernel.trace` off in the normal kernel, that
scheme comes from the trace-mode kernel, so boot it with `--mode trace`. One
boot runs its scripted windows and exits; keep the serial log for the
guest-windowed counts and `FERRIC_BENCH` lines:

```sh
ferric-harness run build/x86_64/ferric-sched-bench/harddrive.img \
    --mode trace --display none --accel kvm --smp 4 --mem 2048 --name a-ring1
```

For host-captured scheduler metrics, run the same image in trace mode with the
trace-mode kernel, the default housekeeping events and the host ring size:

```sh
ferric-harness run build/x86_64/ferric-sched-bench/harddrive.img \
    --mode trace --display none --accel kvm --smp 4 --mem 2048 \
    --trace-ring-kib 4096 --name a-trace1
```

`--mode trace` adds `FERRIC_KERNEL=trace` and `FERRIC_TRACE_HOST=4096`; the
harness turns `sched` on from boot unless `--boot-env FERRIC_TRACE=...` says
otherwise. Use `--trace-ring-kib 65536` only for system-call-heavy captures
(see [Limits](ferric-harness.md#limits)); the scheduler events fit the default
4096 KiB ring for these windows. The harness `trace` verdict check fails if a
capture was not whole or its `stats.start`/`stats.end` snapshots report lost
records, and a lossy capture is omitted from the scheduler summary. Captures are
summed only when their record windows do not overlap; a restarted trace that
re-reads retained records is detected and the summary is omitted rather than
double-counted. A scenario with `trace-start`/`trace-stop` around a single
workload bounds the host capture to that workload; without one the
capture covers boot through power-off and its counters include boot services.
Use the same capture mode, ring size, boot environment and image options for
both sides of a pair.

### 2. Repetitions and A/B pairing

QEMU/KVM noise is several percent, so never compare two single boots:

1. Run at least five `A`/`B` pairs on the same idle host. Alternately boot `A`
   first in odd pairs and `B` first in even pairs, as
   `scripts/ferric-ci/boot-trace-bench.sh` does, so host load drift cancels.
2. Keep the Nth `A` and Nth `B` boot as a pair. Use the harness's paired
   comparison:

   ```sh
   ferric-harness report \
       --a build/harness/a1 build/harness/a2 build/harness/a3 build/harness/a4 build/harness/a5 \
       --b build/harness/b1 build/harness/b2 build/harness/b3 build/harness/b4 build/harness/b5
   ```

   The table gives each pair's percentage difference and the median of those
   differences; `report --json` gives `pair_pct` and `median_pct` per metric.
   A metric missing from any run is listed as incomplete rather than judged on
   fewer runs. Guest-windowed logs use the same pairing and sign-test rule as
   `scripts/ferric-ci/check-trace-overhead.sh` (`sign-test.awk`), not medians
   taken separately over the two groups.
3. If the median fails a gate but its one-sided confidence bound does not,
   the result is inconclusive: run more alternating pairs (the tracing gate
   extends up to 30) and judge again. Do not select a subset of runs after
   seeing the numbers. Report every pair's difference and the host load.
4. A gate passes only when the judged direction is inside the frozen threshold;
   otherwise it fails, even if one boot looked better. Keep the periodic
   baseline in the table for every candidate.

### 3. Collect the records

For each run keep: `report.json`, `serial.log`, the guest `ferric-trace`
captures and `counts`/`latency` output, `FERRIC_SCHED_BENCH_TSC` and
`FERRIC_BENCH` lines, the guest memory snapshots, the exact QEMU command line
and the image/feature manifest. The reference report table should have one row
per scenario/configuration with columns for commit, image configuration, host,
QEMU, accelerator, guest shape and every metric, plus the paired percent
changes. Do not publish a speedup claim from a single boot or from absolute
QEMU numbers; report the profile and the paired evidence.

## Frozen success thresholds

These thresholds are frozen for the initial x86-64 QEMU/KVM profile on
27 December 2026. They are gates on the median paired difference (or the
stated absolute count), not target values to tune against. Changing a threshold
requires a new baseline-protocol change with its own report, not a modification
to a candidate PR.

| Scenario and metric | Direction | Frozen gate |
| --- | --- | --- |
| Tickless idle, 10 s no-deadline window | no periodic timer activity | `sched.tick` count = 0 and `sched.ipi_pit` count = 0 on every CPU (absolute). Applies when the candidate scheduler uses one-shot timers; until then the candidate fails/blocks this gate and the periodic counts are still recorded. |
| Ring waiting workers at 256 rings, execution-overhead memory | reduction from periodic baseline | at least 75% less execution-overhead memory on the paired median (the Phase S exit criterion); at 1, 16 and 64 rings, no more than 5% increase. |
| Throughput: `perf-pipe-throughput`, `perf-write-null`, `perf-mmap-map`/`mmap-touch`, `iobench-randread-4k-qd1`/`-qd32`, ring jobs | regression from baseline | slowdown `A/B - 1` has a one-sided 97.5% lower bound at most +5% (paired median not worse than 5%). |
| Application latency p50/p99 (and p90 where emitted): `perf-*`, `iobench-*`, `ring-scale`, `ferric-trace latency` kinds | regression from baseline | slowdown `B/A - 1` has a one-sided 97.5% lower bound at most +5%. A metric not emitted by the workload is not gated on that workload and is listed as a gap. |
| Scheduler wake-to-run latency p50/p90/p99 (`scheduler.wake_p*_ns`) | regression from baseline | slowdown `B/A - 1` has a one-sided 97.5% lower bound at most +5% on the paired median, on the same trace-mode workload and ring size. |
| Context switches (`scheduler.context_switches`, normalized per fixed window or per completed work) | regression from baseline | increase `B/A - 1` has a one-sided 97.5% lower bound at most +5%. A change that removes periodic wakeups is still judged on the same workload, not on fewer iterations. |
| Scheduler wake-to-run latency under a real-time reservation | absolute dispatch bound (when S8 lands) | zero observed deadline misses over 1,000,000 releases per CPU; dispatch p99 <= 250 µs and maximum <= 2 ms on this QEMU profile. Real-time service claims remain soft/firm until a separate hardware/analysis argument supports them. |
| NUMA/SMT placement sub-scenarios | use the corresponding rows above plus placement consistency | no throughput/latency/context-switch/memory regression beyond the 5% envelope; record node placement and any placement-disabled comparison. Until the topology launcher and S7 placement exist, report the sub-scenario as blocked, not passed. |
| Periodic baseline (`kernel.time.one_shot=false`) | preserve comparison baseline | recorded for every matrix; periodic timer rate/gaps are reported and must remain the explicit `A` side of tickless comparisons. No candidate may claim the tickless gate by dropping the periodic baseline row. |

The relative 5% gates use the same sign-test decision rule as
`scripts/ferric-ci/check-trace-overhead.sh`: a gate fails only when the
one-sided bound is over the threshold; a median over the threshold whose bound
is not is inconclusive and gets more pairs (up to 30); otherwise it passes.
The absolute gates (zero timer interrupts, zero real-time misses, 75% ring
memory reduction, real-time p99/max) are checked on the same paired samples or
on the complete 1,000,000-release run, and a run with lost trace records or an
incomplete capture fails its gate rather than contributing a partial count (the
harness `trace` check fails and the scheduler summary is omitted).
QEMU/KVM's 5–15% noise is not evidence of a speedup; only the paired
direction and these frozen gates are.

## Known gaps

The protocol records these limits rather than adding kernel changes to hide
them:

- **p90 for application lines.** `ferric-perf` prints `median_ns` (p50) and
  `p99_ns`; `ferric-iobench` and `ring-scale` print p50, p99 and p999. None of
  those `FERRIC_BENCH` lines currently emits p90, so application p90 is a gap
  until a recipe adds it. The harness scheduler summary does emit p50, p90 and
  p99 from `sched.wake_run`, and `ferric-trace latency` emits all three for
  system calls, scheme requests, wake-ups and interrupts.
- **Context-switch reason and wake source.** `sched.switch` carries only the
  previous/next pids and debug ids; it has no yield/preempt/block reason and no
  CPU wake source. `sched.wake_run` exists only for contexts made runnable by
  `unblock` (scheme mmap answers and signals to stopped contexts have no
  record), and it carries the running CPU only through the record's CPU field,
  not the waking CPU or NUMA node. Cross-node wake attribution and a separate
  involuntary/voluntary switch count therefore need a trace-format addition;
  until then the report uses the aggregate `scheduler.context_switches` and
  `scheduler.wake_p*_ns`.
- **Capture clock length.** If `ferric-trace follow` cannot measure a TSC's
  period (for example, a capture too short for its host-clock samples), its
  `clock` file has `period_fs unknown`. The harness still counts switches and
  wake-ups from that capture, but `wake_latency` is absent because wait ticks
  cannot be converted to nanoseconds. A real capture of a benchmark window
  normally has a measured period; keep the run long enough and check the
  capture's `clock` file.
- **Guest memory.** The harness does not parse `/scheme/memory` or
  `/scheme/sys/context` into `report.json`; memory snapshots are recorded in
  `serial.log` with the protocol run until a structured marker exists. The
  256-ring execution-overhead measurement also needs the ring worker identities
  to be identified in the context snapshot; the baseline report must state how
  they were selected.
- **Topology and real-time workloads.** The harness's launcher takes a plain
  `--smp N`, and QEMU on x86 does not model heterogeneous core classes. The
  NUMA node flags can be passed as `--qemu-arg`, but the SMT shape, the S7
  placement harness and the S8 reservation workload are future scenarios; a
  report lists them as blocked, not as passing measurements.
- **Tracing overhead.** Trace mode adds host-ring copying and record cost; the
  trace-mode scheduler numbers are compared only with trace-mode baseline runs
  of the same window and ring size. Normal-mode throughput and application
  latency gates use normal-mode images, with the [tracing overhead
  budget](ferric-tracing.md#overhead-budget) checked separately.

## Related instruments

- [Test harness](ferric-harness.md) and [Report fields](ferric-harness.md#run-directory-and-report)
  for `report.json`, `scheduler.*`, paired A/B and trace mode.
- [Scheduler and timer baseline](ferric-tracing.md#scheduler-and-timer-baseline)
  for the four-window guest capture script and `check-sched-bench-log.sh`.
- [Kernel tracing](ferric-tracing.md) for `ferric-trace counts`, `latency`,
  `follow` and the event catalogue.
- [Disk benchmark](ferric-io.md#disk-benchmark-ferric-iobench) and
  [Process and IPC benchmarks](ferric-testing.md#process-and-ipc-benchmarks)
  for the existing `FERRIC_BENCH` workloads.
- [Validation and debugging](ferric-testing.md) for the command lists and CI
  checks around these instruments.
