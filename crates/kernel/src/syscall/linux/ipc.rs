//! Tier 1 Linux ABI event-loop (`epoll`, `poll`/`ppoll`), `eventfd2`,
//! `timerfd_*`, `signalfd4`, `memfd_create`, and `AF_UNIX` socket + `SCM_RIGHTS`
//! syscalls (`x86_64` and `aarch64`), gated by `kernel.linux_abi`.

use alloc::{string::String, sync::Arc, vec, vec::Vec};
use core::mem::size_of;

use ferric_linux_abi::{
    arch::Arch,
    errno::LinuxErrno,
    fs::normalize_posix_path,
    ipc::{
        epoll as ep, eventfd as efd, memfd as mf, poll as pfd, signalfd as sfd,
        socket::{self as sock, CmsgHdr, MsgHdr},
        timerfd as tfd, EpollEvent, ItimerSpec, PollFd,
    },
    types::{ClockId, UIO_MAXIOV},
};
use syscall::{
    data::GlobalSchemes,
    flag::{
        EVENT_READ, EVENT_WRITE, MODE_SOCK, MODE_TYPE, O_CREAT, O_EXCL, O_NONBLOCK, O_WRONLY,
    },
};

use crate::{
    context::{
        self,
        file::{FileDescriptor, KernelSchemeRef, LockedFileDescription},
    },
    scheme::{
        linux_ipc::{
            self, EpollInterest, IpcObject, UnixAddrKey, UnixBindKey, UnixSocketInner,
        },
        FileHandle,
    },
    sync::CleanLockToken,
    syscall::{
        fs::{file_description, release_description},
        usercopy::UserSlice,
    },
    time,
};

use super::{lower_fd, map_err, LinuxResult};

const MAX_POLL_FDS: usize = 4096;
const MAX_EPOLL_EVENTS: usize = 1024;
const MAX_SEND_BYTES: usize = 256 * 1024;

/// Reads a NUL-terminated UTF-8 string from userspace up to `max_len` bytes.
fn read_user_name(ptr: usize, max_len: usize) -> LinuxResult<String> {
    if ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let mut out = Vec::new();
    let mut chunk = [0u8; 64];
    let mut off = 0usize;
    while off < max_len {
        let take = chunk.len().min(max_len.saturating_sub(off));
        let slice = UserSlice::ro(ptr.checked_add(off).ok_or(LinuxErrno::EFAULT)?, take)
            .map_err(map_err)?;
        let Some(dst) = chunk.get_mut(..take) else {
            return Err(LinuxErrno::EINVAL);
        };
        slice.copy_to_slice(dst).map_err(map_err)?;
        if let Some(nul) = dst.iter().position(|&b| b == 0) {
            out.extend_from_slice(dst.get(..nul).unwrap_or(&[]));
            return String::from_utf8(out).map_err(|_| LinuxErrno::EINVAL);
        }
        out.extend_from_slice(dst);
        off = off.saturating_add(take);
    }
    Err(LinuxErrno::ENAMETOOLONG)
}

/// Extracts `(ipc_id, nonblock)` from an open lower descriptor if it belongs to
/// `GlobalSchemes::LinuxIpc`.
fn ipc_id_from_fd(
    fd: FileHandle,
    token: &mut CleanLockToken,
) -> LinuxResult<(usize, bool, Arc<LockedFileDescription>)> {
    let desc = file_description(fd, token).map_err(map_err)?;
    let res = {
        let d = desc.read(token.token());
        if matches!(d.scheme_ref, KernelSchemeRef::Global(GlobalSchemes::LinuxIpc)) {
            Ok((d.number, (d.flags as usize & O_NONBLOCK) != 0))
        } else {
            Err(LinuxErrno::EINVAL)
        }
    };
    match res {
        Ok((id, nb)) => Ok((id, nb, desc)),
        Err(err) => {
            release_description(desc, token);
            Err(err)
        }
    }
}

