# Registered buffers, IOMMUs and rings

The implemented I/O extensions expose registered memory and DMA domains
through kernel schemes. Their ABI definitions live in shared crates so the
kernel, bootstrap, drivers and tests use the same paths and request encoding.

## Registered memory and grants

`kernel.regbuf = true` enables `/scheme/kernel.regbuf`; the default is `false`.
`crates/regbuf/src/abi.rs` defines region/grant paths and requests;
`crates/kernel/src/scheme/regbuf.rs` supplies the kernel implementation.

1. An application opens `region` beneath the scheme root and registers a
   page-aligned range of read-write anonymous memory. Private anonymous and
   `MAP_SHARED` anonymous memory are accepted. File-backed private mappings
   and memory merely borrowed from another process are refused.
2. Registration pins the frames and charges a pin budget to the region
   opener's user ID. Non-root users are limited to 16 MiB each; all users,
   including root, share a total limit of one quarter of memory. Exceeding the
   budget returns `EDQUOT`.
3. Opening a `grant/ro/<offset>/<length>` or `grant/rw/<offset>/<length>` path
   relative to the region creates a descriptor granting only that byte range.
   Offsets and lengths are hexadecimal; use `GrantSpec` to encode them.
4. The application passes the grant descriptor to a service. The holder maps
   it with `MAP_SHARED`; writable mappings require a read-write grant.
5. The owner can revoke a grant through the region. The holder can drop a
   mapping with `Request::Unmap`, or close its grant. Closing the region
   revokes its grants and releases frames only when every mapping is gone.

The mapped whole pages refer directly to the registered frames. A partial
first or last page uses a bounce page containing only the granted bytes, so
bytes outside the grant are not exposed. On teardown, writable bounce pages
copy back only bytes changed from their initial snapshot. That preserves
newer writes by the owner or another grant to untouched bytes; it does not
provide transactional conflict resolution for concurrent writes to the same
byte. The portable rule is in `crates/regbuf/src/bounce.rs`.

A grant holder cannot independently `munmap`, `mprotect` or `mremap` the
pinned mapping (`EBUSY`), or re-share/register it to escape revocation
(`EPERM`). A fork of the holder does not inherit that mapping. Forking the
region owner copies private frames for its child while the region retains the
owner's frames; `MAP_SHARED` frames retain their usual sharing semantics.

Explicit sub-grants let a holder delegate part of its range with equal or
less access. They are opened relative to the parent grant using the `sub`
path encoding. The table permits eight levels of ancestry. Revoking an
ancestor revokes its descendants even if an intermediate descriptor was
closed. Closing an individual grant descriptor does not itself revoke its
descendants. Per-request borrowed buffers can still be forwarded through
scheme requests without becoming permanent grants; the memory capture path
undoes partial forwarding mappings on failure.

## Strict revocation and failed teardown

The grant table in `crates/regbuf/src/table.rs` records both CPU and DMA
mappings. A teardown takes records under the region lock, performs hardware
unmapping after releasing it, then reports success or restores a failed
record. This avoids holding the region lock across other address-space or
domain operations and makes concurrent unmaps visible as work in flight.

A successful `Revoke` waits until all mappings of the selected grant and its
descendants are gone, including work started by another thread. CPU teardown
includes TLB shootdowns; DMA teardown includes completed IOTLB invalidation.
New mappings of revoked grants fail with `ECANCELED`.

