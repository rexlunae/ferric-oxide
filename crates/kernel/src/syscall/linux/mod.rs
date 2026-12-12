//! Tier 1 Linux ABI syscall dispatcher (`x86_64` and `aarch64`), gated by the
//! `linux_abi` kernel feature (`kernel.linux_abi` in `features.toml`).
//!
//! Translates Linux syscall numbers, flags, structures, and negative `errno`
//! conventions defined in [`ferric_linux_abi`] directly onto Ferric Oxide's
//! kernel memory, futex, time, context, and scheme-descriptor primitives.
//!
//! Unimplemented syscalls always return `-ENOSYS` and never fake success.

mod exec;
mod fs;
mod ipc;
mod proc;
mod signal;

pub use signal::{deliver_pending_signal, queue_signal_from_procmgr};

use alloc::{sync::Arc, vec, vec::Vec};
use core::mem::size_of;

use ferric_linux_abi::{
    arch::{Arch, LinuxSyscall},
    errno::LinuxErrno,
    types::{
        apply_linux_setfl_to_redox, redox_status_flags_to_linux, ClockId, FcntlCmd, FutexCmd,
        MmapFlags, MmapProt, SeekWhence, Utsname, AT_FDCWD, AT_REMOVEDIR, AT_SYMLINK_NOFOLLOW,
        FD_CLOEXEC, FUTEX_CLOCK_REALTIME, MADV_DODUMP, MADV_DOFORK, MADV_DONTDUMP, MADV_DONTFORK,
        MADV_DONTNEED, MADV_FREE, MADV_HUGEPAGE, MADV_NOHUGEPAGE, MADV_NORMAL, MADV_RANDOM,
        MADV_SEQUENTIAL, MADV_WILLNEED, MS_ASYNC, MS_INVALIDATE, MS_SYNC, O_CLOEXEC, O_NONBLOCK,
        RUSAGE_CHILDREN, RUSAGE_SELF, RUSAGE_SIZE, RUSAGE_THREAD, TIMER_ABSTIME, UIO_MAXIOV,
    },
};

use crate::{
    context::{
        self,
        file::{
            FileDescription, FileDescriptor, InternalFlags, KernelSchemeRef, LockedFileDescription,
        },
        memory::{AddrSpace, PageSpan, Provider},
    },
    cpu_set,
    memory::{Page, VirtualAddress, PAGE_SIZE},
    scheme::{
        memory::{MemoryScheme, MemoryType},
        pipe, FileHandle,
    },
    sync::{CleanLockToken, RwLock},
    syscall::{
        close,
        data::{GlobalSchemes, Map, TimeSpec},
        dup2,
        error::{Error, ENOSYS, EOPNOTSUPP},
        exit_this_context,
        flag::{
            MapFlags, MremapFlags, FUTEX_WAKE, F_SETFL, O_ACCMODE, O_NONBLOCK as REDOX_O_NONBLOCK,
            O_RDONLY, O_STAT, O_WRONLY,
        },
        fs::{
            description_op, duplicate_file, file_description, lseek_description,
            release_description,
        },
        funmap, futex,
        futex::{futex_wait_bitset_deadline, futex_wake_bitset},
        mprotect, mremap, sched_yield, sys_read, sys_write,
        usercopy::{UserSlice, UserSliceWo},
    },
    time,
};

type LinuxResult<T = usize> = Result<T, LinuxErrno>;

#[inline]
fn map_err(err: Error) -> LinuxErrno {
    LinuxErrno::from_redox_errno(err.errno)
}

#[inline]
fn align_up_page(addr: usize) -> Option<usize> {
    let mask = PAGE_SIZE.checked_sub(1)?;
    addr.checked_add(mask).map(|v| v & !mask)
}

/// Validates a Linux file descriptor integer, rejecting negative values and
/// high-bit Redox upper-table handles (`UPPER_FDTBL_TAG`).
#[inline]
pub(super) fn lower_fd(raw: usize) -> LinuxResult<FileHandle> {
    if raw > i32::MAX as usize {
        return Err(LinuxErrno::EBADF);
    }
    Ok(FileHandle::from(raw))
}

/// Dispatches a Linux system call for a context running under
/// [`ferric_linux_abi::Abi::Linux`], returning the raw register value
/// (non-negative result or negated [`LinuxErrno`]).
#[must_use]
pub fn dispatch(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    token: &mut CleanLockToken,
) -> usize {
    let result = dispatch_inner(nr, a0, a1, a2, a3, a4, a5, token);
    LinuxErrno::encode_result(result)
}