/// Computes current Linux `EPOLL*` readiness, optional next timer deadline, and
/// directional `(in_epoch, out_epoch)` counters for ANY open `LockedFileDescription`.
fn poll_description_readiness(
    desc: &Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> (u32, Option<u128>, u64, u64) {
    let (scheme_ref, number) = {
        let d = desc.read(token.token());
        (d.scheme_ref.clone(), d.number)
    };
    if matches!(scheme_ref, KernelSchemeRef::Global(GlobalSchemes::LinuxIpc)) {
        return linux_ipc::poll_ipc_object(number, token);
    }
    let Ok(scheme) = scheme_ref.upgrade() else {
        return (ep::EPOLLERR | ep::EPOLLHUP, None, 0, 0);
    };
    let (in_epoch, out_epoch) =
        linux_ipc::scheme_event_epochs(scheme.scheme_id(), number, token);
    match scheme.fevent(number, EVENT_READ | EVENT_WRITE, token) {
        Ok(flags) => {
            let mut mask = 0u32;
            if flags.contains(EVENT_READ) {
                mask |= ep::EPOLLIN;
            }
            if flags.contains(EVENT_WRITE) {
                mask |= ep::EPOLLOUT;
            }
            (mask, None, in_epoch, out_epoch)
        }
        Err(_) => {
            // Regular files and schemes without `fevent` are always ready for
            // read/write per POSIX/Linux `poll(2)` semantics.
            (ep::EPOLLIN | ep::EPOLLOUT, None, in_epoch, out_epoch)
        }
    }
}

/// Parses a Linux `struct sockaddr_un` (`AF_UNIX`) from user memory.
fn read_sockaddr_un(
    addr_ptr: usize,
    addrlen: usize,
    token: &mut CleanLockToken,
) -> LinuxResult<UnixAddrKey> {
    if addr_ptr == 0 || addrlen < 2 || addrlen > 2 + sock::UNIX_PATH_MAX {
        return Err(LinuxErrno::EINVAL);
    }
    let mut raw = vec![0u8; addrlen];
    UserSlice::ro(addr_ptr, addrlen)
        .map_err(map_err)?
        .copy_to_slice(&mut raw)
        .map_err(map_err)?;
    let family = u16::from_ne_bytes([
        *raw.first().ok_or(LinuxErrno::EINVAL)?,
        *raw.get(1).ok_or(LinuxErrno::EINVAL)?,
    ]);
    if family != sock::AF_UNIX {
        return Err(LinuxErrno::EAFNOSUPPORT);
    }
    let path_bytes = raw.get(2..).unwrap_or(&[]);
    if path_bytes.is_empty() {
        return Err(LinuxErrno::EINVAL);
    }
    if path_bytes.first() == Some(&0) {
        // Abstract namespace socket (`sun_path[0] == 0`).
        let name = path_bytes.get(1..).unwrap_or(&[]).to_vec();
        if name.is_empty() {
            return Err(LinuxErrno::EINVAL);
        }
        return Ok(UnixAddrKey::Abstract(name));
    }
    let end = path_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(path_bytes.len());
    let path_str = core::str::from_utf8(path_bytes.get(..end).unwrap_or(&[]))
        .map_err(|_| LinuxErrno::EINVAL)?;
    if path_str.is_empty() {
        return Err(LinuxErrno::EINVAL);
    }
    let cwd = {
        let cur = context::current();
        let g = cur.read(token.token());
        if g.linux.cwd_path.is_empty() {
            String::from("/")
        } else {
            g.linux.cwd_path.clone()
        }
    };
    Ok(UnixAddrKey::Path(normalize_posix_path(&cwd, path_str)))
}

/// Writes a [`UnixAddrKey`] into user memory as `struct sockaddr_un` and
/// updates `*addrlen_ptr`.
fn write_sockaddr_un(
    addr_opt: Option<&UnixAddrKey>,
    addr_ptr: usize,
    addrlen_ptr: usize,
) -> LinuxResult<()> {
    if addr_ptr == 0 || addrlen_ptr == 0 {
        return Ok(());
    }
    let mut cap_bytes = [0u8; 4];
    UserSlice::ro(addrlen_ptr, 4)
        .map_err(map_err)?
        .copy_to_slice(&mut cap_bytes)
        .map_err(map_err)?;
    let cap = u32::from_ne_bytes(cap_bytes) as usize;
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&sock::AF_UNIX.to_ne_bytes());
    if let Some(addr) = addr_opt {
        match addr {
            UnixAddrKey::Path(p) => {
                encoded.extend_from_slice(p.as_bytes());
                encoded.push(0);
            }
            UnixAddrKey::Abstract(bytes) => {
                encoded.push(0);
                encoded.extend_from_slice(bytes);
            }
        }
    }
    let copy_n = encoded.len().min(cap);
    if copy_n > 0 {
        UserSlice::wo(addr_ptr, copy_n)
            .map_err(map_err)?
            .copy_from_slice(encoded.get(..copy_n).unwrap_or(&[]))
            .map_err(map_err)?;
    }
    let full_len = (encoded.len() as u32).to_ne_bytes();
    UserSlice::wo(addrlen_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&full_len)
        .map_err(map_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// eventfd2 / eventfd
// ---------------------------------------------------------------------------

/// Linux `eventfd2(2)` (and legacy `eventfd(2)` with `flags = 0`).
pub(super) fn linux_eventfd2(
    initval: u32,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let valid = efd::EFD_SEMAPHORE | efd::EFD_NONBLOCK | efd::EFD_CLOEXEC;
    if (flags & !valid) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let id = linux_ipc::create_eventfd(
        u64::from(initval),
        (flags & efd::EFD_SEMAPHORE) != 0,
        token,
    );
    linux_ipc::install_ipc_fd(
        id,
        (flags & efd::EFD_NONBLOCK) != 0,
        (flags & efd::EFD_CLOEXEC) != 0,
        false,
        token,
    )
}

// ---------------------------------------------------------------------------
// timerfd_create / timerfd_settime / timerfd_gettime
// ---------------------------------------------------------------------------

/// Linux `timerfd_create(2)`.
pub(super) fn linux_timerfd_create(
    clock_raw: i32,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let valid = tfd::TFD_NONBLOCK | tfd::TFD_CLOEXEC;
    if (flags & !valid) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let clock = ClockId::from_raw(clock_raw).ok_or(LinuxErrno::EINVAL)?;
    let id = linux_ipc::create_timerfd(clock, token);
    linux_ipc::install_ipc_fd(
        id,
        (flags & tfd::TFD_NONBLOCK) != 0,
        (flags & tfd::TFD_CLOEXEC) != 0,
        false,
        token,
    )
}

/// Linux `timerfd_settime(2)`.
pub(super) fn linux_timerfd_settime(
    fd: FileHandle,
    flags: u32,
    new_ptr: usize,
    old_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let valid = tfd::TFD_TIMER_ABSTIME | tfd::TFD_TIMER_CANCEL_ON_SET;
    if (flags & !valid) != 0 || new_ptr == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let mut raw = [0u8; 32];
    UserSlice::ro(new_ptr, 32)
        .map_err(map_err)?
        .copy_to_slice(&mut raw)
        .map_err(map_err)?;
    let new_spec = ItimerSpec::from_bytes(&raw);
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let res = linux_ipc::timerfd_settime(id, flags, new_spec, token).map_err(map_err);
    release_description(desc, token);
    let old_spec = res?;
    if old_ptr != 0 {
        UserSlice::wo(old_ptr, 32)
            .map_err(map_err)?
            .copy_from_slice(&old_spec.to_bytes())
            .map_err(map_err)?;
    }
    Ok(0)
}

/// Linux `timerfd_gettime(2)`.
pub(super) fn linux_timerfd_gettime(
    fd: FileHandle,
    curr_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if curr_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let res = linux_ipc::timerfd_gettime(id, token).map_err(map_err);
    release_description(desc, token);
    let spec = res?;
    UserSlice::wo(curr_ptr, 32)
        .map_err(map_err)?
        .copy_from_slice(&spec.to_bytes())
        .map_err(map_err)?;
    Ok(0)
}

// ---------------------------------------------------------------------------
// signalfd4 / signalfd
// ---------------------------------------------------------------------------

/// Linux `signalfd4(2)` (and legacy `signalfd(2)` with `flags = 0`).
pub(super) fn linux_signalfd4(
    fd_raw: i32,
    mask_ptr: usize,
    sizemask: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let valid = sfd::SFD_NONBLOCK | sfd::SFD_CLOEXEC;
    if (flags & !valid) != 0 || sizemask != 8 {
        return Err(LinuxErrno::EINVAL);
    }
    let mut raw = [0u8; 8];
    UserSlice::ro(mask_ptr, 8)
        .map_err(map_err)?
        .copy_to_slice(&mut raw)
        .map_err(map_err)?;
    let mask = u64::from_ne_bytes(raw);

    if fd_raw == -1 {
        let id = linux_ipc::create_signalfd(mask, token);
        return linux_ipc::install_ipc_fd(
            id,
            (flags & sfd::SFD_NONBLOCK) != 0,
            (flags & sfd::SFD_CLOEXEC) != 0,
            false,
            token,
        );
    }
    let fh = lower_fd(fd_raw as usize)?;
    let (id, _, desc) = ipc_id_from_fd(fh, token)?;
    let res = linux_ipc::get_object(id, token).map_err(map_err).and_then(|obj| {
        if let IpcObject::SignalFd(ref s) = *obj {
            let uncatchable = (1u64 << (ferric_linux_abi::proc::sig::SIGKILL.saturating_sub(1)))
                | (1u64 << (ferric_linux_abi::proc::sig::SIGSTOP.saturating_sub(1)));
            s.lock(token.token()).mask = mask & !uncatchable;
            Ok(fd_raw as usize)
        } else {
            Err(LinuxErrno::EINVAL)
        }
    });
    release_description(desc, token);
    res
}

// ---------------------------------------------------------------------------
// memfd_create
// ---------------------------------------------------------------------------

/// Linux `memfd_create(2)`.
pub(super) fn linux_memfd_create(
    name_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let valid = mf::MFD_CLOEXEC | mf::MFD_ALLOW_SEALING | mf::MFD_NOEXEC_SEAL | mf::MFD_EXEC;
    if (flags & !valid) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let name = read_user_name(name_ptr, 249)?;
    let allow_sealing = (flags & mf::MFD_ALLOW_SEALING) != 0;
    let noexec_seal = (flags & mf::MFD_NOEXEC_SEAL) != 0;
    let id = linux_ipc::create_memfd(name, allow_sealing, noexec_seal, token);
    linux_ipc::install_ipc_fd(id, false, (flags & mf::MFD_CLOEXEC) != 0, true, token)
}

/// Handles `fcntl(F_ADD_SEALS)` and `fcntl(F_GET_SEALS)` on `memfd` descriptors.
pub(super) fn linux_fcntl_seals(
    fd: FileHandle,
    cmd: i32,
    arg: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let res = match cmd {
        mf::F_ADD_SEALS => {
            linux_ipc::memfd_add_seals(id, arg as u32, token).map_err(map_err).map(|()| 0)
        }
        mf::F_GET_SEALS => linux_ipc::memfd_get_seals(id, token)
            .map_err(map_err)
            .map(|s| s as usize),
        _ => Err(LinuxErrno::EINVAL),
    };
    release_description(desc, token);
    res
}

// ---------------------------------------------------------------------------
// epoll_create1 / epoll_ctl / epoll_wait / epoll_pwait
// ---------------------------------------------------------------------------

/// Linux `epoll_create1(2)` (and legacy `epoll_create(2)`).
pub(super) fn linux_epoll_create1(flags: u32, token: &mut CleanLockToken) -> LinuxResult {
    if (flags & !ep::EPOLL_CLOEXEC) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let id = linux_ipc::create_epoll(token);
    linux_ipc::install_ipc_fd(id, false, (flags & ep::EPOLL_CLOEXEC) != 0, false, token)
}

/// Linux `epoll_ctl(2)`.
pub(super) fn linux_epoll_ctl(
    arch: Arch,
    epfd: FileHandle,
    op: i32,
    target_fd_raw: i32,
    event_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if target_fd_raw < 0 {
        return Err(LinuxErrno::EBADF);
    }
    let target_fh = lower_fd(target_fd_raw as usize)?;
    if epfd == target_fh {
        return Err(LinuxErrno::EINVAL);
    }
    let (ep_id, _, ep_desc) = ipc_id_from_fd(epfd, token)?;
    let target_desc = match file_description(target_fh, token) {
        Ok(d) => d,
        Err(err) => {
            release_description(ep_desc, token);
            return Err(map_err(err));
        }
    };
    let desc_key = Arc::as_ptr(&target_desc) as usize;
    let key = (target_fh.get(), desc_key);

    let parsed_ev = if op == ep::EPOLL_CTL_DEL {
        None
    } else {
        if event_ptr == 0 {
            release_description(target_desc, token);
            release_description(ep_desc, token);
            return Err(LinuxErrno::EFAULT);
        }
        let wire_len = EpollEvent::wire_size(arch);
        let mut raw = [0u8; 16];
        let slice = raw.get_mut(..wire_len).ok_or(LinuxErrno::EINVAL)?;
        if let Err(err) = UserSlice::ro(event_ptr, wire_len)
            .and_then(|u| u.copy_to_slice(slice))
        {
            release_description(target_desc, token);
            release_description(ep_desc, token);
            return Err(map_err(err));
        }
        EpollEvent::from_wire(arch, slice)
    };

    let target_scheme_key = {
        let d = target_desc.read(token.token());
        if matches!(d.scheme_ref, KernelSchemeRef::Global(GlobalSchemes::LinuxIpc)) {
            None
        } else {
            d.scheme_ref.upgrade().ok().map(|s| (s.scheme_id(), d.number))
        }
    };

    let mut added_watch = None;
    let mut removed_watch = None;
    let res = linux_ipc::get_object(ep_id, token).map_err(map_err).and_then(|obj| {
        let IpcObject::Epoll(ref ep_m) = *obj else {
            return Err(LinuxErrno::EINVAL);
        };
        let mut st = ep_m.lock(token.token());
        match op {
            ep::EPOLL_CTL_ADD => {
                let ev = parsed_ev.ok_or(LinuxErrno::EINVAL)?;
                if st.interests.contains_key(&key) {
                    return Err(LinuxErrno::EEXIST);
                }
                st.interests.insert(
                    key,
                    EpollInterest {
                        desc: Arc::downgrade(&target_desc),
                        scheme_key: target_scheme_key,
                        events: ev.events | ep::EPOLLERR | ep::EPOLLHUP,
                        data: ev.data,
                        last_ready: 0,
                        last_in_epoch: 0,
                        last_out_epoch: 0,
                        disarmed: false,
                    },
                );
                added_watch = target_scheme_key;
                Ok(0)
            }
            ep::EPOLL_CTL_MOD => {
                let ev = parsed_ev.ok_or(LinuxErrno::EINVAL)?;
                let entry = st.interests.get_mut(&key).ok_or(LinuxErrno::ENOENT)?;
                entry.events = ev.events | ep::EPOLLERR | ep::EPOLLHUP;
                entry.data = ev.data;
                entry.last_ready = 0;
                entry.last_in_epoch = 0;
                entry.last_out_epoch = 0;
                entry.disarmed = false;
                Ok(0)
            }
            ep::EPOLL_CTL_DEL => {
                let removed = st.interests.remove(&key).ok_or(LinuxErrno::ENOENT)?;
                removed_watch = removed.scheme_key;
                Ok(0)
            }
            _ => Err(LinuxErrno::EINVAL),
        }
    });

    if let Some((s, n)) = added_watch {
        linux_ipc::register_scheme_watch(s, n, token);
    }
    if let Some((s, n)) = removed_watch {
        linux_ipc::unregister_scheme_watch(s, n, token);
    }

    release_description(target_desc, token);
    release_description(ep_desc, token);
    res
}

/// Linux `epoll_pwait(2)` (and `epoll_wait(2)` with `sigmask_ptr = 0`).
pub(super) fn linux_epoll_pwait(
    arch: Arch,
    epfd: FileHandle,
    events_ptr: usize,
    maxevents: i32,
    timeout_ms: i32,
    sigmask_ptr: usize,
    sigsetsize: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if maxevents <= 0 || events_ptr == 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let max_ev = (maxevents as usize).min(MAX_EPOLL_EVENTS);
    let override_mask = if sigmask_ptr != 0 {
        if sigsetsize != 8 {
            return Err(LinuxErrno::EINVAL);
        }
        let mut raw = [0u8; 8];
        UserSlice::ro(sigmask_ptr, 8)
            .map_err(map_err)?
            .copy_to_slice(&mut raw)
            .map_err(map_err)?;
        Some(u64::from_ne_bytes(raw))
    } else {
        None
    };

    let (ep_id, _, ep_desc) = ipc_id_from_fd(epfd, token)?;
    let ep_obj = match linux_ipc::get_object(ep_id, token) {
        Ok(o) => o,
        Err(err) => {
            release_description(ep_desc, token);
            return Err(map_err(err));
        }
    };
    let IpcObject::Epoll(ref ep_m) = *ep_obj else {
        release_description(ep_desc, token);
        return Err(LinuxErrno::EINVAL);
    };

    let user_deadline = if timeout_ms < 0 {
        None
    } else if timeout_ms == 0 {
        Some(0u128)
    } else {
        let now = time::monotonic(token);
        Some(now.saturating_add((timeout_ms as u128).saturating_mul(1_000_000)))
    };

    let result = loop {
        let obs_gen = linux_ipc::wait_generation(token);
        // Snapshot live interests without holding `ep_m` while polling fds.
        let mut dead_watches = Vec::new();
        let snapshot: Vec<(
            (usize, usize),
            Arc<LockedFileDescription>,
            u32,
            u64,
            u32,
            u64,
            u64,
            bool,
        )> = {
            let mut st = ep_m.lock(token.token());
            let mut dead_keys = Vec::new();
            let mut list = Vec::new();
            for (&k, interest) in &st.interests {
                if let Some(d) = interest.desc.upgrade() {
                    list.push((
                        k,
                        d,
                        interest.events,
                        interest.data,
                        interest.last_ready,
                        interest.last_in_epoch,
                        interest.last_out_epoch,
                        interest.disarmed,
                    ));
                } else {
                    dead_keys.push(k);
                }
            }
            for k in dead_keys {
                if let Some(removed) = st.interests.remove(&k)
                    && let Some(sk) = removed.scheme_key
                {
                    dead_watches.push(sk);
                }
            }
            list
        };
        for (s, n) in dead_watches {
            linux_ipc::unregister_scheme_watch(s, n, token);
        }

        let mut ready_out: Vec<EpollEvent> = Vec::new();
        let mut updates: Vec<((usize, usize), u32, u64, u64, bool)> = Vec::new();
        let mut earliest_timer: Option<u128> = None;

        for (k, d, want, data, prev_ready, prev_in_epoch, prev_out_epoch, disarmed) in snapshot {
            let (cur_ready, t_deadline, cur_in_epoch, cur_out_epoch) =
                poll_description_readiness(&d, token);
            release_description(d, token);
            if let Some(td) = t_deadline {
                earliest_timer = Some(earliest_timer.map_or(td, |cur| cur.min(td)));
            }
            if disarmed {
                continue;
            }
            let matched = cur_ready & (want & !(ep::EPOLLET | ep::EPOLLONESHOT));
            let is_et = (want & ep::EPOLLET) != 0;
            let in_bits =
                matched & (ep::EPOLLIN | ep::EPOLLPRI | ep::EPOLLRDHUP | ep::EPOLLHUP | ep::EPOLLERR);
            let out_bits = matched & ep::EPOLLOUT;
            let refill_edge = (in_bits != 0 && cur_in_epoch > prev_in_epoch)
                || (out_bits != 0 && cur_out_epoch > prev_out_epoch);
            let should_report = if is_et {
                (matched & !prev_ready) != 0 || refill_edge
            } else {
                matched != 0
            };
            if should_report && ready_out.len() < max_ev {
                ready_out.push(EpollEvent {
                    events: matched,
                    data,
                });
                let disarm = (want & ep::EPOLLONESHOT) != 0;
                updates.push((k, matched, cur_in_epoch, cur_out_epoch, disarm));
            } else if !should_report && is_et && matched != prev_ready {
                updates.push((k, matched, cur_in_epoch, cur_out_epoch, false));
            }
        }

        if !updates.is_empty() {
            let mut st = ep_m.lock(token.token());
            for (k, new_last, new_in_epoch, new_out_epoch, disarm) in updates {
                if let Some(entry) = st.interests.get_mut(&k) {
                    entry.last_ready = new_last;
                    entry.last_in_epoch = new_in_epoch;
                    entry.last_out_epoch = new_out_epoch;
                    if disarm {
                        entry.disarmed = true;
                    }
                }
            }
        }

        if !ready_out.is_empty() || timeout_ms == 0 {
            break Ok(ready_out);
        }
        if let Some(dl) = user_deadline
            && time::monotonic(token) >= dl
        {
            break Ok(Vec::new());
        }
        let wake_dl = match (user_deadline, earliest_timer) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Err(err) =
            linux_ipc::sleep_ipc_wait(obs_gen, wake_dl, "epoll_wait", override_mask, token)
        {
            break Err(map_err(err));
        }
    };

    release_description(ep_desc, token);
    let ready = result?;
    let wire_len = EpollEvent::wire_size(arch);
    let total_bytes = ready.len().saturating_mul(wire_len);
    if total_bytes > 0 {
        let mut out_buf = vec![0u8; total_bytes];
        for (idx, ev) in ready.iter().enumerate() {
            let off = idx.saturating_mul(wire_len);
            if let Some(slot) = out_buf.get_mut(off..off.saturating_add(wire_len)) {
                let _ = ev.write_wire(arch, slot);
            }
        }
        UserSlice::wo(events_ptr, total_bytes)
            .map_err(map_err)?
            .copy_from_slice(&out_buf)
            .map_err(map_err)?;
    }
    Ok(ready.len())
}

// ---------------------------------------------------------------------------
// poll / ppoll
// ---------------------------------------------------------------------------

/// Linux `poll(2)` and `ppoll(2)`.
pub(super) fn linux_poll_inner(
    fds_ptr: usize,
    nfds: usize,
    deadline_ns: Option<u128>,
    immediate: bool,
    override_mask: Option<u64>,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if nfds > MAX_POLL_FDS {
        return Err(LinuxErrno::EINVAL);
    }
    let byte_len = nfds.saturating_mul(size_of::<PollFd>());
    let mut pollfds = Vec::with_capacity(nfds);
    if byte_len > 0 {
        let mut raw = vec![0u8; byte_len];
        UserSlice::ro(fds_ptr, byte_len)
            .map_err(map_err)?
            .copy_to_slice(&mut raw)
            .map_err(map_err)?;
        for idx in 0..nfds {
            let off = idx.saturating_mul(8);
            let chunk: [u8; 8] = raw
                .get(off..off.saturating_add(8))
                .and_then(|s| s.try_into().ok())
                .ok_or(LinuxErrno::EINVAL)?;
            let mut p = PollFd::from_bytes(&chunk);
            p.revents = 0;
            pollfds.push(p);
        }
    }

    let ready_count = loop {
        let obs_gen = linux_ipc::wait_generation(token);
        let mut count = 0usize;
        let mut earliest_timer: Option<u128> = None;

        for p in &mut pollfds {
            p.revents = 0;
            if p.fd < 0 {
                continue;
            }
            let Ok(fh) = lower_fd(p.fd as usize) else {
                p.revents = pfd::POLLNVAL;
                count = count.saturating_add(1);
                continue;
            };
            let Ok(desc) = file_description(fh, token) else {
                p.revents = pfd::POLLNVAL;
                count = count.saturating_add(1);
                continue;
            };
            let (mask, t_dl, _, _) = poll_description_readiness(&desc, token);
            release_description(desc, token);
            if let Some(td) = t_dl {
                earliest_timer = Some(earliest_timer.map_or(td, |cur| cur.min(td)));
            }
            let req = (p.events as u16) as u32 | ep::EPOLLERR | ep::EPOLLHUP;
            let matched = (mask & req) as i16;
            if matched != 0 {
                p.revents = matched;
                count = count.saturating_add(1);
            }
        }

        if count > 0 || immediate {
            break count;
        }
        if let Some(dl) = deadline_ns
            && time::monotonic(token) >= dl
        {
            break 0;
        }
        let wake_dl = match (deadline_ns, earliest_timer) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Err(err) =
            linux_ipc::sleep_ipc_wait(obs_gen, wake_dl, "linux_poll", override_mask, token)
        {
            return Err(map_err(err));
        }
    };

    if byte_len > 0 {
        let mut raw = vec![0u8; byte_len];
        for (idx, p) in pollfds.iter().enumerate() {
            let off = idx.saturating_mul(8);
            if let Some(slot) = raw.get_mut(off..off.saturating_add(8)) {
                slot.copy_from_slice(&p.to_bytes());
            }
        }
        UserSlice::wo(fds_ptr, byte_len)
            .map_err(map_err)?
            .copy_from_slice(&raw)
            .map_err(map_err)?;
    }
    Ok(ready_count)
}

/// Linux `poll(2)`.
pub(super) fn linux_poll(
    fds_ptr: usize,
    nfds: usize,
    timeout_ms: i32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (deadline, immediate) = if timeout_ms < 0 {
        (None, false)
    } else if timeout_ms == 0 {
        (None, true)
    } else {
        let now = time::monotonic(token);
        (
            Some(now.saturating_add((timeout_ms as u128).saturating_mul(1_000_000))),
            false,
        )
    };
    linux_poll_inner(fds_ptr, nfds, deadline, immediate, None, token)
}

/// Linux `ppoll(2)`.
pub(super) fn linux_ppoll(
    fds_ptr: usize,
    nfds: usize,
    tmo_ptr: usize,
    sigmask_ptr: usize,
    sigsetsize: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let override_mask = if sigmask_ptr != 0 {
        if sigsetsize != 8 {
            return Err(LinuxErrno::EINVAL);
        }
        let mut raw = [0u8; 8];
        UserSlice::ro(sigmask_ptr, 8)
            .map_err(map_err)?
            .copy_to_slice(&mut raw)
            .map_err(map_err)?;
        Some(u64::from_ne_bytes(raw))
    } else {
        None
    };

    let (deadline, immediate) = if tmo_ptr == 0 {
        (None, false)
    } else {
        let mut raw = [0u8; 16];
        UserSlice::ro(tmo_ptr, 16)
            .map_err(map_err)?
            .copy_to_slice(&mut raw)
            .map_err(map_err)?;
        let sec = i64::from_ne_bytes(raw.get(0..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 8]));
        let nsec =
            i64::from_ne_bytes(raw.get(8..16).and_then(|s| s.try_into().ok()).unwrap_or([0; 8]));
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return Err(LinuxErrno::EINVAL);
        }
        let ns = (sec as u128)
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec as u128);
        if ns == 0 {
            (None, true)
        } else {
            (Some(time::monotonic(token).saturating_add(ns)), false)
        }
    };
    linux_poll_inner(fds_ptr, nfds, deadline, immediate, override_mask, token)
}

