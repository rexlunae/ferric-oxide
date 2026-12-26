# Memory and CPU protection

These mechanisms are integrated into the x86-64 kernel, loader and runtime.
Defaults here refer to a build configured through `ferric.toml`, not a direct
kernel Cargo build or a top-level build without that file.

## Kernel heap

The kernel global heap uses `ferric-heap` (`crates/heap`) around the crates.io
`rlsf` TLSF implementation, under its MIT license option. Segregated free lists
replace the former address-ordered first-fit scan, whose lock hold time grew with
fragmentation. A single global spinlock still serializes heap operations. The
kernel package includes both dependency MIT notices in
`/usr/share/licenses/kernel/` (sources in `crates/kernel/licenses/`).

The initial region and subsequent contiguous growth are mapped in one-MiB
increments. The adapter tracks mapped and incorporated lengths separately,
including unused trailing bytes when it appends a region, so allocations can span
mapping boundaries. Ownership transfer requires exclusive permanently mapped
storage with provenance for the combined region. Freeing requires the exact
original allocation layout. Reinitialization and noncontiguous growth are rejected
without changing live allocations. Heap memory is not unmapped or returned to the
physical allocator.

TLSF bounds local allocation/deallocation bookkeeping, **not** global lock wait,
heap growth, physical-page allocation or TLB shootdown time. Hard IRQ paths must
still avoid allocations and destructors that might enter the allocator: an
interrupt cannot acquire a lock held by code it preempted. The remaining Phase S
preemption and latency audit includes these costs.

