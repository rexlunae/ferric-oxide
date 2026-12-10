//! Tier 1 Linux ABI syscall dispatcher (`x86_64` and `aarch64`), gated by the
//! `linux_abi` kernel feature (`kernel.linux_abi` in `features.toml`).
//!
//! Translates Linux syscall numbers, flags, structures, and negative `errno`
//! conventions defined in [`ferric_linux_abi`] directly onto Ferric Oxide's
//! kernel memory, futex, time, context, and scheme-descriptor primitives.
//!
//! Unimplemented syscalls always return `-ENOSYS` and never fake success.

use core::mem::size_of;

use ferric_linux_abi::{
    arch::{Arch, LinuxSyscall},
    errno::LinuxErrno,
    types::{ClockId, FcntlCmd, FutexCmd, MmapFlags, MmapProt, SeekWhence, Utsname, UIO_MAXIOV},
};

use crate::{
    context::{self, memory::AddrSpace},
    memory::PAGE_SIZE,
    scheme::{
        memory::{MemoryScheme, MemoryType},
        FileHandle,
    },
    sync::CleanLockToken,
    syscall::{
        close,
        data::{Map, TimeSpec},
        dup2,
        error::Error,
        exit_this_context, fcntl, file_op_generic, file_op_generic_ext,
        flag::{MapFlags, FUTEX_WAIT, FUTEX_WAKE, F_DUPFD, F_GETFD, F_GETFL, F_SETFD, F_SETFL},
        funmap, futex, lseek, mprotect, nanosleep, sched_yield, sys_read, sys_write,
        usercopy::{UserSlice, UserSliceRo, UserSliceWo},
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
            sys_read(FileHandle::from(a0), buf, token).map_err(map_err)
        }
        LinuxSyscall::Write => {
            let buf = UserSlice::ro(a1, a2).map_err(map_err)?;
            sys_write(FileHandle::from(a0), buf, token).map_err(map_err)
        }
        LinuxSyscall::Pread64 => {
            let offset = u64::try_from(a3 as i64).map_err(|_| LinuxErrno::EINVAL)?;
            let buf = UserSlice::wo(a1, a2).map_err(map_err)?;
            file_op_generic_ext(FileHandle::from(a0), token, |scheme, _, desc, token| {
                scheme.kreadoff(desc.number, buf, offset, desc.flags, desc.flags, token)
            })
            .map_err(map_err)
        }
        LinuxSyscall::Pwrite64 => {
            let offset = u64::try_from(a3 as i64).map_err(|_| LinuxErrno::EINVAL)?;
            let buf = UserSlice::ro(a1, a2).map_err(map_err)?;
            file_op_generic_ext(FileHandle::from(a0), token, |scheme, _, desc, token| {
                scheme.kwriteoff(desc.number, buf, offset, desc.flags, desc.flags, token)
            })
            .map_err(map_err)
        }
        LinuxSyscall::Readv => linux_readv(FileHandle::from(a0), a1, a2, token),
        LinuxSyscall::Writev => linux_writev(FileHandle::from(a0), a1, a2, token),
        LinuxSyscall::Close => close(FileHandle::from(a0), token)
            .map(|()| 0)
            .map_err(map_err),
        LinuxSyscall::Lseek => {
            let whence = SeekWhence::from_raw(a2).ok_or(LinuxErrno::EINVAL)?;
            lseek(FileHandle::from(a0), a1 as i64, whence as usize, token).map_err(map_err)
        }
        LinuxSyscall::Fsync | LinuxSyscall::Fdatasync => {
            file_op_generic(FileHandle::from(a0), token, |scheme, number, token| {
                scheme.fsync(number, token).map(|()| 0)
            })
            .map_err(map_err)
        }
        LinuxSyscall::Dup => fcntl(FileHandle::from(a0), F_DUPFD, 0, token).map_err(map_err),
        LinuxSyscall::Dup2 => linux_dup2(FileHandle::from(a0), FileHandle::from(a1), false, token),
        LinuxSyscall::Dup3 => {
            if a2 != 0 && a2 != ferric_linux_abi::types::O_CLOEXEC as usize {
                return Err(LinuxErrno::EINVAL);
            }
            linux_dup2(FileHandle::from(a0), FileHandle::from(a1), true, token)
        }
        LinuxSyscall::Fcntl => linux_fcntl(FileHandle::from(a0), a1, a2, token),
        LinuxSyscall::Mmap => linux_mmap(a0, a1, a2, a3, a4, a5, token),
        LinuxSyscall::Munmap => funmap(a0, a1, token).map(|_| 0).map_err(map_err),
        LinuxSyscall::Mprotect => {
            let prot = translate_prot(a2)?;
            mprotect(a0, a1, prot, token).map(|()| 0).map_err(map_err)
        }
        LinuxSyscall::Brk => linux_brk(a0, token),
        LinuxSyscall::ArchPrctl => linux_arch_prctl(a0, a1, token),
        LinuxSyscall::Futex => linux_futex(a0, a1, a2, a3, a4, token),
        LinuxSyscall::ClockGettime => linux_clock_gettime(a0, a1, token),
        LinuxSyscall::ClockGetres => linux_clock_getres(a0, a1),
        LinuxSyscall::Nanosleep => linux_nanosleep(a0, a1, token),
        LinuxSyscall::SchedYield => sched_yield(token).map(|()| 0).map_err(map_err),
        LinuxSyscall::Getpid => Ok(context::current().read(token.token()).pid),
        LinuxSyscall::Gettid => {
            let ctx = context::current();
            let guard = ctx.read(token.token());
            Ok(if guard.pid != 0 {
                guard.pid
            } else {
                guard.debug_id as usize
            })
        }
        LinuxSyscall::Getuid | LinuxSyscall::Geteuid => {
            Ok(context::current().read(token.token()).euid as usize)
        }
        LinuxSyscall::Getgid | LinuxSyscall::Getegid => {
            Ok(context::current().read(token.token()).egid as usize)
        }
        LinuxSyscall::SetTidAddress => {
            let ctx = context::current();
            let mut guard = ctx.write(token.token());
            guard.linux.clear_child_tid = a0;
            Ok(if guard.pid != 0 {
                guard.pid
            } else {
                guard.debug_id as usize
            })
        }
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
        LinuxSyscall::Getrandom => linux_getrandom(a0, a1, a2, token),
        LinuxSyscall::Exit | LinuxSyscall::ExitGroup => {
            clear_child_tid_if_set(token);
            exit_this_context(None, token);
        }
        _ => Err(LinuxErrno::ENOSYS),
    }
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