// ---------------------------------------------------------------------------
// AF_UNIX sockets & SCM_RIGHTS
// ---------------------------------------------------------------------------

fn parse_unix_sock_type(raw_type: u32) -> LinuxResult<(u32, bool, bool)> {
    let base = raw_type & sock::SOCK_TYPE_MASK;
    if !matches!(
        base,
        sock::SOCK_STREAM | sock::SOCK_DGRAM | sock::SOCK_SEQPACKET
    ) {
        return Err(LinuxErrno::ESOCKTNOSUPPORT);
    }
    let allowed = sock::SOCK_TYPE_MASK | sock::SOCK_NONBLOCK | sock::SOCK_CLOEXEC;
    if (raw_type & !allowed) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    Ok((
        base,
        (raw_type & sock::SOCK_NONBLOCK) != 0,
        (raw_type & sock::SOCK_CLOEXEC) != 0,
    ))
}

/// Linux `socket(2)` (`AF_UNIX`).
pub(super) fn linux_socket(
    domain: i32,
    raw_type: u32,
    protocol: i32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if domain != i32::from(sock::AF_UNIX) {
        return Err(LinuxErrno::EAFNOSUPPORT);
    }
    if protocol != 0 {
        return Err(LinuxErrno::EPROTONOSUPPORT);
    }
    let (base, nonblock, cloexec) = parse_unix_sock_type(raw_type)?;
    let id = linux_ipc::create_unix_socket(base, token);
    linux_ipc::install_ipc_fd(id, nonblock, cloexec, false, token)
}