A revoke, or the region's close, takes the registered frames away from a
holder at a moment the holder did not choose. So a holder's CPU mapping is
not unmapped but replaced in place, under one hold of the holder's address
space lock, with zeroed private anonymous memory of the same protection (the
`PROT_READ`, `PROT_WRITE` and `PROT_EXEC` bits the holder mapped it with, so a
`PROT_NONE` mapping stays inaccessible). The frames are unpinned and the TLBs shot down as before, so the holder can no
longer see or change the owner's memory. But the range stays mapped: the
holder reads zeros there, its writes go to its own private pages, and it never
faults on memory it was granted. A driver that keeps a grant mapped (such as
a kernel-bypass queue socket's UMEM in `driver-network`) can therefore check
`GrantInfo::revoked` once per tick and stop serving the grant, without a
revoke between the check and an access crashing it. The replacement memory
is the holder's to `munmap` like any other. When the holder itself lets go,
with `Request::Unmap` or by closing its grant, the mapping is unmapped as
before. `crates/regbuf/src/table.rs` records why each mapping is taken down
(`Teardown`), and its host tests cover which operations keep the range.

If teardown fails, the request reports an error such as `EIO`; it does not
promise revocation completed. The mapping stays recorded for retry, and its
frames remain pinned. Closed regions with outstanding mappings are retained
on the kernel's retry list, keeping their pin charge until drained. A later
close/revoke retries them. Registration racing region closure refunds its
charge and cannot install frames into the closed region. The DMA backend has
additional failure and domain-close limitations described below; the region
table's retry bookkeeping alone does not resolve them.

## IOMMU policies and vendor support

`kernel.iommu` selects an x86-64 policy:

| Policy | Behavior |
| --- | --- |
| `never` (default) | Leaves IOMMU support inactive; no DMA-domain isolation from this feature |
| `auto` | Enables supported firmware-described units, logs unsupported ones, exposes domains; unbound processes retain physical translations and never-attached devices use the compatibility identity domain |
| `enforce` | Requires a bound domain with an attached device for DMA translation; unbound translations fail with `EACCES`, and unattached devices are blocked |

The kernel selects Intel VT-d from ACPI DMAR, or AMD-Vi from IVRS when using
that vendor path. The host-testable vendor crates parse firmware tables and
encode registers, page tables and invalidation commands. Kernel modules under
`arch/x86_64/iommu/` map hardware registers, allocate tables, drive queues and
report faults. `crates/iommu/` supplies common table walking, rings, IOVA
allocation, requester aliases and mapping lifecycle rules.

Firmware-reserved DMA ranges are retained: VT-d RMRRs and applicable AMD-Vi
IVMD ranges receive identity mappings. A domain is therefore constrained by
the platform's required reserved mappings as well as its driver's mappings.
PCI bridges and aliases are resolved so a device's possible requester IDs are
attached together. AMD-Vi tracks shared aliases per domain to prevent takeover
or premature blocking while another function still uses them.

Intel units with the required interrupt-remapping and queued-invalidation
support get interrupt-remapping tables. `pcid` requests MSI/MSI-X entries with
requester validation, and the kernel routes the I/O APIC through remapping.
On those units compatibility-format interrupts are blocked. AMD-Vi currently
implements DMA remapping only and uses compatibility-format interrupts.
Neither the `enforce` policy nor DMA tests establish AMD interrupt isolation.

AMD-Vi reports faults and errors through its event log and the IOMMU
function's own PCI MSI, which the kernel programs at boot for the fault
vector. `pcid` leaves the MSI and MSI-X capabilities of IOMMU-class functions
(base class 08h, subclass 06h) alone when it enables PCI devices, so the
kernel's event interrupt keeps firing. The interrupt handler drains the event
log itself, acknowledging both `EventLogInt` and `ComWaitInt`, so it also
drains under QEMU 10.0, which sets `ComWaitInt` rather than `EventLogInt` when
it logs an event.

## PCI INTx routing on aarch64

On x86, PCI INTx lines use the legacy line assigned by firmware, or line 9 when
the device leaves it at `0xFF`; `pcid` passes that number to drivers, which open
`/scheme/irq/N` through the PIC or I/O APIC. Other architectures have no
implicit line numbering. When the bootloader hands the kernel a device tree,
`pcid` routes INTx through the `interrupt-map` of the `pci-host-ecam-generic`
node in `/scheme/kernel.dtb`. On an ACPI-only aarch64 boot the bootloader
provides only an ACPI descriptor (preferring a device tree when one exists), so
`/scheme/kernel.dtb` is empty, `pcid` has no interrupt map, and devices get no
legacy INTx route. ACPI `_PRT` routing is not yet wired into `pcid` and is
tracked in issue #283. If a mapping is missing, `pcid` refuses to invent a line
number and leaves the function without a legacy interrupt line. MSI and MSI-X
are not implemented on non-x86, so NVMe, xHCI and HDA controllers need the
device-tree INTx route; with `QEMU_MACHINE=virt,acpi=off` the device-tree path
is used directly.

### ACPI `_PRT` tables

`crates/acpi-prt` (`ferric-acpi-prt`, `no_std` with the default `alloc`
feature) is the host-testable slice for the ACPI path. It walks a DSDT/SSDT
AML byte stream (or a complete table with its 36-byte header, checking its
signature, declared length and ACPI byte checksum), collecting
routing properties by normalized namespace path across reopened `Scope`
blocks, to find PCI root bridge devices whose `_HID` is `PNP0A03` or
`PNP0A08`. It reads the secondary bus from `_BBN` and the segment group from
`_SEG` when present, decodes each `Name(_PRT, Package(...))` or constant
`VarPackage` entry, and skips non-routing terms such as module-level `Store`.
When parsing several tables, `PrtTable::from_tables` merges namespace entries
across the DSDT and SSDTs before selecting roots, so a root bridge whose `_HID`
is in the DSDT and whose `_PRT` is in an SSDT is still found. `VarPackage`
allows omitted trailing initializers while rejecting counts above `0xFFFF` as
malformed AML.
A decoded entry keeps the `Address` DWord, the pin (INTA through INTD) and
either a GSI or a link-device name with its source index.
`PrtTable::resolve(segment, bus, device, function, pin)` returns that route,
matching the ACPI wildcard function (`0xFFFF`), and reports typed errors for
malformed/truncated AML, unresolved `_BBN`/`_SEG` values, ambiguous
segment/bus roots and unmatched queries; malformed input never panics.
The parser does not evaluate AML methods, so a firmware `_PRT` implemented as a
`Method` instead of a `Name` package is not decoded; a root bridge whose `_PRT`
is a method or other non-package value is skipped while other bridges still
parse.

Wiring `ferric-acpi-prt` into `pcid`'s `interrupt_map` construction on
ACPI-only boots is a follow-up; issue #283 remains open until then. The crate
is host-tested by `cargo test -p ferric-acpi-prt` and the host-tools workflow
checks its lints and documentation.

## Per-CPU interrupt delivery

The `irq:` scheme lets a driver reserve vector `N + 32` on one CPU by
opening `irq:cpu-XX/N` with `O_CREAT`. Upstream counts interrupts and wakes
handles by vector number only, so the same vector held on two CPUs shows up
on both handles. With `kernel.irq_percpu` (off by default, x86_64 only):

- Interrupts are keyed by (logical CPU, vector). Each CPU increments its own
  row of atomic counters (`ferric_irq::Counts`), without a global lock, and
  only handles opened for that CPU and vector are woken. Interrupts from the
  PIC or I/O APIC belong to the BSP's `irq:N` handles. On an AP, IRQ numbers
  0 to 15 are ordinary vectors and can be reserved there.
- The top-level listing names CPUs by logical id, the number `cpu-XX` takes.
- The root-only file `irq:cpus` lists each online CPU as
  `cpu=<logical hex> apic=<APIC id> node=<NUMA node or ->`. `ferric-irq`
  holds the writer and parser, so user space reads it with
  `ferric_irq::parse_cpus`. The file appears in directory listings of
  `/scheme/irq`.
- Without interrupt remapping, pcid looks up the APIC id of the CPU a driver
  asks for in `irq:cpus` when it builds a compatibility-format MSI message,
  instead of using the logical id as one. It refuses a CPU whose APIC id the
  format cannot name (0xFF or above). Without `irq:cpus`, pcid uses the
  logical id, as upstream did.

In every build, opening `cpu-XX` for a CPU that does not exist returns
`ENOENT` instead of panicking the kernel. `ferric-iommu-test` checks
delivery with `iommu-msi-percpu`.

Drivers give MSI-X table entries to CPUs through `pcid_interface`:

- `Msix::alloc_on(cpu)` programs the next entry with a vector on that logical
  CPU.
- `Msix::alloc_spread(count, node)` programs up to `count` entries, one per CPU
  before any CPU gets a second, with CPUs on the device's NUMA node first
  (`ferric_irq::spread`).
- `InterruptVector::cpu` says where each vector went.

Without `irq:cpus` these calls put every vector on the BSP, like upstream's
`Msix::alloc`. Errors are typed (`pcid_interface::percpu::VectorError`).
`percpu::online_cpus` and `percpu::bsp_cpu` read the CPU map and the BSP's
logical id. `nvmed` uses them for its per-CPU queue pairs (below), and
root can steer a vector to another CPU; progress on roadmap Phase 2.4 is in the
status table in `ROADMAP.md`.

### Steering a vector to another CPU

Root moves a reserved vector to another CPU with a `SYS_CALL` on its `irq:`
handle: `ferric_irq::call::Call::Move { cpu }` (metadata `[1, cpu]`). The
kernel:

1. reserves a free vector (48 or above, not 0x80) on the target CPU;
2. with interrupt remapping (VT-d), rewrites every remapping entry that
   delivered the old vector to the old CPU: one 64-bit store of the entry's
   low half (vector and destination; the source-id check in the high half is
   untouched), then an interrupt entry cache invalidation for each entry;
3. re-keys every handle of the old (CPU, vector) to the new one, so the
   caller keeps its descriptor, and gives the old vector back;
4. reports one interrupt pending on the moved handles, so one that arrived
   on the old vector during the move is not lost (it may be one spurious
   wakeup).

A vector given back this way (or by closing its handle) can be reserved again.
The new reservation starts with the count read just before it was made
acknowledged, so it does not report the interrupts the previous owner
received but does report one that arrives right after. Reserving, moving and
giving back vectors take one lock, so two moves of the same vector run one
after the other (the second from where the first left it), and the owner's
close waits for a move in progress. A remapping unit has to be able to name
the target CPU's APIC only if it holds an entry to move; that is checked for
every unit before any entry changes.

The call returns `ferric_irq::call::Moved`: the new IRQ number and how many
remapping entries moved. When none moved, the device's interrupts are not
remapped and its MSI or MSI-X message names the CPU and vector itself, so
the driver must program the message for the new vector.
`pcid_interface::irq_helpers::Msix::retarget(index, cpu)` does all of this for
one MSI-X table entry (`percpu::move_vector` is the bare call). It goes by the
entry's own message rather than by the count, which can include other
devices' entries for the same vector: a remappable-format message is left to
the kernel, and a compatibility-format one is masked before the move (so the
device holds an interrupt pending instead of sending it to the vector given
back), reprogrammed, and restored to its earlier mask state. A handle
opened with `O_STAT`, which reserves nothing, can move a vector only when
remapping entries carry it. Errors: `EINVAL` (a legacy IRQ, an unreserved
vector, or the same CPU), `ENOENT` (no such CPU), `EEXIST` (no free vector on
the target), `EOPNOTSUPP` (an `O_STAT` handle without remapping, or a kernel
without `kernel.irq_percpu`) and `EIO` (an invalidation failed).

pcid remembers the remapping entry it made for each (CPU, vector) a driver
asked for, to hand it out again. Before it does, it asks the kernel where the
entry delivers now (`IrteTarget` on its IOMMU capability), and makes a new
entry when root steered the old one elsewhere. Policy, such as balancing
vectors across CPUs, is left to user space. `ferric-iommu-test` checks
steering with `iommu-msi-steer`, which moves edu's vector while the device
fires.

### Per-CPU NVMe queue pairs

With `drivers.nvme_percore` (off by default; needs `kernel.irq_percpu`),
`nvmed` gives each online CPU an I/O queue pair of its own:

- The admin queue and the first I/O queue pair stay on MSI-X entry 0, on the
  BSP, as upstream. Before it creates that first pair, it asks the controller
  for one more pair per CPU (Set Features, Number of Queues), since the
  specification allows that request only before any I/O queue exists, and
  takes as many as the controller grants and the MSI-X table has entries for.
  A pair counts only once the controller accepts both its Create I/O
  Completion Queue and Create I/O Submission Queue commands. If the
  submission queue fails, nvmed deletes the completion queue again and
  carries on with the pairs it already has. The log then says
  `nvmed: N I/O queue pairs (controller grants G): pair 1 on the main thread,
  N-1 per-CPU, workers on CPUs [...]`.
- It programs one MSI-X entry per pair with `Msix::alloc_spread`, in two
  batches, and checks each vector's CPU against `irq:cpus` and the order
  `ferric_irq::spread` promises (`ferric_irq::verify_spread`). The log says
  `nvmed: MSI-X entries 1..=N spread over CPUs [...]`.
- Each pair's completion queue interrupts through its own entry, and a worker
  thread pinned to that CPU (`pcid_interface::percpu::pin_current_thread`,
  which writes the thread's `sched-affinity` mask from `ferric_irq::affinity`)
  serves it with its own executor, `irq:` handle and bounce buffer. The
  scheduler queues a woken context on the CPU it last ran on, which a thread
  that just pinned itself elsewhere may no longer be allowed to use. The
  kernel then hands such a context to a CPU in its affinity
  (`context::switch`), instead of leaving it in a queue that never runs it.
  A context that is running when its affinity stops including its CPU is
  switched out at the next schedule and handed on the same way.
- The disk scheme stays on the main thread. A read or write that arrives while
  no other is in flight runs there, on the first I/O queue pair, exactly as
  with one queue: a hand-off costs two cross-CPU wake-ups (about 40 us a
  request on CI runners) and gains nothing without overlap. Requests that
  overlap go to the workers in turn, and the main thread waits for each
  worker to report its job done on a pipe. This rule is
  `ferric_blkqueue::QueuePolicy::Adaptive`. The disk scheme's set-policy call
  (`ferric_blkqueue::abi`, on a disk or partition descriptor) can instead keep
  every request on the main queue (`MainQueue`) or send every request to a
  worker (`Workers`). Only the process that opened the descriptor, which must
  be root, may make this call: driver-block refuses it with `EPERM` on a
  descriptor passed to another process (`ferric_blkqueue::openers`). The
  scheme cannot see the caller's CPU yet, so worker requests are spread
  round-robin. Native rings with a home CPU (later steps of the plan) are what
  route a request to the queue of the core it came from.
- Each job's result goes through a `ferric_blkqueue::slot::JobSlot`, which
  the worker settles exactly once: done, or abandoned if it drops the job
  unfinished. When a worker thread ends, even by a panic, it marks itself
  dead, abandons the jobs still queued for it, and reports
  `ferric_blkqueue::ids::WORKER_GONE` on the pipe. That wakes every waiting
  request, and the abandoned ones fail with `EIO` instead of hanging. Later
  requests skip dead workers, and run on the main queue once none is left.
  The pipe's reader keeps the part of an id that a read splits for the next
  read (`ferric_blkqueue::ids::IdStream`).
- driver-block (roadmap Phase 2.4, #133) serves a disk's plain reads and
  writes as concurrent tasks when the disk says its clones may run at once
  (`Disk::concurrent`). nvmed says so
  only with per-CPU workers under the `Workers` policy
  (`QueuePolicy::serves_concurrently`). Each request is checked and located
  at once, and becomes a `driver_block::PendingIo`: the request together with
  what it needs to answer itself, from any thread. The disk can take it with
  `Disk::submit`. nvmed hands it to a worker (#134), which runs it on its own queue
  pair and writes the scheme's response itself, so the reply skips the main
  thread (no completion pipe, no main-thread wake-up). Otherwise it runs as a
  task on the scheme's thread, on a clone of the disk. A `PendingIo` dropped
  unanswered (a worker that ends) answers `EIO`. Every other
  call, and every call on other disks, is still served one at a time, as
  upstream. A descriptor closed while its requests run stays open until the
  last one ends (`driver_block::SharedGate`, over
  `ferric_blkqueue::order::CloseGate`). The close then runs before the next
  request is served, and the request that makes it ready wakes the scheme's
  loop (`SharedGate::ready`, which nvmed waits on beside the scheme's events),
  so it runs on an idle disk too. So a later exclusive open cannot see
  the lock released before the writes land. On nvmed's side, the main
  thread's queue pair still serves one request at a time (its thread context
  and bounce buffer are shared): `MainQueue` requests queue for it on an
  async lock.
- A client's submissions reach driver-block through its disk ring
  (`redox-rings` shared queues; redoxfs is the main client). When the ring
  worker finds the submission queue empty it sets its waiting bit in the
  queue's head, re-checks the tail and waits for an event on the ring's pipe;
  a client that sees the bit after pushing writes one byte to the pipe. The
  pipe bytes do not pair up with pops: a submission that arrives while the
  worker is still spinning or re-checking is popped with no byte written,
  and a client can write several bytes before the worker wakes. So the worker
  opens the pipe non-blocking and drains it after each event
  (`RingEventSource`), instead of a blocking one-byte read after every pop,
  which could stop the whole executor on an empty pipe with the request
  unserved. Both sides fence between storing their own index and reading the
  other's (the waiting-bit handshake in
  [rexlunae/redox-rings#1](https://github.com/rexlunae/redox-rings/pull/1),
  with stress tests and loom models there).
- On QEMU, spilling overlapping requests to per-CPU workers cannot beat one
  queue. The emulated controller serves all its queues from one thread, and
  each hand-off costs cross-CPU wake-ups. With `Adaptive` served
  concurrently, two-thread reads reached 0.78 of the single queue and
  four-thread reads 0.67. So `Adaptive` and `MainQueue` are served one call at
  a time, as before, and the benchmark's `workers_iops` rows (true overlap)
  are the signal to watch for changes that could make spilling pay.
- A watchdog ticks once a second on each worker and on the main thread. It
  logs `nvmed: watchdog ...` when a job has waited a second or more, saying
  whether its completion queue holds an entry nobody was woken for, or when
  it finds finished jobs whose report never arrived. The tick also wakes the
  executor, so a lost wake-up shows up as a stall rather than a hang. CI fails
  on any watchdog line.

`ferric-blkgrant-test` prints `FERRIC_BENCH nvme-read-4k-t<N>` with the
throughput of 4 KiB `pread`s from 1, 2 and 4 threads at once. It is a
same-boot A/B: three rounds of each queue policy in alternating order, or
fifteen when the first three fail (see below). Buffers are prepared before the
round, all submitters wait at the shared `ferric_blkqueue::round` start gate,
and timing ends at the last completed read before buffer destruction and
thread joining. The iobench runner uses that same gate. Per-round
`FERRIC_BENCH_SAMPLE` lines are emitted after measurement, retaining the paired
policy order for diagnosis. It reports the medians (`copy_iops` for the default policy, `single_iops` for
`MainQueue`, `workers_iops` for `Workers`) and the verdict of
`ferric_blkqueue::ab`. Rounds are paired: the geometric Hodges-Lehmann
pseudomedian of the default's per-round ratio to the single queue (`ab_ratio`,
which cancels drift during the boot and resists bimodal jumps on `aio=io_uring`
runners without letting outliers hide a regression) must reach 1 less the
rounds' spread (`ab_tolerance`, between 5% and 17.5%). When the first three
rounds fail, the benchmark runs twelve more rounds of each policy and decides
on all fifteen (`ab_rounds` says how many ran).
A round whose single queue measured nothing counts as a tie if the default
measured nothing too, and as a win for the default otherwise. While the scheme serves one call at a
time, `Adaptive` runs exactly the `MainQueue` path. The earlier runner included
thread creation, buffer allocation and thread teardown in its I/O clock. A
nine-round AMD-Vi gate failure exposed this measurement gap, tracked in
[#359](https://github.com/rexlunae/ferric-oxide/issues/359). The synchronized runner
excludes those costs; the paired A/B gate still rejects slower candidates, including
a consistent 20% regression at maximum spread. That correction alone does not
establish the cause of the original failure. Runner hardware varies
about 2x between CI jobs, so numbers from different runs make a poor gate.
CI fails a boot whose line says `ab=fail`.

The kernel fix this work turned up is not specific to NVMe. When `schedule`
passes a runnable context over because its lock or its address space's lock
is held elsewhere for a moment, `switch` now returns
`SwitchResult::Contended` and the idle loop tries again instead of halting.
Before, the context waited for the CPU's next timer interrupt (up to about
4 ms). With two threads reading at once, nvmed's main thread mapping the next
client's buffer kept tripping this on the CPU of the worker it had just
woken, which held two-thread reads to about 400 IOPS.

A wake-up drained into an idling CPU must not be left behind either (#200).
The wake-up IPI handler moves the wake-ups into the CPU's local list, which
only the next `switch` processes, so on a CPU that runs its idle context the
handler switches at once. Before it halts, the idle loop re-checks the local
list with interrupts disabled. That check is for wake-ups that have no
interrupt behind them: a contended switch's re-push, or a direct switch back.
A wake-up IPI cannot strand anything at the halt. `sti; hlt` holds interrupts
until the `hlt` has executed, and an interrupt that ends a halt returns past
the `hlt` (Intel SDM, STI and HLT), so the loop always runs again. A
`Contended` result from the handler's switch is therefore not retried inside
the handler, where spinning with interrupts off could wait on a CPU that is
waiting for this one. The loop it returns to retries with interrupts on. The handler asks
whether the CPU is idling through `try_idle_context` (#214). The reason is
`kernel.profiling`'s profiler CPU, which routes every vector from 33 up to
this handler and never sets up contexts. Asking that CPU for its idle context
panicked; it then stopped answering TLB shootdowns, and the profile image hung
with the other CPUs waiting for it. Because the TLB shootdown vector is among
those routed vectors, the handler now answers a pending shootdown on such a
CPU, as the `tlb` handler would. Otherwise its `wants_tlb_shootdown` stays
set, and the next broadcast shootdown (sent when a kernel shadow stack is
freed) spins on it forever.

The context-free acknowledgement branch is shared with host/Miri regression
tests: it returns no idle context, services a pending TLB shootdown before EOI
and never reads current-context state. This is control-flow coverage; actual
interrupt entry/TLB hardware remain covered by target boots and hardware tests.
Device IRQ targeting now excludes the profiler CPU from `irq:` listings,
steering and IOMMU destinations. The xAPIC ID register is decoded from bits
31:24, while x2APIC retains its full ID; host tests cover nonzero IDs in both
modes, and smoke CI also boots with x2APIC disabled.

### NVMe command lifetimes

Each NVMe queue pair reserves command identifiers separately from submission-ring
positions, using the host-tested `ferric-blkqueue::command_ids::CommandIds` pool.
The controller's reported submission head frees ring entries it has fetched;
those commands may still be outstanding. Reusing a ring position as its command
identifier could replace a completion waiter and hang a later filesystem write.
The driver releases an identifier only when it consumes that command's completion,
including when the waiting future has been cancelled. Admin, single-queue and
per-core I/O queues all use this rule. This is a correctness requirement, enabled
in every NVMe build.

Completion reads first observe the current slot's phase tag, then acquire device
publication before loading its other fields. Reading the whole record first can
sample a previous cycle's command identifier before seeing a newly published
phase, even on x86. The controller writes the phase last, as required by NVMe
Base Specification 2.1, sections 4.2.1 and 4.2.4. `NvmeCompWire`, generated from
the native record with `simple_endian::Endianize`, defines the 16-byte
little-endian DMA layout. Queue lookahead reads only the phase/status field.

A hardware completion also wakes one waiting submitter even when cancellation
has removed its completion owner. Cancellation does not return a hardware queue
credit; completion does. This keeps a full queue from stranding its submitters
when the command that frees its next slot has been cancelled.

The pool uses 8 KiB per queue pair, does not allocate on submission or completion,
and permits up to 65,535 outstanding commands independently of submission-ring
capacity. It follows the distinction between consumed entries and completed
commands in the [NVMe Base Specification 2.0c](https://nvmexpress.org/wp-content/uploads/NVM-Express-Base-Specification-2.0c-2022.10.04-Ratified.pdf),
section 3.3.3.2, Figures 90–91, and the outstanding-command limit in
[revision 2.1](https://nvmexpress.org/wp-content/uploads/NVM-Express-Base-Specification-Revision-2.1-2024.08.05-Ratified.pdf).
The [validation guide](ferric-testing.md#nvme-command-identifiers) describes the
host regressions; host coverage alone does not establish hardware reliability.

### NVMe interrupt masking

nvmed's executor masks a queue pair's interrupt vector while it drains that
pair's completion queues, then unmasks it. Which register it writes is decided
once, when the driver starts, from the vector's delivery mechanism
(`pcid_interface::irq_helpers::InterruptVector::mechanism`), and kept as
`nvme::intmask::InterruptMask`:

- Pin-based and MSI interrupts use the controller's INTMS (offset 0Ch) and
  INTMC (offset 10h) registers, one bit per vector. At start nvmed masks every
  vector and unmasks vector 0.
- MSI-X uses the Mask bit of the vector's table entry (its Vector Control
  word). nvmed never reads or writes INTMS or INTMC then: the NVM Express Base
  Specification 1.4 (sections 3.1.3 and 3.1.4) says host software shall not
  access them when the controller is configured for MSI-X. Each per-CPU queue
  pair masks its own entry.

The driver has preferred MSI-X since it was imported, and its MSI-X path never
wrote INTMS or INTMC; this rule makes that a typed, tested decision rather than
a side effect of `set_masked_if_fast`.

The Mask bit shares the Vector Control word with reserved bits that the PCI
Express specification has software preserve, so upstream sets it with a
read-modify-write: a mask and an unmask were two reads and two writes of the
MSI-X table on every interrupt, besides the two doorbell writes, and under
emulation each is an MMIO exit. That accounts for the six exits per request
that #271 measured on CI's QEMU. pcid now caches the word in the
`InterruptVector` (`pcid_interface::msi::VectorControl`), read once when the
entry is programmed, so each mask or unmask is one write, and a request costs
four exits. The cache holds because only the driver that owns the table writes
it, and `Msix::retarget`, the one other writer, restores the Mask bit it found.

Measured on CI's QEMU/KVM (MSI-X, x2APIC, 4 vCPUs), with the same diagnostic
image before and after the change: 6.00 MMIO exits per request before and 4.00
after, in every single-thread round of every queue policy and with KVM halt
polling on or off. Multi-thread rounds on the per-CPU workers come out
slightly lower in both (5.8 before, 3.8 to 3.9 after), since one interrupt can
complete more than one request there. The method: a throwaway diagnostic
branch prints a marker around each `ferric-blkgrant-test` threaded-read round
(1024 4 KiB `pread`s), and a host-side monitor snapshots the QEMU process's
KVM debugfs counters (`mmio_exits`, `exits`) at each marker; per-request exits
are the round's delta, less the same window's idle delta (zero MMIO exits),
divided by 1024. The runs are
[40472544866](https://github.com/rexlunae/ferric-oxide/actions/runs/40472544866)
(main at 232069712) and
[40472602252](https://github.com/rexlunae/ferric-oxide/actions/runs/40472602252)
(this change at d78c3fc6a). No regular CI job counts exits; the host tests below are what
keeps the one-write mask from regressing.

`cargo test -p nvmed` (in `userspace/base`) covers the masking choice for each
mechanism and the INTMS/INTMC bit values. `cargo test -p pcid` counts register
accesses on a mock Vector Control word: one read for the cache, then one write
per mask or unmask with the reserved bits kept, against two accesses each for
the read-modify-write.

### NVMe request lifetime accounting

The dispatcher counts inline requests, awaited worker jobs and requests that
workers answer directly through one `ferric-blkqueue::activity::Claim` per
request. A direct job carries its claim from enqueue until its response or
drop, including failed delivery and worker exit. Completing another inline
request cannot hide a worker that is still active when the queue policy changes.
The shared counter uses atomics because direct jobs finish on worker threads.
Adaptive and MainQueue continue serving requests serially; explicit Workers
continues to use concurrent direct responses.

### Where a request's time goes (drivers.nvmed_perf)

`drivers.nvmed_perf` builds nvmed with its `perf` Cargo feature, which times
each I/O request's phases with the CPU cycle counter and logs a summary about
once a second:

```text
nvmed: perf: read.service n=2048 mean=196.633 min=176.044 max=227.512 us
nvmed: perf: read.device n=2048 mean=151.790 min=139.812 max=179.145 us
```

- `read.service`/`write.service` cover request entry through return, including
  partial errors, on both buffered and DMA paths. Timing belongs to the request
  future, so interleaved requests on one executor thread remain separate.
- `read.device`/`write.device` sum each request's command durations, starting
  when a free submission-queue slot is accepted and ending when its completion
  is observed by that future. Full-queue waits are excluded; doorbell batching,
  controller service and completion wakeup latency are included. These are not
  pure controller-time measurements. Each request publishes one sample of each
  phase together, so the counts and interval boundaries match.
- Service minus command time measures the remaining driver work, including
  buffer preparation, free-slot waits and copies.

A separate reporting thread takes and resets the counters once a second, so
samples are reported even after an I/O burst goes idle. Logging happens outside
the counter lock. Reports are time windows, not benchmark rounds: a short job
may share a window with another job. Use isolated workloads or explicit trace
markers for round attribution, rather than assigning a report to the last job.

On x86 the counter reads add no system calls and are calibrated against the
monotonic clock at startup; other architectures read the monotonic clock.
The reporting thread adds its own timer/logging calls. Kernel tracing supplies
thread identity and socket/request timing (`scheme.request`/`scheme.response`,
`sched.switch`, `irq.deliver`/`irq.ack`, and debug-level `scheme.sqe_deliver`/
`scheme.cqe_receive`). Historical measurements from before these accounting
fixes need remeasurement before deriving per-request phase differences. The
phase figures compare one boot; they are not a documented time source.
## Disk benchmark (ferric-iobench)

Phase 2's exit benchmark measures the NVMe paths with fio-style jobs.
fio itself is GPL-2.0, so the project does not ship or port it
(`recipes/wip/bench/io/fio` is an upstream recipe and stays unused). The
benchmark is its own MIT code, in two parts:

- `crates/iobench` (`ferric-iobench`, `no_std`, host-tested) holds the logic.
  It parses fio's options (`--rw`, `--bs`, `--iodepth`, `--numjobs`,
  `--io_size`/`--size`, `--randseed`, `--ioengine=psync`, `--direct`,
  `--filename`, `--end_fsync`), plus Ferric's request-path options
  `--ioengine=regbuf|ring` and `--align=heap|page`
  ([Request paths](#request-paths)), and refuses by name what the runner does not
  do: fio engines other than `psync`, Ferric's engines on a file job, and on
  the disk writes, `--end_fsync=1` and
  buffered I/O (`--direct=0`). A job with `--filename` is a file job: it runs
  on a file through the file system, buffered (`--direct=0`; Redox has no
  `O_DIRECT`), may write, and with `--end_fsync=1` ends with one `fsync`
  inside its timed part, as fio does. Before a disk job runs, its block size
  is checked against the partition's logical block size (`st_blksize`), since
  the disk scheme refuses reads that are not whole blocks. A job with fewer
  blocks than reads in flight is refused too: some threads would have nothing
  to read, and the fio command fewer jobs. It has the block order, a
  latency histogram with fio's bucket layout, the IOPS, bandwidth and
  percentile report, and the fio command line for running the same job on
  Linux.
- `recipes/tests/ferric-iobench` is the on-target runner. It reads the
  largest partition of the NVMe disk scheme. Without arguments it runs three
  disk jobs, `randread-4k-qd1` (latency), `randread-4k-qd32` (IOPS) and
  `read-128k-qd1` (bandwidth), and two file jobs on `/tmp/ferric-iobench`,
  `file-randwrite-4k-qd1` (4 MiB of 4 KiB random overwrites, then `fsync`) and
  `file-write-128k-qd1` (32 MiB of 128 KiB sequential overwrites, then
  `fsync`). With arguments it runs the one job they describe, for example
  `ferric-iobench --rw=randread --bs=4k --iodepth=8`.

When nvmed has per-CPU queue pairs, every round runs the job once with each
queue policy: `MainQueue` (the one-queue path), `Adaptive` (the default) and
`Workers`. Odd rounds run the policies in reverse order.
`ferric_blkqueue::ab` compares `Adaptive` against `MainQueue` round by round,
with the same paired rule and confirmation rounds as `nvme-read-4k-t<N>`
above. The runner prints one line per policy and one for the comparison:

```text
FERRIC_BENCH iobench-randread-4k-qd32 policy=main rounds=3 ios=6144 iops=… mib_s=… lat_min_ns=… lat_mean_ns=… lat_p50_ns=… lat_p99_ns=… lat_p999_ns=… lat_max_ns=…
FERRIC_BENCH iobench-randread-4k-qd32 ab_baseline_iops=… ab_candidate_iops=… ab_ratio=… ab_tolerance=… ab_rounds=3 ab=pass
```

A policy's line covers all of its rounds: total reads over total time, and
every read in the histogram. The A/B line gives the per-round medians. Without
per-CPU queues there is one path, `policy=single`, and `ab=none`.
`scripts/ferric-ci/check-iobench-log.sh` requires every line on each of the
five CI boots, fails on `ab=fail`, and puts the numbers in a notice and in a
table in the job summary. CI runs on emulated NVMe under KVM on shared
runners, so its numbers are only good for the same-boot comparison, not as
absolute figures.

### Request paths

By default each submitter reads with `pread` into a `vec![0; bs]` heap buffer.
That buffer is rarely page-aligned, so for every read the kernel's capture of
the client buffer (`scheme/user.rs`) copies the partial first and last pages
into bounce pages, maps them (and any whole pages between, borrowed) into
nvmed, and unmaps them when nvmed answers. Each map and unmap is a TLB
shootdown round on the CPUs running nvmed. Two options measure that cost
against paths that map less or nothing per read. They change only the buffer
and the call: the submitters, blocks, order, rounds and policies stay the same,
so the lines of one boot compare. File jobs take `--align`, which places
their buffer the same way, but not the other engines.

| Option | Path | Per-read mapping | Needs |
| --- | --- | --- | --- |
| (default) `--ioengine=psync --align=heap` | `pread` into a heap buffer | head and tail bounce pages, middle pages borrowed, then unmapped | nothing |
| `--align=page` | `pread` into a page-aligned buffer (an over-allocated heap buffer, cut at a page boundary) | whole pages borrowed, no head or tail copy; still mapped and unmapped | nothing |
| `--ioengine=regbuf` | A registered buffer, one page-aligned stride per submitter, attached once per job as a read-write grant to slot 0 of the partition descriptor; each read is a `ferric_blkgrant` `Read` call with no payload, and the controller DMAs into the buffer | none (one in-kernel grant `Info` call per read in the driver) | `kernel.regbuf`, `drivers.grant_dma` and an IOMMU |
| `--ioengine=ring` | Each submitter has its own `kernel.ring` ring and runs each read as one `Read` entry and one `Enter` | the same as `pread` with the same `--align`: the kernel runs the entry as the system call it stands for | `kernel.rings` |

`regbuf` buffers are always page-aligned, so `--align` does not change that
path. The job name gets the path as a suffix, so the default name is
unchanged: `randread-4k-qd1-page`, `randread-4k-qd1-regbuf`,
`randread-4k-qd1-ring`, `randread-4k-qd1-ring-page`. A path that needs a
feature the system was built without fails the run with
`FERRIC_TEST_FAIL iobench: the job's request path failed: --ioengine=regbuf
needs kernel.regbuf (there is no kernel.regbuf scheme), which this system was
built without (errno …)`; for `regbuf` the failure names `drivers.grant_dma`
when nvmed answers `EOPNOTSUPP` to the attach, or the IOMMU when it answers
`ENODEV`. The registered buffer pins `iodepth × numjobs` strides of `bs`
rounded up to a page, which counts against the `kernel.regbuf` pin budget for
users other than root.

```sh
ferric-iobench --rw=randread --bs=4k --iodepth=1 --io_size=4m                 # heap buffer
ferric-iobench --rw=randread --bs=4k --iodepth=1 --io_size=4m --align=page    # whole pages
ferric-iobench --rw=randread --bs=4k --iodepth=1 --io_size=4m --ioengine=regbuf  # zero-copy ceiling
ferric-iobench --rw=randread --bs=4k --iodepth=1 --io_size=4m --ioengine=ring --align=page
```

The ring path does not yet batch reads or keep several in flight per thread,
and kernel rings refuse grant buffers (`SqeFlags::BUF_GRANT`, `EOPNOTSUPP`), so
it measures a ring entry against a system call, not a zero-copy path.
driver-block's own shared-memory disk ring (`dup(disk, "uring")`, the
`redox-rings` and `redox-buffer-pool` crates; RedoxFS's `disk/ring.rs` is the
client) also maps nothing per request and needs no IOMMU, but the runner has
no path for it yet.

The smoke image runs `ferric-iobench` without arguments, so CI runs only the
default path. To add a run of another path to the smoke boot, add a line with
the job's options after the existing one in `config/ferric-smoke.toml`'s
`/usr/lib/ferric-smoke.ion`, for example
`ferric-iobench --rw=randread --bs=4k --iodepth=1 --io_size=4m --ioengine=regbuf || echo FERRIC_TEST_FAIL iobench exited with an error`.
The CI image (`.github/workflows/image.yml`) turns on `kernel.rings`,
`kernel.regbuf` and `drivers.grant_dma`, so a `ring` or `--align=page` run
works on every boot. Only the boots with an IOMMU (`vtd`, `enforce`, `amdvi`,
`amdvi-enforce`) can attach a grant, and a run that fails on a missing
feature prints `FERRIC_TEST_FAIL iobench`, which `check-iobench-log.sh` treats
as a failure, so a `regbuf` run must be limited to those boots (the `none` boot
has no DMA domain). The check script requires only the default jobs' lines, so
it accepts the extra lines as they are.

A file job fills its file before the first round, outside the timed part, so
its writes overwrite data in place, and runs one untimed round through each
path before the timed ones. Each round runs it once through each of two
paths: `path=fs`, a descriptor opened `O_FSYNC`, which RedoxFS always serves
itself, so every read and write is a request to RedoxFS as without the page
cache; and `path=cache`, a plain descriptor, which the page cache serves where
it can (reads with `kernel.page_cache`, writes too with
`kernel.page_cache_writeback`). Every round ends with an `fsync`, so the next
starts with no dirty pages. The A/B line compares `cache` against `fs` and is
reported, not gated: with the cached writes off, a write job's two paths are
the same path.

```text
FERRIC_BENCH iobench-file-randwrite-4k-qd1 path=fs rounds=3 ios=3072 iops=… mib_s=… lat_…_ns=…
FERRIC_BENCH iobench-file-randwrite-4k-qd1 path=cache rounds=3 ios=3072 iops=… mib_s=… lat_…_ns=…
FERRIC_BENCH iobench-file-randwrite-4k-qd1 ab_baseline_iops=… ab_candidate_iops=… ab_ratio=… ab_tolerance=… ab_rounds=3 ab=pass
```

### Comparing with fio on Linux

`Job::fio_command` prints the fio command line that runs the same job on
Linux. Run it in a guest with the same shape (the same QEMU `-cpu`, CPU count,
memory and `-device nvme` options as `boot-smoke.sh`, or the same reference
machine), against the partition block device that matches the one the runner
read. There are two engines, and they answer different questions:

- `FioEngine::Psync` is the like-for-like run. It uses
  `--ioengine=psync --numjobs=N`, so there are N threads each doing one
  synchronous `pread`, which is exactly what the runner does. The runner
  shares a single block order between its threads. fio gives each job its own
  region, so the command cuts the region into one range of whole blocks per
  job (`Job::ranges`, one `--name=… --offset=… --size=…` section each; when
  the blocks do not divide evenly, the first jobs get one block more), and
  `--group_reporting` adds the jobs together. In both, every block is read
  once, and every offset and size is a multiple of `bs`, as direct I/O needs. The difference between the two
  numbers is the system's per-read cost: Ferric Oxide's system call, scheme
  IPC and nvmed against Linux's block layer and NVMe driver.
- `FioEngine::IoUring` is the exit baseline. It uses
  `--ioengine=io_uring --iodepth=N`: one thread with N reads in flight, which
  is Linux's fastest path. The disk sees the same queue depth. Ferric Oxide
  has no asynchronous disk path in the runner yet (kernel rings can carry disk
  reads later), so this gap includes the cost of using threads instead of a
  ring.

For the default jobs, with `DEV` as the partition device:

```sh
fio --filename=DEV --rw=randread --bs=4096 --direct=1 --randseed=9223372040899026669 --ioengine=psync --group_reporting --name=randread-4k-qd1-0 --offset=0 --size=4194304
# 32 sections of 262144 bytes, from --offset=0 to --offset=8126464:
fio --filename=DEV --rw=randread --bs=4096 --direct=1 --randseed=9223372040899026669 --ioengine=psync --group_reporting --name=randread-4k-qd32-0 --offset=0 --size=262144 --name=randread-4k-qd32-1 --offset=262144 --size=262144 … --name=randread-4k-qd32-31 --offset=8126464 --size=262144
fio --name=randread-4k-qd32 --filename=DEV --rw=randread --bs=4096 --direct=1 --randseed=9223372040899026669 --ioengine=io_uring --iodepth=32 --numjobs=1 --size=8388608
fio --filename=DEV --rw=read --bs=131072 --direct=1 --randseed=9223372040899026669 --ioengine=psync --group_reporting --name=read-128k-qd1-0 --offset=0 --size=33554432
```

The figures map onto fio's output like this:

| `ferric-iobench` | fio | Notes |
| --- | --- | --- |
| `iops` | `read: IOPS=` | Reads over the wall-clock time from the first submission to the last completion. Like fio, the runner starts its threads before its clock: they wait at a barrier, and the clock starts when they are all there. |
| `mib_s` | `BW=… MiB/s` | Both use `kb_base=1024`. |
| `lat_*_ns` | `clat` (and `lat`) | Measured per read, from just before the `pread` to just after it returns. With a synchronous engine, fio's `slat` is close to zero, so `lat` and `clat` agree. fio prints microseconds by default. |
| `lat_p50_ns`, `lat_p99_ns`, `lat_p999_ns` | `clat percentiles` 50.00th, 99.00th, 99.90th | The bucket layout is the same: exact below 128 ns, then 64 linear buckets per power of two, so each bucket is within 1/64 (1.6%). Like fio, the value reported is the middle of the bucket that holds the read of that rank, with the rank rounded up. |
| `lat_min_ns`, `lat_max_ns`, `lat_mean_ns` | `clat min`, `max`, `avg` | Exact, not from the buckets. |

The random order is a seeded permutation (a bijective mix over the next power
of two, with cycle-walking), not fio's LFSR. The same `--randseed` therefore
gives a different sequence on each system. Both read every block exactly once,
with no locality. A flash drive's random-read figure does not depend on the
exact sequence, so the numbers compare. The disk scheme has no page cache, so
every read reaches the device, as `--direct=1` does on Linux. Neither side has
a ramp-up period (`ramp_time` is 0 by default).

## From PCI discovery to a driver's DMA address

1. Bootstrap exposes `/scheme/kernel.iommu`. `pcid` opens its root as root
   to obtain the attach capability and reports bridge information.
2. `pcid` creates an empty `domain`, attaches the function and its requester
   aliases, and passes the domain descriptor through its driver interface.
3. The driver interface binds the first domain to the driver's address space
   before DMA allocation. Additional functions join their devices into that
   domain. A process binds at most one domain, and a domain is bound by at
   most one live address space; a forked child starts unbound.
4. `memory:translation` now returns an IOVA in that domain. The first
   translation pins and maps the frames; repeated translations reuse the
   mapping. Contiguous allocations receive contiguous IOVA ranges.
5. Removing write access with `mprotect` narrows device permissions too.
   Unmapping memory, process exit and domain closure retire translations
   with the required invalidations before frames can be released. A
   translation whose installation could not confirm its invalidation, or a
   mapping whose strict unmap failed, may still be reachable by the device,
   so the kernel keeps its IOVA block and frame pins owned without a mapping
   record; only a domain closure that blocks every device releases them, and
   exactly once. A closure that cannot block them keeps them pinned. The
   physical range is reserved before frames are pinned, and
   `ferric_iommu::dma::Retained::install` decides from the installation's
   outcome whether its block and pins go to the new mapping, back to the
   allocators (a table failure that `Domain::map` rolled back), or to the
   retained set, so no failure path drops them unowned. Host fault-injection
   tests in `crates/iommu/tests/translation_failures.rs` cover clean and
   uncertain first installations, failed teardowns and one-time release on
   blocked and unblocked closes; the kernel path itself only runs when
   hardware fails an invalidation.
6. Moving memory away with `mremap` or a proc transfer (`AddrSpace::r#move`)
   releases the source's translations one grant at a time, right after that
   grant has left the source (`ferric_iommu::dma::moved`). A move that fails
   part way, for example when a destination page table cannot be allocated,
   keeps the translations of the grants still mapped in the source, so the
   device can keep using them. In a move within one process, the destination
   span is not released. The tail a shrinking move unmaps, and
   a fixed destination it replaces, follow `munmap` and are released even when
   the unmap stops early. A translation shared by a moved and an unmoved
   grant is retired whole, as for a partial `munmap`
   ([#306](https://github.com/rexlunae/ferric-oxide/issues/306)).

The entry points are `userspace/base/drivers/pcid/src/iommu.rs`,
`src/driver_interface/mod.rs`, `crates/kernel/src/scheme/iommu.rs`, and
`crates/kernel/src/arch/x86_64/iommu/dma.rs`.

`enforce` intentionally rejects callers without a device domain. In-memory
drivers such as `lived`, `nbdd` and `usbscsid` that use DMA allocation interfaces
without their own PCI device need an adapted allocation path. Do not assume
every existing image configuration works unchanged under enforcement.

## Mapping grants for device access

With registered buffers enabled, a driver can issue `MapGrant` on the domain
it has bound, naming a grant descriptor it holds. The request maps the
registered frames at consecutive IOVAs with the grant's access and returns
the starting IOVA. DMA requires a whole-page-aligned grant; byte grants using
partial-page bounce views cannot expose those pages directly to a device.

`MapGrant` and `UnmapGrant` both require the caller's address space to be bound
to the supplied domain. Possessing its descriptor does not grant permission
to remove another address space's mappings. A caller that has not bound this
domain, including one bound to a different domain, receives `ENODEV`. A mapping
ticket distinguishes successive uses of an IOVA so a delayed revocation
cannot remove a newer mapping. The normal grant-revocation path removes the
DMA mapping and waits for invalidation. Revocation does not free the
mapping's IOVA range: the kernel *retires* it, and it stays reserved until the
driver's `UnmapGrant` of that IOVA (which then succeeds) or the domain's close.
A driver that still has a command queued for the revoked grant can only make
the device fault, never reach a buffer mapped later at a reused IOVA. `UnmapGrant`
answers `ENOENT` for an IOVA that is neither mapped nor reserved. The
interface never hands out physical addresses of another process's buffer as
a fallback. Drivers needing a fallback must manage their own bounce buffers.

Domain closure blocks its devices before removing the handle and records
whether that blocking succeeded. On success, it retires the domain's grant
links and completes their matching region records, including restored records
on closed grants. Closed regions release their frames and pin charges when
the last mapping completes. Region records are reconciled outside the handle
lock to preserve the region-before-handle lock order.

When a failed unmap is still in flight during domain closure, the link may
reach its region before the revoker publishes that failure. Before restoring
the record, teardown rechecks confirmed domain closure under the region lock.
It completes an already blocked mapping instead of stranding a restored record
after its link was removed. Failed device blocking still requires retention.

Failed DMA-grant unmapping retains its mapping record, grant link, frame
references and allocated IOVA. Once hardware unmapping fails, later attempts
return `EIO` rather than treating cleared page-table entries as proof of
completed invalidation. Resources are retired only after confirmed unmapping
or a safely blocked domain. If device blocking fails during domain close,
its failure marker remains after handle removal: later revocation returns
`EIO`, and the grant records and pinned frames remain retained. Concurrent
close and revocation retire a mapping only once. See `scheme/iommu.rs` and
`arch/x86_64/iommu/dma.rs` in the kernel.

Failed grant installation is also part of the mapping lifecycle. A confirmed
rollback releases its IOVA and pins. If installation or rollback cannot
confirm invalidation, the kernel retains the reservation, frame pins and a
failed mapping record in both the domain and grant before returning `EIO`.
Revoking or closing that grant keeps reporting failure and retains its region
records until the domain's devices are successfully blocked. This applies to
failures on the first physical run and after earlier runs succeeded; cleared
page-table entries alone do not prove cached DMA translations are gone.

Host fault-injection tests in `crates/iommu/tests/grant_failures.rs` cover
those installation and rollback failures, grant and region closure, and IOVA
retention and release. Hardware boot tests exercise the normal mapping path;
they do not inject invalidation failures into a real IOMMU.

With `kernel.trace_iommu` and an info-or-more-verbose maximum, `iommu.map`,
`iommu.protect` and `iommu.unmap` record completed domain operations after
required invalidations, including translation and grant paths. Failed/partial
operations and whole-domain destruction are absent; see [DMA tracing](ferric-tracing.md#completed-dma-domain-operations)
for the domain identity, fields and scope.

## Storage DMA into registered buffers

`drivers.grant_dma = true` (Drivers menu, default `false`) lets an application
have `nvmed` move disk blocks straight between the NVMe device and its
registered buffer: no bounce buffer, no copy and no per-request mapping. It
depends on `kernel.regbuf` and on `kernel.iommu` other than `never`, and sets
`FERRIC_INITFS_FEATURES=nvmed/grant-dma`, which `userspace/base/Makefile`
passes to the initfs build. Without the option, `nvmed` behaves as upstream.
The call ABI is defined once in `crates/blkgrant/src/abi.rs`; the driver side is
`userspace/base/drivers/storage/driver-block/src/grant.rs` (feature
`grant-dma`) and `nvmed`'s `PcidGrantDma`.

On an `nvmed` disk or partition descriptor:

1. **Attach.** The application passes a whole, page-aligned grant descriptor
   with `SYS_CALL` and `CallFlags::FD`, one metadata word naming a slot
   (0 to 63). The driver checks the grant is not revoked, maps it once with
   `MapGrant` in its bound domain, and keeps the descriptor. Attaching to an
   occupied slot replaces its grant. Errors: `EINVAL` for a bad slot or a
   descriptor that is not a grant, `ECANCELED` for a revoked grant, `ENODEV`
   without an IOMMU domain, and `EOPNOTSUPP` from drivers that do not map grants.
2. **Read and Write.** A `SYS_CALL` with `Request::Read` or `Request::Write`
   moves `len` bytes between block `lba` of the descriptor (relative to the
   partition) and the slot's grant at `offset`, and returns `len`. Errors:
   `ENOENT` for an empty slot, `EINVAL` for a length that is not whole blocks
   or a range outside the grant, `EACCES` for a read into a read-only grant,
   `ECANCELED` once the grant is revoked, and `EOVERFLOW` past the partition.
3. **Detach.** `Request::Detach` empties a slot. Closing the descriptor
   detaches every slot.

The kernel passes a scheme exactly three metadata words for a call on one
descriptor, and fills any the caller did not send with zeros. A request
therefore packs into three words. Word 0 holds the verb (bits 0 to 7), the slot
(bits 8 to 15) and the offset in the grant in whole 4 KiB pages (bits 16 to
63); words 1 and 2 are the LBA and the length. Offsets in a grant are
therefore page-granular, and `Request::encode` refuses an unaligned offset or
a zero length; `decode` reads missing words as zero.

Before each transfer the driver asks the kernel (`Info`) whether the grant was
revoked and refuses it with `ECANCELED`, so the device is normally never
pointed at an unmapped IOVA. A revocation that races a running command makes
the device fault at the IOMMU instead, because the retired IOVA stays reserved
until the driver unmaps it. The driver unmaps only once nothing uses the IOVA:
each transfer holds a lease on its grant until the device completes it, and a
detached, replaced or closed grant is unmapped when its last lease is dropped
(`crates/blkgrant/src/slots.rs`). With the option on, `nvmed` also builds PRP
lists for zero-copy commands, so a command carries up to the controller's
MDTS (one list page; 512 KiB on QEMU) instead of two pages; larger transfers
are split into several commands.

This is a direct-call path on `nvmed` descriptors only. RedoxFS does not
forward grants yet, the ring interface (`redox-rings` SQEs) has no grant slots,
and `ahcid` and `virtio-blkd` do not map grants.

`ferric-blkgrant-test` covers attach, reads and writes compared with `pread`
(writes go only to the BIOS boot partition and are restored), the refusals
above, revocation (`ECANCELED`, buffer untouched), detach releasing the retired
IOVA, and a copy versus grant read benchmark. Without an IOMMU its grant steps
skip, and it still prints the copy benchmark.
`scripts/ferric-ci/check-blkgrant-log.sh` checks those markers and the kernel's
map, unmap and IOVA-release lines in each IOMMU boot variant. Host tests in
`crates/blkgrant` cover the encoding, the slot checks, PRP layout and the lease
rule, including a revocation and detach while a transfer is in flight.

These are available primitives and tested integration paths. Apart from the
`nvmed` path above, they do not make the filesystem, network stack or other
drivers use an end-to-end registered-buffer protocol. The dedicated image tests exercise CPU
grants, forwarding, sub-grants, device DMA and revocation; see
[Validation and debugging](ferric-testing.md).

## Submission/completion rings

`kernel.rings = true` (Kernel menu, default `false`) enables `/scheme/kernel.ring`.
`crates/ring` (ferric-ring) is the one definition of the ring format: the
memory layout, the 64-byte SQE and 32-byte CQE, opcodes (the kernel's scheme
request numbers, so `Read` is 5 in both), flags, notify modes, chain rules and
the scheme's calls. It is `no_std` with no `unsafe` code, and the kernel,
bootstrap and clients all use it. The kernel side is
`crates/kernel/src/scheme/ring.rs`. The ring memory is a native-endian 64-bit
word layout accessed atomically by both sides on the same machine; its magic
word is the fixed little-endian word spelling `FRNG` followed by four zero
bytes, pinned by literal-byte fixture tests through `simple_endian`.

1. Open `ring` beneath the scheme root. `Request::Setup` allocates the ring:
   one header page, then the SQ and CQ slots, each on pages of its own. Entry
   counts are powers of two, at most 4096 SQ and 8192 CQ entries, with a CQ at
   least as large as the SQ (twice the SQ by default). Map the whole
   `Layout::map_len()` with `MAP_SHARED`.
2. Write SQEs with a `Producer<Sqe>` and publish them, then call
   `Request::Enter`. The kernel takes complete chains from the SQ and runs
   each SQE in the caller's context as the system call it stands for, on the
   caller's descriptor and buffer: `Read`/`Write` at an offset as
   `SYS_READ2`/`SYS_WRITE2`, at `CURRENT_POSITION` as `read`/`write`, and
   `Fsize`, `Fstat` and `Fsync` as the system calls of those names. A user
   scheme receives an ordinary scheme request, so every scheme works with
   rings unchanged.
3. Read one CQE per SQE with a `Consumer<Cqe>`: the SQE's `user_data` and the
   result, or minus the errno. `fevent` on the ring descriptor reports
   `EVENT_READ` while completions are waiting, and `Enter` triggers it.

Linked SQEs (`SqeFlags::LINK`) form a chain that runs in order, possibly
across schemes. A failure, or a `Read`/`Write` that moves fewer bytes than
asked, cancels the rest of the chain with `ECANCELED`. A chain is taken only
once its last SQE is published and only when the CQ has room for all of its
completions, so completions are never dropped: `Enter` returns `EBUSY` when
not even the first chain fits. Chains of more than 32 SQEs, or ones that fill
the SQ without ending, complete with `EINVAL`.

`Enter` looks up every descriptor a chain names when it takes the chain, before
any SQE runs, and holds those open file descriptions until the chain is done.
If another thread closes a descriptor, or replaces it with `dup2`, while the
chain waits, the chain still acts on the files it named when it was taken, as
one system call would. Whichever holder lets go of a description last (the
descriptor table, the ring, or a file system call still running on it, through
`syscall::fs::release_description`) closes it, so a description closed while a
ring or a call holds it is still closed exactly once.

The ring memory is shared with the application, which may write any of it at
any time. The kernel reads it atomically through its own mapping, keeps its
own indices, copies each SQE once before checking it, and fails `Enter` with
`EINVAL` when the application's SQ tail is out of range. One `Enter` runs on
a ring at a time; a concurrent one gets `EBUSY`.

Each ring has a file table of 1024 slots. `Request::RegisterFiles { first }`
is a `SYS_CALL` with `CallFlags::FD` whose payload holds descriptors (add
`FD_CLONE` to keep them open in the caller); they go into consecutive slots
from `first`, all or none. An SQE with `SqeFlags::FIXED_FILE` names a slot
instead of a descriptor, which skips the descriptor lookup and keeps working
after the application closes its descriptor. A slot keeps its file until
`Request::UnregisterFiles { first, count }` or until the ring is closed. A
full slot is refused with `EBUSY`; slots past the table and ring descriptors
(a ring may not hold a ring open) with `EINVAL`; the descriptors of a
refused call are closed. An empty slot completes with `EBADF`.

A chain whose first SQE has `SqeFlags::ASYNC` runs on the ring's worker, a
kernel context the ring starts on first use. `Enter` takes the chain, sets
aside room in the CQ for its completions, looks up the files it names
(refusing rings with `EINVAL`, since a chain holding its ring would keep the
ring from closing), and returns without waiting; the worker runs asynchronous chains in order, with
the submitter's address space and credentials, and posts each chain's CQEs
together, then triggers `EVENT_READ`. After each chain and address-space cleanup,
the worker restores its original PID and credentials before becoming idle
or exiting; its lifecycle start and exit therefore both identify a kernel
worker (PID 0). `Request::Enter { to_submit,
min_complete }` waits after submitting until the CQ holds `min_complete`
completions or nothing submitted is still running, on the worker or in
another thread's `Enter` (`EINTR` on a signal, `EINVAL` above the CQ's size);
`Enter` announces each chain it runs itself as soon as its CQEs are posted.
Closing the ring cancels the worker for good, as a signal that never clears:
the wait the running chain is in ends, as does any it starts later, and the
queued chains complete with `ECANCELED`.

[Batched asynchronous system calls](ferric-async-syscalls.md) designs the
next extension (planned): more opcodes, kernel service points that take
entries without `Enter`, and an `async` Rust runtime.

Registered-buffer grants as SQE buffers, polled (`SqPoll`) and `UMWAIT`
notification, and rings served natively by user schemes come later (see the design in
`io/rings-design.md` in the project files). Their flags and modes already
have encodings and return `EOPNOTSUPP` today. `ferric-ring-test` covers the
calls, chains across RedoxFS, the pipe scheme and the null scheme, the file
table, `Fstat`, asynchronous chains and waits, closing a ring with a chain
blocked, the refusals, back-pressure and a corrupt tail, and prints ring
versus system call timings, by descriptor, by slot and on the worker.

The host tests in `crates/ring/tests/threads.rs` also run the need-wakeup
handshake in both directions — a producer publishing into an empty ring
against a consumer starting to wait, and a consumer popping from a full ring
against a producer starting to wait — in aligned, repeated rounds with a
bounded timeout, so a lost wake-up fails with the queue state instead of
hanging.

## Page cache

The fill queue's fixed 40-byte little-endian records use a native `Endianize`
layout and its generated `simple_endian` wire type. Serialization and parsing
use safe slice I/O without allocation or alignment requirements. Literal-byte
regressions cover the record fields, fills, releases, accesses and all writeback
reasons (dirtied, urgent and run), retaining their existing encoding and
reserved-field checks. The RedoxFS pump's two scheme call tags (`pcacherc` and
`pcachewb`) are fixed big-endian `BigEndian<u64>` words; the scheme metadata
words themselves stay native-endian in the same-machine system-call ABI.


With `kernel.page_cache = true` in `ferric.toml` (Kernel menu, off by
default), the kernel has a `kernel.pcache` scheme that caches file contents in
kernel memory and serves `read` and `pread` from it, without a round trip to
the file system once the pages are there (roadmap Phase 2.6, design in
`io/pagecache-design.md` in the project files). RedoxFS serves the files its
clients open read-only from it, and writes stay with RedoxFS, which drops the
pages they change; with `kernel.page_cache_writeback` too (below), writes go
into the cache as well. Mappings and reclaim are later steps, so an object
keeps every page it was given until it closes. Without the option the kernel
has no such scheme and every read goes to the file system, as upstream.

How a file system uses it:

1. It opens `/scheme/kernel.pcache/queue` (root only) and binds the queue to
   its own scheme with `Bind`, passing its scheme socket as a `CallFlags::FD`
   descriptor. The queue then serves only that scheme's descriptions. Only the
   process that opened the queue can use it or its objects, binding included:
   calls from any other process, including a child that inherited the
   descriptors, get `EPERM`. The process is its pid as the process manager
   sets it on every thread, so all of its threads may call, before and after
   it `exec`s.
2. It opens `object/<hex id>` from the queue for each file it caches (an empty
   object, `EEXIST` if the ID is in use), sets its size with `SetSize`, and
   attaches each client description it opens with `Attach`, naming the handle
   number its scheme gave the description.
3. A positioned `read` or `pread` of an attached description is served from
   the object. Pages that are there are copied to the reader. Absent ones
   become 32-byte `Fill` records on the queue, with readahead past them (a
   window that starts at 4 pages and doubles on sequential reads, up to the
   queue's `SetReadaheadMax`, 32 pages by default); the reader waits.
4. The file system reads records from the queue (`fevent` reports
   `EVENT_READ` while there are some) and answers each with `Filled` on the
   object: the pages' bytes as the payload, zero past the end of the file,
   which the kernel copies into new frames. A failed answer carries a non-zero
   errno and an empty payload; the readers waiting for those pages get `EIO`,
   and the next read fills them again. A reader that was already waiting when
   the fill failed gets `EIO` even if a newer read has queued a new fill
   for the page by the time it wakes. Every record carries the
   object's 64-bit generation, which is new each time an object is opened and
   never repeats on a queue, and its answer must repeat it. Each fill record
   also carries a fill ID, numbered from 1 up on each object and never reused
   (an object that has used all 2^64 refuses reads that need a fill with
   `EOVERFLOW`),
   which the answer repeats too; each page being filled remembers the fill it
   waits for, and an answer acts only on the pages its fill still owns. An
   answer to a fill that owns none of its pages any more (it failed, was
   answered or was invalidated, and the pages may be filling again for a newer
   fill), or to a record of an earlier object with the same ID, is stale: the
   call returns 0 and changes nothing, however malformed the answer, so a late
   answer never fails a newer fill or the queue. Any other answer returns how
   many of its pages it acted on. A queue read
   that faults copying records out puts back those of objects still open and
   reports `EVENT_READ` again.
5. Shrinking an object with `SetSize` drops the cached pages past the new end,
   including the page the end now falls in, so a later read fills it again
   with zeros past the end. A reader keeps the outcome of each fill it waits
   for, so a failure reaches it whatever happens to the pages meanwhile, and
   the cache keeps nothing for a failed page.
6. When the file system changes a file's bytes itself (it served a write or a
   truncation), it calls `Invalidate` on the object with the pages that
   changed, then `SetSize`, before it replies. The cached copies are dropped;
   a fill in flight over them is stale, so its answer is not taken and its
   readers fill again. A read after a write therefore sees the new bytes.
7. Closing a description detaches it. Closing an object or its queue ends the
   cache of it: outstanding fills fail with `EIO`, its records still on the
   queue are dropped, and later reads of its
   descriptions go to the file system's scheme as before.

Every call fits the three metadata words the kernel passes a kernel scheme.
`ferric-pcache` (`crates/pcache`) is the one definition of the interface and
holds the policies, host-tested:

- `abi`: the scheme's paths, the `SYS_CALL` requests on queues and objects,
  and the fill-queue records. A record names 1 to `MAX_RECORD_PAGES` (1024)
  pages, which `RecordPages` enforces; longer runs are split. An answer is
  `[verb | count << 16 | errno << 32, first page, generation]` on the object
  the record named.
- `page`: the state of one cached page and the transitions fills, writes,
  writeback and truncation make.
- `object` (with the `alloc` feature): one object's page index, which turns a
  read into fills to queue or wait for and applies the file system's answers.
- `readahead`: the per-description window.
- `clock` and `rmap` (with the `alloc` feature): two-list CLOCK replacement
  for reclaim, and the reverse map from a file page to the mappings that show
  it, for the later steps.
- `client` (with the `client` feature, on Redox): the file system's side, the
  queue and object calls with typed errors, and `spawn_pump`, a thread that
  waits on the queue and hands each batch of records to the file system.
- `pump`: what that thread does with a batch it cannot hand on. Taking a
  record off the queue is final, so it answers every fill in the batch as
  failed with `EIO` (the readers get `EIO` and the next read fills again); if
  even that fails, it closes the queue, which fails every fill left. The
  thread retries a queue read a signal interrupts (`EINTR`), and closes the
  queue whenever it stops, so a queue is never left with nobody reading it.
  An answer to a fill that has ended, including the pump's late failure of a
  fill of an object RedoxFS has since reopened, is stale: the kernel ignores
  it and returns 0 (`client::Answered::Stale`), so it closes nothing.

RedoxFS (`userspace/redoxfs/src/mount/redox/pcache.rs`) binds a queue when it
mounts and the kernel has the scheme. Each regular file with a description
opened `O_RDONLY` gets an object (the node ID is the object ID), and those
descriptions are attached, except `O_FSYNC` ones; writers, directories, `mmap`
and `fstat` stay with RedoxFS. Its pump thread forwards fill records to RedoxFS's own scheme (through a
description it makes from the scheme socket, since RedoxFS runs in the null
namespace once mounted and cannot open its own path) as a
call, so the main loop answers them in order with the writes it serves,
reading the pages the way a `read` does (after decompression and decryption,
and from a mapped buffer when there is one). Writes, appends, `ftruncate` and
`O_TRUNC` invalidate the pages they change; an append invalidates from the old
end, not from its descriptor's offset. A file with a shared writable mapping
is not cached while the mapping lasts, because RedoxFS writes those mappings
back on `fsync` and `munmap` without a write call. Each of RedoxFS's mapped
ranges counts its shared writable mappings (the kernel says on `munmap` which
kind went), and the page cache keeps their total per file, updated on every
`mmap` and `munmap` whatever happens to the descriptors or to read-only
mappings beside them; the first closes the file's object, which drops its
pages, and once the count is back to 0 new read-only descriptions are cached
again. A private mapping never changes RedoxFS's buffer (the kernel copies a
page on its first store), so RedoxFS no longer writes it back, nor ranges
nothing maps any more, whose retained buffers can be older than later writes.

After the last attached description closes, RedoxFS flushes dirty pages and
keeps clean objects for reuse by later opens. The idle cache keeps at most
64 files and 256 MiB by logical file size, evicting the least recently closed
files first. Reopening compares the node's size, modification time and change
time with their values at close; a different stamp discards the old object.
Failed attachments leave reusable objects in the idle budget. A failed
last-close flush discards the object, and removing a file's last link, by
unlink or rename replacement, discards an idle object immediately or prevents
an open one from entering the idle cache when its last description closes.
The rename transaction reports the replaced node only when its last link
disappears (`Transaction::rename_node_replaced`), so surviving hard links
keep their objects. Successful fills overwrite their complete buffer,
including zeroing any tail past EOF; later fills reuse the allocation.

The host-tools workflow runs its tests, Clippy and Rustdoc with and without
`alloc`. `ferric-pcache-test` runs in the smoke image, which CI builds with
the option on: it serves a small file system scheme of its own and checks a
miss, a hit with no scheme read, readahead, a failed fill, a done answer it
cannot take (which fails the fill rather than leave its reader waiting), records put back
after a faulting queue read, the owner check, invalidation (with a stale fill
answered with the wrong bytes), generations across a reopened object, and a
closed queue, and prints the time of a cached 4 KiB `pread` next to the same
read through the scheme. Then,
on RedoxFS, it checks that a read-only description sees writes, a write past
the end, truncations and an append made through another one (the append
leaving the pages before it cached), that a shared writable mapping keeps the
file out of the cache exactly while it lasts, even after its descriptor closes
or beside a read-only mapping, and a private one changes neither the file nor
its caching (the
access time shows whether a read was served from the cache: RedoxFS moves it
when it reads a file, the cache does not). It also closes the last description
and reopens the file, requiring a retained-page hit rather than another fill,
and benchmarks warm 4 KiB
`pread`s and 1 MiB sequential reads of one file through a read-only
description (cached) against an `O_FSYNC` one (served by RedoxFS, as with the
option off) in the same boot, with the paired A/B rule of
`ferric_blkqueue::ab`; it fails if the cache is slower.

### Cached writes and writeback

With `kernel.page_cache_writeback = true` as well (Kernel menu, off by
default; it needs `kernel.page_cache`), a `write` or `pwrite` inside the file
goes into the cache: the kernel copies the bytes into new frames, swaps them
into the object's index (pages are copy-on-write, never changed in place
under a reader), and returns, with no round trip to the file system. The pages
are *dirty* until the file system writes them back. Without the option the
kernel refuses every writeback request with `EOPNOTSUPP`, RedoxFS attaches
only read-only descriptions, and the cache behaves as above.

The kernel serves a write from the cache only when all of these hold, and
otherwise sends it to the file system as before: the description is attached
for writing, the write is positioned (not `O_APPEND`), the description is not
`O_FSYNC`, the write lies inside the file's current size and spans at most
1024 pages, the file system is not holding the object's writes, and the queue
has fewer than twice its dirty limit dirty. The edges of a write that covers
only part of a page need the page's old bytes: the kernel fills those pages
first, as a read would, then merges them under the object's lock. A write that
grows the file always goes to the file system, which owns the size.

Writeback is pulled by the file system, so the kernel never waits on it:

1. `SetWriteback` on the queue turns cached writes on and sets the dirty limit
   in pages. `AttachAccess` attaches a description for reading, writing or
   both (`Attach` stays read-only).
2. When an object gets its first dirty page, the kernel puts a `Writeback`
   record on the queue. When the queue goes past its dirty limit, it puts an
   *urgent* one, once, until the count is back under half the limit. When a
   sequential writer (each write starting where the last ended) has dirtied
   256 whole pages (1 MiB, `abi::STREAM_RUN_PAGES`) that no writeback has
   taken, and no run of the object is in flight, it puts a *run* record
   naming them, once, until the file system next takes dirty pages of the
   object. The record's reason (`WritebackReason`) is in its last word.
3. `TakeDirty { from }` on an object marks the next run of dirty pages at or
   after page `from` (up to 1024 pages, and as many as the payload holds) as
   under writeback, copies them into the payload, and returns the run's first
   page and length (`abi::encode_taken`), or nothing when no page is dirty
   there. One run per object is in flight at a time (`EBUSY` otherwise). A
   writer may dirty a page again while its run is in flight; the new bytes
   are in a new frame, so the run's copy is unaffected.
4. The file system writes the run to the file and answers `WrittenBack` with
   the run and an errno (0 for success). Pages written and not dirtied again
   become clean; failed pages become dirty again, so the data is not lost. The
   answer returns how many dirty pages the object has left.
5. `HoldWrites` on an object makes cached writes fall back to the file system
   until it is released. The file system holds and writes back before it
   changes a file itself, so its own writes, truncations and mappings never
   race the cache.

A truncation drops the dirty pages past the new end; a page under writeback
that it cuts is dropped when its writeback completes, and readers and writers
wait for it meanwhile. Reclaim (`PageIndex::evict`, and so `Clock`) takes only
clean pages that are in the file: a dirty page or one under writeback is never
evicted. When an object or its queue closes with dirty pages still in it, the
kernel drops them and logs a warning: the file system writes back before it
closes an object.

`ferric_pcache::writeback` holds the file system's side, host-tested:
`DirtyObjects` keeps the dirty objects and since when (the earliest dirtying
since they were last clean) and says which are due, oldest first, and `flush`
writes one object back, run by run in page order from page 0, each run
starting where the last one ended, so a writer dirtying pages behind the pass
does not keep it going; a run that fails is answered as failed and the pass
goes on, and the failures are counted. `flush_run` writes the next dirty run at or after the
record's starting page. `client` has the calls and
`spawn_flush_timer`, a thread that wakes the file system once a second while
some object is dirty.

A page-cache sequential-write run notification is a starting hint, rather than
an exact range restriction. If fsync or another pass cleaned its pages while
the record waited in the pump, `flush_run` may take the next dirty run at or
after that start, including newer pages beyond the recorded range. It still
performs only one take, bounded to 1024 pages, and concurrent rewrites remain
dirty. The host writeback regression covers this delayed-record ordering.

Before arming the age timer for a writeback record, RedoxFS queries the object's
current dirty-page count (`Request::DirtyPages`, verb 13, no payload). A record
can wait in the pump until after fsync has cleaned the object; a zero count
then removes it from the dirty set and leaves the timer disarmed if nothing
else is dirty. The main loop serializes this check with its flush completions.
A write after a zero answer posts another first-dirty record; a write before
the answer is included in the count. Query errors retain the timer for retry.
The kernel reads the count under only the object lock, without nesting a queue
lock or altering the ordering used by writers and writeback.

RedoxFS attaches every regular-file description except `O_FSYNC` ones, as
opened (read-only, write-only or read-write), and writes back an object:

- on `fsync`, before it serves a read itself, and at the last close of the
  file, before the clean object enters the bounded idle cache described above;
- before it serves a write, an `ftruncate` or an `mmap` itself, after holding
  the object's writes; the hold lasts while the file has any mapping, since
  RedoxFS's mapped buffers are written back without a write call (a shared
  writable mapping closes the object altogether, as on the read path, so
  descriptions opened after it goes are cached again);
- when the object has been dirty for 5 s (`DEFAULT_AGE_MS`), checked by its
  timer once a second;
- every dirty object at once on an urgent record (the default limit is 8192
  pages, 32 MiB, per mount), and every one at unmount;
- one run at once on a run record. The writer keeps filling the cache while
  RedoxFS writes the run, and the kernel posts the next record once it has
  dirtied another run, so a large sequential write is mostly on disk by the
  time `fsync` comes, instead of all of it being written then. Random writes
  never form a run, so they still coalesce in the cache until the age or
  `fsync`.

It writes a run through its usual write path, clipped at the file's size, so
the run is stored (compressed or encrypted where the file system is) as any
write is. Cached writes
are durable only after `fsync` or writeback, as on other systems with a page
cache: a crash loses up to the writeback age of them. A file's modification
time moves when its writes are written back, not when they are made.

`ferric-pcache-test` checks the cached writes in the smoke image, which has the
option on: data written through a plain description is seen at once by a
cached reader and by one RedoxFS serves (which writes the dirty pages back
first), and survives `fsync`, close and reopen; a write left dirty at the last
close reaches the file; a write nobody syncs is written back on its own within
the age; and a mapping made over dirty pages sees them, writes are not cached
while a shared writable mapping lasts, and a description opened once it goes
is cached again. The
modification time shows whether a write was cached (`cached=yes`), since a
cached write does not move it until it is written back. The steps that need
RedoxFS to serve a description open it `O_FSYNC`, so the read-path steps hold
with the option on or off. `ferric-iobench`'s file jobs compare writes through
the cache against writes RedoxFS serves in the same boot.

The kernel fix this test turned up is not specific to the page cache. When a
request is sent to a user scheme, the caller switches straight to the context
that created the scheme, so the handler can answer without a trip through the
scheduler. The test creates its scheme on its main thread, serves it from
another thread, and opens the file from the main thread. The caller was then
switching to itself. `direct_switch_to` returns at once in that case, so the
caller spun in `UserInner::call_inner` without ever blocking. Its CPU never
ran the serving thread, and no other CPU stole it, because work stealing does
not take a lone context. The caller now direct-switches only when the handler
context is a different context.

## ext4, read-only

`ext4d` (`userspace/ext4d/`, features.toml `fs.ext4`, off by default) serves an
ext4 volume read-only as a scheme, the way RedoxFS serves its own:

```text
ext4d [--read-only] [--offset BYTES] [--length BYTES] DEVICE SCHEME
```

`DEVICE` is a disk, a partition or an image file; `--offset` and `--length` pick
the volume's bytes out of a whole disk. The volume appears at `/scheme/SCHEME`.
The daemon registers the scheme, enters the null namespace (it already holds the
device) and serves in the foreground until it is stopped.

`--read-only` forces this mount to keep the device open only for reading, even
when `fs.ext4_write` and `fs.ext4_journal_replay` are compiled in. A volume that
needs recovery is served through the committed journal's in-memory overlay;
the daemon does not replay that journal onto the device. Without the flag,
the configured replay/write capabilities keep their existing behavior.

- **Reading** is done by the `ext4-view` crate (MIT or Apache-2.0): extents,
  hashed (htree) directories, metadata checksums, 64-bit block numbers and the
  journal. ext4d reads the superblock's block counts itself for `statvfs`,
  written from "The Super Block" in "Ext4 Disk Layout" on the ext4 wiki at
  kernel.org. No code comes from Linux.
- **Read-only:** opens for writing, creating or truncating, and `unlinkat`,
  `ftruncate`, `fchmod`, `fchown`, `futimens`, `frename` and `flink`, fail with
  `EROFS` (with `fs.ext4_write`, `futimens`, `fchmod`, `fchown`, `ftruncate`,
  opens for writing, creating (regular files) and truncating, and `write` are
  served: see
  [Writing through the journal](#writing-through-the-journal)).
- **Access:** the scheme uses the caller's UID and primary GID. It checks
  directory search permissions at each path component, including expanded
  symlink targets, and read permission on the final inode. UID zero bypasses
  these checks. Supplementary groups and ACLs are unsupported; permissions
  use the inode's owner/group/other mode bits. `O_STAT` handles expose metadata
  without permitting data reads, and `O_STAT | O_NOFOLLOW` stats the link itself.
  `O_SYMLINK` on a regular file fails with `EINVAL`; relative opens require a
  directory handle, including paths containing `..`.
- **Layers:** ext4 on LUKS or LVM is ext4d over a volume `ferric-blockd`
  serves: `ext4d /scheme/NAME SCHEME` reads it like any disk (see
  [Block layers](#block-layers-luks-and-lvm-read-only)).
- **Change times:** `ext4-view` exposes neither inode numbers nor change
  times, so ext4d finds each handle's inode at open itself (`ext4d::lookup`,
  below) and `fstat` reads `st_ctime` from it (`i_ctime` with
  `i_ctime_extra`'s epoch bits and nanoseconds). Where the inode cannot be
  found (a path through an inline-data or encrypted directory) it reports the
  modification time instead. Both read the same device, which on a volume
  that needs recovery is the volume as its replay would leave it (see
  [Journal replay](#journal-replay)), so they always read the same copy of
  the inode.
- **Limits:** `st_ino` is a hash of the path (hard links get different
  numbers); `mmap` is not served; encrypted files and devices are refused
  (`EOPNOTSUPP`).

### Journal replay

A volume that was not cleanly unmounted has `needs_recovery` set: its journal
holds committed transactions that may not have reached their home blocks.
Without `fs.ext4_journal_replay`, ext4d reads it as the replay would leave
it, without writing: `ext4d::journal::replayed_blocks` works out in memory
every block the replay would write (each committed block, checked as the
replay checks it, and the volume superblock with `needs_recovery` cleared),
and every read, `ext4-view`'s and ext4d's own, sees those blocks in place of
their home blocks. Free-space and inode counts reported by `statvfs`
come from this same overlaid superblock; the recovery diagnostic still
reports the physical device's original flag, since a read-only mount does
not replay onto disk. Recovery-flag edits and their checksum use a generated
`simple_endian` superblock wire layout, checked against a known-good fixture.
Even an empty journal needs the superblock overlay when
`needs_recovery` is set; `tests/unreplayed.rs` checks this for 1 KiB and 4 KiB
blocks and verifies that the underlying image stays unchanged. `ext4-view`
then finds a clean volume and does not use its
own view of the journal, which as of 1.0.0 refuses a journal that holds an
escaped block (one whose data starts with the JBD2 magic number) and, on a
log that wraps round from the end of the journal to its start, ignores the
committed transactions and serves the old contents. `tests/unreplayed.rs`
pins `ext4-view`'s behaviour down, and checks that every file, its contents
and its metadata on each journal fixture match `e2fsck`'s replay of it. If
the journal cannot be read (a damaged block, an external journal), the
volume is given to `ext4-view` as it is and the reason is logged.

`fs.ext4_journal_replay` (default off, needs `fs.ext4`; Cargo feature
`journal-replay`) has ext4d replay the journal onto the disk before it serves
the volume, as `e2fsck -E journal_only` does. ext4d opens the device for
writing only when the volume needs recovery, and only for the replay; it still
serves the volume read-only. This is the groundwork for writable ext4, which
has to start from a replayed journal.

- **`ferric-jbd2`** (`crates/jbd2`, `no_std`, host-tested) reads the JBD2
  log: the journal superblock, descriptor blocks and their tags, revoke blocks
  and commit blocks, with version 2 and 3 CRC32C checksums. It keeps the
  transactions that have a valid commit block, applies the revoke records (a
  revoke in transaction *r* cancels copies of the block logged in transactions
  up to *r*) and yields the newest surviving copy of each block. Every logged
  block is checked against its tag checksum when its transaction's commit
  block is reached, before anything is written. Under a journal with
  `INCOMPAT_ASYNC_COMMIT` (where the commit block need not be written last) a
  damaged block marks its transaction as torn: the log ends there and the
  transactions before it are replayed. Otherwise a damaged block stops the
  replay if it is the copy that would be written; a copy that a newer one
  replaces or that is revoked is never written, so it does not. Fast commits
  and external journal devices are refused; version 1 commit checksums are not
  verified.
- **ext4d** (`userspace/ext4d/src/journal/`) finds the journal inode through
  its group descriptor and extent tree (or ext3 block map). It checks the map
  before trusting it: the inode's block map and size must match the backup in
  the superblock (`s_jnl_blocks`), the superblock checksum must hold, and the
  journal must lie inside the volume, without holes, and clear of the
  superblocks, group descriptors, reserved GDT blocks, bitmaps and inode
  tables (volumes with `meta_bg` are refused for now). No replayed block may
  land inside the journal. It then writes the planned
  blocks and flushes, then empties the journal (`s_start` 0) and flushes, then
  clears `needs_recovery`, updates the superblock checksum and flushes. A replay
  interrupted at any point can be run again and gives the same volume; the
  tests crash a replay before each write to check that.

Both are written from "Journal (jbd2)" and the superblock, group descriptor,
inode and extent tree sections of "Ext4 Disk Layout" on the ext4 wiki at
kernel.org. Where that document is silent, the behaviour was settled by
experiment with e2fsprogs 1.47: `debugfs` (`journal_open -c -v N`,
`journal_write`) wrote transactions into test volumes, `e2fsck -E
journal_only` replayed them, and the bytes were compared. That is how these
were found:

- every checksum is CRC32C started from `0xFFFF_FFFF` and not inverted at the
  end, run over the journal UUID and then the covered bytes;
- with version 2 checksums a tag is two bytes longer than its fields (10
  bytes, or 14 with 64-bit block numbers);
- the tag checksum of an escaped block covers the block as stored, with its
  magic number zeroed (ext4d accepts the other form too, since the layout does
  not say);
- after a replay, `s_sequence` is one past the first sequence that had no
  commit.

The fixtures are volumes `make-fixtures.sh` builds this way, gzipped (about
70 KB in all): version 3 and version 2 checksums with 32- and 64-bit tags, an
ext3 volume with no checksums and an indirect-mapped journal, 4 KiB blocks, and
a log that wraps round. Each comes with `e2fsck`'s replay of it, and the tests
compare ext4d's replay with it block by block (apart from the write time and
write count e2fsck also updates). CI also builds fresh ones with the runner's
e2fsprogs and runs the same tests on them.

### Writing through the journal

`fs.ext4_write` (default off, needs `fs.ext4_journal_replay`; Cargo feature
`write`) is the first step towards writable ext4: changing a volume through its
journal. The changes so far rewrite one existing inode (`ext4d::write::change`):
its access, modification and change times (`futimens`), its permission bits
(`fchmod`) or its owner and group (`fchown`), each with a new change time; write
a file's data, allocating blocks past its end and in its holes (`write`); set its
size, freeing or zeroing what is past the new end (`ftruncate`, `O_TRUNC`); and
create an empty regular file (`O_CREAT`). Every other change (removal, renames,
links, directories, symbolic links) still fails with `EROFS`. At mount, ext4d
opens the device for writing and serves the volume read-write (those calls) when
`ext4d::write::check_writable` accepts it, and otherwise serves it read-only
and says why; a device that does not open for writing (no write permission, a
read-only medium) is also served read-only, with the reason logged
(`Fs::mount_preferring_write`).

An explicit `--read-only` mount uses the read-only filesystem implementation
instead, so every modifying operation returns `EROFS`. The compiled writer
remains available to other mounts of the same daemon binary.

- **`ferric-jbd2`**'s `Writer` logs a `Transaction` (the new contents of each
  changed block) into an empty journal from `s_first`: descriptor blocks with
  a tag per block (the UUID after the first, `LAST_TAG` on the last, a block
  that starts with the magic number logged with it zeroed and marked
  `ESCAPE`), the copies, and a commit block. Descriptor tails, tags and the
  commit block carry version 2 or 3 CRC32C checksums when the journal has
  them; journals with version 1 checksums are refused. After a flush the
  journal superblock is pointed at the transaction (`s_start`), and from then
  on a replay finds it. `checkpoint` writes the blocks home, flushes, and
  empties the journal again with the next sequence number.
- **ext4d** (`userspace/ext4d/src/write.rs`) builds the new inode table block
  (the times, with the epoch bits and nanoseconds in the `_extra` fields when
  the inode has them; `i_mode`'s permission bits, keeping its file type; or
  `i_uid` and `i_gid`, with their high halves at `0x78` and `0x7A` when
  `s_creator_os` is Linux or Hurd, whose `osd2` keeps them there, and IDs above
  65535 refused (`EINVAL`) on other creators' volumes; and the inode checksum
  from the volume's checksum seed,
  `s_checksum_seed` with `metadata_csum_seed`), sets `needs_recovery`, commits
  and checkpoints the transaction, and clears `needs_recovery`. It refuses
  volumes that need recovery (replay them first), have no journal, or have a
  feature it does not know it can write under (`mmp`, `meta_bg`, `readonly`, unknown
  bits), and inodes that are free or already fail their checksum. On a volume
  with `quota`, a new owner or group is refused (`EOPNOTSUPP`): its quota files
  would have to move the inode's usage from one ID to another, which ext4d does
  not do yet. A new mode is not counted and is written.
- **The path's inode** (`userspace/ext4d/src/lookup.rs`): `ext4-view` resolves
  paths but does not say which inode one ends at, so ext4d walks the handle's
  normalized path itself from the root (inode 2), mapping each directory's
  blocks with the journal code's extent and indirect block map (holes allowed)
  and scanning their entries. Every directory is read as a linear one, which
  covers hashed ones too: their index blocks read as unused entries, and their
  leaves are linear blocks ("Directory Entries" in "Ext4 Disk Layout").
  Inline-data and encrypted directories are refused (`EOPNOTSUPP`); names match
  byte for byte, also in case-insensitive directories. With 64 KiB blocks, an
  entry that spans a whole block (length 65536, which `rec_len`'s 16 bits cannot
  hold) is stored as `0xFFFF`, or 0, which `e2fsck` also accepts; both are read
  as 65536 (found from `mke2fs`'s output and `e2fsck`'s verdicts, and covered by
  the `dir-64k` fixture). The lookup is in every build, as `fstat` uses it too.
- **`futimens`** (`Fs::set_times`) reads `tv_nsec`'s `UTIME_NOW` and
  `UTIME_OMIT` from `ferric-abi` (`crates/abi`), the one definition relibc's
  `sys/stat.h` constants are checked against when relibc builds, and follows
  POSIX: `UTIME_OMIT` for both times
  changes nothing; `UTIME_NOW` for both (or a null pointer, which relibc sends
  as that) needs the caller to own the file or have write permission on it;
  any other times need the caller to own it (`EPERM` otherwise); UID 0 may do
  all of them. The change time is set to now. `ext4-view` keeps the blocks it
  has read, so after each change it is loaded again and every open handle's
  metadata is read again; open files keep reading their contents, which a time
  change does not touch.
- **`fchmod`** (`Fs::set_mode`) follows POSIX `chmod`: the caller must own the
  file or be UID 0 (`EPERM` otherwise); the file type bits of the argument are
  ignored; a caller other than UID 0 whose GID is not the file's group loses
  the set-group-ID bit on a regular file. A symbolic link opened itself
  (`O_SYMLINK`) is refused with `EOPNOTSUPP`, as its mode is not used.
- **`fchown`** (`Fs::set_owner`) follows POSIX `chown` with
  `_POSIX_CHOWN_RESTRICTED`, through the rules `ramfs` shares
  (`ferric_abi::id`, see [owner, group and mode changes](./security.md#owner-group-and-mode-changes)):
  `-1` (`ferric_abi::id::UNCHANGED`) keeps an ID;
  UID 0 may set any owner and group; any other caller must own the file, may
  not give it to another owner, and may set its group only to its own or the
  caller's GID (`EPERM` otherwise), and then the set-user-ID and set-group-ID
  bits of a regular file are cleared. A symbolic link opened itself gets its
  own owner and group. The kernel checks first, before the scheme sees the
  call: a caller other than root may name only its own effective UID and GID,
  or `-1` in either position (`crates/kernel/src/scheme/chown.rs`).
- **The caller's IDs:** `fchown` (the kernel's direct call) and `openat`
  arrive with the caller's effective UID and GID. `fchmod` and `futimens`
  arrive as a `StdFsCall`, whose caller IDs read as root, so the scheme asks
  procmgr for the calling process's effective IDs through the
  `proc-creds-capability` handle it opens at mount, before leaving its
  namespace (`ferric-proc-creds`, `crates/proc-creds`; issue
  [#399](https://github.com/rexlunae/ferric-oxide/issues/399)). `ftruncate` and
  `write` use no IDs: opening the file for writing was checked.
- **`write`** (`Fs::write`, `ext4d::write::write_data`) writes into the
  blocks a regular file already has, as ext4's default ordered mode does: the
  data is written home and flushed without going through the journal, then
  one transaction records the new modification and change times and, when the
  write ends past the old size, the new size (`i_size_lo`, `i_size_high`).
  After a crash the inode therefore never claims data that is not on the
  disk; a crash before the commit leaves the new bytes with the old size and
  times. Every block the write touches is mapped first (extents or indirect
  blocks); a mapped one must be an initialized block of the file inside the
  volume and outside the journal and the fixed metadata (boot and superblock
  copies, descriptor tables, bitmaps and inode tables). Holes and blocks past
  the end are allocated (below). Between the old end and the write, the rest of
  the old last block and every block the file kept past its end (after a
  shrink) are zeroed, and holes are left as they are, so the gap reads as
  zeroes. An unwritten extent is not converted yet, so a write into one is
  refused (`EOPNOTSUPP`) before anything is written. Immutable and append-only
  files are refused (`EPERM`); inline-data, encrypted, verity and journaled-data
  files are not written yet (`EOPNOTSUPP`). Opening for writing needs write
  permission (and read permission unless `O_WRONLY`). A write with
  `O_APPEND` (set at open or later through `F_SETFL`; each write's flags
  decide) goes to the end of the file whatever the cursor, and the kernel then
  moves the cursor to the size `fsize` reports
  ([#244](https://github.com/rexlunae/ferric-oxide/issues/244); see
  [Architecture](ferric-architecture.md#schemes-descriptors-and-services)). The inode's
  size and flags use a generated `simple_endian` native/wire layout, with a byte
  fixture protecting unchanged fields. Every open file is opened again in
  `ext4-view` after a write, so reads see it.
- **Allocation** (`userspace/ext4d/src/write/txn.rs`) reads and changes the
  block and inode bitmaps, the group descriptors' free counts, `bg_flags`,
  `bg_itable_unused` and checksums, and the superblock's free counts, all inside
  the change's one transaction ("Block Group Descriptors", "Block and inode
  Bitmaps" and "Checksums" in "Ext4 Disk Layout"). Both descriptor checksum
  kinds are written: CRC32C with `metadata_csum` (with the bitmaps' own
  checksums) and CRC16 with `gdt_csum`. A descriptor or bitmap whose checksum
  is wrong is not changed (`EIO`). A block goes to the first free one at or
  after a goal (the block after the file's previous one, so a file grows in
  place, or the inode's group), wrapping round the volume; an inode to the
  parent's group or the first one after it with room. Groups still marked
  `BLOCK_UNINIT` or `INODE_UNINIT` are skipped, and the superblock, descriptors,
  bitmaps, inode tables and journal are never handed out or freed. No space
  gives `ENOSPC` before anything is written; the reserved blocks
  (`s_r_blocks_count`) are not held back from other users yet. The group
  descriptor, extent and directory records are each declared once, with
  `simple_endian`'s `#[derive(Endianize)]` (`userspace/ext4d/src/ondisk.rs`),
  shared by lookup, journal mapping and the write path rather than assembled
  from bytes by hand.
- **The extent tree** (`userspace/ext4d/src/write/extents.rs`) maps a new block
  by lengthening the extent before it when the block follows on, and otherwise
  by inserting an extent in the root or in the leaf under it, fixing the index
  keys and the leaf's checksum tail ("Extent Tree" in "Ext4 Disk Layout"). The
  tree does not grow yet: a leaf with no room refuses the write (`EOPNOTSUPP`),
  and a file without extents (an ext3 block map) cannot be allocated to or
  freed from. Truncating cuts the extents past the new end, frees their blocks
  and any leaf or index block left empty, and resets an emptied tree to an
  empty root.
- **`ftruncate` and `O_TRUNC`** (`Fs::truncate`, `ext4d::write::truncate`) need
  a handle open for writing (`EBADF` otherwise) or, at open, write permission.
  A shrink commits the new size and the freed blocks in one transaction and
  then zeroes the rest of the new last block, so a crash leaves the old size or
  the new one; a growth zeroes that tail first and then commits the size, leaving
  a hole. Directories give `EISDIR`.
- **`O_CREAT`** (`Fs::open_as`, `ext4d::write::create`) needs write and search
  permission on the parent directory; `O_EXCL` gives `EEXIST` when the name is
  taken. The new inode is a regular file with an empty extent root, one link,
  the caller's UID, its GID or the directory's when the directory is
  set-group-ID, the open's permission bits, all four times set to now, a
  generation and `i_extra_isize` 32, and the directory's project with `project`.
  The entry (`userspace/ext4d/src/write/dir.rs`, "Linear (Classic) Directories"
  in "Ext4 Disk Layout") goes into the slack of an entry or an unused entry with
  room in the first block that has some, or into a new block added to the
  directory, with the checksum tail with `metadata_csum`. Hashed (htree),
  encrypted, inline-data, case-insensitive and block-mapped directories are
  refused (`EOPNOTSUPP`), as are directories, symbolic links and device files
  (`O_DIRECTORY`, `O_SYMLINK`), and creating on a volume with `quota` (whose
  usage would change). Names of more than 255 bytes give `ENAMETOOLONG`.

A crash at any write leaves the old inode or a journal whose replay gives the
new one. The tests crash a change before each of its eight writes and check
that both ext4d's replay and `e2fsck`'s give one or the other, never a mix;
with `EXT4D_E2FSCK` set (CI sets it) `e2fsck -fy` replays and `e2fsck -fn`
must then find nothing to fix, on every volume the tests leave. The format
comes from the same sources as the replay ("Journal (jbd2)", "Inode Table",
"Inode Timestamps" and "Checksums" in "Ext4 Disk Layout", and experiments with
e2fsprogs 1.47); nothing comes from the Linux kernel or e2fsprogs code.
`tests/futimens.rs` checks each lookup by its effect (times set on the inode it
finds are the ones `ext4-view` then reads at that path, and nowhere else),
including all 200 entries of `basic.ext4`'s `many/` directory (three blocks) and ext3's
indirect-mapped directories, and checks the permission rules, `UTIME_NOW` and
`UTIME_OMIT`, a symbolic link's own times, and `e2fsck` on what is left.
`tests/chmod_chown.rs` checks the mode, owner and group bytes in the inode
(32-bit IDs in both halves), the permission rules of both calls, the set-ID
bits, symbolic links, the `quota` fixture (`quota.ext4.gz`), a volume made for
FreeBSD (`s_creator_os` 3), and a crash before each write of an `fchmod`.
`tests/write_data.rs` writes inside a block, across blocks and whole blocks,
and past the end inside the last block, checks the permission rules, that
other open handles read the new bytes, that unwritten extents are refused with
nothing written (the `write-data` fixture, which also has immutable and
append-only files), that appends from an earlier cursor, from EOF and past
it all write at the end (and are refused on read-only mounts), that
`append_data` returns where it wrote, and that ordinary offset writes still
work, and crashes a write before each of its nine writes.
`tests/alloc.rs` runs on `alloc.ext4.gz` (`metadata_csum`) and
`alloc-gdt.ext4.gz` (`gdt_csum`, 32-byte descriptors): writes past the end and
into holes, extents that grow in place, a full root and a leaf under the root,
`ENOSPC`, truncation down, to zero and up, creation in a block with room and in
a full directory, the refusals, `O_CREAT`, `O_EXCL`, `O_TRUNC` and `ftruncate`
through `Fs`, and the free counts each leaves. Every volume is then checked
with `e2fsck -fn` as it is, without a replay; and a write past the end, a
truncate and a create are each crashed before every one of their writes, with
ext4d's replay and `e2fsck`'s both giving the old state or the new one.

Host tests run against `tests/fixtures/basic.ext4`, made by `mke2fs` with
`tests/fixtures/make-fixtures.sh`, and the journal fixtures above;
`ferric-ext4-test` mounts the same image on the target, and with
`fs.ext4_journal_replay` replays and mounts `journal-v3` (`ext4-journal`), including `symlink_metadata` and refusal of `read_link` on a regular
file. A UID/GID 2000 child must read a public file and receive `EACCES` for
protected files, directories and symlink targets. Host fixtures additionally
cover owner and primary-group access.
The image workflow checks the ext4 markers only for smoke boots, since the
nightly fuzz script runs only the fuzzer and package verification.

## FAT, read-only

FAT and ext4 daemons both use `ferric-fspath` for text path normalization and
stable path-derived inode numbers. ext4d re-exports its existing `normalize`
entry point from the shared crate. Each daemon still walks and validates
components against its own filesystem; the text helper does no lookup or
symlink resolution.

`fatd` (`userspace/fatd/`, features.toml `fs.fat`, off by default) serves a
FAT12, FAT16 or FAT32 volume read-only as a scheme: the EFI system partition, a
USB stick or an SD card. It takes the same arguments as ext4d:

```text
fatd [--offset BYTES] [--length BYTES] DEVICE SCHEME
```

The device is only ever opened for reading. The daemon registers the scheme,
enters the null namespace and serves in the foreground until it is stopped.

- **Reading** is done by the `fatfs` crate (MIT), which the image installer
  already uses to write the EFI partition: the boot sector, FAT type by
  cluster count, the allocation tables, cluster chains and long file names.
  fatd adds the time conversion and the name lookup, written from Microsoft's
  "FAT: General Overview of On-Disk Format" (the FAT32 File System
  Specification, version 1.03). No code comes from Linux.
- **Device:** reads go through `ferric-blocklayer`'s `BlockDevice`, so a
  partition is a `Slice` and FAT on LUKS or LVM is fatd over a volume
  `ferric-blockd` serves. `fatfs` reads the allocation table and directories a
  few bytes at a time; fatd keeps the last 4 KiB it read and serves those
  reads from it, so they do not each cost a whole-block disk read.
- **Names:** directories list each entry's long name, or its 8.3 short name
  when it has none (in lower case when the entry's case flags say so). Lookups
  ignore case and match the short name too, as the specification asks, so
  `/efi/boot/bootx64.efi` and `/EFI/BOOT/BOOTX64.EFI` open the same file, and
  `fpath` gives the names as the directories store them.
- **Owners:** FAT has none. Every file is root's and mode `0444`, every
  directory `0555`, and no caller is refused a read.
- **Read-only:** opens for writing, creating or truncating, and `unlinkat`,
  `ftruncate`, `fchmod`, `fchown`, `futimens`, `frename` and `flink`, fail with
  `EROFS`. The device below refuses writes too, so nothing `fatfs` does can
  change the volume, and access dates are not updated.
- **Limits:** FAT has no inode numbers, so `st_ino` is a hash of the stored
  path (`ferric-fspath`, shared with the other daemons); FAT times have no time
  zone and are read as UTC; `st_atime` has only a date; `st_ctime` is the
  modification time.

The host tests (`userspace/fatd/tests/`) read FAT12, FAT16 and FAT32 images
that `tests/fixtures/make-fixtures.sh` builds with `mkfs.fat` and `mtools`:
long, short and non-ASCII names, a file whose cluster chain is split around
another, a directory over several clusters, deleted entries and a partition
inside a larger disk. CI also runs them on images the runner's dosfstools and
mtools make (`FATD_FIXTURES`). `ferric-fat-test` mounts the FAT32 image on the
target.

### exFAT

With `fs.exfat` (off by default; it needs `fs.fat`), fatd is built with its
`exfat` Cargo feature and also serves exFAT volumes, the format of SD cards and
USB sticks over 32 GiB. It looks at the boot sector's file system name: an
`EXFAT` volume goes to the exFAT reader, everything else to `fatfs`. Without the
option, fatd refuses an exFAT volume with `EOPNOTSUPP` ("built without exFAT
support") rather than as a damaged FAT volume. The parser dependency is optional:
without this feature, fatd compiles only the shared identification constants and
timestamp arithmetic in `ferric-fat-types` (`crates/fat-types/`), not `ferric-exfat`.

The reader is `ferric-exfat` (`crates/exfat/`), a `no_std` crate written from
Microsoft's published "exFAT file system specification" (revision 1.00 of the
format). No suitable maintained crate existed, and no code comes from Linux or
other exFAT implementations. It reads through the same `BlockDevice`, so exFAT
on a partition, on LUKS or on LVM works as FAT does. Its disk records use native
`Endianize` layouts and generated `simple_endian` wire types. A safe slice
adapter reads those fields without casts, including from unaligned buffers;
the crate forbids unsafe code.

- **Checks:** the boot sector's fields and layout, the boot region's checksum
  (sector 11), the up-case table's checksum, and every directory entry set's
  checksum. The up-case table's declared length must be even and at most
  128 KiB before its buffer is allocated or its payload read; compressed tables
  cannot expand beyond 65536 UTF-16 entries. A critical entry type it does not know is an error; benign ones
  are skipped. The allocation bitmap must cover every cluster, the root
  directory's chain is refused once it passes the 256 MiB a directory may be
  (before anything is read into memory), and each file's FAT chain is checked
  on its first read to end exactly where the file's length says, so a chain
  that loops or ends early is an error rather than repeated or missing data.
- **Names** are compared through the volume's own up-case table, as the
  specification asks; exFAT has no short names. `fpath` gives the names as
  stored.
- **Data:** cluster chains are followed through the active FAT, or not at all
  for files marked `NoFatChain` (one contiguous run). Each open file keeps
  where its last read ended in the chain, so sequential reads do not walk it
  from the start. Bytes past a file's valid data length read as zeros.
- **Times** are kept to 10 ms and converted to UTC with the zone offset exFAT
  records (as UTC when it records none); unlike FAT, `st_atime` has the time
  of day.
- **Free space** for `statvfs` is counted from the allocation bitmap.

`crates/exfat/tests/fixtures/make-fixtures.sh` builds two images (4 KiB and
512-byte clusters) with `mkfs.exfat` and fills them through a loop mount, with
the same tree as the FAT images plus a `big.bin` whose clusters are a real FAT
chain; it checks them with `fsck.exfat`. The crate's own tests and fatd's
(`tests/exfat.rs`, with `--features exfat`) read them, and CI also runs both on
fresh images. `ferric-fat-test` mounts the 4 KiB image on the target too, and
prints `FERRIC_TEST_SKIP exfat` when fatd was built without it.

## Block layers: LUKS and LVM, read-only

`ferric-blocklayer` (`crates/blocklayer/`) is a stack of read-only block
layers, each a `BlockDevice` (a size and a positioned read) built on the
devices below it, so they nest in whatever order the disk was set up in:

- **`Slice`**: a byte window of a device, such as a partition.
- **`Crypt`** (feature `luks`): opens a LUKS1 or LUKS2 volume through
  `ferric-luks` (header, passphrase, volume key, data segment) and decrypts
  AES-XTS sectors of 512 to 4096 bytes with `plain64` IVs, or `plain` ones,
  which wrap to 0 at sector 2^32 (2 TiB in). Whole sectors are
  decrypted in the caller's buffer; a partial sector at either end goes through
  one sector of scratch space. Segments that are flagged (reencryption),
  integrity-protected, or more than one are refused.
- **`Lvm`** (feature `lvm`): reads every PV's label and metadata through
  `ferric-lvm`, takes the newest metadata (highest `seqno`), matches each PV of
  the group to a device by its label's UUID, and splits reads wherever the
  logical volume moves to another extent run, stripe chunk or PV. Every PV of the
  group must be given; mirror, RAID, thin, cache and snapshot segments are
  refused.
- **`Stack`**: one type for a stack chosen at run time, whose error
  (`StackError`) keeps each layer's error in its source chain.

The crate is `no_std` (`alloc` for the LUKS, LVM and `Stack` layers) and has
no `unsafe` code. It builds for bare-metal targets, with
`RUSTFLAGS="--cfg aes_force_soft"` and `ferric-luks/force-soft` where SIMD is
not available, as for the bootloader.

**IVs of large sectors.** The LUKS2 specification (1.1.4, section 3.3) gives a
crypt segment's `sector_size` and its `iv_tweak` ("the starting offset for the
Initialization Vector") but not the unit the IV counts in when sectors are
larger than 512 bytes. This was settled by experiment, without reading any
implementation's source: cryptsetup 2.7 encrypted a volume with 4096-byte
sectors (`crates/blocklayer/tests/fixtures/make-fixtures.sh`), and its data
decrypts only when the IV of the sector at byte `b` of the segment is
`iv_tweak + b / 512`; counting in 4096-byte units gives noise from the second
sector on. So the IV always counts 512-byte units (`ferric_luks::data::IV_UNIT`),
and the fixture test `lvm_on_luks_with_4k_sectors_decrypts` reads sectors whose
IVs differ under the two readings.

`ferric-blockd` (`userspace/blockd/`, features.toml `fs.luks` and `fs.lvm`, off
by default; each builds in its layer) serves the top of a stack as a read-only
scheme:

```text
ferric-blockd SCHEME STEP...
  dev:PATH              push a disk, partition or image file
  slice:OFFSET:LENGTH   the top volume's bytes OFFSET..OFFSET+LENGTH (LENGTH "-": to the end)
  luks:KEYFILE          the LUKS volume on the top volume
  lvm:NAME              logical volume NAME of the group whose PVs are all the volumes so far
```

For example, LVM on LUKS on a partition, with ext4 on the logical volume:

```text
ferric-blockd root dev:/scheme/disk.nvme/0p2 luks:/etc/keys/root lvm:root
ext4d /scheme/root rootfs
```

- **Disks:** a Redox disk scheme serves only whole, aligned blocks, so every
  read is widened to the device's blocks (`st_blksize`): the aligned middle goes
  straight into the caller's buffer and a partial first or last block through a
  one-block bounce buffer.
- **Passphrase:** the whole content of `KEYFILE`, byte for byte (a trailing
  newline is part of it), as cryptsetup reads `--key-file`; never from the
  command line. The daemon reads key files and opens devices before it enters
  the null namespace.
- **Access:** the scheme holds one file, the volume, at its root. Only UID 0
  may open it (it is decrypted data), and the scheme root handle itself serves
  no data or metadata (`EBADF`), so every read goes through a checked open.
  Opens for writing, creating or truncating, and writes, `ftruncate`, `fchmod`, `fchown` and `futimens`, fail
  with `EROFS`. Reads stop at the end of the volume.
- **Limits:** read-only; no keyslot management, tokens, detached headers or
  reencryption; ciphers other than AES-XTS (`plain`/`plain64`) are refused;
  started by hand or at boot by `ferric-unlock` (below), not by the installer
  or the bootloader.

The fixtures (`crates/blocklayer/tests/fixtures/`, made by `make-fixtures.sh`
as root with cryptsetup, lvm2 and Python's `cryptography`, no device-mapper)
hold a known byte pattern in every volume: LUKS2 (512-byte sectors) on an LV
split over two extent runs, an LV on LUKS2 with 4096-byte sectors, and LUKS1
data OpenSSL encrypted with the key of `crates/luks/tests/fixtures/luks1.img`.
Bytes no test reads are zeroed to keep them small. `ferric-blocklayer-test`
serves the same images through `ferric-blockd` on the target.

### Unlocking at boot

With `fs.unlock_at_boot` (File systems menu, default `false`, needs `fs.luks`
or `fs.lvm`), the `ferric-blockd` package also holds `ferric-unlock` and the
init unit `05_ferric-unlock.service`. Init runs it once, as a oneshot, after
the base services (`00_*`) and before the network and console (`10_*` and up),
so the volumes are served before the services that use them start; a service
can also name the unit in `requires_weak`. It reads `/etc/ferric/crypttab`:

```text
# NAME   STEP...                                               [FILESYSTEM:SCHEME]
home     dev:/scheme/disk.nvme/0p2 luks:/etc/keys/home lvm:home ext4:home-fs
scratch  dev:/scheme/disk.nvme/0p3 luks:/etc/keys/scratch
```

Each line is a `ferric-blockd` command line (the scheme name, then the steps),
with an optional last field `ext4:SCHEME` that has `ext4d` (`fs.ext4`) mount
the volume at `/scheme/SCHEME`. `#` starts a comment, and every scheme name in
the table must be unique. For each line in order, `ferric-unlock` refuses the
line if `/scheme/NAME` is already served, starts `ferric-blockd`, and waits up
to 60 seconds (LUKS key derivation is slow on purpose) for the daemon's
readiness line (`crates/ready`, `ferric-ready`): started with
`FERRIC_READY=stdout`, `ferric-blockd` and `ext4d` write `ready` to stdout once
they have registered their scheme themselves, so another process's scheme of
the same name is never taken for the volume. A daemon that exits, says
anything else or misses the deadline has failed, and one still running is
killed, so a volume cannot appear after its failure was logged. Then it does
the same for the file system daemon. The daemons keep serving after it exits. A line that fails
is logged with its whole error chain and does not stop the others; a table
that does not parse starts nothing; with no table it does nothing. The table
is Ferric Oxide's own format (`userspace/blockd/src/crypttab.rs`), shaped like
a crypttab line.

- **Passphrases** come from key files only (`luks:KEYFILE`); there is no prompt
  on the console yet, and the key files must be readable at boot, so put them
  on the root file system or an already-unlocked volume.
- **RedoxFS** cannot be mounted this way: it opens its disk for writing, and
  `ferric-blockd` serves volumes read-only. `redoxfs:SCHEME` is refused with
  its own error.
- **ext4 journals:** a volume that needs recovery is served from ext4-view's
  in-memory view of the journal. With `fs.ext4_journal_replay`, `ext4d` tries
  to replay it onto the disk instead, cannot open the read-only volume for
  writing, and does not mount it.
- **Root:** this unlocks volumes after the root file system is mounted; an
  encrypted root (unlocked by the bootloader or initfs) is not covered.

`ferric-blocklayer-test` installs a table with LVM on LUKS from a key file and
an ext4 volume, and its `blocklayer-unlock-boot` step reads both back.

## Kernel-bypass network queues

`ferric-netq` (`crates/netq`) is the ABI of the kernel-bypass network queues
(roadmap Phase 2.5, design in `io/netbypass-design.md` in the project files),
and the driver's side of copy mode. It is `no_std` with no `unsafe` code and
is host-tested. `drivers.net_bypass = true` (Drivers menu, default `false`,
needs `kernel.regbuf`) builds `driver-network` with its `bypass` feature
(through `e1000d/bypass` and `virtio-netd/bypass`), which adds the `queue`
path in copy mode to both drivers. Without
the option the network schemes have no `queue` path, as upstream.
Zero-copy mode, `igbd` and unprivileged sockets come in later changes.

An application opens `queue` beneath a network scheme
(`/scheme/network.<nic>/queue`), registers a UMEM (a regbuf region split into
2 or 4 KiB frames) and exchanges frames with the driver through four rings in
shared memory: Fill and TX from the application, RX and Completion from the
driver. Filters say which received frames go to the socket instead of
netstack.

- `umem`: frame geometry, and the check that an offset names one of its
  frames.
- `desc`: the ring entries (8-byte frame entries for Fill and Completion,
  16-byte packet descriptors for RX and TX), checked against the UMEM on
  decode, since neither side trusts the other.
- `frame`: the Ethernet, VLAN, IP and TCP/UDP header fields filters match on.
  Priority tags (VLAN ID 0) name no VLAN, as in IEEE 802.1Q.
- `filter`: steering filters (an exact match, every frame of the port, or a
  secondary MAC address), their validation, a canonical 64-byte encoding and
  the software match copy mode will use. A match can select one VLAN ID or
  untagged traffic.
- `call`: the queue socket's `SYS_CALL` requests and the statistics record.
  `Attach` passes the UMEM grant and the ring grant as `CallFlags::FD`
  descriptors (the kernel gives a scheme only the first metadata word of such
  a call), then `Bind` starts the queue with its parameters (frame size, ring
  sizes, mode, CPU, and `BindFlags`) in a 32-byte payload. `Own`,
  `AddFilter`, `RemoveFilter`, `Kick` and `Stats` follow. Every request fits
  the three metadata words the kernel passes on a plain call.
- `own`: port ownership and TX validation. `Own` passes a netstack `udp` or
  `tcp` socket bound on a port (another `CallFlags::FD` call). The driver
  reads the port from the socket's path, `/scheme/udp/<remote>/<local>`, and
  keeps the socket open, so netstack keeps the port reserved; an `Own` of a
  port the socket already owns keeps no second descriptor. netstack is itself
  a client of the driver's scheme, and its frame reads wait on the driver's
  request loop, so the driver asks for the path on a helper thread and parks
  the `Own` request until the answer is in (scheme-utils' `ReadinessBased`
  re-polls an fd-passing request whose handler returns `EWOULDBLOCK`). The
  helper wakes the request loop through a pipe made before the driver enters
  the null namespace, which each network driver's event loop watches next to
  the scheme socket (`NetworkScheme::wake_handle`). Asking
  from the request loop deadlocked the two whenever netstack was in a read
  (#323). `NetworkScheme::new` makes the scheme socket and the pipe before it
  initialises the adapter; if either, or the scheme registration, fails it
  returns a `NetworkSchemeError` rather than panicking, and every network
  driver logs that error with its full source chain
  (`common::exit_with_error`) and exits without reporting readiness to init
  (#325). The netstack
  socket must be bound to one address: one bound to `0.0.0.0` (or `::`) is
  refused with `EINVAL` (`OwnError::UnspecifiedAddress`), since owning a port
  on every address would let the socket send from any source address. So an
  owned port is always an (address, port) pair. A filter on a TCP or UDP
  destination port needs that port owned on the filter's destination
  address, which it must name. TX validation drops a frame unless it has the
  NIC's source MAC, no VLAN header (a priority tag counts), and is TCP or UDP
  from an owned port and that port's address: the source IP is checked on
  every validated frame, so a socket cannot spoof another host on its
  network. Validated TX sends no IP
  fragments, the first one included, since a fragment's ports cannot be
  checked without reassembly; `BindFlags::RAW_TX` skips validation and is the
  supported path for fragments and anything else it does not cover. Dropped frames still
  come back on Completion and are counted in `Stats::tx_rejected`. The path
  check guards against mistakes, not a hostile root, since queue sockets are
  root's and root can serve any scheme. Unprivileged sockets will need the
  kernel to vouch for the scheme that answered.
- `ring`: the four rings on `ferric-ring`'s index protocol. `RingLayout`
  places them in the ring grant (one header page of indices and flags, then
  each ring's slots on pages of their own, Fill, RX, TX, Completion), and
  hands each side its producers and consumers. A peer's out-of-range index is
  `ferric-ring`'s `RingError::Corrupt`, and the driver sets `NEED_WAKEUP` before it sleeps on
  an empty Fill or TX ring, so the application only `Kick`s when asked.
  `CopyQueue::transmit` also leaves `NEED_WAKEUP` set on TX when it stops with
  entries still there, because its budget ran out or Completion was full: the
  driver sends only when kicked, so the application must kick again (after
  reaping Completion) for the rest. Each `transmit` clears the flag first.

- `copy`: one socket in copy mode (`CopyQueue`): up to 16 filters, the copy
  of a matched received frame into the next Fill frame and onto RX, and the
  copy of TX frames out of the UMEM for the NIC, handed back on Completion
  only when it has room, so no frame is lost. Frames that cannot be delivered
  are dropped and counted in `Stats`. UMEM and ring memory are seen as atomic
  words, so the application writing them at any time cannot cause undefined
  behaviour. `write_frame` and `read_frame` are those copies; applications
  use them for their side too.

In `driver-network` (`src/bypass.rs`), `Attach` maps both grants read-write
and shared; each must be a read-write grant of whole pages. `Bind` starts the
socket in copy mode (`Mode::ZeroCopy` fails with `ENOSPC`). While any socket
is bound, every tick drains the adapter, gives each frame to the first socket
with a matching filter (`ferric_netq::copy::offer`; `EVENT_READ` is posted
only when a frame reached the socket's RX ring), and keeps the rest, in
order, for netstack's reads (up to 256 frames; the oldest is dropped beyond
that). `Kick` sends up to 256 TX packets through the adapter, after TX
validation unless the socket was bound with `RAW_TX`. A filter on a port the
socket does not own fails with `EACCES`, and an `Own` with anything but a
netstack TCP or UDP socket bound to one address with `EINVAL`. Every TX
descriptor is checked before its frame is read: its offset must be the start
of one of the socket's UMEM frames, its length at most a frame and its
reserved flags clear, so the driver never copies (or, in a later zero-copy
mode, DMAs) from outside the registered pages; a descriptor that fails is
counted in `Stats::invalid_descriptors` and is not handed back on Completion,
since it names no frame of the socket's. A socket whose rings turn
out corrupt, or whose grant its owner revokes (checked on every tick and
call), is stopped, and its calls fail with `EIO`; a socket stopped during a
pass gets none of that pass's later frames. Closing a socket unmaps its
grants and closes its netstack sockets. Every queue socket is root's, since
the scheme root is root-only, so any socket may ask for raw TX.

`ferric-netq-test` (`recipes/tests/ferric-netq-test`, in the CI smoke image)
is the on-target test. It checks netstack answers an ICMP echo to the
gateway, attaches a UMEM and a ring region to a queue socket on the NIC's
driver (e1000d; one CI boot uses a virtio-net card and virtio-netd), and
checks the refusals (calls before `Bind`, a zero-copy `Bind`, a second
`Bind`, an unknown filter, a short `Stats` payload) and that `Mode::Auto`
runs in copy mode. With an ARP filter it sends an ARP request for the
gateway through its TX ring and receives the reply on RX, while netstack's
echo still works beside it; with an ICMP filter it sends its own echo
request and receives the reply; this socket is bound with `RAW_TX`. A second
socket, bound without it, owns a UDP port through a netstack socket bound to
the interface's address. Filters on unowned ports or on the owned port at
another address, an `Own` with a file and an `Own` with a socket bound to
`0.0.0.0` are refused. From that port it sends one TFTP read request to
QEMU's gateway, verifies the exact fixture bytes in DATA block 1, and sends
the final ACK to the server's transfer port. The fixture follows
[RFC 1350](https://www.rfc-editor.org/rfc/rfc1350.html), uses octet mode and
fits in one block. This checks owned-port TX and RX without a public DNS
resolver or external network. It then has four spoofed frames dropped and
counted: a foreign source MAC, an unowned source port, the owned port from another source
address, and ICMP. `netq-tx-bounds` puts TX descriptors outside the UMEM on
TX (past its end, near the top of the address space, inside it but not at a
frame's start, longer than a frame, with a reserved flag) and checks each is
counted as invalid and none is sent. A TX benchmark then sends 20,000 60-byte
UDP frames through the socket and the same number through netstack's UDP
socket, and prints both rates (`FERRIC_BENCH netq-tx-udp60`), and a latency
benchmark (`netq-latency`) times 200 ICMP echoes to the gateway through the
socket's rings and 200 through netstack's `icmp` scheme, both polled without
sleeping, and prints the p50 and p99 of each (`FERRIC_BENCH netq-echo-rtt`).
These are QEMU numbers, for trend only. Last, it
checks the counters, closes both sockets with requests in flight, and checks
netstack answers again. It skips when the driver has no queue sockets or
there is no `kernel.regbuf` scheme.

`scripts/ferric-ci/boot-smoke.sh` enables QEMU's read-only TFTP server and
serves only `recipes/tests/ferric-netq-test/files/fixtures/ferric-netq.txt`
from a temporary directory unique to that boot, removed on exit. For a
manual QEMU run of this test image, add
`tftp=/absolute/path/to/recipes/tests/ferric-netq-test/files/fixtures` to
its `-netdev user,...` argument. The guest expects the server at its default
gateway. A missing server, wrong payload or missing reply fails `netq-udp`
within ten seconds; it does not skip or retry the request. QEMU documents
the server under its [user-network options](https://www.qemu.org/docs/master/system/invocation.html#network-options).
The host protocol tests check the request and ACK byte fixtures, the chosen
server port, address and port matching, malformed headers and altered,
truncated or extended payloads.

Frame formats follow IEEE 802.3, IEEE 802.1Q, RFC 791, RFC 8200, RFC 768 and
RFC 9293, parsed with the `etherparse` crate.