[Validation](ferric-testing.md#kernel-heap-regions) describes host ownership/growth
regressions, Miri, the fragmentation comparison and native checks. This adapter
adds no allocator choice or fallback and changes no feature defaults.

## CPU state and feature policy

`kernel.cpu.*` options generally choose `always`, `auto` or `never`. The
kernel build script reads generated CPU policy and compiles or patches the
appropriate paths. Automatic CPU alternatives require
`kernel.self_modifying`; without it, automatic alternatives become disabled.
An `always` policy requires the relevant hardware rather than silently falling
back.

`crates/kernel/src/arch/x86_64/alternative.rs` enables the selected extended
state components in XCR0 and sizes XSAVE areas from CPUID. It supports AVX,
and, when selected and supported, AVX-512 opmask and ZMM components.
`src/context/arch/x86_64.rs` saves and restores that state across context
switches using the selected XSAVE/XSAVEOPT paths. v3 requires XSAVE; v4 also
requires AVX-512 state. This support is implemented, rather than a future
requirement for using v4.

SMAP and FSGSBASE retain the same policy model. SMAP limits supervisor access
to user mappings; FSGSBASE provides the selected fast FS/GS-base operations.
CPU baseline validation is in `arch/x86_64/cpu_level.rs`.

Saved CPU-state buffers use `ferric-aligned-buffer` (`crates/aligned-buffer/`).
It retains each allocation's exact layout for deallocation and uses the same
implementation in host tests and the kernel. Empty buffers require no allocation;
invalid alignments and oversized layouts return typed errors. Kernel context
creation maps allocation failures to `ENOMEM`. The buffer holds initialized bytes
rather than arbitrary zeroed Rust types, so it needs no unsafe zero-validity trait.

On x86-64, relibc also preserves vector state across standard and realtime signals
and resumable exceptions. The public `ucontext` keeps its existing x87/XMM/YMM
layout. A private 1,600-byte spill saves the upper halves of zmm0-zmm15,
zmm16-zmm31 and k0-k7; it is restored after the YMM loads, whose VEX encoding
clears the upper ZMM halves. Realtime dequeue uses a per-thread scratch area
before a handler stack has been selected. Ordinary handlers use private stack
space below the public context, including on an alternate signal stack.
Every thread reserves the additional 1,600 bytes of TLS scratch. The extra
1,600 stack bytes are reserved only when AVX-512 state is enabled.

The runtime checks CPUID and XCR0 before using AVX or AVX-512 instructions.
AVX512F processors use 16-bit mask moves; AVX512BW processors preserve all 64
mask bits. The shared spill instructions follow the Intel instruction reference,
and exception entry also preserves YMM state. On x86-64 Redox the minimum
alternate stack (`MINSIGSTKSZ`) is now 8 KiB and the recommended `SIGSTKSZ` is
16 KiB, to accommodate the private spill and runtime frames. Applications with
fixed smaller alternate stacks must enlarge them. The extra ZMM/mask state is
preserved privately and is not exposed for editing through the legacy context.
[Signal-state validation](ferric-testing.md#x86-64-signal-state) covers each path.

The boot-time `rmm::BumpAllocator` requires an unsafe constructor: its caller
must transfer exclusive ownership of disjoint, aligned, writable mapped areas.
It rejects zero or overflowing frame requests
before advancing its cursor. An initial offset beyond every memory area produces
an exhausted allocator with zero remaining capacity. Its host tests cover these
boundaries and zeroing/disjointness of allocations in the software memory model.
These checks do not validate real page-table or TLB operations.

An empty kernel wait condition can be destroyed without acquiring a lock or
creating another clean lock token. This covers drained page-cache objects and
queues closed during RedoxFS startup, including with `kernel.drop_panic` enabled.
Explicit scheme-buffer release also cleans up after a copy-back fault and
returns its errno without entering the unexpected-Drop diagnostic. The syscall
fuzzer's fixed regressions pass a read-only mapped byte as read/write call
output and require `EFAULT`, including with `kernel.drop_panic` enabled.
Capture preparation retains ownership of head/tail buffers and records its
mapped prefix until admission succeeds. A copy-in or mapping failure releases
that partial capture after dropping the map lock. Fixed regressions fault both
aligned and unaligned inputs, then require a successful write to confirm the
borrowed syscall buffers can be reused.
Image CI enables `kernel.drop_panic` to enforce these explicit-cleanup paths.
The diagnostic still catches implicit destruction of a nonempty wait list;
callers that hold a token use explicit notification/destruction paths. Host
tests compile the actual ordered-lock and wait-condition modules and verify
empty destruction while another lock is held. They do not emulate scheduling.

### ARM64 signal arguments

In relibc, `redox-rt/src/arch/aarch64.rs` saves an interrupted program's
integer registers in the order defined by `ArchIntRegs` and restores them
after the signal handler. In particular, the saved x2 slot precedes x1.
Reversing that pair swaps arguments when execution resumes: a signal arriving
during the dynamic loader's `memcpy` can replace its byte count with its source
address and make an otherwise ordinary `ls` launch fault. The signal frame
now saves that pair in the same order as its restore sequence.

ARM64 also defers signal delivery while a system call is executing. The SVC
exit first publishes the result in x0, then selects a pending handler, so its
saved x0 is the result rather than the call's original argument. In particular,
an interrupted startup `yield` must return zero; restoring its sentinel `-1`
argument instead made relibc's host check abort a valid executable.

The `ferric-signal-test` recipe exercises asynchronous delivery with a source
pointer in x1 and a length in x2, then checks repeated dynamic command
launches; see [validation](ferric-testing.md#arm64-signal-return-regression).
It also verifies SIMD registers and FPCR/FPSR across a handler that deliberately
clobbers them. The trampoline preserves SIMD state privately below the public
integer frame; the opaque ARM64 `ucontext_t` layout remains unchanged.

## Port-I/O authorization

Port-I/O access through `kernel.proc` is authorized at the request using the
calling thread's effective UID: only root can enable the current all-ports
bitmap. A thread descriptor opened before dropping privileges grants no
exception. This does not revoke access already enabled as root; bounded,
delegable port capabilities remain planned. See the
[security chapter](./security.md#users-and-root) and the
[on-target authorization test](./ferric-testing.md#port-io-authorization).

## Address randomization and guards

| Option | Integration | Limits |
| --- | --- | --- |
| `kernel.kaslr` (default `true`) | `arch/x86_64/kaslr.rs` chooses a randomized, 1 GiB-aligned base for the linear physical-memory map | The initial loader/boot-stack mapping remains reserved |
| `kernel.kaslr_image` (default `true`) | UEFI bootloader and `crates/elfreloc/` replay retained relocations and slide the kernel within its reserved window | Needs retained relocations and entropy; fallback is the link address |
| `kernel.aslr` (default `true`) | Kernel address spaces randomize the search start for non-fixed mappings; relibc `redox-rt` randomizes the main stack and reserves its guard | Fixed mappings, including non-PIE executable mappings, are not moved |
| `kernel.prot_none` (default `true`) | Kernel page-table permissions make `PROT_NONE` inaccessible from user mode | Kernel-mediated access on behalf of syscalls is a separate permission path |

`crates/hwrand/` supplies layout randomness from x86-64 RDRAND. It returns
`None` if unavailable, allowing the caller to keep the fixed layout. This is
layout entropy, not a general cryptographic key generator. Randomization
therefore depends on available hardware and the selected build.

Exec sets the minimum address for later non-fixed mappings from the ELF image
spans, including the interpreter. It does not raise that minimum to an arbitrary
argument/environment mapping: best-fit placement can put that buffer above the
randomized stack. Making its end a hard minimum confined future library and heap
mappings to the remaining stack-ASLR gap (at most 16 GiB), sometimes returning
`ENOMEM` for ordinary library loads despite ample physical RAM
([#300](https://github.com/rexlunae/ferric-oxide/issues/300)). The existing grant
protects the argument/environment buffer from overlap. `ferric-aslr-test` reserves
and releases 32 GiB of `PROT_NONE` virtual space to detect this limit without
committing data pages, then checks address variation between executions.

The ELF relocation helper validates every relevant relocation before applying
any. It supports the absolute and PC-relative relocation forms needed by the
linked kernel and ignores relocations for unloaded debug sections. Unsupported
or overflowing relocations return typed errors. Kernel stack traces translate
back to link addresses so they can be compared with `kernel.sym`.

The runtime maps guard pages below allocated thread stacks, and its exec path
also reserves a main-stack guard. With `kernel.prot_none`, user access to a
guard faults instead of reading ordinary mapped memory. The guard and ASLR
image tests exercise these behaviors.

## Loading dynamic objects

`ld.so` maps only the start of each object that loading reads: up to the end of
its program header table or of the last part of the file a program header
covers, decided from the object's first 4 KiB (`crates/relibc/src/ld_so/`,
`image::loaded_len`). The section headers and the sections no segment holds, such
as debug information and the full symbol table, usually follow and stay
unmapped; an object whose headers are not in its first 4 KiB is mapped whole.
This matters because a scheme fills a file mapping when it is made: RedoxFS
reads the whole mapped range into a buffer of its own and holds it while the
file is in use (see [RedoxFS mapping buffers](#redoxfs-mapping-buffers)). With
`build.debug = true`, `cosmic-comp` is a 392 MiB file of which loading uses
26 MiB, and mapping it and the libcosmic example whole ran a 2 GiB guest out of
memory, which panics the kernel
([#372](https://github.com/rexlunae/ferric-oxide/issues/372)).

## RedoxFS mapping buffers

RedoxFS backs each mapped file with one buffer of its own
(`userspace/redoxfs/src/fmap.rs`). It reads a range into the buffer when the
range is first mapped, counts the mappings of every page range, and writes a
range back, clamped to the file's size, when the kernel unmaps a shared writable
mapping of it. Stores through a private mapping are never written back. Writes
through the file update the buffered copy, so later mappings see them.

The buffer and its accounting are freed once the file is no longer in use: no
open description of it remains and every mapping is gone, whichever happens
last. A file that stays open keeps its buffer between mappings, so mapping it
again does not read it again. Before this, RedoxFS kept every buffer until it
exited, and a removal spanning several ranges left all but the first counted, a
`range-tree` 0.1.0 bug fixed in 0.1.1
([#373](https://github.com/rexlunae/ferric-oxide/issues/373)). Host tests in
`userspace/redoxfs/src/fmap/tests.rs` cover release, write-back, multiple
mappers and partial unmaps.

Freeing a buffer never leaves a process mapping freed memory. Each mapping holds
its own reference to every frame: shared mappings take `RefKind::Shared` in
`Grant::borrow_fmap`, and private ones take copy-on-write references through
`Grant::copy_mappings`. A frame is deallocated only when its last reference goes,
after the TLB shootdown (`handle_free_action`). The kernel also sends `funmap`
only after it has unmapped the process's pages and shot them down, whether the
mapping goes through `munmap` (of all or part of it), process exit or `MAP_FIXED`
replacement. `mremap` used to drop the `funmap`s for mappings that shrinking or
a fixed destination removed, so their buffers and descriptions were never released
and shared write-back was lost. It now sends them (`syscall::fs::mremap`). The
`fmap` module documentation gives the code references.

## Mapping ranges stay inside user space

User space ends at `USER_END_OFFSET` (2^47, `0x0000_8000_0000_0000`, on
x86-64 with four-level paging). The grant table of an address space keeps
its grants and free holes only below that limit, so a span that leaves the
range is not accounted for, and one whose end wraps past the top can make a
later selection hand out pages that a grant already owns. The address space
then panics on the overlap assertion in `UserGrants::insert`; the syscall
fuzzer found this through `fmap` and `mremap` with addresses in the kernel
half.

Every entry point rejects such a span before it reaches the grant table:

| Entry point | Validation |
| --- | --- |
| Anonymous `fmap` (memory scheme) and `proc` mappings | `PageSpan::validate_nonempty` on the requested range |
| `fmap` of a scheme file descriptor (`fmap_inner`) | the page count must fit in `USER_END_OFFSET`, and a `MAP_FIXED` address plus that size must end below it |
| `funmap` | the aligned length must be representable and the range must validate |
| `mremap` | both the old and the new range must validate |
| `AddrSpace::r#move` (proc transfer, `mremap`) | the destination size and, for a fixed base, base plus size must stay below `USER_END_OFFSET`, because it inserts a grant without calling `mmap` |
| `AddrSpace::mmap` | last check for every caller: the span size and, for a fixed base, base plus size are compared with `USER_END_OFFSET` before any hole or grant is touched |

The `AddrSpace::mmap` check runs inside the region that emits `mm.map`, so a
rejected span is recorded in kernel traces like any other failed mapping. The
hole bookkeeping also saturates and checks its arithmetic, so an unvalidated
span cannot wrap a hole end into a smaller address and pass the fit test in
`find_free`, and a hole can never replace an existing one in only one of the
two indexes. The `ferric-syscall-fuzz` regression calls repeat the requests
that found these bugs on every run: `mremap` and an anonymous `fmap` with
`MAP_FIXED` at the top of the kernel half, a file-backed `fmap` with
`MAP_FIXED` whose end leaves user space, and a `funmap` length with no aligned
value.

### Prepared lazy borrowed mapping faults

The fault handler for `Provider::FmapBorrowed` begins a fresh reply slot before
sending `RequestMmap`. Under the context write lock it registers a wait only
if no reply is ready. `ProvideMmap` uses that same lock to publish the frame
and make a registered waiter runnable. A reply before registration therefore
requires neither blocking nor a scheduler switch; a reply after registration
has a waiter to wake. Responses are consumed once, and each new request
clears stale state. If request dispatch fails (currently, for example, request
tag allocation), the fault becomes `PfError::Segv` rather than a kernel panic.
An unavailable user scheme also produces that fault.

This remains a prepared path: `fmap_inner` hardcodes `mapping_is_lazy=false`,
and no current scheme answers `RequestMmap`. Ordinary `fmap` cannot exercise
it. Enabling it needs both lazy mapping creation and a responder. The actual
reply-slot state machine is included in host/Miri helper tests for both
reply/park orders, stale replies, duplicates and failed dispatch cleanup;
those tests do not emulate a user-copy fault or a hardware context switch.

### Out of memory in a page fault

A fault on a user address, raised by user mode or by a kernel copy to or from
user memory (usercopy), first tries to map the page: demand paging, copy on
write, or a borrowed mapping. That can fail for lack of memory, when no
physical frame is free or a page reference count would overflow
(`PfError::Oom`). The handler used to panic there (`todo!("oom")`,
[#372](https://github.com/rexlunae/ferric-oxide/issues/372)); it now fails
the faulting operation instead, through the same paths as a refused access:

- A usercopy fault makes the copy fail, and the system call returns `EFAULT`.
  `futex`, which corrects the page tables itself, still returns `ENOMEM`.
- A user-mode fault is unhandled. On every architecture the fault path
  delivers it as an exception to the faulting thread, which `redox-rt` turns
  into a signal (`SIGSEGV` for a page fault on x86_64, whose default action
  ends the process); a thread with no
  exception handler, or one that faults again while handling the exception
  (for example because its handler also needs a page), is ended by the kernel
  with the exception as its status.

A failed fault does not leak memory. When a page table on the path cannot be
allocated, the handler unlinks the empty tables it added and frees them, along
with a zeroed frame it allocated for the page, after the TLB shootdown. It
also gives back a reference it took on a frame borrowed from another address
space. Without that, each retried fault would hold more memory. One mapping
can remain: a fault on a page borrowed from another address space may first
map the missing source page there. That page belongs to the source's grant,
which frees it, and a retried fault reuses it.

The kernel logs a warning naming the address, and with `kernel.trace_mm` the
`mm.page_fault` record has the `out of memory` outcome. No process is exempt:
a service the system needs, such as `redoxfs`, fails as it would on any other
fatal fault, and the kernel keeps running. Choosing a victim to free memory
(an OOM killer), a distinct signal such as `SIGBUS`, or protecting essential
services are not implemented. The decision is in
`crates/kernel/src/memory/fault_outcome.rs` and is host-tested by
`crates/kernel/tests`; no boot test exhausts memory yet.

## KPTI and PCID

`kernel.cpu.kpti` defaults to `auto`. It enables kernel page-table isolation
on Intel CPUs that do not report `RDCL_NO`; the automatic policy leaves it
off on AMD and on Intel CPUs reporting that protection. `always` forces the
path for validation.

Each address space has a user shadow page table mapping very little kernel
memory. System-call and interrupt entry switch to the kernel table; return
switches back. The minimal entry mappings and per-CPU entry stacks make those
transitions possible. The implementation is in `arch/x86_64/kpti.rs`,
`arch/x86_64/interrupt/` and the x86-64 `rmm` page-table code.

`kernel.cpu.pcid` defaults to `auto` and applies only while KPTI is active.
With PCID and INVPCID available, a fixed kernel/user PCID pair preserves TLB
entries across entry and return. Page invalidations and shootdowns invalidate
the user PCID as well; switches between address spaces still flush because
they share the pair. This is not a cache of a separate PCID pair per process.

A CPU that waits for a contended lock keeps answering TLB shootdowns. Every
ordered lock path, including the context switch's `write_arc` on a context
lock and the upgrade of an upgradeable read guard, retries the lock and
acknowledges any pending shootdown between tries (`sync/spin_wait.rs`). The context switch runs with interrupts off, so without
this a CPU waiting for a context lock cannot acknowledge a flush. If the
flushing CPU holds a lock that the context lock's holder waits for, none of
them can continue; that was the boot-smoke hang in
[#198](https://github.com/rexlunae/ferric-oxide/issues/198). The host tests
in `crates/kernel/tests` model the wait with threads and an acknowledgement
flag; only the image boots exercise the real context-switch path.

On x86, adding a mapping where no present page-table entry was sends no TLB
shootdown and does no local flush, because x86 never caches not-present
entries. This covers each user-scheme request that maps a client buffer into
the scheme daemon, and each anonymous `mmap`. AArch64 and RISC-V still flush
after new mappings (`TlbShootdownActions::NEW_MAPPING` in
`context/memory.rs`). Remaps, permission changes and unmaps flush on every
architecture.

A user page fault on a page whose present entry already permits the access is
spurious: another CPU resolved it while this one waited for the address-space
lock, or this CPU still uses an older translation (an AArch64 walk that has not
yet seen the new descriptor, or a RISC-V hart caching the invalid entry). The
fault handler then only invalidates the page on the faulting CPU, for every
grant provider. It does not take another frame reference for a borrowed
(`External`) grant or send another fmap request to the scheme for an
`FmapBorrowed` grant. A write to an `External` page whose entry is still read-only
after `mprotect` added `PROT_WRITE` reuses the frame already mapped, which
holds its reference. The decision is in `context/fault_access.rs`. AArch64 and
RISC-V still keep the new-mapping shootdown described above.

A shootdown round invalidates only the pages it changed when there are at most
32 of them (`TLB_SINGLE_PAGE_FLUSH_CEILING` in `memory/tlb.rs`); a larger round
flushes the whole TLB. The flushing CPU invalidates the pages itself (`invlpg`,
plus `INVPCID` for the user PCID under KPTI with PCID; `TLBI VAAE1IS` on
AArch64) and posts the list to each target CPU's mailbox in its per-CPU block
before setting its shootdown flag. A mailbox that already holds a request the
target has not taken is upgraded to a full flush, so concurrent requesters never
get less than they asked for; the module documentation describes the protocol
and its memory ordering. RISC-V keeps the full flush, because `sfence.vma` with
an address does not cover the page tables an unmap frees. Shadow-stack
teardown and a queued page the caller cannot name also flush everything. A
requester displaced while it fills the mailbox marks the mailbox until its
stores are done, so they cannot overwrite the next requester's list. A
requester that finds a full flush already pending still rewrites it with an
atomic compare-and-swap rather than only reading it: a plain read can return a
full flush the target has already taken, and it would not order the requester's
page-table writes before the target's take, so the request could be lost.

The flushing CPU frees the round's frames only after every CPU it asked has
handled that round's request. Each post to a mailbox returns a ticket, and the
target publishes the last ticket it covered after invalidating. The requester
waits for each target's own ticket (`TlbAcks` in `memory/tlb.rs`) and answers
shootdowns sent to it while it waits. The earlier shared counter per address
space could be satisfied by the wrong acknowledgements: from a CPU that left the
address space during the round, or from a CPU answering an unrelated request.
The wait could then end before a CPU that still held translations had flushed
([#264](https://github.com/rexlunae/ferric-oxide/issues/264)). A CPU that leaves
an address space acknowledges only by handling its mailbox like any other
target. A requester whose target's flag is already set sends no second
interrupt, because the pending handling will see its post.

On ARM64 every user address space uses ASID 0 (`TCR_EL1.A1` is clear and
`TTBR0_EL1` carries no ASID), so the TLB is not tagged by process. Switching
address spaces (`set_table` in `rmm/src/arch/aarch64.rs`) writes the table
base, runs `isb` so the new base is in effect, and then invalidates the whole
TLB with `tlbi vmalle1is`. Without that `isb`, the CPU may still walk the old
table speculatively after the invalidation, leaving the previous process's
translations behind for the same virtual addresses. After `fork`, the parent
and child map the same addresses to different frames, so one process then
writes into the other's memory. TCG does not show this; Apple CPUs under HVF
do, as a bootstrap panic right after its first fork.

The obsolete `kernel.pti` option has been removed: it selected a Cargo feature
absent from the kernel manifest. Configurations that still contain it fail
validation. Remove that entry and use `kernel.cpu.kpti` for the implemented
Ferric isolation path. To require isolation, set `kernel.cpu.kpti = "always"`;
the default remains `"auto"`.

## CET: enforcement versus preparation

`kernel.cpu.ibt` defaults to `never`. Selecting `auto` or `always` makes the
kernel Makefile compile the kernel and its build-std libraries with branch
protection and disabled jump tables. Indirect targets and assembly entry points
have `endbr64`; the kernel enables supervisor IBT on supporting CPUs. A bad
target raises the control-protection exception, decoded with `crates/cet/`.
User-mode CET remains off. See `arch/x86_64/ibt.rs` and
`scripts/ferric-ci/check-kernel-ibt.sh`.

`kernel.cpu.shstk` accepts `never` (default), `auto`, and `always`. With
`kernel.self_modifying` enabled, it maintains kernel shadow stacks and enables
supervisor return checking on supporting CPUs when KPTI is off. `always`
requires CET support and `kernel.cpu.kpti=never`; `auto` leaves checking off
when CET is missing or KPTI is on. User-mode CET and the KPTI entry shadow-stack
switch remain unsupported. IBT is an independent choice.

Compiled shadow-stack support reserves 32 MiB at boot for 4096 simultaneous
8 KiB shadow stacks, including boot and per-CPU stacks. The pool is excluded
from both the ordinary frame allocator and the writable physical-memory map;
exhaustion returns an allocation failure, with no writable fallback. The kernel
checks every reserved page after constructing its boot mappings and invalidates
old bootloader translations before AP startup. Pool frames are mapped only with
read-only shadow-stack PTEs and an unmapped guard below each stack.

Shadow-stack PTEs are global, like the rest of the kernel half while KPTI is
off, and a page-table reload does not drop global TLB entries. Freeing a shadow
stack therefore broadcasts a shootdown (`shootdown_tlb_all`) that asks
every CPU to drop global entries as well: each CPU that sees a new request,
counted by a generation in `percpu/global_flush.rs`, invalidates with `INVPCID`
type 2 when every CPU has it, or by toggling CR4.PGE (Intel SDM Volume 3A,
4.10.4.1). The BSP enables `INVPCID` for this if its CPUID reports it, and each
AP that lacks it turns it off for all CPUs before it can handle a shootdown
([#282](https://github.com/rexlunae/ferric-oxide/issues/282)). Shootdowns for user address spaces still only reload the page table
([#260](https://github.com/rexlunae/ferric-oxide/issues/260)). The broadcast
waits, through the same per-CPU tickets as a targeted round, until every other
CPU has flushed, and only then is the stack's frame returned to the pool
([#281](https://github.com/rexlunae/ferric-oxide/issues/281)). A CPU checks
for a pending global flush after it reads its mailbox's ticket counter, so the
handling that acknowledges a broadcast always drops global entries.

Live CPUs write entries with `WRSS`. Pre-enable initialization makes a bounded
store through the same read-only mapping while interrupts are masked and the
CPU's CET/WP state is temporarily disabled. It restores CR0, CR4 and RFLAGS
before returning, with no calls while protection is off and no writable PTE
that another CPU could cache. The sequence follows Intel SDM Volume 3A sections
2.5 and 4.6. Once a CPU has a live shadow stack it always uses `WRSS`.

Host tests cover slot bounds, reservation exclusion, pool exhaustion and reuse.
The boot self-test also checks PTEs, attempts ordinary writes to the shadow
mapping and both physical-map addresses, and requires page faults without
changing the entries. Its narrowly scoped fault recovery restarts the same
`rep stosq` with zero count, preserving the return RIP and CET shadow frame.
It checks clearing and reuse after the secondary CPUs start but before CET is
enabled, and repeats with real `WRSS` after the BSP enables CET. Secondary CPUs
service TLB shootdowns while waiting for BSP context initialization, because
interrupts are still masked and mapping retirement can otherwise deadlock the
BSP's second probe. See `arch/x86_64/shstk.rs` and `crates/cet/src/shstk/`.
If no complete reserved key fits the supported window, it retains the boot
mapping checks and explicitly skips the window-dependent probe. This preserves
the CET-disabled `auto` boot when the pool is above the 1 TiB window limit.

CI checks IBT and shadow-stack binary sequences and runs the pool isolation
self-test even on CPUs without CET. Those boots do not validate CET enforcement.
An older Kleya image enabled CET and passed its initial self-test, then panicked
during syscall fuzzing; [#78](https://github.com/rexlunae/ferric-oxide/issues/78)
tracks the required fresh hardware rerun.

## Speculation hardening and lifetime rules

`crates/nospec/` provides data-dependent bounds-index clamping and checked
slice access for attacker-controlled indices. Kernel consumers use these
helpers at selected lookup boundaries. Their presence is not a claim that
all speculative-execution attacks are mitigated.

Memory protection also depends on frame ownership and invalidation ordering.
Pinned grants cannot be re-shared as ordinary mappings, private copy-on-write
pages must be allocator-owned, and frames cannot be reused while a CPU or DMA
mapping may still reach them. [Registered buffers and IOMMUs](ferric-io.md)
describes the strict teardown and retry behavior that enforces those lifetimes.

The same holds for page-table pages. When unmapping a user page empties a page
table, `rmm`'s `PageMapper::unmap_phys_deferring_tables` unlinks the table and
hands its frame to the caller instead of freeing it. The kernel's user unmap
paths (`Grant::unmap` and `Grant::transfer` in `context/memory.rs`) queue it on
the address space's `Flusher` as a `FREE_TABLE` action, so it returns to the
allocator only after every CPU running that address space has acknowledged the
TLB shootdown, which also drops paging-structure (page-walk) cache entries that
point at it. Before this, a CPU running another thread of the process could
walk through a freed and reused table
([#259](https://github.com/rexlunae/ferric-oxide/issues/259)). Address spaces
that no CPU has loaded, such as one being dropped, use `NopFlusher` and free
tables at once. `PageMapper::unmap_phys` still frees emptied tables immediately,
so its contract allows only callers where no other CPU can still walk a table it
frees. Every caller was audited for
[#336](https://github.com/rexlunae/ferric-oxide/issues/336). The boot-time AP
trampoline (`acpi/madt/arch/x86.rs`) and shadow-stack teardown
(`arch/x86_64/shstk.rs`) use `unmap_phys_deferring_tables` and free any emptied
tables only after `percpu::shootdown_tlb_all()` has waited for every other CPU to
drop its paging-structure caches. The early local-APIC setup
(`arch/x86_shared/device/local_apic.rs`) runs on the boot processor before any AP
starts and, on x86 and x86_64, unmaps an upper-half address that frees no parent
table; the `rmm` binary's emulator is single-threaded. New kernel callers must
use the deferred path unless they can establish the same guarantee.

The same ordering applies to CPU translations. When a scheme shares a page
it holds copy-on-write with a client (`Grant::borrow_fmap`), the kernel first
gives the scheme a private copy, then remaps the scheme's page to it. The old
translation stays in other CPUs' TLBs until a shootdown, so the remap is queued
on the scheme address space's flusher, and that flusher runs once all pages
are borrowed, while the address-space lock is still held. The old frame is
released only after every CPU using that address space has acknowledged the
shootdown. This also holds when the call fails part way (`ENOMEM` from the copy,
a reference-count overflow, a destination page table that cannot be allocated,
or `EIO` from faulting in a source page): the flusher is dropped, and so
flushed, before the lock guard, and it is flushed before each source fault-in,
which may release the lock. The destination pages mapped before the failure are
unmapped again and the references they took are released after the
destination's shootdown
([#277](https://github.com/rexlunae/ferric-oxide/issues/277)).

Moving a grant (`Grant::transfer`, used by `AddrSpace::r#move` for `mremap` and
proc transfers) maps every destination page with `PageMapper::map_span_or_none`
before it unmaps any source page. If the destination needs a page table and no
frame is free, the move fails with `ENOMEM` instead of panicking: the
destination pages and the page tables allocated for them are unmapped again and
queued on the destination's flusher, the source is untouched, and the grant
returns to the source address space
([#278](https://github.com/rexlunae/ferric-oxide/issues/278)). Mapping the
destination first also means a source unmap cannot empty, and so queue for
freeing, a page table that a later destination page needs: such tables are
never reused before the shootdown. Grants already moved by an earlier step of
the same `r#move` stay moved; only the failing grant is rolled back. The
source's IOMMU translations are released per grant after it moves, so the
grant that is rolled back keeps its device access
([Registered buffers and IOMMUs](ferric-io.md),
[#306](https://github.com/rexlunae/ferric-oxide/issues/306)).

### Branch predictor barriers between processes

`kernel.cpu.ibpb` defaults to `auto`. On CPUs that report IBPB support
(Intel CPUID.(7,0):EDX\[26\], AMD CPUID.80000008h:EBX\[12\]) the kernel
writes `IA32_PRED_CMD` bit 0 (MSR 0x49) when a CPU is about to run a user
address space other than the last one it ran. This discards indirect branch
predictions one process trained before another runs (Spectre v2 user-to-user,
CVE-2017-5715). The choice is made once on the bootstrap processor, like KPTI;
`always` panics at boot on a CPU without support and `never` builds the code
out. Every other CPU checks its own CPUID as it starts, since the MSR is
written by whichever CPU switches: under `always` a CPU without IBPB panics,
and under `auto` it runs without barriers and logs a warning. A CPU whose
barrier write faults despite its CPUID stops issuing barriers instead of
crashing. Without a `ferric.toml` the kernel config example keeps it `never`, as
upstream Redox has no barrier.

Each CPU remembers the last address space whose user code it ran through a
weak reference, which keeps that address space's allocation alive so a new
address space cannot reuse its address and be mistaken for it. Switches to
contexts that run no user code keep that record and issue nothing: kernel and
idle contexts, and ring workers, which install a submitter's address space to
reach its buffers but never enter user mode (`Context::runs_user_code` tells
them apart, since workers also set `userspace` to be scheduled). A process that
yields to the idle loop or to a ring worker and resumes pays no barrier;
neither do switches between threads of one process. `ibpb::before_switch`
makes the check and the MSR write, called from the x86_64 `switch_to` and from
`Context::set_addr_space`, which covers a context that gets a new address space
through exec. The decision and the
CPUID decoding are pure functions in `arch/x86_64/ibpb/policy.rs`, covered by
the kernel helper tests; `sys:stat` reports the number of barriers issued as
`ibpb_barriers`.

The default follows KPTI: on where the CPU provides the mitigation. An IBPB
costs thousands of cycles, but it is paid only on switches between processes,
not on system calls, interrupts or switches through the idle loop. Linux makes
the barrier conditional by default, issuing it only for tasks that opt in
through `prctl`; Ferric has no such per-process opt-in yet, so the
choice is all switches or none. Systems running only mutually trusted
processes can select `never`. The kernel does not yet use IBRS, STIBP or
retpolines, so this covers user-to-user attacks only, not user-to-kernel
branch target injection or attacks from a sibling hyperthread. `auto`
looks only at IBPB support, not at vulnerability bits. Image CI boots under KVM with
`-cpu host` and requires the boot-time decision in the log; whether barriers
are on there depends on the runner exposing IBPB to the guest. When they are,
it also requires a non-zero `ibpb_barriers` count, which the smoke script
prints from `sys:stat` after its tests have run.