/// Linux `socketpair(2)` (`AF_UNIX`).
pub(super) fn linux_socketpair(
    domain: i32,
    raw_type: u32,
    protocol: i32,
    sv_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if domain != i32::from(sock::AF_UNIX) {
        return Err(LinuxErrno::EAFNOSUPPORT);
    }
    if protocol != 0 {
        return Err(LinuxErrno::EPROTONOSUPPORT);
    }
    if sv_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let (base, nonblock, cloexec) = parse_unix_sock_type(raw_type)?;
    let (id0, id1) = linux_ipc::create_unix_socketpair(base, token);
    let fd0 = match linux_ipc::install_ipc_fd(id0, nonblock, cloexec, false, token) {
        Ok(f) => f,
        Err(err) => {
            let _ = crate::scheme::KernelScheme::close(&linux_ipc::LinuxIpcScheme, id0, token);
            let _ = crate::scheme::KernelScheme::close(&linux_ipc::LinuxIpcScheme, id1, token);
            return Err(err);
        }
    };
    let fd1 = match linux_ipc::install_ipc_fd(id1, nonblock, cloexec, false, token) {
        Ok(f) => f,
        Err(err) => {
            let _ = crate::syscall::close(FileHandle::from(fd0), token);
            let _ = crate::scheme::KernelScheme::close(&linux_ipc::LinuxIpcScheme, id1, token);
            return Err(err);
        }
    };
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&(fd0 as i32).to_ne_bytes());
    out[4..8].copy_from_slice(&(fd1 as i32).to_ne_bytes());
    if let Err(err) = UserSlice::wo(sv_ptr, 8).and_then(|u| u.copy_from_slice(&out)) {
        let _ = crate::syscall::close(FileHandle::from(fd0), token);
        let _ = crate::syscall::close(FileHandle::from(fd1), token);
        return Err(map_err(err));
    }
    Ok(0)
}