fn linux_readv(
    fd: FileHandle,
    iov_base: usize,
    iovcnt: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if iovcnt > UIO_MAXIOV {
        return Err(LinuxErrno::EINVAL);
    }
    let mut total = 0usize;
    for i in 0..iovcnt {
        let (base, len) = read_iovec(iov_base, i)?;
        if len == 0 {
            continue;
        }
        let buf = UserSlice::wo(base, len).map_err(map_err)?;
        let n = sys_read(fd, buf, token).map_err(map_err)?;
        total = total.checked_add(n).ok_or(LinuxErrno::EOVERFLOW)?;
        if n < len {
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
    if iovcnt > UIO_MAXIOV {
        return Err(LinuxErrno::EINVAL);
    }
    let mut total = 0usize;
    for i in 0..iovcnt {
        let (base, len) = read_iovec(iov_base, i)?;
        if len == 0 {
            continue;
        }
        let buf = UserSlice::ro(base, len).map_err(map_err)?;
        let n = sys_write(fd, buf, token).map_err(map_err)?;
        total = total.checked_add(n).ok_or(LinuxErrno::EOVERFLOW)?;
        if n < len {
            break;
        }
    }
    Ok(total)
}

fn linux_dup2(
    old: FileHandle,
    new: FileHandle,
    reject_same: bool,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if old == new {
        if reject_same {
            return Err(LinuxErrno::EINVAL);
        }
        // Validate `old` is open before returning it unchanged.
        let current_lock = context::current();
        let mut current = current_lock.read(token.token());
        let (context, mut subtoken) = current.token_split();
        if context.get_file(old, &mut subtoken).is_none() {
            return Err(LinuxErrno::EBADF);
        }
        return Ok(new.into());
    }
    dup2(old, new, UserSlice::empty(), token)
        .map(FileHandle::into)
        .map_err(map_err)
}

fn linux_fcntl(fd: FileHandle, cmd: usize, arg: usize, token: &mut CleanLockToken) -> LinuxResult {
    let cmd = FcntlCmd::from_raw(cmd).ok_or(LinuxErrno::EINVAL)?;
    let redox_cmd = match cmd {
        FcntlCmd::DupFd | FcntlCmd::DupFdCloexec => F_DUPFD,
        FcntlCmd::GetFd => F_GETFD,
        FcntlCmd::SetFd => F_SETFD,
        FcntlCmd::GetFl => F_GETFL,
        FcntlCmd::SetFl => F_SETFL,
    };
    fcntl(fd, redox_cmd, arg, token).map_err(map_err)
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
    if len == 0 {
        return Err(LinuxErrno::EINVAL);
    }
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
        redox_flags |= MapFlags::MAP_FIXED_NOREPLACE;
    } else if linux_flags.contains(MmapFlags::FIXED) {
        redox_flags |= MapFlags::MAP_FIXED;
    }

    let addrspace = AddrSpace::current().map_err(map_err)?;
    let map = Map {
        offset,
        size: len,
        flags: redox_flags,
        address: addr,
    };

    if linux_flags.contains(MmapFlags::ANONYMOUS) {
        MemoryScheme::fmap_anonymous(&addrspace, &map, false, MemoryType::Writeback, token)
            .map_err(map_err)
    } else {
        file_op_generic(FileHandle::from(fd_raw), token, |scheme, number, token| {
            scheme.kfmap(number, &addrspace, &map, false, token)
        })
        .map_err(map_err)
    }
}

fn linux_brk(new_brk: usize, token: &mut CleanLockToken) -> LinuxResult {
    let (mut base, mut current) = {
        let ctx = context::current();
        let guard = ctx.read(token.token());
        (guard.linux.brk_base, guard.linux.brk_current)
    };

    // Lazily allocate the initial break page on first brk() call if the loader
    // has not seeded a data-segment break yet.
    if base == 0 {
        let addrspace = AddrSpace::current().map_err(map_err)?;
        let map = Map {
            offset: 0,
            size: PAGE_SIZE,
            flags: MapFlags::MAP_PRIVATE | MapFlags::PROT_READ | MapFlags::PROT_WRITE,
            address: 0,
        };
        let mapped =
            MemoryScheme::fmap_anonymous(&addrspace, &map, false, MemoryType::Writeback, token)
                .map_err(map_err)?;
        let end = mapped.checked_add(PAGE_SIZE).ok_or(LinuxErrno::ENOMEM)?;
        base = mapped;
        current = end;
        let ctx = context::current();
        let mut guard = ctx.write(token.token());
        guard.linux.brk_base = base;
        guard.linux.brk_current = current;
    }

    if new_brk == 0 || new_brk < base {
        return Ok(current);
    }

    let Some(old_page_end) = align_up_page(current) else {
        return Ok(current);
    };
    let Some(new_page_end) = align_up_page(new_brk) else {
        return Ok(current);
    };

    if new_page_end > old_page_end {
        let delta = new_page_end.saturating_sub(old_page_end);
        let Ok(addrspace) = AddrSpace::current() else {
            return Ok(current);
        };
        let map = Map {
            offset: 0,
            size: delta,
            flags: MapFlags::MAP_PRIVATE
                | MapFlags::MAP_FIXED_NOREPLACE
                | MapFlags::PROT_READ
                | MapFlags::PROT_WRITE,
            address: old_page_end,
        };
        if MemoryScheme::fmap_anonymous(&addrspace, &map, false, MemoryType::Writeback, token)
            .is_err()
        {
            // Linux brk(2) returns the unchanged current break on allocation failure.
            return Ok(current);
        }
    } else if new_page_end < old_page_end {
        let delta = old_page_end.saturating_sub(new_page_end);
        let _ = funmap(new_page_end, delta, token);
    }

    context::current().write(token.token()).linux.brk_current = new_brk;
    Ok(new_brk)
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

fn linux_futex(
    uaddr: usize,
    op_raw: usize,
    val: usize,
    val2: usize,
    uaddr2: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let cmd = FutexCmd::from_raw_op(op_raw as u32).ok_or(LinuxErrno::ENOSYS)?;
    match cmd {
        FutexCmd::Wait => futex(uaddr, FUTEX_WAIT, val, val2, uaddr2, token).map_err(map_err),
        FutexCmd::Wake => futex(uaddr, FUTEX_WAKE, val, val2, uaddr2, token).map_err(map_err),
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

fn linux_nanosleep(req_ptr: usize, rem_ptr: usize, token: &mut CleanLockToken) -> LinuxResult {
    const _: () = assert!(size_of::<TimeSpec>() == 16);
    let req: UserSliceRo = UserSlice::ro(req_ptr, size_of::<TimeSpec>()).map_err(map_err)?;
    let rem = if rem_ptr == 0 {
        None
    } else {
        Some(UserSlice::wo(rem_ptr, size_of::<TimeSpec>()).map_err(map_err)?)
    };
    nanosleep(req, rem, token).map(|()| 0).map_err(map_err)
}

fn linux_getrandom(
    buf_ptr: usize,
    buf_len: usize,
    flags: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    // Supported Linux GRND_NONBLOCK (0x1) and GRND_RANDOM (0x2); reject unknown bits.
    if flags & !0x3 != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    if buf_len == 0 {
        return Ok(0);
    }
    let dst = UserSlice::wo(buf_ptr, buf_len).map_err(map_err)?;
    let mut state = ferric_hwrand::u64().unwrap_or_else(|| {
        let t = time::monotonic(token) as u64;
        t ^ 0x9e37_79b9_7f4a_7c15
    });

    let mut written = 0usize;
    let mut chunk = [0u8; 64];
    while written < buf_len {
        let remaining = buf_len.saturating_sub(written);
        let take = remaining.min(chunk.len());
        let mut off = 0usize;
        while off < take {
            let word = ferric_hwrand::u64().unwrap_or_else(|| {
                // SplitMix64 mixing when hardware RDRAND is unavailable (e.g. aarch64 QEMU).
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            });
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

fn clear_child_tid_if_set(token: &mut CleanLockToken) {
    let tid_addr = {
        let ctx = context::current();
        let mut guard = ctx.write(token.token());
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
}