fn dispatch_inner(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let arch = Arch::CURRENT.ok_or(LinuxErrno::ENOSYS)?;
    let call = LinuxSyscall::decode(arch, nr).ok_or(LinuxErrno::ENOSYS)?;

    match call {
        LinuxSyscall::Read => {
            let buf = UserSlice::wo(a1, a2).map_err(map_err)?;
            sys_read(lower_fd(a0)?, buf, token).map_err(map_err)
        }
        LinuxSyscall::Write => {
            let buf = UserSlice::ro(a1, a2).map_err(map_err)?;
            sys_write(lower_fd(a0)?, buf, token).map_err(map_err)
        }
        LinuxSyscall::Pread64 => fs::linux_pread64(lower_fd(a0)?, a1, a2, a3 as i64, token),
        LinuxSyscall::Pwrite64 => fs::linux_pwrite64(lower_fd(a0)?, a1, a2, a3 as i64, token),
        LinuxSyscall::Readv => linux_readv(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Writev => linux_writev(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Open => fs::linux_openat(arch, AT_FDCWD, a0, a1, a2, token),
        LinuxSyscall::OpenAt => fs::linux_openat(arch, a0 as i32, a1, a2, a3, token),
        LinuxSyscall::Fstat => fs::linux_fstat(arch, lower_fd(a0)?, a1, token),
        LinuxSyscall::Stat => fs::linux_newfstatat(arch, AT_FDCWD, a0, a1, 0, token),
        LinuxSyscall::Lstat => {
            fs::linux_newfstatat(arch, AT_FDCWD, a0, a1, AT_SYMLINK_NOFOLLOW, token)
        }
        LinuxSyscall::NewFstatAt => fs::linux_newfstatat(arch, a0 as i32, a1, a2, a3 as u32, token),
        LinuxSyscall::Statx => fs::linux_statx(a0 as i32, a1, a2 as u32, a3 as u32, a4, token),
        LinuxSyscall::Statfs => fs::linux_statfs(a0, a1, token),
        LinuxSyscall::Fstatfs => fs::linux_fstatfs(lower_fd(a0)?, a1, token),
        LinuxSyscall::Access => fs::linux_faccessat(AT_FDCWD, a0, a1 as u32, 0, token),
        LinuxSyscall::FaccessAt => fs::linux_faccessat(a0 as i32, a1, a2 as u32, 0, token),
        LinuxSyscall::FaccessAt2 => fs::linux_faccessat(a0 as i32, a1, a2 as u32, a3 as u32, token),
        LinuxSyscall::Getcwd => fs::linux_getcwd(a0, a1, token),
        LinuxSyscall::Chdir => fs::linux_chdir(a0, token),
        LinuxSyscall::Fchdir => fs::linux_fchdir(lower_fd(a0)?, token),
        LinuxSyscall::Chroot => fs::linux_chroot(a0, token),
        LinuxSyscall::Getdents64 => fs::linux_getdents64(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Readlink => fs::linux_readlinkat(AT_FDCWD, a0, a1, a2, token),
        LinuxSyscall::ReadlinkAt => fs::linux_readlinkat(a0 as i32, a1, a2, a3, token),
        LinuxSyscall::Symlink => fs::linux_symlinkat(a0, AT_FDCWD, a1, token),
        LinuxSyscall::SymlinkAt => fs::linux_symlinkat(a0, a1 as i32, a2, token),
        LinuxSyscall::Link => fs::linux_linkat(AT_FDCWD, a0, AT_FDCWD, a1, 0, token),
        LinuxSyscall::LinkAt => fs::linux_linkat(a0 as i32, a1, a2 as i32, a3, a4 as u32, token),
        LinuxSyscall::Chmod => fs::linux_fchmodat(AT_FDCWD, a0, a1 as u32, 0, token),
        LinuxSyscall::Fchmod => fs::linux_fchmod(lower_fd(a0)?, a1 as u32, token),
        LinuxSyscall::FchmodAt => fs::linux_fchmodat(a0 as i32, a1, a2 as u32, a3 as u32, token),
        LinuxSyscall::Chown => fs::linux_fchownat(AT_FDCWD, a0, a1 as u32, a2 as u32, 0, token),
        LinuxSyscall::Lchown => fs::linux_fchownat(
            AT_FDCWD,
            a0,
            a1 as u32,
            a2 as u32,
            AT_SYMLINK_NOFOLLOW,
            token,
        ),
        LinuxSyscall::Fchown => fs::linux_fchown(lower_fd(a0)?, a1 as u32, a2 as u32, token),
        LinuxSyscall::FchownAt => {
            fs::linux_fchownat(a0 as i32, a1, a2 as u32, a3 as u32, a4 as u32, token)
        }
        LinuxSyscall::Utimensat => fs::linux_utimensat(a0 as i32, a1, a2, a3 as u32, token),
        LinuxSyscall::Mkdir => fs::linux_mkdirat(AT_FDCWD, a0, a1 as u32, token),
        LinuxSyscall::MkdirAt => fs::linux_mkdirat(a0 as i32, a1, a2 as u32, token),
        LinuxSyscall::Unlink => fs::linux_unlinkat(AT_FDCWD, a0, 0, token),
        LinuxSyscall::Rmdir => fs::linux_unlinkat(AT_FDCWD, a0, AT_REMOVEDIR, token),
        LinuxSyscall::UnlinkAt => fs::linux_unlinkat(a0 as i32, a1, a2 as u32, token),
        LinuxSyscall::Rename => fs::linux_renameat2(AT_FDCWD, a0, AT_FDCWD, a1, 0, token),
        LinuxSyscall::RenameAt => fs::linux_renameat2(a0 as i32, a1, a2 as i32, a3, 0, token),
        LinuxSyscall::RenameAt2 => {
            fs::linux_renameat2(a0 as i32, a1, a2 as i32, a3, a4 as u32, token)
        }
        LinuxSyscall::Ftruncate => fs::linux_ftruncate(lower_fd(a0)?, a1 as i64, token),
        LinuxSyscall::Truncate => fs::linux_truncate(a0, a1 as i64, token),
        LinuxSyscall::Close => close(lower_fd(a0)?, token).map(|()| 0).map_err(map_err),
        LinuxSyscall::Lseek => linux_lseek(lower_fd(a0)?, a1 as i64, a2, token),
        LinuxSyscall::Fsync | LinuxSyscall::Fdatasync => fs::linux_fsync(lower_fd(a0)?, token),
        LinuxSyscall::Dup => linux_dup_min(lower_fd(a0)?, 0, false, token),
        LinuxSyscall::Dup2 => linux_dup2(lower_fd(a0)?, lower_fd(a1)?, false, false, token),
        LinuxSyscall::Dup3 => {
            if a2 & !(O_CLOEXEC as usize) != 0 {
                return Err(LinuxErrno::EINVAL);
            }
            let cloexec = a2 & (O_CLOEXEC as usize) != 0;
            linux_dup2(lower_fd(a0)?, lower_fd(a1)?, true, cloexec, token)
        }
        LinuxSyscall::Pipe => linux_pipe2(a0, 0, token),
        LinuxSyscall::Pipe2 => linux_pipe2(a0, a1, token),
        LinuxSyscall::Fcntl => linux_fcntl(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Mmap => linux_mmap(a0, a1, a2, a3, a4, a5, token),
        LinuxSyscall::Mremap => fs::linux_mremap(a0, a1, a2, a3, a4, token),
        LinuxSyscall::Msync => linux_msync(a0, a1, a2 as i32, token),
        LinuxSyscall::Madvise => linux_madvise(a0, a1, a2 as i32),
        LinuxSyscall::Munmap => {
            if a1 == 0 || !a0.is_multiple_of(PAGE_SIZE) {
                return Err(LinuxErrno::EINVAL);
            }
            let aligned_len = align_up_page(a1).ok_or(LinuxErrno::EINVAL)?;
            funmap(a0, aligned_len, token).map(|_| 0).map_err(map_err)
        }
        LinuxSyscall::Mprotect => {
            if !a0.is_multiple_of(PAGE_SIZE) {
                return Err(LinuxErrno::EINVAL);
            }
            let prot = translate_prot(a2)?;
            if a1 == 0 {
                return Ok(0);
            }
            let aligned_len = align_up_page(a1).ok_or(LinuxErrno::ENOMEM)?;
            mprotect(a0, aligned_len, prot, token)
                .map(|()| 0)
                .map_err(map_err)
        }
        LinuxSyscall::Brk => linux_brk(a0, token),
        LinuxSyscall::ArchPrctl => linux_arch_prctl(a0, a1, token),
        LinuxSyscall::Futex => linux_futex(a0, a1, a2, a3, a5, token),
        LinuxSyscall::ClockGettime => linux_clock_gettime(a0, a1, token),
        LinuxSyscall::ClockGetres => linux_clock_getres(a0, a1),
        LinuxSyscall::ClockNanosleep => linux_clock_nanosleep(a0, a1 as u32, a2, a3, token),
        LinuxSyscall::Gettimeofday => linux_gettimeofday(a0, a1, token),
        LinuxSyscall::Getrusage => linux_getrusage(a0 as i32, a1, token),
        LinuxSyscall::Nanosleep => linux_nanosleep(a0, a1, token),
        LinuxSyscall::SchedYield => sched_yield(token).map(|()| 0).map_err(map_err),
        LinuxSyscall::SchedGetaffinity => linux_sched_getaffinity(a0 as i32, a1, a2, token),
        LinuxSyscall::SchedSetaffinity => linux_sched_setaffinity(a0 as i32, a1, a2, token),
        LinuxSyscall::Getpid => Ok(context::current().read(token.token()).pid),
        LinuxSyscall::Getppid => proc::linux_getppid(token),
        LinuxSyscall::Gettid => {
            let ctx = context::current();
            let guard = ctx.read(token.token());
            Ok(if guard.linux.tid != 0 {
                guard.linux.tid
            } else if guard.pid != 0 {
                guard.pid
            } else {
                guard.debug_id as usize
            })
        }
        LinuxSyscall::Getpgid => proc::linux_getpgid(a0 as i32, token),
        LinuxSyscall::Getpgrp => proc::linux_getpgrp(token),
        LinuxSyscall::Setpgid => proc::linux_setpgid(a0 as i32, a1 as i32, token),
        LinuxSyscall::Getsid => proc::linux_getsid(a0 as i32, token),
        LinuxSyscall::Setsid => proc::linux_setsid(token),
        LinuxSyscall::Getuid => proc::linux_getuid(token),
        LinuxSyscall::Geteuid => Ok(context::current().read(token.token()).euid as usize),
        LinuxSyscall::Getgid => proc::linux_getgid(token),
        LinuxSyscall::Getegid => Ok(context::current().read(token.token()).egid as usize),
        LinuxSyscall::Getgroups => linux_getgroups(a0 as i32, a1, token),
        LinuxSyscall::Setresuid => proc::linux_setresuid(a0 as u32, a1 as u32, a2 as u32, token),
        LinuxSyscall::Getresuid => proc::linux_getresuid(a0, a1, a2, token),
        LinuxSyscall::Setresgid => proc::linux_setresgid(a0 as u32, a1 as u32, a2 as u32, token),
        LinuxSyscall::Getresgid => proc::linux_getresgid(a0, a1, a2, token),
        LinuxSyscall::SetTidAddress => {
            let ctx = context::current();
            let mut guard = ctx.write(token.token());
            guard.linux.clear_child_tid = a0;
            Ok(if guard.linux.tid != 0 {
                guard.linux.tid
            } else if guard.pid != 0 {
                guard.pid
            } else {
                guard.debug_id as usize
            })
        }
        LinuxSyscall::Clone => {
            // `x86_64` passes `(flags, stack, ptid, ctid, tls)`; `aarch64`
            // swaps the last two arguments to `(flags, stack, ptid, tls, ctid)`.
            let (ctid, tls) = match arch {
                Arch::X86_64 => (a3, a4),
                Arch::Aarch64 => (a4, a3),
            };
            proc::linux_clone(a0 as u64, a1, a2, ctid, tls, token)
        }
        LinuxSyscall::Clone3 => proc::linux_clone3(a0, a1, token),
        LinuxSyscall::Fork => proc::linux_fork(token),
        LinuxSyscall::Vfork => proc::linux_vfork(token),
        LinuxSyscall::Execve => exec::linux_execve(arch, a0, a1, a2, token),
        LinuxSyscall::ExecveAt => {
            exec::linux_execveat(arch, a0 as i32, a1, a2, a3, a4 as u32, token)
        }
        LinuxSyscall::Wait4 => proc::linux_wait4(a0 as i32, a1, a2 as u32, a3, token),
        LinuxSyscall::Waitid => proc::linux_waitid(a0, a1 as u32, a2, a3 as u32, a4, token),
        LinuxSyscall::Kill => signal::linux_kill(a0 as i32, a1 as i32, token),
        LinuxSyscall::Tgkill => signal::linux_tgkill(a0 as i32, a1 as i32, a2 as i32, token),
        LinuxSyscall::Tkill => signal::linux_tkill(a0 as i32, a1 as i32, token),
        LinuxSyscall::RtSigaction => signal::linux_rt_sigaction(a0, a1, a2, a3, token),
        LinuxSyscall::RtSigprocmask => signal::linux_rt_sigprocmask(a0, a1, a2, a3, token),
        LinuxSyscall::RtSigpending => signal::linux_rt_sigpending(a0, a1, token),
        LinuxSyscall::Sigaltstack => signal::linux_sigaltstack(a0, a1, token),
        LinuxSyscall::RtSigreturn => signal::linux_rt_sigreturn(token),
        LinuxSyscall::Prlimit64 => proc::linux_prlimit64(a0 as i32, a1, a2, a3, token),
        LinuxSyscall::Getrlimit => proc::linux_getrlimit(a0, a1, token),
        LinuxSyscall::Setrlimit => proc::linux_setrlimit(a0, a1, token),
        LinuxSyscall::Prctl => proc::linux_prctl(a0, a1, a2, a3, a4, token),
        LinuxSyscall::Ioctl => proc::linux_ioctl(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::SetRobustList => proc::linux_set_robust_list(a0, a1, token),
        LinuxSyscall::GetRobustList => proc::linux_get_robust_list(a0 as i32, a1, a2, token),
        LinuxSyscall::Umask => {
            let ctx = context::current();
            let mut guard = ctx.write(token.token());
            let prev = guard.linux.umask;
            guard.linux.umask = (a0 as u32) & 0o777;
            Ok(prev as usize)
        }
        LinuxSyscall::Uname => {
            let bytes = Utsname::ferric(arch).to_bytes();
            let dst = UserSlice::wo(a0, bytes.len()).map_err(map_err)?;
            dst.copy_from_slice(&bytes).map_err(map_err)?;
            Ok(0)
        }
        LinuxSyscall::EpollCreate => {
            if (a0 as i32) <= 0 {
                return Err(LinuxErrno::EINVAL);
            }
            ipc::linux_epoll_create1(0, token)
        }
        LinuxSyscall::EpollCreate1 => ipc::linux_epoll_create1(a0 as u32, token),
        LinuxSyscall::EpollCtl => {
            ipc::linux_epoll_ctl(arch, lower_fd(a0)?, a1 as i32, a2 as i32, a3, token)
        }
        LinuxSyscall::EpollWait => {
            ipc::linux_epoll_pwait(arch, lower_fd(a0)?, a1, a2 as i32, a3 as i32, 0, 0, token)
        }
        LinuxSyscall::EpollPwait => {
            ipc::linux_epoll_pwait(arch, lower_fd(a0)?, a1, a2 as i32, a3 as i32, a4, a5, token)
        }
        LinuxSyscall::Poll => ipc::linux_poll(a0, a1, a2 as i32, token),
        LinuxSyscall::Ppoll => ipc::linux_ppoll(a0, a1, a2, a3, a4, token),
        LinuxSyscall::Eventfd => ipc::linux_eventfd2(a0 as u32, 0, token),
        LinuxSyscall::Eventfd2 => ipc::linux_eventfd2(a0 as u32, a1 as u32, token),
        LinuxSyscall::TimerfdCreate => ipc::linux_timerfd_create(a0 as i32, a1 as u32, token),
        LinuxSyscall::TimerfdSettime => {
            ipc::linux_timerfd_settime(lower_fd(a0)?, a1 as u32, a2, a3, token)
        }
        LinuxSyscall::TimerfdGettime => ipc::linux_timerfd_gettime(lower_fd(a0)?, a1, token),
        LinuxSyscall::Signalfd => ipc::linux_signalfd4(a0 as i32, a1, a2, 0, token),
        LinuxSyscall::Signalfd4 => ipc::linux_signalfd4(a0 as i32, a1, a2, a3 as u32, token),
        LinuxSyscall::MemfdCreate => ipc::linux_memfd_create(a0, a1 as u32, token),
        LinuxSyscall::Socket => ipc::linux_socket(a0 as i32, a1 as u32, a2 as i32, token),
        LinuxSyscall::Socketpair => {
            ipc::linux_socketpair(a0 as i32, a1 as u32, a2 as i32, a3, token)
        }
        LinuxSyscall::Bind => ipc::linux_bind(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Listen => ipc::linux_listen(lower_fd(a0)?, a1 as i32, token),
        LinuxSyscall::Accept => ipc::linux_accept4(lower_fd(a0)?, a1, a2, 0, token),
        LinuxSyscall::Accept4 => ipc::linux_accept4(lower_fd(a0)?, a1, a2, a3 as u32, token),
        LinuxSyscall::Connect => ipc::linux_connect(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Sendto => ipc::linux_sendto(lower_fd(a0)?, a1, a2, a3 as u32, a4, a5, token),
        LinuxSyscall::Recvfrom => {
            ipc::linux_recvfrom(lower_fd(a0)?, a1, a2, a3 as u32, a4, a5, token)
        }
        LinuxSyscall::Sendmsg => ipc::linux_sendmsg(lower_fd(a0)?, a1, a2 as u32, token),
        LinuxSyscall::Recvmsg => ipc::linux_recvmsg(lower_fd(a0)?, a1, a2 as u32, token),
        LinuxSyscall::Shutdown => ipc::linux_shutdown(lower_fd(a0)?, a1 as i32, token),
        LinuxSyscall::Getsockname => ipc::linux_getsockname(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Getpeername => ipc::linux_getpeername(lower_fd(a0)?, a1, a2, token),
        LinuxSyscall::Getsockopt => {
            ipc::linux_getsockopt(lower_fd(a0)?, a1 as i32, a2 as i32, a3, a4, token)
        }
        LinuxSyscall::Setsockopt => {
            ipc::linux_setsockopt(lower_fd(a0)?, a1 as i32, a2 as i32, a3, a4, token)
        }
        LinuxSyscall::Getrandom => linux_getrandom(a0, a1, a2),
        LinuxSyscall::Exit => {
            // Single-thread exit: record status and exit only this context.
            context::current().write(token.token()).linux.exit_status = Some((a0 as i32) & 0xff);
            exit_this_context(None, token);
        }
        LinuxSyscall::ExitGroup => {
            // Process-group exit: record status, ask procmgr to terminate all
            // sibling threads with this status, then exit this context.
            let code = (a0 as i32) & 0xff;
            context::current().write(token.token()).linux.exit_status = Some(code);
            proc::terminate_process_group(code as u16, token);
            exit_this_context(None, token);
        }
        _ => Err(LinuxErrno::ENOSYS),
    }
}

fn descriptor_is_positioned(fd: FileHandle, token: &mut CleanLockToken) -> LinuxResult<bool> {
    let current_lock = context::current();
    let mut current = current_lock.read(token.token());
    let (context, mut subtoken) = current.token_split();
    let mut files_guard = context.files.read(subtoken.token());
    let (files, mut desc_token) = files_guard.token_split();
    let file = files.get_file(fd).ok_or(LinuxErrno::EBADF)?;
    let desc = file.description.read(desc_token.token());
    Ok(desc.internal_flags.contains(InternalFlags::POSITIONED))
}

fn linux_lseek(
    fd: FileHandle,
    offset: i64,
    whence_raw: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let whence = SeekWhence::from_raw(whence_raw).ok_or(LinuxErrno::EINVAL)?;
    let description = file_description(fd, token).map_err(map_err)?;
    let flags = description.read(token.token()).internal_flags;
    let res = if flags.contains(InternalFlags::POSITIONED) {
        lseek_description(&description, offset, whence as usize, token).map_err(map_err)
    } else if flags.contains(InternalFlags::NOOP_SEEK) {
        Ok(0)
    } else {
        Err(LinuxErrno::ESPIPE)
    };
    release_description(description, token);
    res
}

fn read_iovec(iov_base: usize, index: usize) -> LinuxResult<(usize, usize)> {
    const IOV_SIZE: usize = size_of::<usize>() * 2;
    let offset = index.checked_mul(IOV_SIZE).ok_or(LinuxErrno::EINVAL)?;
    let addr = iov_base.checked_add(offset).ok_or(LinuxErrno::EFAULT)?;
    let slice = UserSlice::ro(addr, IOV_SIZE).map_err(map_err)?;
    let mut raw = [0u8; IOV_SIZE];
    slice.copy_to_slice(&mut raw).map_err(map_err)?;
    let word = size_of::<usize>();
    let base_bytes: [u8; size_of::<usize>()] = raw
        .get(..word)
        .and_then(|s| s.try_into().ok())
        .ok_or(LinuxErrno::EINVAL)?;
    let len_bytes: [u8; size_of::<usize>()] = raw
        .get(word..IOV_SIZE)
        .and_then(|s| s.try_into().ok())
        .ok_or(LinuxErrno::EINVAL)?;
    Ok((
        usize::from_ne_bytes(base_bytes),
        usize::from_ne_bytes(len_bytes),
    ))
}

fn validate_iov_total(iov_base: usize, iovcnt: usize) -> LinuxResult<usize> {
    if iovcnt > UIO_MAXIOV {
        return Err(LinuxErrno::EINVAL);
    }
    let mut sum = 0usize;
    for i in 0..iovcnt {
        let (_base, len) = read_iovec(iov_base, i)?;
        sum = sum.checked_add(len).ok_or(LinuxErrno::EINVAL)?;
        if sum > isize::MAX as usize {
            return Err(LinuxErrno::EINVAL);
        }
    }
    Ok(sum)
}

fn linux_readv(
    fd: FileHandle,
    iov_base: usize,
    iovcnt: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let total_req = validate_iov_total(iov_base, iovcnt)?;
    let positioned = descriptor_is_positioned(fd, token)?;
    if total_req == 0 {
        return Ok(0);
    }
    let mut total = 0usize;
    for i in 0..iovcnt {
        let (base, len) = read_iovec(iov_base, i)?;
        if len == 0 {
            continue;
        }
        let buf = match UserSlice::wo(base, len) {
            Ok(buf) => buf,
            Err(err) => {
                return if total > 0 {
                    Ok(total)
                } else {
                    Err(map_err(err))
                };
            }
        };
        let n = match sys_read(fd, buf, token) {
            Ok(n) => n,
            Err(err) => {
                return if total > 0 {
                    Ok(total)
                } else {
                    Err(map_err(err))
                };
            }
        };
        total = total.checked_add(n).ok_or(LinuxErrno::EOVERFLOW)?;
        // On non-positioned streams (pipes, sockets, terminals), return
        // immediately after receiving data rather than blocking on a second
        // read for subsequent iovecs.
        if n < len || (!positioned && total > 0) {
            break;
        }
    }
    Ok(total)
}

fn linux_writev(
    fd: FileHandle,
    iov_base: usize,
    iovcnt: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let total_req = validate_iov_total(iov_base, iovcnt)?;
    let description = file_description(fd, token).map_err(map_err)?;
    let pipe_info = {
        let desc = description.read(token.token());
        if matches!(
            desc.scheme_ref,
            KernelSchemeRef::Global(GlobalSchemes::Pipe)
        ) {
            Some((desc.number, desc.flags))
        } else {
            None
        }
    };
    if let Some((pipe_id, pipe_flags)) = pipe_info {
        let res = (|| {
            if total_req == 0 {
                return Ok(0);
            }
            let mut slices = alloc::vec::Vec::new();
            for i in 0..iovcnt {
                let (base, len) = read_iovec(iov_base, i)?;
                if len == 0 {
                    continue;
                }
                match UserSlice::ro(base, len) {
                    Ok(buf) => slices.push(buf),
                    Err(err) => {
                        if slices.is_empty() {
                            return Err(map_err(err));
                        }
                        break;
                    }
                }
            }
            let slice_total = slices
                .iter()
                .try_fold(0usize, |acc, s| acc.checked_add(s.len()))
                .ok_or(LinuxErrno::EINVAL)?;
            pipe::write_vectored(pipe_id, &slices, slice_total, pipe_flags, token).map_err(map_err)
        })();
        release_description(description, token);
        return res;
    }
    release_description(description, token);

    if total_req == 0 {
        return Ok(0);
    }
    let mut total = 0usize;
    for i in 0..iovcnt {
        let (base, len) = read_iovec(iov_base, i)?;
        if len == 0 {
            continue;
        }
        let buf = match UserSlice::ro(base, len) {
            Ok(buf) => buf,
            Err(err) => {
                return if total > 0 {
                    Ok(total)
                } else {
                    Err(map_err(err))
                };
            }
        };
        let n = match sys_write(fd, buf, token) {
            Ok(n) => n,
            Err(err) => {
                return if total > 0 {
                    Ok(total)
                } else {
                    Err(map_err(err))
                };
            }
        };
        total = total.checked_add(n).ok_or(LinuxErrno::EOVERFLOW)?;
        if n < len {
            break;
        }
    }
    Ok(total)
}

fn linux_pipe2(pipefd_ptr: usize, flags: usize, token: &mut CleanLockToken) -> LinuxResult {
    let allowed = (O_CLOEXEC | O_NONBLOCK) as usize;
    if flags & !allowed != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let cloexec = flags & (O_CLOEXEC as usize) != 0;
    let nonblock = flags & (O_NONBLOCK as usize) != 0;
    let dst = UserSlice::wo(pipefd_ptr, 8).map_err(map_err)?;

    let (read_id, write_id) = pipe::pipe_pair(token).map_err(map_err)?;
    let nb_flag = if nonblock { REDOX_O_NONBLOCK as u32 } else { 0 };
    let read_desc = FileDescriptor {
        description: Arc::new(RwLock::new(FileDescription {
            offset: 0,
            scheme_ref: KernelSchemeRef::Global(GlobalSchemes::Pipe),
            number: read_id,
            flags: (O_RDONLY as u32) | nb_flag,
            internal_flags: InternalFlags::empty(),
        })),
    };
    let write_desc = FileDescriptor {
        description: Arc::new(RwLock::new(FileDescription {
            offset: 0,
            scheme_ref: KernelSchemeRef::Global(GlobalSchemes::Pipe),
            number: write_id,
            flags: (O_WRONLY as u32) | nb_flag,
            internal_flags: InternalFlags::empty(),
        })),
    };

    let installed = {
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        let mut files = context.files.write(subtoken.token());
        match files.insert_file_at_least(0, read_desc, cloexec) {
            Ok(rfd) => match files.insert_file_at_least(0, write_desc, cloexec) {
                Ok(wfd) => Ok((rfd, wfd)),
                Err((err, uninserted_w)) => {
                    let removed_r = files.remove_file(rfd);
                    Err((err, removed_r, Some(uninserted_w)))
                }
            },
            Err((err, uninserted_r)) => Err((err, Some(uninserted_r), Some(write_desc))),
        }
    };

    let (rfd, wfd) = match installed {
        Ok(pair) => pair,
        Err((err, fd_a, fd_b)) => {
            if let Some(fd) = fd_a {
                let _ = fd.close(token);
            }
            if let Some(fd) = fd_b {
                let _ = fd.close(token);
            }
            return Err(map_err(err));
        }
    };

    let Ok(rfd_i32) = i32::try_from(rfd.get()) else {
        let _ = close(rfd, token);
        let _ = close(wfd, token);
        return Err(LinuxErrno::EMFILE);
    };
    let Ok(wfd_i32) = i32::try_from(wfd.get()) else {
        let _ = close(rfd, token);
        let _ = close(wfd, token);
        return Err(LinuxErrno::EMFILE);
    };
    let mut raw = [0u8; 8];
    if let Some(a) = raw.get_mut(..4) {
        a.copy_from_slice(&rfd_i32.to_ne_bytes());
    }
    if let Some(b) = raw.get_mut(4..8) {
        b.copy_from_slice(&wfd_i32.to_ne_bytes());
    }
    if let Err(err) = dst.copy_from_slice(&raw) {
        let _ = close(rfd, token);
        let _ = close(wfd, token);
        return Err(map_err(err));
    }
    Ok(0)
}

fn linux_dup_min(
    old: FileHandle,
    min_fd: usize,
    cloexec: bool,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let new_file = duplicate_file(old, UserSlice::empty(), token).map_err(map_err)?;
    let res = {
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        let mut files = context.files.write(subtoken.token());
        files.insert_file_at_least(min_fd, new_file, cloexec)
    };
    match res {
        Ok(handle) => Ok(handle.into()),
        Err((err, uninserted)) => {
            let _ = uninserted.close(token);
            Err(map_err(err))
        }
    }
}

fn linux_dup2(
    old: FileHandle,
    new: FileHandle,
    reject_same: bool,
    cloexec: bool,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if old == new {
        if reject_same {
            return Err(LinuxErrno::EINVAL);
        }
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        if context.files.read(subtoken.token()).get_file(old).is_none() {
            return Err(LinuxErrno::EBADF);
        }
        return Ok(new.into());
    }
    let handle = dup2(old, new, UserSlice::empty(), token).map_err(map_err)?;
    let current_lock = context::current();
    let mut current = current_lock.read(token.token());
    let (context, mut subtoken) = current.token_split();
    context
        .files
        .write(subtoken.token())
        .set_cloexec(handle, cloexec);
    Ok(handle.into())
}

fn linux_fcntl(fd: FileHandle, cmd: usize, arg: usize, token: &mut CleanLockToken) -> LinuxResult {
    if matches!(
        cmd as i32,
        ferric_linux_abi::ipc::memfd::F_ADD_SEALS | ferric_linux_abi::ipc::memfd::F_GET_SEALS
    ) {
        return ipc::linux_fcntl_seals(fd, cmd as i32, arg, token);
    }
    let cmd = FcntlCmd::from_raw(cmd).ok_or(LinuxErrno::EINVAL)?;
    match cmd {
        FcntlCmd::DupFd => linux_dup_min(fd, arg, false, token),
        FcntlCmd::DupFdCloexec => linux_dup_min(fd, arg, true, token),
        FcntlCmd::GetFd => {
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut subtoken) = current.token_split();
            let files = context.files.read(subtoken.token());
            if files.get_file(fd).is_none() {
                return Err(LinuxErrno::EBADF);
            }
            Ok(if files.get_cloexec(fd) { FD_CLOEXEC } else { 0 })
        }
        FcntlCmd::SetFd => {
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut subtoken) = current.token_split();
            let mut files = context.files.write(subtoken.token());
            if files.get_file(fd).is_none() {
                return Err(LinuxErrno::EBADF);
            }
            files.set_cloexec(fd, arg & FD_CLOEXEC != 0);
            Ok(0)
        }
        FcntlCmd::GetFl => {
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut subtoken) = current.token_split();
            let mut files_guard = context.files.read(subtoken.token());
            let (files, mut desc_token) = files_guard.token_split();
            let file = files.get_file(fd).ok_or(LinuxErrno::EBADF)?;
            let redox_flags = file.description.read(desc_token.token()).flags;
            Ok(redox_status_flags_to_linux(redox_flags) as usize)
        }
        FcntlCmd::SetFl => {
            let description = file_description(fd, token).map_err(map_err)?;
            let res = (|| {
                let (scheme, number, new_redox_flags) = {
                    let desc = description.read(token.token());
                    let updated = apply_linux_setfl_to_redox(desc.flags, arg as u32);
                    (
                        desc.scheme_ref.upgrade().map_err(map_err)?,
                        desc.number,
                        updated,
                    )
                };
                scheme
                    .fcntl(number, F_SETFL, new_redox_flags as usize, token)
                    .map_err(map_err)?;
                description.write(token.token()).flags = new_redox_flags;
                Ok(0)
            })();
            release_description(description, token);
            res
        }
    }
}

fn translate_prot(raw: usize) -> LinuxResult<MapFlags> {
    let raw_u32 = u32::try_from(raw).map_err(|_| LinuxErrno::EINVAL)?;
    let prot = MmapProt::from_bits(raw_u32).ok_or(LinuxErrno::EINVAL)?;
    let mut flags = MapFlags::PROT_NONE;
    if prot.contains(MmapProt::READ) {
        flags |= MapFlags::PROT_READ;
    }
    if prot.contains(MmapProt::WRITE) {
        flags |= MapFlags::PROT_WRITE;
    }
    if prot.contains(MmapProt::EXEC) {
        flags |= MapFlags::PROT_EXEC;
    }
    Ok(flags)
}

fn linux_mmap(
    addr: usize,
    len: usize,
    prot_raw: usize,
    flags_raw: usize,
    fd_raw: usize,
    offset: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if len == 0 || !offset.is_multiple_of(PAGE_SIZE) {
        return Err(LinuxErrno::EINVAL);
    }
    let aligned_len = align_up_page(len).ok_or(LinuxErrno::ENOMEM)?;
    let flags_u32 = u32::try_from(flags_raw).map_err(|_| LinuxErrno::EINVAL)?;
    let linux_flags = MmapFlags::from_bits_truncate(flags_u32);
    let is_shared = linux_flags.contains(MmapFlags::SHARED);
    let is_private = linux_flags.contains(MmapFlags::PRIVATE);
    if is_shared == is_private {
        return Err(LinuxErrno::EINVAL);
    }

    let mut redox_flags = translate_prot(prot_raw)?;
    if is_shared {
        redox_flags |= MapFlags::MAP_SHARED;
    } else {
        redox_flags |= MapFlags::MAP_PRIVATE;
    }
    if linux_flags.contains(MmapFlags::FIXED_NOREPLACE) {
        if !addr.is_multiple_of(PAGE_SIZE) {
            return Err(LinuxErrno::EINVAL);
        }
        redox_flags |= MapFlags::MAP_FIXED_NOREPLACE;
    } else if linux_flags.contains(MmapFlags::FIXED) {
        if !addr.is_multiple_of(PAGE_SIZE) {
            return Err(LinuxErrno::EINVAL);
        }
        redox_flags |= MapFlags::MAP_FIXED;
    }

    let addrspace = AddrSpace::current().map_err(map_err)?;
    let map = Map {
        offset,
        size: aligned_len,
        flags: redox_flags,
        address: addr,
    };

    if linux_flags.contains(MmapFlags::ANONYMOUS) {
        MemoryScheme::fmap_anonymous(&addrspace, &map, false, MemoryType::Writeback, token)
            .map_err(map_err)
    } else {
        let fh = lower_fd(fd_raw)?;
        let desc = file_description(fh, token).map_err(map_err)?;
        let (scheme, number, desc_flags) = {
            let d = desc.read(token.token());
            let dflags = d.flags as usize;
            if dflags & O_STAT != 0 {
                drop(d);
                release_description(desc, token);
                return Err(LinuxErrno::EBADF);
            }
            if (dflags & O_ACCMODE) == O_WRONLY {
                drop(d);
                release_description(desc, token);
                return Err(LinuxErrno::EACCES);
            }
            match d.scheme_ref.upgrade() {
                Ok(s) => (s, d.number, d.flags),
                Err(err) => {
                    drop(d);
                    release_description(desc, token);
                    return Err(map_err(err));
                }
            }
        };
        let direct = scheme.kfmap(number, &addrspace, &map, false, token);
        match direct {
            Ok(mapped) => {
                release_description(desc, token);
                Ok(mapped)
            }
            Err(err) if is_private && matches!(err.errno, ENOSYS | EOPNOTSUPP) => {
                // Schemes such as `ramfs` do not implement `mmap_prep` on
                // regular files; materialize a private copy-on-write snapshot
                // into anonymous pages and apply the requested protection.
                //
                // Always stage into a fresh non-fixed mapping outside the
                // target `[addr, addr + aligned_len)` span (or exact-match
                // `addr` when the span is completely free) so a failed read
                // never destroys an existing mapping and the staging range
                // never collides with itself during `mremap`.
                let is_fixed = redox_flags.contains(MapFlags::MAP_FIXED);
                let is_fixed_noreplace = redox_flags.contains(MapFlags::MAP_FIXED_NOREPLACE);
                let mut overlap_probes = vec::Vec::new();
                let staged = if is_fixed || is_fixed_noreplace {
                    let Some(target_end) = addr.checked_add(aligned_len) else {
                        release_description(desc, token);
                        return Err(LinuxErrno::ENOMEM);
                    };
                    let mut chosen = None;
                    for attempt in 0..3 {
                        let hint = if attempt == 0 { target_end } else { 0 };
                        let probe_map = Map {
                            offset: 0,
                            size: aligned_len,
                            flags: MapFlags::MAP_PRIVATE
                                | MapFlags::PROT_READ
                                | MapFlags::PROT_WRITE,
                            address: hint,
                        };
                        match MemoryScheme::fmap_anonymous(
                            &addrspace,
                            &probe_map,
                            false,
                            MemoryType::Writeback,
                            token,
                        ) {
                            Ok(candidate) => {
                                let cand_end = candidate.saturating_add(aligned_len);
                                if candidate == addr || cand_end <= addr || candidate >= target_end
                                {
                                    chosen = Some(candidate);
                                    break;
                                }
                                overlap_probes.push(candidate);
                            }
                            Err(e) => {
                                for p in overlap_probes {
                                    let _ = funmap(p, aligned_len, token);
                                }
                                release_description(desc, token);
                                return Err(map_err(e));
                            }
                        }
                    }
                    for p in overlap_probes {
                        let _ = funmap(p, aligned_len, token);
                    }
                    match chosen {
                        Some(a) => a,
                        None => {
                            release_description(desc, token);
                            return Err(LinuxErrno::ENOMEM);
                        }
                    }
                } else {
                    let stage_map = Map {
                        offset: 0,
                        size: aligned_len,
                        flags: MapFlags::MAP_PRIVATE | MapFlags::PROT_READ | MapFlags::PROT_WRITE,
                        address: addr,
                    };
                    match MemoryScheme::fmap_anonymous(
                        &addrspace,
                        &stage_map,
                        false,
                        MemoryType::Writeback,
                        token,
                    ) {
                        Ok(a) => a,
                        Err(e) => {
                            release_description(desc, token);
                            return Err(map_err(e));
                        }
                    }
                };
                let req_prot = translate_prot(prot_raw);
                let populate_res = (|| -> LinuxResult<usize> {
                    let req_prot = req_prot?;
                    let mut kbuf = vec![0u8; PAGE_SIZE];
                    let mut copied = 0usize;
                    while copied < aligned_len {
                        let step = (aligned_len - copied).min(PAGE_SIZE);
                        let chunk = kbuf.get_mut(..step).ok_or(LinuxErrno::EINVAL)?;
                        let file_off = (offset as u64)
                            .checked_add(copied as u64)
                            .ok_or(LinuxErrno::EOVERFLOW)?;
                        let n = scheme
                            .read_kernel(number, chunk, file_off, desc_flags, token)
                            .map_err(map_err)?;
                        if n == 0 {
                            break;
                        }
                        let dst_addr = staged.checked_add(copied).ok_or(LinuxErrno::EFAULT)?;
                        let dst = UserSlice::wo(dst_addr, n).map_err(map_err)?;
                        let src = kbuf.get(..n).ok_or(LinuxErrno::EINVAL)?;
                        dst.copy_from_slice(src).map_err(map_err)?;
                        copied = copied.saturating_add(n);
                    }
                    if req_prot != (MapFlags::PROT_READ | MapFlags::PROT_WRITE) {
                        mprotect(staged, aligned_len, req_prot, token).map_err(map_err)?;
                    }
                    if (is_fixed || is_fixed_noreplace) && staged == addr {
                        // Non-fixed placement landed directly on `addr`, so
                        // the target span was free and is already populated.
                        return Ok(staged);
                    }
                    if is_fixed_noreplace {
                        let mflags = MremapFlags::FIXED.bits() | req_prot.bits();
                        return mremap(staged, aligned_len, addr, aligned_len, mflags, token)
                            .map_err(|e| {
                                if e.errno == syscall::EBUSY {
                                    LinuxErrno::EEXIST
                                } else {
                                    map_err(e)
                                }
                            });
                    }
                    if is_fixed {
                        let mflags = MremapFlags::FIXED_REPLACE.bits() | req_prot.bits();
                        return mremap(staged, aligned_len, addr, aligned_len, mflags, token)
                            .map_err(map_err);
                    }
                    Ok(staged)
                })();
                release_description(desc, token);
                match populate_res {
                    Ok(final_addr) => Ok(final_addr),
                    Err(e) => {
                        let _ = funmap(staged, aligned_len, token);
                        Err(e)
                    }
                }
            }
            Err(err) => {
                release_description(desc, token);
                Err(map_err(err))
            }
        }
    }
}

fn linux_brk(new_brk: usize, token: &mut CleanLockToken) -> LinuxResult {
    let addrspace = AddrSpace::current().map_err(map_err)?;
    let seed = context::current().read(token.token()).linux.initial_brk;
    let (result_brk, notify_opt) = addrspace
        .linux_brk_update(new_brk, seed, token)
        .map_err(map_err)?;
    if let Some(notify) = notify_opt {
        crate::context::memory::handle_notify_files(notify, token);
    }
    Ok(result_brk)
}

#[cfg(target_arch = "x86_64")]
fn linux_arch_prctl(code: usize, addr: usize, token: &mut CleanLockToken) -> LinuxResult {
    use ferric_linux_abi::arch::x86_64::ArchPrctlOp;

    let op = ArchPrctlOp::from_raw(code).ok_or(LinuxErrno::EINVAL)?;
    let ctx = context::current();
    match op {
        ArchPrctlOp::SetFs => {
            let mut guard = ctx.write(token.token());
            let mut regs = guard.read_current_env_regs().map_err(map_err)?;
            regs.fsbase = addr as u64;
            guard.write_current_env_regs(regs).map_err(map_err)?;
            Ok(0)
        }
        ArchPrctlOp::SetGs => {
            let mut guard = ctx.write(token.token());
            let mut regs = guard.read_current_env_regs().map_err(map_err)?;
            regs.gsbase = addr as u64;
            guard.write_current_env_regs(regs).map_err(map_err)?;
            Ok(0)
        }
        ArchPrctlOp::GetFs => {
            let fsbase = ctx
                .read(token.token())
                .read_current_env_regs()
                .map_err(map_err)?
                .fsbase as usize;
            let dst = UserSlice::wo(addr, size_of::<usize>()).map_err(map_err)?;
            dst.write_usize(fsbase).map_err(map_err)?;
            Ok(0)
        }
        ArchPrctlOp::GetGs => {
            let gsbase = ctx
                .read(token.token())
                .read_current_env_regs()
                .map_err(map_err)?
                .gsbase as usize;
            let dst = UserSlice::wo(addr, size_of::<usize>()).map_err(map_err)?;
            dst.write_usize(gsbase).map_err(map_err)?;
            Ok(0)
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn linux_arch_prctl(_code: usize, _addr: usize, _token: &mut CleanLockToken) -> LinuxResult {
    Err(LinuxErrno::ENOSYS)
}

fn read_linux_timespec(ptr: usize) -> LinuxResult<(i64, i64)> {
    let slice = UserSlice::ro(ptr, 16).map_err(map_err)?;
    let mut raw = [0u8; 16];
    slice.copy_to_slice(&mut raw).map_err(map_err)?;
    let sec_bytes: [u8; 8] = raw
        .get(..8)
        .and_then(|s| s.try_into().ok())
        .ok_or(LinuxErrno::EINVAL)?;
    let nsec_bytes: [u8; 8] = raw
        .get(8..16)
        .and_then(|s| s.try_into().ok())
        .ok_or(LinuxErrno::EINVAL)?;
    let tv_sec = i64::from_ne_bytes(sec_bytes);
    let tv_nsec = i64::from_ne_bytes(nsec_bytes);
    if tv_sec < 0 || !(0..1_000_000_000).contains(&tv_nsec) {
        return Err(LinuxErrno::EINVAL);
    }
    Ok((tv_sec, tv_nsec))
}

fn linux_futex(
    uaddr: usize,
    op_raw: usize,
    val: usize,
    val2: usize,
    val3: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let op = op_raw as u32;
    let cmd = FutexCmd::from_raw_op(op).ok_or(LinuxErrno::ENOSYS)?;
    match cmd {
        FutexCmd::Wait => {
            // Linux FUTEX_WAIT passes a relative timeout; convert it into an
            // absolute monotonic deadline before delegating to the kernel wait.
            let deadline_ns = if val2 == 0 {
                None
            } else {
                let (sec, nsec) = read_linux_timespec(val2)?;
                let rel_ns = u128::try_from(sec)
                    .ok()
                    .and_then(|s| s.checked_mul(1_000_000_000))
                    .and_then(|s| s.checked_add(u128::try_from(nsec).ok()?))
                    .ok_or(LinuxErrno::EINVAL)?;
                Some(time::monotonic(token).saturating_add(rel_ns))
            };
            futex_wait_bitset_deadline(uaddr, val, deadline_ns, u32::MAX, token).map_err(map_err)
        }
        FutexCmd::WaitBitset => {
            let bitset = val3 as u32;
            if bitset == 0 {
                return Err(LinuxErrno::EINVAL);
            }
            // Linux FUTEX_WAIT_BITSET passes an absolute deadline on
            // CLOCK_MONOTONIC (default) or CLOCK_REALTIME (when
            // FUTEX_CLOCK_REALTIME is set).
            let deadline_ns = if val2 == 0 {
                None
            } else {
                let (sec, nsec) = read_linux_timespec(val2)?;
                let abs_ns = u128::try_from(sec)
                    .ok()
                    .and_then(|s| s.checked_mul(1_000_000_000))
                    .and_then(|s| s.checked_add(u128::try_from(nsec).ok()?))
                    .ok_or(LinuxErrno::EINVAL)?;
                if (op & FUTEX_CLOCK_REALTIME) != 0 {
                    let now_rt = time::realtime(token);
                    let now_mono = time::monotonic(token);
                    Some(now_mono.saturating_add(abs_ns.saturating_sub(now_rt)))
                } else {
                    Some(abs_ns)
                }
            };
            futex_wait_bitset_deadline(uaddr, val, deadline_ns, bitset, token).map_err(map_err)
        }
        FutexCmd::Wake => futex_wake_bitset(uaddr, val, u32::MAX, token).map_err(map_err),
        FutexCmd::WakeBitset => {
            let bitset = val3 as u32;
            if bitset == 0 {
                return Err(LinuxErrno::EINVAL);
            }
            futex_wake_bitset(uaddr, val, bitset, token).map_err(map_err)
        }
        _ => Err(LinuxErrno::ENOSYS),
    }
}

fn write_timespec(dst: UserSliceWo, secs: i64, nanos: i64) -> LinuxResult {
    let mut raw = [0u8; 16];
    if let Some(s) = raw.get_mut(..8) {
        s.copy_from_slice(&secs.to_ne_bytes());
    }
    if let Some(n) = raw.get_mut(8..16) {
        n.copy_from_slice(&nanos.to_ne_bytes());
    }
    dst.copy_from_slice(&raw).map_err(map_err)?;
    Ok(0)
}

fn linux_clock_gettime(clock_raw: usize, tp_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    let clock = ClockId::from_raw(clock_raw as i32).ok_or(LinuxErrno::EINVAL)?;
    let nanos = match clock {
        ClockId::Realtime | ClockId::RealtimeCoarse => time::realtime(token),
        ClockId::Monotonic
        | ClockId::MonotonicRaw
        | ClockId::MonotonicCoarse
        | ClockId::Boottime => time::monotonic(token),
    };
    let ts = TimeSpec::from_nanos(nanos);
    let dst = UserSlice::wo(tp_ptr, 16).map_err(map_err)?;
    write_timespec(dst, ts.tv_sec, i64::from(ts.tv_nsec))
}

fn linux_clock_getres(clock_raw: usize, tp_ptr: usize) -> LinuxResult {
    let _clock = ClockId::from_raw(clock_raw as i32).ok_or(LinuxErrno::EINVAL)?;
    if tp_ptr != 0 {
        let dst = UserSlice::wo(tp_ptr, 16).map_err(map_err)?;
        write_timespec(dst, 0, 1)?;
    }
    Ok(0)
}

fn sleep_until_monotonic(end_ns: u128, rem_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    {
        let context_lock = context::current();
        let mut context = context_lock.upgradeable_read(token.token());
        let has_linux_sig = {
            let (ctx, mut l4_tok) = context.token_split();
            let shared = ctx
                .linux
                .shared_pending
                .as_ref()
                .map_or(0, |q| q.read(l4_tok.token()).pending);
            ((ctx.linux.sigpending | shared) & !ctx.linux.sigmask) != 0
        };
        if has_linux_sig || context.killed_before_wait() {
            return Err(LinuxErrno::EINTR);
        }
        let mut context = context.upgrade();
        context.wake = Some(end_ns);
        context.block("linux_nanosleep");
    }

    context::switch(context::ScheduleReason::Block, token);

    let was_interrupted = context::current()
        .write(token.token())
        .wake
        .take()
        .is_some();

    if was_interrupted {
        if rem_ptr != 0 {
            let now = time::monotonic(token);
            let diff = end_ns.saturating_sub(now);
            let ts = TimeSpec::from_nanos(diff);
            let dst = UserSlice::wo(rem_ptr, 16).map_err(map_err)?;
            write_timespec(dst, ts.tv_sec, i64::from(ts.tv_nsec))?;
        }
        Err(LinuxErrno::EINTR)
    } else {
        Ok(0)
    }
}

fn linux_nanosleep(req_ptr: usize, rem_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    let (sec, nsec) = read_linux_timespec(req_ptr)?;
    let rel_ns = u128::try_from(sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|s| s.checked_add(u128::try_from(nsec).ok()?))
        .ok_or(LinuxErrno::EINVAL)?;
    let end = time::monotonic(token).saturating_add(rel_ns);
    sleep_until_monotonic(end, rem_ptr, token)
}

fn linux_clock_nanosleep(
    clock_raw: usize,
    flags: u32,
    req_ptr: usize,
    rem_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let clock = ClockId::from_raw(clock_raw as i32).ok_or(LinuxErrno::EINVAL)?;
    if flags & !TIMER_ABSTIME != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let (sec, nsec) = read_linux_timespec(req_ptr)?;
    let req_ns = u128::try_from(sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|s| s.checked_add(u128::try_from(nsec).ok()?))
        .ok_or(LinuxErrno::EINVAL)?;
    let (end_ns, effective_rem) = if (flags & TIMER_ABSTIME) != 0 {
        let end = match clock {
            ClockId::Realtime | ClockId::RealtimeCoarse => {
                let now_rt = time::realtime(token);
                if req_ns <= now_rt {
                    return Ok(0);
                }
                time::monotonic(token).saturating_add(req_ns - now_rt)
            }
            ClockId::Monotonic
            | ClockId::MonotonicRaw
            | ClockId::MonotonicCoarse
            | ClockId::Boottime => {
                if req_ns <= time::monotonic(token) {
                    return Ok(0);
                }
                req_ns
            }
        };
        // POSIX/Linux: TIMER_ABSTIME never writes `rem`.
        (end, 0)
    } else {
        (time::monotonic(token).saturating_add(req_ns), rem_ptr)
    };
    sleep_until_monotonic(end_ns, effective_rem, token)
}

fn linux_gettimeofday(tv_ptr: usize, tz_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    if tv_ptr != 0 {
        let nanos = time::realtime(token);
        let secs = (nanos / 1_000_000_000) as i64;
        let usecs = ((nanos % 1_000_000_000) / 1_000) as i64;
        let dst = UserSlice::wo(tv_ptr, 16).map_err(map_err)?;
        write_timespec(dst, secs, usecs)?;
    }
    if tz_ptr != 0 {
        let dst = UserSlice::wo(tz_ptr, 8).map_err(map_err)?;
        dst.copy_from_slice(&[0u8; 8]).map_err(map_err)?;
    }
    Ok(0)
}

fn linux_getrusage(who: i32, usage_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    if !matches!(who, RUSAGE_SELF | RUSAGE_CHILDREN | RUSAGE_THREAD) {
        return Err(LinuxErrno::EINVAL);
    }
    let mut buf = [0u8; RUSAGE_SIZE];
    if matches!(who, RUSAGE_SELF | RUSAGE_THREAD) {
        let cpu_ns = context::current().read(token.token()).active_cpu_time;
        let secs = (cpu_ns / 1_000_000_000) as i64;
        let usecs = ((cpu_ns % 1_000_000_000) / 1_000) as i64;
        buf[0..8].copy_from_slice(&secs.to_ne_bytes());
        buf[8..16].copy_from_slice(&usecs.to_ne_bytes());
    }
    UserSlice::wo(usage_ptr, RUSAGE_SIZE)
        .map_err(map_err)?
        .copy_from_slice(&buf)
        .map_err(map_err)?;
    Ok(0)
}

fn linux_madvise(addr: usize, len: usize, advice: i32) -> LinuxResult {
    if addr & (PAGE_SIZE - 1) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if addr.checked_add(len).is_none() {
        return Err(LinuxErrno::EINVAL);
    }
    match advice {
        MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL | MADV_WILLNEED | MADV_DONTNEED | MADV_FREE
        | MADV_DONTFORK | MADV_DOFORK | MADV_HUGEPAGE | MADV_NOHUGEPAGE | MADV_DONTDUMP
        | MADV_DODUMP => Ok(0),
        _ => Err(LinuxErrno::EINVAL),
    }
}

fn linux_msync(addr: usize, len: usize, flags: i32, token: &mut CleanLockToken) -> LinuxResult {
    if addr & (PAGE_SIZE - 1) != 0 || addr.checked_add(len).is_none() {
        return Err(LinuxErrno::EINVAL);
    }
    let allowed = MS_ASYNC | MS_INVALIDATE | MS_SYNC;
    if (flags & !allowed) != 0 || ((flags & MS_ASYNC) != 0 && (flags & MS_SYNC) != 0) {
        return Err(LinuxErrno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let aligned_len = align_up_page(len).ok_or(LinuxErrno::ENOMEM)?;
    let end_addr = addr.checked_add(aligned_len).ok_or(LinuxErrno::ENOMEM)?;
    if end_addr > crate::USER_END_OFFSET {
        return Err(LinuxErrno::ENOMEM);
    }
    let page_count = aligned_len / PAGE_SIZE;
    let start_page = Page::containing_address(VirtualAddress::new(addr));
    let end_page = start_page.next_by(page_count);
    let span = PageSpan::new(start_page, page_count);

    let addr_space = AddrSpace::current().map_err(map_err)?;
    let backing_files = {
        let space_guard = addr_space.acquire_read(token.downgrade());
        let mut covered_until = start_page;
        for (grant_base, info) in space_guard.grants.conflicts(span) {
            if grant_base > covered_until {
                return Err(LinuxErrno::ENOMEM);
            }
            let grant_end = grant_base.next_by(info.page_count());
            if grant_end > covered_until {
                covered_until = grant_end;
            }
        }
        if covered_until < end_page {
            return Err(LinuxErrno::ENOMEM);
        }

        let mut files: Vec<Arc<LockedFileDescription>> = Vec::new();
        if (flags & MS_SYNC) != 0 {
            for (_grant_base, info) in space_guard.grants.conflicts(span) {
                if let Provider::FmapBorrowed { ref file_ref, .. } = info.provider
                    && !files
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, &file_ref.description))
                {
                    files.push(Arc::clone(&file_ref.description));
                }
            }
        }
        files
    };

    let mut iter = backing_files.into_iter();
    while let Some(desc) = iter.next() {
        let res = description_op(desc, token, |scheme, _, d, token| {
            scheme.fsync(d.number, token)
        });
        if let Err(err) = res {
            for rest in iter {
                release_description(rest, token);
            }
            return Err(map_err(err));
        }
    }
    Ok(0)
}

fn resolve_affinity_target(
    pid: i32,
    require_write_perm: bool,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<context::ContextLock>> {
    if pid < 0 {
        return Err(LinuxErrno::ESRCH);
    }
    if pid == 0 {
        return Ok(Arc::clone(&*context::current()));
    }
    let target =
        signal::find_linux_context(0, Some(pid as usize), token).ok_or(LinuxErrno::ESRCH)?;
    if require_write_perm {
        let (caller_pid, caller_euid) = {
            let cur = context::current();
            let g = cur.read(token.token());
            (g.pid, g.euid)
        };
        let (target_pid, target_euid) = {
            let g = target.read(token.token());
            (g.pid, g.euid)
        };
        if caller_euid != 0 && caller_pid != target_pid && caller_euid != target_euid {
            return Err(LinuxErrno::EPERM);
        }
    }
    Ok(target)
}

fn linux_sched_getaffinity(
    pid: i32,
    cpusetsize: usize,
    mask_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let target = resolve_affinity_target(pid, false, token)?;
    let word_bytes = size_of::<usize>();
    if cpusetsize < word_bytes || !cpusetsize.is_multiple_of(word_bytes) {
        return Err(LinuxErrno::EINVAL);
    }
    let online = (cpu_set::cpu_count().max(1) as usize).min(cpu_set::MAX_CPU_COUNT as usize);
    let bytes_needed = online.div_ceil(8).next_multiple_of(word_bytes);
    if cpusetsize < bytes_needed {
        return Err(LinuxErrno::EINVAL);
    }
    let raw = target.read(token.token()).sched_affinity.to_raw();
    let mut buf = vec![0u8; bytes_needed];
    let word_bits = usize::BITS as usize;
    for cpu in 0..online {
        let word = raw.get(cpu / word_bits).copied().unwrap_or(0);
        if (word & (1usize << (cpu % word_bits))) != 0
            && let Some(slot) = buf.get_mut(cpu / 8)
        {
            *slot |= 1u8 << (cpu % 8);
        }
    }
    UserSlice::wo(mask_ptr, bytes_needed)
        .map_err(map_err)?
        .copy_from_slice(&buf)
        .map_err(map_err)?;
    Ok(bytes_needed)
}

fn linux_sched_setaffinity(
    pid: i32,
    cpusetsize: usize,
    mask_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let target = resolve_affinity_target(pid, true, token)?;
    if cpusetsize == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let online = (cpu_set::cpu_count().max(1) as usize).min(cpu_set::MAX_CPU_COUNT as usize);
    let max_bytes = (cpu_set::MAX_CPU_COUNT as usize).div_ceil(8);
    let check_len = cpusetsize.min(max_bytes);
    let mut buf = vec![0u8; check_len];
    UserSlice::ro(mask_ptr, check_len)
        .map_err(map_err)?
        .copy_to_slice(&mut buf)
        .map_err(map_err)?;
    let mut new_raw = cpu_set::LogicalCpuSet::empty().to_raw();
    let word_bits = usize::BITS as usize;
    let mut any_online = false;
    for cpu in 0..online {
        let is_set = buf
            .get(cpu / 8)
            .is_some_and(|byte| (byte & (1u8 << (cpu % 8))) != 0);
        if is_set && let Some(word) = new_raw.get_mut(cpu / word_bits) {
            *word |= 1usize << (cpu % word_bits);
            any_online = true;
        }
    }
    if !any_online {
        return Err(LinuxErrno::EINVAL);
    }
    target
        .write(token.token())
        .sched_affinity
        .override_from(&new_raw);
    Ok(0)
}

fn linux_getgroups(size: i32, list_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    if size < 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let egid = context::current().read(token.token()).egid;
    if size == 0 {
        return Ok(1);
    }
    UserSlice::wo(list_ptr, size_of::<u32>())
        .map_err(map_err)?
        .copy_from_slice(&egid.to_ne_bytes())
        .map_err(map_err)?;
    Ok(1)
}

fn linux_getrandom(buf_ptr: usize, buf_len: usize, flags: usize) -> LinuxResult {
    // Supported Linux GRND_NONBLOCK (0x1) and GRND_RANDOM (0x2); reject unknown bits.
    if flags & !0x3 != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if buf_len == 0 {
        return Ok(0);
    }
    // Never fabricate cryptographic entropy from a clock or PRNG: require
    // hardware RNG output here and return -ENOSYS when unavailable so callers
    // fall back to /dev/urandom rather than consuming predictable bytes.
    let dst = UserSlice::wo(buf_ptr, buf_len).map_err(map_err)?;
    let mut written = 0usize;
    let mut chunk = [0u8; 64];
    while written < buf_len {
        let remaining = buf_len.saturating_sub(written);
        let take = remaining.min(chunk.len());
        let mut off = 0usize;
        while off < take {
            let Some(word) = ferric_hwrand::u64() else {
                return if written > 0 {
                    Ok(written)
                } else {
                    Err(LinuxErrno::ENOSYS)
                };
            };
            let bytes = word.to_ne_bytes();
            let copy_len = take.saturating_sub(off).min(bytes.len());
            if let (Some(d), Some(s)) = (
                chunk.get_mut(off..off.saturating_add(copy_len)),
                bytes.get(..copy_len),
            ) {
                d.copy_from_slice(s);
            }
            off = off.saturating_add(copy_len);
        }
        let target = dst
            .advance(written)
            .and_then(|s| s.limit(take))
            .ok_or(LinuxErrno::EFAULT)?;
        if let Some(src) = chunk.get(..take) {
            target.copy_from_slice(src).map_err(map_err)?;
        }
        written = written.saturating_add(take);
    }
    Ok(written)
}

/// Clears the Linux `clear_child_tid` word in user memory and wakes one futex
/// waiter if registered. Invoked from [`exit_this_context`] before address-space
/// teardown so both explicit exits and forced kills honor the contract.
pub(crate) fn clear_child_tid_if_set(token: &mut CleanLockToken) {
    let tid_addr = {
        let ctx = context::current();
        let mut guard = ctx.write(token.token());
        if guard.abi != ferric_linux_abi::Abi::Linux {
            return;
        }
        let addr = guard.linux.clear_child_tid;
        guard.linux.clear_child_tid = 0;
        addr
    };
    if tid_addr != 0
        && let Ok(dst) = UserSlice::wo(tid_addr, size_of::<u32>())
        && dst.copy_from_slice(&0u32.to_ne_bytes()).is_ok()
    {
        let _ = futex(tid_addr, FUTEX_WAKE, 1, 0, 0, token);
    }
    proc::wake_vfork_parent_if_set(token);
}