/// Creates the backing socket inode for a pathname `AF_UNIX` `bind(2)`
/// (enforcing parent directory write/traverse permissions, `umask`, and
/// `chroot`) and returns its `(st_dev, st_ino)` binding key together with the
/// open description pinning that inode until the socket closes.
fn resolve_unix_bind_key_for_bind(
    addr: &UnixAddrKey,
    token: &mut CleanLockToken,
) -> LinuxResult<(UnixBindKey, Option<Arc<LockedFileDescription>>)> {
    match addr {
        UnixAddrKey::Abstract(bytes) => Ok((UnixBindKey::Abstract(bytes.clone()), None)),
        UnixAddrKey::Path(path) => {
            let umask = context::current().read(token.token()).linux.umask;
            let mode = (0o777usize & !(umask as usize)) & 0o777;
            let desc = super::fs::open_linux_description(
                ferric_linux_abi::types::AT_FDCWD,
                path,
                O_CREAT | O_EXCL | (MODE_SOCK as usize) | mode,
                0,
                token,
            )
            .map_err(|err| {
                if err == LinuxErrno::EEXIST {
                    LinuxErrno::EADDRINUSE
                } else {
                    err
                }
            })?;
            let st = match super::fs::stat_from_description(&desc, token) {
                Ok(st) => st,
                Err(err) => {
                    release_description(desc, token);
                    return Err(err);
                }
            };
            Ok((UnixBindKey::Inode(st.st_dev, st.st_ino), Some(desc)))
        }
    }
}

/// Resolves an existing pathname `AF_UNIX` socket for `connect(2)` /
/// `sendto(2)` / `sendmsg(2)` through the VFS, enforcing directory search and
/// socket write permission as well as `chroot` isolation.
fn resolve_unix_bind_key_for_access(
    addr: &UnixAddrKey,
    token: &mut CleanLockToken,
) -> LinuxResult<UnixBindKey> {
    match addr {
        UnixAddrKey::Abstract(bytes) => Ok(UnixBindKey::Abstract(bytes.clone())),
        UnixAddrKey::Path(path) => {
            let desc = super::fs::open_linux_description(
                ferric_linux_abi::types::AT_FDCWD,
                path,
                O_WRONLY,
                0,
                token,
            )?;
            let st = super::fs::stat_from_description(&desc, token);
            release_description(desc, token);
            let st = st?;
            if (st.st_mode & MODE_TYPE) != MODE_SOCK {
                return Err(LinuxErrno::ECONNREFUSED);
            }
            Ok(UnixBindKey::Inode(st.st_dev, st.st_ino))
        }
    }
}

