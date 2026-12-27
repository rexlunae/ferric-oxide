# Linux ABI Compatibility (Tier 1)

**Linux ABI support is a Tier 1 objective of Ferric Oxide alongside the native
Redox ABI, targeting both `x86_64` and `aarch64` from day one.**

Instead of manually maintaining Redox-specific ports of the entire Linux
desktop and application ecosystem (Wayland, `smithay`, `libcosmic`, COSMIC
desktop components, Mesa, and general CLI/server software), Ferric Oxide
implements the Linux binary format, Linux system-call ABI, and Linux ABI
virtual filesystems (`/proc`, `/sys`, `/dev`, `/tmp`, `/run`) as a first-class
execution personality on top of Ferric's microkernel and Rust base services.

Implementation and validation are tracked by
[Phase L](./ferric-roadmap.md#phase-l-linux-userspace-compatibility).

## Scope and Tier 1 Contract

A Linux process runs as a native Ferric-managed kernel context with
`Abi::Linux` (distinct from `Abi::Redox`). The Tier 1 Linux ABI contract
consists of four pillars:

1. **Binary format and startup:** ELF64 executables and shared objects
   (`ET_EXEC`, `ET_DYN`), dynamic interpreters named by `PT_INTERP` (for
   example `/lib64/ld-linux-x86-64.so.2`, `/lib/ld-linux-aarch64.so.1`,
   `/lib/ld-musl-x86_64.so.1`, `/lib/ld-musl-aarch64.so.1`), Linux initial
   stack layout (`argc`, `argv`, `envp`, auxiliary vector `auxv` including
   `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_PAGESZ`, `AT_BASE`, `AT_ENTRY`,
   `AT_UID`/`AT_EUID`/`AT_GID`/`AT_EGID`, `AT_RANDOM`, `AT_SECURE`), and
   thread-local storage (`FS_BASE` via `arch_prctl` on `x86_64`, `TPIDR_EL0`
   on `aarch64`).
2. **Linux system calls (`x86_64` and `aarch64`):** Both architectures already
   use the same hardware entry register conventions in Ferric's kernel as Linux
   (`rax` + `rdi, rsi, rdx, r10, r8, r9` on `x86_64` `SYSCALL`; `x8` +
   `x0..x5` on `aarch64` `SVC #0`). Syscall numbers, structure layouts, flag
   bits, and negative `errno` return values follow the Linux UAPI for each
   architecture.
3. **Linux ABI filesystems and device interfaces:** `/proc`, `/sys`, `/dev`,
   `/tmp`, and `/run` are part of the ABI definition, not optional extras.
   Metadata, symlinks, directory iteration, partial reads/writes, `ioctl`s,
   mappings, polling, and permissions must reflect live kernel and service
   state.
4. **Dual-ABI interoperability:** Native Redox processes (`Abi::Redox`) and
   Linux processes (`Abi::Linux`) coexist on the same kernel, share
   filesystems, sockets, pipes, and display services, and remain subject to
   Ferric's capability and credential boundaries.

Compatibility is verified against real workloads rather than stubbed out.
Unsupported syscalls return `-ENOSYS` and unsupported flags or `ioctl`s return
the matching Linux error (`-EINVAL`, `-EOPNOTSUPP`, `-ENOTTY`). Silent no-op
successes and empty placeholder files are prohibited.

## Hybrid Microkernel Architecture

Ferric Oxide uses a **hybrid architecture** that keeps the microkernel small
while avoiding an extra IPC round-trip on hot Linux syscalls:

```mermaid
flowchart TD
    Native["Native Redox process (Abi::Redox)"] --> Entry["Kernel syscall entry (SYSCALL / SVC #0)"]
    Linux["Linux ELF process (Abi::Linux)"] --> Entry
    Entry -->|"Abi::Redox"| RedoxDispatch["Redox syscall dispatcher"]
    Entry -->|"Abi::Linux"| LinuxDispatch["Linux syscall dispatcher (crates/kernel/src/syscall/linux)"]
    LinuxDispatch --> SharedABI["ferric-linux-abi (no_std, x86_64 + aarch64)"]
    LinuxDispatch --> KernelCore["Kernel primitives (AddrSpace, FileHandle, Futex, Time, Signals)"]
    RedoxDispatch --> KernelCore
    KernelCore --> Schemes["Userspace Rust scheme daemons"]
    Schemes --> CoreFS["redoxfs / ext4d / fatd / ramfs (tmpfs)"]
    Schemes --> LinuxFS["Linux ABI FS daemons: procfsd (/proc), sysfsd (/sys), devfsd (/dev)"]
    Schemes --> NetGfx["netstack / Unix sockets / DRM & input services"]
```

- **Kernel `Abi::Linux` personality (`kernel.linux_abi`):** Handles hot and
  kernel-native operations directly in `crates/kernel/src/syscall/linux/` over
  Ferric's existing `AddrSpace`, `FileHandle`, `futex`, `time`, and signal
  primitives:
  - I/O and descriptors: `read`, `write`, `pread64`, `pwrite64`, `readv`,
    `writev`, `close`, `lseek`, `dup`, `dup2`/`dup3`, `pipe2`, `fcntl`, `ioctl`
  - Memory management: `brk`, `mmap`, `munmap`, `mprotect`, `mremap`, `madvise`
  - Threading, time, and identity: `arch_prctl` (`x86_64`), `set_tid_address`,
    `futex`, `clock_gettime`, `clock_getres`, `nanosleep`, `sched_yield`,
    `getpid`, `gettid`, `getuid`/`geteuid`/`getgid`/`getegid`, `umask`,
    `uname`, `getrandom`, `exit`, `exit_group`
  - Signals and process lifecycle (expanding in L2): `rt_sigaction`,
    `rt_sigprocmask`, `rt_sigreturn`, `clone`/`clone3`, `execve`, `wait4`,
    `kill`/`tgkill`
  - A context's ABI personality is configured through the capability-checked
    `kernel.proc` context handle (`proc:<id>/abi`) before entering userspace.
- **Shared `no_std` ABI crate (`crates/linux-abi`, `ferric-linux-abi`):**
  Single source of truth shared across the kernel, process loaders, and
  userspace filesystem daemons. Defines `x86_64` and `aarch64` syscall
  numbers, C ABI structures (`Stat`, `Timespec`, `Iovec`, `Utsname`,
  `AuxvEntry`), Linux negative `errno` conversions to and from `redox_syscall`
  errors, ELF64 ABI classification, initial stack/`auxv` layout, and `/proc`,
  `/sys`, `/dev`, and sysroot path contracts.
- **Rust userspace ABI filesystem and process daemons:** All pseudo-filesystems,
  device registries, path resolution, and heavy policy stay in unprivileged
  Rust daemons serving schemes:
  - `/proc` (`procfsd`): process and thread directories (`/proc/self`,
    `/proc/thread-self`, `/proc/<pid>/{status,cmdline,maps,fd,exe,cwd}`),
    `/proc/meminfo`, `/proc/cpuinfo`, `/proc/uptime`, `/proc/mounts`,
    `/proc/version`, backed by `/scheme/sys/proc`, `/scheme/sys/cpu`,
    `/scheme/sys/uname`, and `/scheme/memory`.
  - `/sys` (`sysfsd`): `/sys/bus/pci`, `/sys/class/drm`, `/sys/class/input`,
    `/sys/class/block`, `/sys/devices`, `/sys/dev/char`, `/sys/dev/block`.
  - `/dev` (`devfsd`): `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random`,
    `/dev/urandom`, `/dev/tty`, `/dev/ptmx`, `/dev/pts/*`, `/dev/shm`
    (`tmpfs`), `/dev/dri/card*` and `/dev/dri/renderD*`, `/dev/input/event*`.
  - `/tmp` and `/run`: backed by `ramfs` (`tmpfs` semantics) for Unix domain
    sockets, Wayland sockets (`$XDG_RUNTIME_DIR`), and `memfd`/SHM buffers.

Syscalls and filesystem views must stay strictly consistent: PIDs, TIDs, open
file descriptors, credentials, and memory mappings observed through `/proc`
must match those observed via syscalls and never grant authority beyond the
process's Ferric capabilities.

## Filesystem Namespace and Shared Libraries

Ferric supports **both** seamless mixed execution on a unified root and
optional isolated Linux sysroot/distro rootfs namespaces:

1. **Unified POSIX root (`/`):** Native Redox and Linux processes share `/`,
   with Linux ABI filesystems mounted at `/proc`, `/sys`, `/dev`, `/tmp`, and
   `/run`. On `exec`, the loader classifies the ELF64 binary via
   `ferric_linux_abi::elf::classify_elf64`:
   - Linux binaries (identified by `EI_OSABI == ELFOSABI_LINUX`, a Linux
     dynamic interpreter such as `/lib64/ld-linux-x86-64.so.2`,
     `/lib/ld-linux-aarch64.so.1`, or `/lib/ld-musl-*.so.1`, or a `GNU`
     `NT_GNU_ABI_TAG` ELF note for Linux) automatically start with
     `Abi::Linux`.
   - Native Redox binaries (such as `/usr/lib/ld64.so.1` or Redox-tagged ELFs)
     continue to run with `Abi::Redox` and `/scheme/*` access.
   - Multiarch and distinct interpreter paths (`/lib64/ld-linux-x86-64.so.2`,
     `/usr/lib/x86_64-linux-gnu/`, `/usr/lib/aarch64-linux-gnu/`) keep Linux
     shared libraries separate from Redox's `relibc` in `/usr/lib/`.
2. **Optional Linux sysroot / ext4 rootfs namespace:** A Linux process or
   session may bind a dedicated Linux root tree (for example `/linux` or a
   mounted Linux ext4 volume served by `ext4d`) as its `/` while bind-sharing
   Ferric's `/proc`, `/sys`, `/dev`, `/tmp`, and `/run`. This lets unmodified
   Debian, Ubuntu, Pop!_OS, or Alpine userspace trees drop in without any
   `/usr/lib` or `/etc` collision with Redox base files.

## Role of `relibc`, `musl`, and `glibc`

Because the kernel and ABI filesystems implement the real Linux syscall ABI for
`x86_64` and `aarch64`, the execution layer is **libc-agnostic**:

    - **First-party MIT-licensed libc (`relibc` via `relibc-linux`):**
      `crates/relibc/src/platform/linux/` implements a native Linux syscall
      backend and built-in dynamic linker (`ld_so`) for `x86_64` and `aarch64`.
      `recipes/core/relibc-linux` (included automatically when
      `kernel.linux_abi = true`) installs `relibc`'s Linux `libc.a`, `libc.so.6`,
      CRT objects, Linux headers (`<sys/eventfd.h>`, `<sys/timerfd.h>`,
      `<sys/signalfd.h>`, `<sys/prctl.h>`, `<link.h>`, `<sched.h>`,
      `memfd_create`, `accept4`, `F_ADD_SEALS`), and dynamic linker symlink
      (`/lib64/ld-linux-x86-64.so.2` or `/lib/ld-linux-aarch64.so.1`) into
      multiarch paths (`/usr/lib/{x86_64,aarch64}-linux-gnu`) with zero
      collision against Redox's `/usr/lib`. This is the primary MIT-licensed
      C library for Ferric's Linux-ABI userspace and COSMIC desktop stack.
- **Unmodified Linux binaries (`glibc`, `musl`, static Rust/Go):** Statically
  linked Linux binaries (whether built with `relibc`, `musl`, Rust, or Go) talk
  directly to the Linux syscall ABI. Dynamically linked Linux binaries bring
  their expected dynamic interpreter and libc (`ld-linux` + `glibc`, or
  `ld-musl` + `musl`) inside multiarch paths or a Linux sysroot. Replacing
  `glibc`'s symbol-versioned `libc.so.6` ABI with `relibc` is **not** required
  to run unmodified Linux applications, Mesa, or COSMIC.

## Graphics and COSMIC Desktop Integration

Running the unmodified Linux Wayland and COSMIC stack on Ferric's Tier 1 Linux
ABI is the primary path to a full COSMIC desktop, eliminating the need to
maintain manual Redox forks of `wayland-rs`, `smithay`, `libcosmic`,
`cosmic-comp`, `cosmic-panel`, `cosmic-applets`, `cosmic-bg`,
`cosmic-notifications`, and `cosmic-osd`.

This requires the Linux ABI interfaces that Wayland compositors, clients, and
Mesa depend on:

- Event and IPC primitives: `epoll`, `eventfd`, `signalfd`, `timerfd`,
  `memfd_create`, `AF_UNIX` stream/seqpacket sockets with `SCM_RIGHTS`
  descriptor passing, and `shm` under `/dev/shm`.
- Graphics and input device interfaces: `/dev/dri/card*` and
  `/dev/dri/renderD*` (DRM/KMS modesetting, dumb buffers, DMA-BUF/PRIME buffer
  sharing, sync files) and `/dev/input/event*` (`evdev`) plus `/sys/class/drm`
  and `/sys/class/input` discovery.
- X11 applications run via Linux `Xwayland` on top of the compositor.

The planned [microVM environments](./ferric-virt.md) and
[WebAssembly userland](./ferric-wasm.md) remain separate, complementary
execution models. Linux kernel-driver source compatibility (LinuxKPI or driver
VMs) remains a separate Phase 5/6 decision subject to Ferric's MIT licensing
rules.

## Configuration and Current Implementation Status

- **Feature toggle:** `kernel.linux_abi` in `features.toml` compiles the
  kernel's `linux_abi` feature (`crates/kernel/Cargo.toml`). It currently
  defaults to `false` during initial bring-up so default native Redox images
  remain unchanged; it will promote to default-on once L2/L3 smoke validation
  passes in CI.
- **Implemented foundation (L1–L3):**
  - `crates/linux-abi` (`ferric-linux-abi`): `no_std`, `#![deny(missing_docs)]`,
    `#![forbid(unsafe_code)]` crate defining `x86_64` and `aarch64` syscall
    numbers, ABI structs and layout assertions (`stat`, `statx`, `statfs`,
    `rt_sigframe`), Linux↔Redox errno and status flag mapping, `proc:<id>/abi`
    wire config/status codecs, ELF64 ABI detection, initial stack/`auxv`
    serialization, and `/proc`, `/sys`, `/dev`, and sysroot path contracts with
    host unit tests. Multi-byte wire records (the `proc:<id>/abi` headers and
    ELF64 records) use private `simple_endian` `Endianize` little-endian layouts
    read through its no_std `FromSlice` codec, with literal-byte fixture tests.
  - `userspace/linuxfs` (`recipes/core/ferric-linuxfs`, added automatically
    when `kernel.linux_abi = true`): clean-room `#![forbid(unsafe_code)]` Rust
    userspace scheme daemons started via `init.d` (`05_procfsd.service`,
    `05_sysfsd.service`, `05_devfsd.service`) with host unit tests:
    - `procfsd` (`/scheme/procfs` → `/proc`): `/proc/self`,
      `/proc/thread-self`, `/proc/<pid>/{status,stat,comm,cmdline,maps,exe,cwd,
      root,fd/*,fdinfo/*,limits,mounts,task/*}`, `/proc/meminfo`,
      `/proc/cpuinfo`, `/proc/uptime`, `/proc/stat`, `/proc/version`,
      `/proc/mounts`, `/proc/filesystems`, `/proc/loadavg`, and
      `/proc/sys/kernel/*`, backed by `/scheme/sys/{proc,cpu,uname,stat}`,
      `/scheme/memory`, and `/scheme` with owner/root capability checks.
    - `sysfsd` (`/scheme/sysfs` → `/sys`): CPU topology
      (`/sys/devices/system/cpu/{online,possible,present,cpuN/topology/*}`),
      PCI bus enumeration (`/sys/bus/pci/devices/*`), device classes
      (`/sys/class/{drm,input,block,net,tty,misc}`), `/sys/dev/{char,block}`,
      `/sys/fs`, and `/sys/kernel`.
    - `devfsd` (`/scheme/dev` → `/dev`): `/dev/{null,zero,full,random,urandom,
      tty,ptmx,pts/*,shm/*,fd,stdin,stdout,stderr,dri,input}` with an
      in-memory sticky-bit `/dev/shm` tmpfs store supporting `MAP_SHARED` and
      `O_APPEND`, and `-ENOSPC` write enforcement on `/dev/full`. `/dev/dri`
      and `/dev/input` remain empty until DRM/KMS and evdev bridge endpoints
      are wired in Phase L5.
  - `crates/kernel/src/syscall/linux/`: feature-gated (`linux_abi`) per-context
    `Abi` personality (`Redox` / `Linux`), `proc:<id>/abi` control/status
    handle (with extended v2 config carrying `initial_brk`, inherited `umask`,
    `ns_fd`, `cwd_fd`, and normalized `cwd_path`, plus atomic `execve` switch
    on `AwaitingAddrSpaceChange`), per-descriptor `FD_CLOEXEC` and
    lowest-free-slot allocation on `FdTbl`, and `x86_64` + `aarch64` kernel
    syscall dispatch covering:
    - Descriptor & positioned I/O: `read`, `write`, `pread64`, `pwrite64`,
      `readv`, `writev` (atomic `PIPE_BUF` vectored pipe writes), `lseek`,
      `close`, `dup`/`dup2`/`dup3`, `pipe`/`pipe2`, `fcntl`, `fsync`,
      `fdatasync`.
    - Filesystem, path, stat, directory, and namespace syscalls (`linux/fs.rs`):
      `open`/`openat` (with cross-scheme symlink `EXDEV` resolution, in-kernel
      `/proc/self/fd/<n>` & `/dev/{fd/<n>,stdin,stdout,stderr}` reopening, and
      `/dev/{null,zero,random,urandom}` routing), `fstat`,
      `stat`/`lstat`/`newfstatat` (`AT_EMPTY_PATH`, `AT_SYMLINK_NOFOLLOW`),
      `statx`, `statfs`/`fstatfs` (with Linux `f_type` superblock magics),
      `access`/`faccessat`/`faccessat2`, `getcwd`, `chdir`, `fchdir`, `chroot`
      (supporting both directory sysroots and mounted `/scheme/ext4*` volumes
      while keeping `/proc`, `/sys`, `/dev`, `/tmp`, and `/run` bind-shared),
      `getdents64`, `readlink`/`readlinkat` (including live `/proc/self/{exe,
      cwd,fd/<n>}`), `mkdir`/`mkdirat`, `unlink`/`rmdir`/`unlinkat`,
      `rename`/`renameat`/`renameat2` (`flags = 0`; unsupported flags return
      `-EINVAL`), `symlink`/`symlinkat`, `link`/`linkat`,
      `chmod`/`fchmod`/`fchmodat`, `chown`/`lchown`/`fchown`/`fchownat`,
      `utimensat`, `truncate`/`ftruncate`.
    - Memory, TLS, sync, and identity: `brk`, `mmap` (anonymous and
      file-backed), `mremap` (shrink/move and private anonymous growth),
      `munmap`, `mprotect`, `madvise`, `msync`, `arch_prctl`, `futex`
      (`FUTEX_WAIT`, `FUTEX_WAKE`, `FUTEX_WAIT_BITSET`, `FUTEX_WAKE_BITSET`,
      including `FUTEX_CLOCK_REALTIME` and relative/absolute monotonic
      deadlines), clocks/sleep (`clock_gettime`, `clock_getres`, `nanosleep`,
      `clock_nanosleep`, `gettimeofday`, `getrusage`), scheduling
      (`sched_yield`, `sched_getaffinity`, `sched_setaffinity`), identity
      (`getpid`, `getppid`, `gettid`, `getpgid`/`getpgrp`/`setpgid`,
      `getsid`/`setsid`, `getuid`/`geteuid`/`getgid`/`getegid`, `getgroups`,
      `getresuid`/`getresgid`/`setresuid`/`setresgid`), `umask`, `uname`, `getrandom`,
      `prlimit64`/`getrlimit`/`setrlimit`, `prctl`, `ioctl`
      (`FIOCLEX`/`FIONCLEX`/`FIONBIO`, DRM/KMS `_IOC_TYPE == 'd'` marshaling to
      Ferric's `driver-graphics` `redox-ioctl` wire protocol, `evdev`
      `_IOC_TYPE == 'E'` forwarding to `devfsd`, and `ENOTTY` non-TTY
      detection), `set_robust_list`/`get_robust_list`, and `exit`/`exit_group`
      (with `clear_child_tid` cleanup and `vfork` wakeup on all exit paths).
    - Process/thread lifecycle & Linux signals (`linux/proc.rs`,
      `linux/exec.rs`, `linux/signal.rs`): `clone`/`clone3`/`fork`/`vfork`
      (CoW processes, `CLONE_VFORK` parent rendezvous, and `CLONE_THREAD`
      threads with TLS and `PARENT_SETTID`/`CHILD_SETTID`/`CHILD_CLEARTID`),
      Linux-to-Linux `execve`/`execveat` (static `ET_EXEC`/`ET_DYN` PIE and `PT_INTERP`
      dynamic ELF64 loading with atomic address-space rollback, `FD_CLOEXEC`
      teardown, and `SIG_IGN` preservation), `wait4`/`waitid`,
      `kill`/`tgkill`/`tkill`, and full `x86_64` + `aarch64` `rt_sigframe`
      delivery/restoration (`rt_sigaction`, `rt_sigprocmask`, `rt_sigpending`,
      `sigaltstack`, `rt_sigreturn`).
    - Event loops, IPC, `memfd`, and `AF_UNIX` (`scheme/linux_ipc.rs`,
      `linux/ipc.rs`): kernel scheme `GlobalSchemes::LinuxIpc` backing
      `epoll_create`/`epoll_create1`/`epoll_ctl`/`epoll_wait`/`epoll_pwait`
      (level-triggered, `EPOLLET`, `EPOLLONESHOT`), `poll`/`ppoll`,
      `eventfd`/`eventfd2` (`EFD_SEMAPHORE`), `timerfd_create`/
      `timerfd_settime`/`timerfd_gettime`, `signalfd`/`signalfd4`,
      `memfd_create` (with `F_ADD_SEALS`/`F_GET_SEALS` and zero-copy
      `MAP_SHARED` `mmap`), and `AF_UNIX` `socket`/`socketpair`/`bind`/
      `listen`/`accept`/`accept4`/`connect`/`getsockname`/`getpeername`/
      `sendto`/`recvfrom`/`sendmsg`/`recvmsg`/`shutdown`/`setsockopt`/
      `getsockopt` (`SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`, path &
      abstract namespaces, `SO_PEERCRED`, and `SCM_RIGHTS` file-descriptor
      passing across processes).
  - `crates/relibc/redox-rt/src/proc.rs` & `userspace/base/bootstrap/src/procmgr.rs`:
    automatic Linux ELF64 detection in `fexec_impl` (handling static ELF64 and
    `PT_INTERP` dynamic linkers, incremental `PT_NOTE` scanning, 16-byte-aligned
    Linux stack and standard `auxv`, initial `brk` + `umask` + `ns_fd`/`cwd_fd`
    + `proc_fd` handoff, and clean `ENOEXEC` rejection when `kernel.linux_abi`
    is disabled) plus Linux normal exit-code and fatal-signal reaping in
    `procmgr`.
    - Graphics & input device endpoints (`crates/linux-abi/src/drm_evdev.rs`,
      `driver-graphics`, `userspace/linuxfs`, `zerod`, `randd`): separate
      kernel-trusted `st_dev` and character-device `rdev` (`KernelStat`)
      reporting `st_rdev` (`major:minor`) in `stat`/`fstat`/`statx` across
      `/dev/{null,zero,full,random,urandom,input/*,dri/*}`; consistent
      multi-card `/dev/dri/cardN` and `/sys/class/drm/cardN/{dev,uevent}`
      enumeration backed by the Linux seat VT from `inputd` with in-kernel
      DRM/KMS `ioctl` translation (31 implemented commands including
      `MODE_PAGE_FLIP` with `DRM_EVENT_FLIP_COMPLETE`, `MODE_GETGAMMA`, CRTC/
      connector/encoder/plane/property/FB/dumb-buffer ioctls, and zero-copy
      dumb-buffer `mmap`); `/dev/input/event0` (keyboard, `13:64`) and
      `/dev/input/event1` (pointer, `13:65`) `evdev` character devices wired to
      live `/scheme/input/consumer` events with `EVIOC*` ioctls, per-client
      `EVIOCSCLOCKID` timestamps, deferred blocking `read(2)`, and
      `Response::post_fevent` `poll`/`epoll` wakeups.
  - `recipes/core/relibc-linux`: MIT-licensed Linux-ABI build of `relibc`
    (`USE_RUST_LIBM=1`, zero undefined symbols in `libc.so.6`, built-in `ld_so`
    searching multiarch `/usr/lib/{x86_64,aarch64}-linux-gnu` before `/lib`),
    including `EXIT_GROUP` process termination, detached-thread stack-unmapping
    `exit_thread`, POSIX `dup2(fd, fd)` and `posix_spawn`, `<sys/eventfd.h>`,
    `<sys/timerfd.h>`, `<sys/signalfd.h>`, `<sys/prctl.h>`, `<link.h>`
    (`dl_iterate_phdr`), `memfd_create`, `F_ADD_SEALS`/`F_GET_SEALS`, `accept4`,
    and `sched_getaffinity`/`sched_setaffinity`.
  - `recipes/tests/ferric-linux-abi-test` &
    `scripts/ferric-ci/test-linux-abi-parity.sh`: end-to-end KVM smoke test
    executing freestanding static and `PT_INTERP` dynamic Linux ELF64 binaries,
    `relibc-linux`-linked static (`libc.a`) and dynamic (`libc.so.6` via
    `/lib64/ld-linux-x86-64.so.2`) C binaries (`relibc_guest.c`) exercising
    stdio, `malloc`, `pthread_create`/`pthread_cond_wait` (`FUTEX_WAIT_BITSET`),
    `eventfd`/`timerfd`/`signalfd`/`memfd`, `AF_UNIX` `accept4`, `prctl`,
    `sched_getaffinity`, `dl_iterate_phdr`, and `fchmod`/`symlink`/`utimensat`,
    plus a shared Linux-vs-Ferric behavioral parity probe (`parity.c`) that runs
    unmodified on both native Linux CI (`host-tools`) and Ferric KVM
    (`config/ferric-smoke.toml`), verifying L2a–L5 syscalls, `/proc`/`/sys`/
    `/dev`, `epoll`/`eventfd`/`timerfd`/`signalfd`/`memfd`/`AF_UNIX`,
    `/dev/input/event*` `evdev`, and `/dev/dri/card0` DRM/KMS when a display
    driver is active.
- **Remaining work (L5 graduation):**
  - Full unmodified Linux COSMIC Wayland desktop session boot validation,
    overhead measurements against native Redox paths on both `x86_64` and
    `aarch64`, and promoting `kernel.linux_abi` to default-on once those gates
    pass.

## Clean-Room Policy and References

All Linux ABI code in Ferric Oxide is implemented clean-room from published
specifications and documentation, never by copying or translating GPL Linux
kernel source:

- System V Application Binary Interface — AMD64 Architecture Processor
  Supplement (ELF64, initial process stack, `auxv`, `SYSCALL` register ABI).
- Procedure Call Standard for the Arm 64-bit Architecture (AAPCS64) and ELF
  for the Arm 64-bit Architecture (`SVC #0` register ABI, `TPIDR_EL0`).
- Linux `man-pages`: `syscall(2)`, `syscalls(2)`, `execve(2)`, `mmap(2)`,
  `futex(2)`, `arch_prctl(2)`, `errno(3)`, `elf(5)`, `proc(5)`, `sysfs(5)`.
- Published Linux kernel documentation (`docs.kernel.org`) for ABI contracts
  and DRM/evdev user-space interfaces.
- Architectural prior art: Fuchsia's
  [Starnix](https://fuchsia.dev/fuchsia-src/concepts/starnix/kernel) design
  methodology for behavioral cross-testing against Linux (not integrated into
  Ferric).

## Validation

Every Phase L milestone requires automated verification before claiming support:

- **Host tests (`ferric-linux-abi`):** ABI struct sizes and offsets for both
  `x86_64` and `aarch64`, syscall-table uniqueness, errno mappings, ELF64
  classification, `auxv` stack layouts, and `/proc`/`/sys`/`/dev`/sysroot path
  rules.
- **Kernel checks:** Both `x86_64` and `aarch64` kernel builds with
  `linux_abi` off and on, kernel lint ratchet, and Rustdoc with warnings denied.
- **Behavioral cross-tests (L2–L5):** The same Linux-built test binaries
  (including `relibc`-on-Linux, static musl, and dynamic glibc) run on both
  Linux and Ferric in QEMU, followed by Linux Wayland/COSMIC compositor and
  client tests and overhead measurements against native Redox paths.