/// Linux `bind(2)` (`AF_UNIX`).
pub(super) fn linux_bind(
    fd: FileHandle,
    addr_ptr: usize,
    addrlen: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let addr = read_sockaddr_un(addr_ptr, addrlen, token)?;
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let pre = linux_ipc::check_unix_unbound(id, token).map_err(map_err);
    if let Err(err) = pre {
        release_description(desc, token);
        return Err(err);
    }
    let (bind_key, bound_vfs_desc) = match resolve_unix_bind_key_for_bind(&addr, token) {
        Ok(pair) => pair,
        Err(err) => {
            release_description(desc, token);
            return Err(err);
        }
    };
    let res = linux_ipc::unix_bind(id, addr, bind_key, bound_vfs_desc, token).map_err(map_err);
    release_description(desc, token);
    res.map(|()| 0)
}

/// Linux `listen(2)` (`AF_UNIX`).
pub(super) fn linux_listen(
    fd: FileHandle,
    backlog: i32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let res = linux_ipc::unix_listen(id, backlog, token).map_err(map_err);
    release_description(desc, token);
    res.map(|()| 0)
}

/// Linux `connect(2)` (`AF_UNIX`).
pub(super) fn linux_connect(
    fd: FileHandle,
    addr_ptr: usize,
    addrlen: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let addr = read_sockaddr_un(addr_ptr, addrlen, token)?;
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let bind_key = match resolve_unix_bind_key_for_access(&addr, token) {
        Ok(k) => k,
        Err(err) => {
            release_description(desc, token);
            return Err(err);
        }
    };
    let res = linux_ipc::unix_connect(id, addr, bind_key, token).map_err(map_err);
    release_description(desc, token);
    res.map(|()| 0)
}

/// Linux `accept4(2)` (and `accept(2)` with `flags = 0`).
pub(super) fn linux_accept4(
    fd: FileHandle,
    addr_ptr: usize,
    addrlen_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let allowed = sock::SOCK_NONBLOCK | sock::SOCK_CLOEXEC;
    if (flags & !allowed) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let (id, nonblock, desc) = ipc_id_from_fd(fd, token)?;
    let res = linux_ipc::unix_accept(id, nonblock, token).map_err(map_err);
    release_description(desc, token);
    let (accepted_id, peer_addr) = res?;
    if let Err(err) = write_sockaddr_un(peer_addr.as_ref(), addr_ptr, addrlen_ptr) {
        let _ = crate::scheme::KernelScheme::close(&linux_ipc::LinuxIpcScheme, accepted_id, token);
        return Err(err);
    }
    match linux_ipc::install_ipc_fd(
        accepted_id,
        (flags & sock::SOCK_NONBLOCK) != 0,
        (flags & sock::SOCK_CLOEXEC) != 0,
        false,
        token,
    ) {
        Ok(new_fd) => Ok(new_fd),
        Err(err) => {
            let _ =
                crate::scheme::KernelScheme::close(&linux_ipc::LinuxIpcScheme, accepted_id, token);
            Err(err)
        }
    }
}

/// Linux `sendto(2)` (`AF_UNIX`).
pub(super) fn linux_sendto(
    fd: FileHandle,
    buf_ptr: usize,
    len: usize,
    flags: u32,
    dest_ptr: usize,
    dest_len: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let dest_key = if dest_ptr != 0 && dest_len > 0 {
        let addr = read_sockaddr_un(dest_ptr, dest_len, token)?;
        Some(resolve_unix_bind_key_for_access(&addr, token)?)
    } else {
        None
    };
    let take = len.min(MAX_SEND_BYTES);
    let mut data = vec![0u8; take];
    if take > 0 {
        UserSlice::ro(buf_ptr, take)
            .map_err(map_err)?
            .copy_to_slice(&mut data)
            .map_err(map_err)?;
    }
    let (id, fd_nonblock, desc) = ipc_id_from_fd(fd, token)?;
    let nonblock = fd_nonblock || (flags & sock::MSG_DONTWAIT) != 0;
    let res = linux_ipc::unix_send(id, data, Vec::new(), dest_key, nonblock, token).map_err(map_err);
    release_description(desc, token);
    res
}

/// Linux `recvfrom(2)` (`AF_UNIX`).
pub(super) fn linux_recvfrom(
    fd: FileHandle,
    buf_ptr: usize,
    len: usize,
    flags: u32,
    src_ptr: usize,
    srclen_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (id, fd_nonblock, desc) = ipc_id_from_fd(fd, token)?;
    let nonblock = fd_nonblock || (flags & sock::MSG_DONTWAIT) != 0;
    let peek = (flags & sock::MSG_PEEK) != 0;
    let res = linux_ipc::unix_recv(id, len.min(MAX_SEND_BYTES), peek, nonblock, token)
        .map_err(map_err);
    release_description(desc, token);
    let (data, fds, sender, _trunc) = res?;
    for d in fds {
        release_description(d, token);
    }
    if !data.is_empty() {
        UserSlice::wo(buf_ptr, data.len())
            .map_err(map_err)?
            .copy_from_slice(&data)
            .map_err(map_err)?;
    }
    write_sockaddr_un(sender.as_ref(), src_ptr, srclen_ptr)?;
    Ok(data.len())
}

/// Parses `SCM_RIGHTS` file descriptors from a `sendmsg` `msg_control` buffer.
fn parse_scm_rights(
    ctrl_ptr: usize,
    ctrl_len: usize,
    token: &mut CleanLockToken,
) -> LinuxResult<Vec<Arc<LockedFileDescription>>> {
    if ctrl_ptr == 0 || ctrl_len == 0 {
        return Ok(Vec::new());
    }
    if ctrl_len > 4096 {
        return Err(LinuxErrno::EINVAL);
    }
    let mut buf = vec![0u8; ctrl_len];
    UserSlice::ro(ctrl_ptr, ctrl_len)
        .map_err(map_err)?
        .copy_to_slice(&mut buf)
        .map_err(map_err)?;

    let mut out_fds = Vec::new();
    let mut off = 0usize;
    while off.saturating_add(CmsgHdr::WIRE_SIZE) <= ctrl_len {
        let hdr_raw: [u8; CmsgHdr::WIRE_SIZE] = buf
            .get(off..off.saturating_add(CmsgHdr::WIRE_SIZE))
            .and_then(|s| s.try_into().ok())
            .ok_or(LinuxErrno::EINVAL)?;
        let hdr = CmsgHdr::from_bytes(&hdr_raw);
        if hdr.cmsg_len < CmsgHdr::WIRE_SIZE || off.saturating_add(hdr.cmsg_len) > ctrl_len {
            for d in out_fds {
                release_description(d, token);
            }
            return Err(LinuxErrno::EINVAL);
        }
        if hdr.cmsg_level == sock::SOL_SOCKET && hdr.cmsg_type == sock::SCM_RIGHTS {
            let payload_start = off.saturating_add(CmsgHdr::WIRE_SIZE);
            let payload_len = hdr.cmsg_len.saturating_sub(CmsgHdr::WIRE_SIZE);
            if payload_len % 4 != 0 {
                for d in out_fds {
                    release_description(d, token);
                }
                return Err(LinuxErrno::EINVAL);
            }
            let fd_count = payload_len / 4;
            if out_fds.len().saturating_add(fd_count) > sock::SCM_MAX_FD {
                for d in out_fds {
                    release_description(d, token);
                }
                return Err(LinuxErrno::EINVAL);
            }
            for i in 0..fd_count {
                let p = payload_start.saturating_add(i.saturating_mul(4));
                let fd_raw = i32::from_ne_bytes(
                    buf.get(p..p.saturating_add(4))
                        .and_then(|s| s.try_into().ok())
                        .unwrap_or([0; 4]),
                );
                if fd_raw < 0 {
                    for d in out_fds {
                        release_description(d, token);
                    }
                    return Err(LinuxErrno::EBADF);
                }
                let fh = match lower_fd(fd_raw as usize) {
                    Ok(h) => h,
                    Err(e) => {
                        for d in out_fds {
                            release_description(d, token);
                        }
                        return Err(e);
                    }
                };
                match file_description(fh, token) {
                    Ok(d) => out_fds.push(d),
                    Err(err) => {
                        for d in out_fds {
                            release_description(d, token);
                        }
                        return Err(map_err(err));
                    }
                }
            }
        }
        let step = CmsgHdr::align(hdr.cmsg_len);
        if step == 0 {
            break;
        }
        off = off.saturating_add(step);
    }
    Ok(out_fds)
}

/// Linux `sendmsg(2)` (`AF_UNIX` + `SCM_RIGHTS`).
pub(super) fn linux_sendmsg(
    fd: FileHandle,
    msg_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if msg_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let mut raw_msg = [0u8; MsgHdr::WIRE_SIZE];
    UserSlice::ro(msg_ptr, MsgHdr::WIRE_SIZE)
        .map_err(map_err)?
        .copy_to_slice(&mut raw_msg)
        .map_err(map_err)?;
    let msg = MsgHdr::from_bytes(&raw_msg);
    if msg.msg_iovlen > UIO_MAXIOV {
        return Err(LinuxErrno::EINVAL);
    }

    let dest_key = if msg.msg_name != 0 && msg.msg_namelen > 0 {
        let addr = read_sockaddr_un(msg.msg_name, msg.msg_namelen as usize, token)?;
        Some(resolve_unix_bind_key_for_access(&addr, token)?)
    } else {
        None
    };

    // Gather iovecs into one contiguous message buffer.
    let mut data = Vec::new();
    for i in 0..msg.msg_iovlen {
        let iov_addr = msg
            .msg_iov
            .checked_add(i.saturating_mul(16))
            .ok_or(LinuxErrno::EFAULT)?;
        let mut iov_raw = [0u8; 16];
        UserSlice::ro(iov_addr, 16)
            .map_err(map_err)?
            .copy_to_slice(&mut iov_raw)
            .map_err(map_err)?;
        let base = u64::from_ne_bytes(iov_raw.get(0..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 8])) as usize;
        let len = u64::from_ne_bytes(iov_raw.get(8..16).and_then(|s| s.try_into().ok()).unwrap_or([0; 8])) as usize;
        if len == 0 {
            continue;
        }
        if data.len().saturating_add(len) > MAX_SEND_BYTES {
            return Err(LinuxErrno::EMSGSIZE);
        }
        let start = data.len();
        data.resize(start.saturating_add(len), 0);
        if let Some(dst) = data.get_mut(start..) {
            UserSlice::ro(base, len)
                .map_err(map_err)?
                .copy_to_slice(dst)
                .map_err(map_err)?;
        }
    }

    let fds = parse_scm_rights(msg.msg_control, msg.msg_controllen, token)?;
    let (id, fd_nonblock, desc) = match ipc_id_from_fd(fd, token) {
        Ok(v) => v,
        Err(err) => {
            for d in fds {
                release_description(d, token);
            }
            return Err(err);
        }
    };
    let nonblock = fd_nonblock || (flags & sock::MSG_DONTWAIT) != 0;
    let res = linux_ipc::unix_send(id, data, fds, dest_key, nonblock, token).map_err(map_err);
    release_description(desc, token);
    res
}

/// Linux `recvmsg(2)` (`AF_UNIX` + `SCM_RIGHTS` with `MSG_CMSG_CLOEXEC`).
pub(super) fn linux_recvmsg(
    fd: FileHandle,
    msg_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if msg_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let mut raw_msg = [0u8; MsgHdr::WIRE_SIZE];
    UserSlice::ro(msg_ptr, MsgHdr::WIRE_SIZE)
        .map_err(map_err)?
        .copy_to_slice(&mut raw_msg)
        .map_err(map_err)?;
    let mut msg = MsgHdr::from_bytes(&raw_msg);
    if msg.msg_iovlen > UIO_MAXIOV {
        return Err(LinuxErrno::EINVAL);
    }

    let mut iovs: Vec<(usize, usize)> = Vec::with_capacity(msg.msg_iovlen);
    let mut total_cap = 0usize;
    for i in 0..msg.msg_iovlen {
        let iov_addr = msg
            .msg_iov
            .checked_add(i.saturating_mul(16))
            .ok_or(LinuxErrno::EFAULT)?;
        let mut iov_raw = [0u8; 16];
        UserSlice::ro(iov_addr, 16)
            .map_err(map_err)?
            .copy_to_slice(&mut iov_raw)
            .map_err(map_err)?;
        let base = u64::from_ne_bytes(iov_raw.get(0..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 8])) as usize;
        let len = u64::from_ne_bytes(iov_raw.get(8..16).and_then(|s| s.try_into().ok()).unwrap_or([0; 8])) as usize;
        iovs.push((base, len));
        total_cap = total_cap.saturating_add(len);
    }

    let (id, fd_nonblock, desc) = ipc_id_from_fd(fd, token)?;
    let nonblock = fd_nonblock || (flags & sock::MSG_DONTWAIT) != 0;
    let peek = (flags & sock::MSG_PEEK) != 0;
    let res = linux_ipc::unix_recv(id, total_cap.min(MAX_SEND_BYTES), peek, nonblock, token)
        .map_err(map_err);
    release_description(desc, token);
    let (data, rx_fds, _sender, truncated) = res?;

    // Scatter received bytes across caller's iovecs.
    let mut off = 0usize;
    for (base, len) in iovs {
        if off >= data.len() {
            break;
        }
        let take = len.min(data.len().saturating_sub(off));
        if take > 0 {
            if let Err(err) = UserSlice::wo(base, take)
                .and_then(|u| u.copy_from_slice(data.get(off..off.saturating_add(take)).unwrap_or(&[])))
            {
                for d in rx_fds {
                    release_description(d, token);
                }
                return Err(map_err(err));
            }
            off = off.saturating_add(take);
        }
    }

    // Install received `SCM_RIGHTS` descriptions into caller's `FdTbl` and
    // serialize a `cmsghdr` into `msg_control`.
    let mut out_flags = if truncated { sock::MSG_TRUNC } else { 0 };
    let mut written_ctrl = 0usize;
    if !rx_fds.is_empty() {
        let max_fds = if msg.msg_control != 0 && msg.msg_controllen >= CmsgHdr::WIRE_SIZE {
            msg.msg_controllen.saturating_sub(CmsgHdr::WIRE_SIZE) / 4
        } else {
            0
        };
        let cloexec = (flags & sock::MSG_CMSG_CLOEXEC) != 0;
        let mut installed_fds: Vec<i32> = Vec::new();
        for (idx, rx_desc) in rx_fds.into_iter().enumerate() {
            if idx >= max_fds {
                out_flags |= sock::MSG_CTRUNC;
                release_description(rx_desc, token);
                continue;
            }
            let fd_obj = FileDescriptor {
                description: rx_desc,
            };
            let insert_res = {
                let cur = context::current();
                let mut g = cur.read(token.token());
                let (ctx, mut sub) = g.token_split();
                let mut files = ctx.files.write(sub.token());
                match files.reserve_lower_slot(0) {
                    Ok(slot) => files
                        .commit_reserved_lower_slot(slot, fd_obj, cloexec)
                        .map_err(|(_, fd)| fd),
                    Err(_) => Err(fd_obj),
                }
            };
            match insert_res {
                Ok(fh) => installed_fds.push(fh.get() as i32),
                Err(fd) => {
                    out_flags |= sock::MSG_CTRUNC;
                    release_description(fd.description, token);
                }
            }
        }
        if !installed_fds.is_empty() {
            let cmsg_len = CmsgHdr::WIRE_SIZE.saturating_add(installed_fds.len().saturating_mul(4));
            let aligned_len = CmsgHdr::align(cmsg_len).min(msg.msg_controllen);
            let mut cbuf = vec![0u8; aligned_len];
            let hdr = CmsgHdr {
                cmsg_len,
                cmsg_level: sock::SOL_SOCKET,
                cmsg_type: sock::SCM_RIGHTS,
            };
            if let Some(dst) = cbuf.get_mut(..CmsgHdr::WIRE_SIZE) {
                dst.copy_from_slice(&hdr.to_bytes());
            }
            for (i, fd_num) in installed_fds.iter().enumerate() {
                let pos = CmsgHdr::WIRE_SIZE.saturating_add(i.saturating_mul(4));
                if let Some(dst) = cbuf.get_mut(pos..pos.saturating_add(4)) {
                    dst.copy_from_slice(&fd_num.to_ne_bytes());
                }
            }
            UserSlice::wo(msg.msg_control, cbuf.len())
                .map_err(map_err)?
                .copy_from_slice(&cbuf)
                .map_err(map_err)?;
            written_ctrl = aligned_len;
        }
    }

    msg.msg_controllen = written_ctrl;
    msg.msg_flags = out_flags;
    UserSlice::wo(msg_ptr, MsgHdr::WIRE_SIZE)
        .map_err(map_err)?
        .copy_from_slice(&msg.to_bytes())
        .map_err(map_err)?;
    Ok(data.len())
}

/// Linux `shutdown(2)` (`AF_UNIX`).
pub(super) fn linux_shutdown(
    fd: FileHandle,
    how: i32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let res = linux_ipc::unix_shutdown(id, how, token).map_err(map_err);
    release_description(desc, token);
    res.map(|()| 0)
}

fn unix_socket_arc(
    fd: FileHandle,
    token: &mut CleanLockToken,
) -> LinuxResult<(Arc<UnixSocketInner>, Arc<LockedFileDescription>)> {
    let (id, _, desc) = ipc_id_from_fd(fd, token)?;
    let obj = match linux_ipc::get_object(id, token) {
        Ok(o) => o,
        Err(err) => {
            release_description(desc, token);
            return Err(map_err(err));
        }
    };
    if let IpcObject::UnixSocket(ref s) = *obj {
        Ok((Arc::clone(s), desc))
    } else {
        release_description(desc, token);
        Err(LinuxErrno::ENOTSOCK)
    }
}

/// Linux `getsockname(2)` (`AF_UNIX`).
pub(super) fn linux_getsockname(
    fd: FileHandle,
    addr_ptr: usize,
    addrlen_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (sock_arc, desc) = unix_socket_arc(fd, token)?;
    let bound = sock_arc.state.lock(token.token()).bound_addr.clone();
    release_description(desc, token);
    write_sockaddr_un(bound.as_ref(), addr_ptr, addrlen_ptr)?;
    Ok(0)
}

/// Linux `getpeername(2)` (`AF_UNIX`).
pub(super) fn linux_getpeername(
    fd: FileHandle,
    addr_ptr: usize,
    addrlen_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let (sock_arc, desc) = unix_socket_arc(fd, token)?;
    let peer_opt = sock_arc.state.lock(token.token()).peer.clone();
    release_description(desc, token);
    let peer = peer_opt.ok_or(LinuxErrno::ENOTCONN)?;
    let peer_addr = peer.state.lock(token.token()).bound_addr.clone();
    write_sockaddr_un(peer_addr.as_ref(), addr_ptr, addrlen_ptr)?;
    Ok(0)
}

/// Linux `getsockopt(2)` (`SOL_SOCKET` on `AF_UNIX`).
pub(super) fn linux_getsockopt(
    fd: FileHandle,
    level: i32,
    optname: i32,
    optval_ptr: usize,
    optlen_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if level != sock::SOL_SOCKET {
        return Err(LinuxErrno::ENOPROTOOPT);
    }
    if optval_ptr == 0 || optlen_ptr == 0 {
        return Err(LinuxErrno::EFAULT);
    }
    let mut len_bytes = [0u8; 4];
    UserSlice::ro(optlen_ptr, 4)
        .map_err(map_err)?
        .copy_to_slice(&mut len_bytes)
        .map_err(map_err)?;
    let cap = u32::from_ne_bytes(len_bytes) as usize;

    let (sock_arc, desc) = unix_socket_arc(fd, token)?;
    let (sock_type, listening, peer_cred) = {
        let st = sock_arc.state.lock(token.token());
        (st.sock_type, st.listening, st.peer_cred)
    };
    release_description(desc, token);

    let payload: Vec<u8> = match optname {
        sock::SO_TYPE => (sock_type as i32).to_ne_bytes().to_vec(),
        sock::SO_ERROR => 0i32.to_ne_bytes().to_vec(),
        sock::SO_ACCEPTCONN => i32::from(listening).to_ne_bytes().to_vec(),
        sock::SO_DOMAIN => i32::from(sock::AF_UNIX).to_ne_bytes().to_vec(),
        sock::SO_SNDBUF | sock::SO_RCVBUF => (256 * 1024_i32).to_ne_bytes().to_vec(),
        sock::SO_PEERCRED => peer_cred.to_bytes().to_vec(),
        _ => return Err(LinuxErrno::ENOPROTOOPT),
    };
    let copy_n = payload.len().min(cap);
    if copy_n > 0 {
        UserSlice::wo(optval_ptr, copy_n)
            .map_err(map_err)?
            .copy_from_slice(payload.get(..copy_n).unwrap_or(&[]))
            .map_err(map_err)?;
    }
    UserSlice::wo(optlen_ptr, 4)
        .map_err(map_err)?
        .copy_from_slice(&(copy_n as u32).to_ne_bytes())
        .map_err(map_err)?;
    Ok(0)
}

/// Linux `setsockopt(2)` (`SOL_SOCKET` on `AF_UNIX`).
pub(super) fn linux_setsockopt(
    fd: FileHandle,
    level: i32,
    optname: i32,
    _optval_ptr: usize,
    _optlen: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if level != sock::SOL_SOCKET {
        return Err(LinuxErrno::ENOPROTOOPT);
    }
    let (_sock_arc, desc) = unix_socket_arc(fd, token)?;
    release_description(desc, token);
    match optname {
        sock::SO_SNDBUF | sock::SO_RCVBUF | sock::SO_PASSCRED => Ok(0),
        _ => Err(LinuxErrno::ENOPROTOOPT),
    }
}
