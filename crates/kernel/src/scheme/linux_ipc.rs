//! Kernel-backed Linux ABI event and IPC scheme (`GlobalSchemes::LinuxIpc`),
//! gated by `kernel.linux_abi`.
//!
//! Backs `eventfd2`, `timerfd_*`, `signalfd4`, `memfd_create`, `epoll_*`, and
//! `AF_UNIX` sockets (`SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`, including
//! path-bound/abstract namespaces and `SCM_RIGHTS` descriptor passing) as
//! first-class kernel file descriptions so `read`, `write`, `pread64`,
//! `pwrite64`, `fstat`, `ftruncate`, `fcntl`, `mmap`, `dup*`, `close`, `fork`,
//! and `execve` `FD_CLOEXEC` work uniformly through Ferric's descriptor table.

use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use ferric_linux_abi::{
    errno::LinuxErrno,
    ipc::{
        epoll as ep, memfd as mf, signalfd as sfd,
        socket::{self as sock, UCred},
        ItimerSpec,
    },
    proc::sig,
    types::ClockId,
};
use syscall::{
    data::{GlobalSchemes, Map, Stat},
    error::{
        Error, Result, EAGAIN, EBADF, ECONNREFUSED, EINTR, EINVAL, EIO, ENOBUFS, ENOMEM,
        ENOTCONN, EOPNOTSUPP, EPERM, EPIPE,
    },
    flag::{
        EventFlags, MapFlags, EVENT_READ, EVENT_WRITE, MODE_FILE, MODE_FIFO, MODE_SOCK, O_APPEND,
        O_NONBLOCK,
    },
    MunmapFlags,
};

use crate::{
    context::{
        self,
        file::{FileDescription, FileDescriptor, InternalFlags, LockedFileDescription},
        memory::{handle_notify_files, AddrSpaceWrapper, Grant, GrantFileRef, PageSpan, UnmapVec},
    },
    event,
    memory::{Frame, Page, RaiiFrame, VirtualAddress, PAGE_SIZE},
    scheme::{KernelScheme, SchemeExt, SchemeId},
    sync::{CleanLockToken, LockToken, Mutex, RwLock, WaitCondition, L1, L2},
    syscall::{
        fs::release_description,
        usercopy::{UserSliceRo, UserSliceWo},
    },
    time,
};

/// Maximum size of a single `memfd_create` backing store (64 MiB).
const MEMFD_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum queued bytes per `AF_UNIX` socket receive buffer (256 KiB).
const UNIX_BUF_LIMIT: usize = 256 * 1024;
/// Maximum number of queued messages per `AF_UNIX` socket.
const UNIX_MSG_LIMIT: usize = 256;

/// Monotonic object ID generator for `LinuxIpcScheme`.
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
/// Global table of live kernel Linux IPC objects.
static OBJECTS: RwLock<L1, BTreeMap<usize, Arc<IpcObject>>> = RwLock::new(BTreeMap::new());
/// Global registry of bound `AF_UNIX` sockets (filesystem inodes and abstract names).
static UNIX_BINDINGS: RwLock<L1, BTreeMap<UnixBindKey, Weak<UnixSocketInner>>> =
    RwLock::new(BTreeMap::new());
/// Static wait condition shared by blocking Linux IPC operations and `epoll`/`poll`.
/// Static lifetime guarantees it is never dropped under `kernel.drop_panic`.
static IPC_WAIT: WaitCondition = WaitCondition::new();
/// Level-2 gate protecting the monotonic wait generation counter so notifiers
/// (even from `event::trigger_locked` holding an `L1` token) serialize with
/// waiters entering `IPC_WAIT.wait_inner`, eliminating lost wakeups.
static WAIT_GATE: Mutex<L2, u64> = Mutex::new(0);
/// Per-descriptor directional `(in_epoch, out_epoch, watch_count)` counters for
/// non-`LinuxIpc` descriptions currently watched by at least one `epoll`
/// instance. Entries exist only while `watch_count > 0`, so unwatched pipes
/// never allocate entries and closing a separately reopened handle never resets
/// a live watch's epoch.
static SCHEME_EVENT_EPOCHS: Mutex<L2, BTreeMap<(SchemeId, usize), (u64, u64, usize)>> =
    Mutex::new(BTreeMap::new());
/// Monotonic counter bumped only when a Linux signal is queued (for `signalfd` `EPOLLET`).
static SIGNAL_EVENT_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Reads the current wait generation counter (capture BEFORE scanning readiness
/// and pass into [`sleep_ipc_wait`]).
pub fn wait_generation(token: &mut CleanLockToken) -> u64 {
    *WAIT_GATE.lock(token.token())
}

/// Reads the per-descriptor `(in_epoch, out_epoch)` counters for a watched
/// non-`LinuxIpc` file description `(scheme, number)`.
pub fn scheme_event_epochs(
    scheme: SchemeId,
    number: usize,
    token: &mut CleanLockToken,
) -> (u64, u64) {
    SCHEME_EVENT_EPOCHS
        .lock(token.token())
        .get(&(scheme, number))
        .map_or((0, 0), |&(in_ep, out_ep, _)| (in_ep, out_ep))
}

/// Registers an active `epoll` watch on non-`LinuxIpc` `(scheme, number)`.
///
/// Takes a level-1 lock token so callers update `SCHEME_EVENT_EPOCHS` inside
/// the same `EpollState` lock critical section as `st.interests` mutations,
/// preventing concurrent `epoll_pwait` / `EPOLL_CTL_DEL` races.
pub fn register_scheme_watch(scheme: SchemeId, number: usize, token: LockToken<'_, L1>) {
    if scheme != GlobalSchemes::LinuxIpc.scheme_id() {
        let mut map = SCHEME_EVENT_EPOCHS.lock(token);
        let entry = map.entry((scheme, number)).or_insert((0, 0, 0));
        entry.2 = entry.2.saturating_add(1);
    }
}

/// Unregisters an `epoll` watch on non-`LinuxIpc` `(scheme, number)`, removing
/// the epoch entry when no watches remain.
///
/// Takes a level-1 lock token so callers update `SCHEME_EVENT_EPOCHS` inside
/// the same `EpollState` lock critical section as `st.interests` removal.
pub fn unregister_scheme_watch(scheme: SchemeId, number: usize, token: LockToken<'_, L1>) {
    if scheme != GlobalSchemes::LinuxIpc.scheme_id() {
        let mut map = SCHEME_EVENT_EPOCHS.lock(token);
        if let Some(entry) = map.get_mut(&(scheme, number)) {
            entry.2 = entry.2.saturating_sub(1);
            if entry.2 == 0 {
                map.remove(&(scheme, number));
            }
        }
    }
}

/// Records directional readiness activity on `(scheme, number)` for any
/// actively watched `epoll` entry and wakes waiters blocked on `LinuxIpc`
/// (invoked from `event::trigger_locked`).
pub fn notify_scheme_event(
    scheme: SchemeId,
    number: usize,
    flags: EventFlags,
    mut token: LockToken<'_, L1>,
) {
    if scheme != GlobalSchemes::LinuxIpc.scheme_id() {
        let mut map = SCHEME_EVENT_EPOCHS.lock(token.token());
        if let Some(entry) = map.get_mut(&(scheme, number)) {
            if flags.contains(EVENT_READ) {
                entry.0 = entry.0.saturating_add(1);
            }
            if flags.contains(EVENT_WRITE) {
                entry.1 = entry.1.saturating_add(1);
            }
        }
        drop(map);
    }
    notify_any_event(token);
}

/// Bumps the signal delivery epoch and wakes waiters (for `signalfd` and `EINTR`).
pub fn notify_signal_event(token: &mut CleanLockToken) {
    SIGNAL_EVENT_EPOCH.fetch_add(1, Ordering::AcqRel);
    notify_any_event_clean(token);
}

/// Wakes any waiters blocked on `LinuxIpc`.
pub fn notify_any_event(token: LockToken<'_, L1>) {
    let mut gen_guard = WAIT_GATE.lock(token);
    *gen_guard = gen_guard.wrapping_add(1);
    let (_g, mut subtoken) = gen_guard.into_split();
    let _ = IPC_WAIT.notify_locked_l2(subtoken.token());
}

/// Clean-token variant of [`notify_any_event`] for Linux signal delivery and
/// internal state changes.
pub fn notify_any_event_clean(token: &mut CleanLockToken) {
    notify_any_event(token.token().downgrade());
}

fn next_id() -> usize {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn notify_object(id: usize, flags: EventFlags, token: &mut CleanLockToken) {
    event::trigger(GlobalSchemes::LinuxIpc.scheme_id(), id, flags, token);
    notify_any_event_clean(token);
}

/// Checks whether the current Linux thread has an unblocked pending signal
/// (excluding signals masked by `override_mask` if provided).
pub fn current_has_pending_linux_signal(
    override_mask: Option<u64>,
    token: &mut CleanLockToken,
) -> bool {
    let cur = context::current();
    let (mask, priv_pend, shared) = {
        let g = cur.read(token.token());
        (
            override_mask.unwrap_or(g.linux.sigmask),
            g.linux.sigpending,
            g.linux.shared_pending.clone(),
        )
    };
    let shared_pend = shared.map_or(0, |q| q.read(token.token()).pending);
    let pending = priv_pend | shared_pend;
    (pending & !mask) != 0
}

/// Sleeps on `IPC_WAIT` only if `WAIT_GATE` still equals `observed_gen`,
/// waking on notification, `deadline_ns`, or an unblocked Linux signal.
/// Returns `Err(EINTR)` on signal.
pub fn sleep_ipc_wait(
    observed_gen: u64,
    deadline_ns: Option<u128>,
    reason: &'static str,
    override_sigmask: Option<u64>,
    token: &mut CleanLockToken,
) -> Result<bool> {
    if current_has_pending_linux_signal(override_sigmask, token) {
        return Err(Error::new(EINTR));
    }
    if let Some(deadline) = deadline_ns {
        if time::monotonic(token) >= deadline {
            return Ok(false);
        }
        context::current().write(token.token()).wake = Some(deadline);
    }
    let waited = {
        let guard = WAIT_GATE.lock(token.token());
        if *guard != observed_gen {
            false
        } else {
            let (inner, mut subtoken) = guard.into_split();
            IPC_WAIT.wait_inner(inner, reason, &mut subtoken)
        }
    };
    if deadline_ns.is_some() {
        let _ = context::current().write(token.token()).wake.take();
    }
    if current_has_pending_linux_signal(override_sigmask, token) {
        return Err(Error::new(EINTR));
    }
    Ok(waited)
}

/// Kernel object variants hosted by [`LinuxIpcScheme`].
pub enum IpcObject {
    /// `eventfd2(2)` 64-bit event counter.
    EventFd(Mutex<L1, EventFdState>),
    /// `timerfd_create(2)` timer descriptor.
    TimerFd(Mutex<L1, TimerFdState>),
    /// `signalfd4(2)` signal reader descriptor.
    SignalFd(Mutex<L1, SignalFdState>),
    /// `memfd_create(2)` RAM-backed file supporting sealing and shared `mmap`.
    MemFd(Mutex<L1, MemFdState>),
    /// `epoll_create1(2)` interest table.
    Epoll(Mutex<L1, EpollState>),
    /// `AF_UNIX` stream, datagram, or seqpacket socket.
    UnixSocket(Arc<UnixSocketInner>),
}

/// State of an `eventfd2(2)` object.
pub struct EventFdState {
    counter: u64,
    semaphore: bool,
    /// Monotonic epoch bumped whenever new events are written (for `EPOLLET` `EPOLLIN`).
    in_epoch: u64,
    /// Monotonic epoch bumped whenever events are consumed (for `EPOLLET` `EPOLLOUT`).
    out_epoch: u64,
}

/// State of a `timerfd_create(2)` object.
pub struct TimerFdState {
    clock_id: ClockId,
    /// Next expiration deadline in monotonic nanoseconds (`None` = disarmed).
    expiry_mono_ns: Option<u128>,
    /// Periodic reload interval in nanoseconds (`0` = one-shot).
    interval_ns: u128,
    /// Monotonic epoch bumped whenever the timer is re-armed (for `EPOLLET` `EPOLLIN`).
    in_epoch: u64,
}

/// State of a `signalfd4(2)` object.
pub struct SignalFdState {
    /// Bitmask of signals watched (`1 << (signum - 1)`), never including
    /// `SIGKILL` or `SIGSTOP`.
    pub mask: u64,
}

/// State of a `memfd_create(2)` anonymous RAM file.
pub struct MemFdState {
    name: String,
    frames: Vec<Arc<Mutex<L2, RaiiFrame>>>,
    /// Active shared mapping count per page (keeps truncated pages pinned/zeroed
    /// in place so existing `MAP_SHARED` mappings stay coherent across regrow).
    all_map_pages: Vec<usize>,
    /// Active writable shared mapping count per page (blocks `F_SEAL_WRITE`
    /// with `EBUSY` while any writable shared mapping exists).
    writable_map_pages: Vec<usize>,
    size: u64,
    seals: u32,
    allow_sealing: bool,
    noexec: bool,
}

/// One registered descriptor inside an `epoll` instance.
pub struct EpollInterest {
    /// Weak handle to the watched file description (auto-pruned on final close).
    pub desc: Weak<LockedFileDescription>,
    /// Non-`LinuxIpc` `(scheme_id, number)` registered in `SCHEME_EVENT_EPOCHS`.
    pub scheme_key: Option<(SchemeId, usize)>,
    /// Requested `EPOLL*` event bits (including `EPOLLET` / `EPOLLONESHOT`).
    pub events: u32,
    /// Opaque 64-bit user data (`epoll_data_t`).
    pub data: u64,
    /// Last reported readiness mask (for `EPOLLET` edge detection).
    pub last_ready: u32,
    /// Last observed read-side producer epoch (for `EPOLLET` `EPOLLIN`/`HUP` refill detection).
    pub last_in_epoch: u64,
    /// Last observed write-side producer epoch (for `EPOLLET` `EPOLLOUT` refill detection).
    pub last_out_epoch: u64,
    /// Disarmed by `EPOLLONESHOT` until re-armed via `EPOLL_CTL_MOD`.
    pub disarmed: bool,
}

/// State of an `epoll_create1(2)` instance.
pub struct EpollState {
    /// Watched entries keyed by `(fd, description_ptr_identity)`.
    pub interests: BTreeMap<(usize, usize), EpollInterest>,
}

/// Key for a bound `AF_UNIX` socket address reported by `getsockname`/`getpeername`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnixAddrKey {
    /// Filesystem path socket (normalized POSIX path such as `"/run/wayland-0"`).
    Path(String),
    /// Linux abstract namespace socket (`sun_path[0] == 0`, remaining bytes).
    Abstract(Vec<u8>),
}

/// Binding identity stored in `UNIX_BINDINGS`: filesystem sockets are keyed by
/// their verified `(st_dev, st_ino)` after VFS directory/file permission checks,
/// while abstract sockets live in the kernel abstract namespace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnixBindKey {
    /// Verified filesystem inode `(st_dev, st_ino)`.
    Inode(u64, u64),
    /// Linux abstract namespace key (`sun_path[0] == 0`, remaining bytes).
    Abstract(Vec<u8>),
}

/// One message queued in an `AF_UNIX` socket receive buffer.
pub struct UnixMessage {
    /// Payload bytes.
    pub data: Vec<u8>,
    /// Passed `SCM_RIGHTS` open file descriptions.
    pub fds: Vec<Arc<LockedFileDescription>>,
    /// Optional sender address for `recvfrom` / `recvmsg`.
    pub sender: Option<UnixAddrKey>,
}

/// Inner state of one `AF_UNIX` socket endpoint.
pub struct UnixSockState {
    /// `SOCK_STREAM`, `SOCK_DGRAM`, or `SOCK_SEQPACKET`.
    pub sock_type: u32,
    /// Bound local address, if any.
    pub bound_addr: Option<UnixAddrKey>,
    /// Registry binding key (`Inode` or `Abstract`), if bound.
    pub bound_key: Option<UnixBindKey>,
    /// Open handle to the backing VFS socket inode (pinned until close so the
    /// filesystem cannot recycle `(st_dev, st_ino)` while this binding is live).
    pub bound_vfs_desc: Option<Arc<LockedFileDescription>>,
    /// Listening state (`listen(2)` called).
    pub listening: bool,
    /// Listen backlog cap.
    pub backlog: usize,
    /// Pending incoming connections awaiting `accept` / `accept4`.
    pub accept_queue: VecDeque<Arc<UnixSocketInner>>,
    /// Connected peer endpoint (for `SOCK_STREAM`/`SOCK_SEQPACKET` or connected `SOCK_DGRAM`).
    pub peer: Option<Arc<UnixSocketInner>>,
    /// Incoming messages/bytes awaiting `read` / `recvfrom` / `recvmsg`.
    pub recv_queue: VecDeque<UnixMessage>,
    /// Total queued payload bytes across `recv_queue`.
    pub recv_bytes: usize,
    /// Reading half shut down (`SHUT_RD`).
    pub shut_rd: bool,
    /// Writing half shut down (`SHUT_WR`).
    pub shut_wr: bool,
    /// Peer endpoint has closed or shut down writing.
    pub peer_closed: bool,
    /// Peer credentials (`SO_PEERCRED`).
    pub peer_cred: UCred,
    /// Local credentials captured at socket creation.
    pub self_cred: UCred,
    /// Monotonic epoch bumped whenever incoming data/connections/EOF arrive.
    pub in_epoch: u64,
    /// Monotonic epoch bumped whenever peer drains space or closes.
    pub out_epoch: u64,
}

/// Shared handle to one `AF_UNIX` socket endpoint.
pub struct UnixSocketInner {
    /// Object ID in `OBJECTS` (for `event::trigger`).
    pub id: usize,
    /// Mutable socket state.
    pub state: Mutex<L1, UnixSockState>,
}

/// Inserts `object` into the global `LinuxIpc` table and returns its handle ID.
pub fn insert_object(object: IpcObject, token: &mut CleanLockToken) -> usize {
    let id = next_id();
    OBJECTS.write(token.token()).insert(id, Arc::new(object));
    id
}

/// Looks up a live [`IpcObject`] by handle ID.
pub fn get_object(id: usize, token: &mut CleanLockToken) -> Result<Arc<IpcObject>> {
    OBJECTS
        .read(token.token())
        .get(&id)
        .cloned()
        .ok_or(Error::new(EBADF))
}

/// Wraps an already-inserted `LinuxIpc` handle ID into a `FileDescription` and
/// installs it into the current process's lower `FdTbl`.
pub fn install_ipc_fd(
    id: usize,
    nonblock: bool,
    cloexec: bool,
    positioned: bool,
    token: &mut CleanLockToken,
) -> core::result::Result<usize, LinuxErrno> {
    let flags = syscall::flag::O_RDWR | if nonblock { O_NONBLOCK } else { 0 };
    let internal_flags = if positioned {
        InternalFlags::POSITIONED | InternalFlags::APPENDS
    } else {
        InternalFlags::empty()
    };
    let desc = Arc::new(RwLock::new(FileDescription {
        offset: 0,
        scheme_ref: crate::context::file::KernelSchemeRef::Global(GlobalSchemes::LinuxIpc),
        number: id,
        flags: flags as u32,
        internal_flags,
    }));
    let fd_obj = FileDescriptor { description: desc };
    let cur = context::current();
    let mut g = cur.read(token.token());
    let (ctx, mut sub) = g.token_split();
    let mut files = ctx.files.write(sub.token());
    let slot = files
        .reserve_lower_slot(0)
        .map_err(|e| LinuxErrno::from_redox_errno(e.errno))?;
    match files.commit_reserved_lower_slot(slot, fd_obj, cloexec) {
        Ok(fh) => Ok(fh.get()),
        Err((err, fd)) => {
            drop(files);
            drop(g);
            release_description(fd.description, token);
            Err(LinuxErrno::from_redox_errno(err.errno))
        }
    }
}

/// Creates a new `eventfd2` object and returns its handle ID.
pub fn create_eventfd(initval: u64, semaphore: bool, token: &mut CleanLockToken) -> usize {
    insert_object(
        IpcObject::EventFd(Mutex::new(EventFdState {
            counter: initval,
            semaphore,
            in_epoch: if initval > 0 { 1 } else { 0 },
            out_epoch: 0,
        })),
        token,
    )
}

/// Creates a new `timerfd` object and returns its handle ID.
pub fn create_timerfd(clock_id: ClockId, token: &mut CleanLockToken) -> usize {
    insert_object(
        IpcObject::TimerFd(Mutex::new(TimerFdState {
            clock_id,
            expiry_mono_ns: None,
            interval_ns: 0,
            in_epoch: 0,
        })),
        token,
    )
}

/// Creates a new `signalfd` object and returns its handle ID.
pub fn create_signalfd(mask: u64, token: &mut CleanLockToken) -> usize {
    let uncatchable =
        (1u64 << (sig::SIGKILL.saturating_sub(1))) | (1u64 << (sig::SIGSTOP.saturating_sub(1)));
    insert_object(
        IpcObject::SignalFd(Mutex::new(SignalFdState {
            mask: mask & !uncatchable,
        })),
        token,
    )
}

/// Creates a new `memfd_create` object and returns its handle ID.
pub fn create_memfd(
    name: String,
    allow_sealing: bool,
    noexec_seal: bool,
    token: &mut CleanLockToken,
) -> usize {
    let eff_sealing = allow_sealing || noexec_seal;
    let mut seals = if eff_sealing { 0 } else { mf::F_SEAL_SEAL };
    if noexec_seal {
        seals |= mf::F_SEAL_EXEC;
    }
    insert_object(
        IpcObject::MemFd(Mutex::new(MemFdState {
            name,
            frames: Vec::new(),
            all_map_pages: Vec::new(),
            writable_map_pages: Vec::new(),
            size: 0,
            seals,
            allow_sealing: eff_sealing,
            noexec: noexec_seal,
        })),
        token,
    )
}

/// Creates a new `epoll` object and returns its handle ID.
pub fn create_epoll(token: &mut CleanLockToken) -> usize {
    insert_object(
        IpcObject::Epoll(Mutex::new(EpollState {
            interests: BTreeMap::new(),
        })),
        token,
    )
}

/// Creates a new unbound `AF_UNIX` socket and returns its handle ID.
pub fn create_unix_socket(sock_type: u32, token: &mut CleanLockToken) -> usize {
    let cred = current_ucred(token);
    let id = next_id();
    let inner = Arc::new(UnixSocketInner {
        id,
        state: Mutex::new(UnixSockState {
            sock_type,
            bound_addr: None,
            bound_key: None,
            bound_vfs_desc: None,
            listening: false,
            backlog: 0,
            accept_queue: VecDeque::new(),
            peer: None,
            recv_queue: VecDeque::new(),
            recv_bytes: 0,
            shut_rd: false,
            shut_wr: false,
            peer_closed: false,
            peer_cred: UCred::default(),
            self_cred: cred,
            in_epoch: 0,
            out_epoch: 0,
        }),
    });
    OBJECTS
        .write(token.token())
        .insert(id, Arc::new(IpcObject::UnixSocket(inner)));
    id
}

/// Creates a pre-connected pair of `AF_UNIX` sockets (`socketpair(2)`) and
/// returns `(id0, id1)`.
pub fn create_unix_socketpair(sock_type: u32, token: &mut CleanLockToken) -> (usize, usize) {
    let cred = current_ucred(token);
    let id0 = next_id();
    let id1 = next_id();
    let s0 = Arc::new(UnixSocketInner {
        id: id0,
        state: Mutex::new(UnixSockState {
            sock_type,
            bound_addr: None,
            bound_key: None,
            bound_vfs_desc: None,
            listening: false,
            backlog: 0,
            accept_queue: VecDeque::new(),
            peer: None,
            recv_queue: VecDeque::new(),
            recv_bytes: 0,
            shut_rd: false,
            shut_wr: false,
            peer_closed: false,
            peer_cred: cred,
            self_cred: cred,
            in_epoch: 0,
            out_epoch: 0,
        }),
    });
    let s1 = Arc::new(UnixSocketInner {
        id: id1,
        state: Mutex::new(UnixSockState {
            sock_type,
            bound_addr: None,
            bound_key: None,
            bound_vfs_desc: None,
            listening: false,
            backlog: 0,
            accept_queue: VecDeque::new(),
            peer: Some(Arc::clone(&s0)),
            recv_queue: VecDeque::new(),
            recv_bytes: 0,
            shut_rd: false,
            shut_wr: false,
            peer_closed: false,
            peer_cred: cred,
            self_cred: cred,
            in_epoch: 0,
            out_epoch: 0,
        }),
    });
    s0.state.lock(token.token()).peer = Some(Arc::clone(&s1));
    let mut objs = OBJECTS.write(token.token());
    objs.insert(id0, Arc::new(IpcObject::UnixSocket(s0)));
    objs.insert(id1, Arc::new(IpcObject::UnixSocket(s1)));
    (id0, id1)
}

fn current_ucred(token: &mut CleanLockToken) -> UCred {
    let cur = context::current();
    let g = cur.read(token.token());
    UCred {
        pid: g.pid as i32,
        uid: g.euid,
        gid: g.egid,
    }
}

/// Arms or disarms a `timerfd` and returns its previous `ItimerSpec`.
pub fn timerfd_settime(
    id: usize,
    flags: u32,
    new_spec: ItimerSpec,
    token: &mut CleanLockToken,
) -> Result<ItimerSpec> {
    if new_spec.it_value_sec < 0
        || new_spec.it_value_nsec < 0
        || new_spec.it_value_nsec >= 1_000_000_000
        || new_spec.it_interval_sec < 0
        || new_spec.it_interval_nsec < 0
        || new_spec.it_interval_nsec >= 1_000_000_000
    {
        return Err(Error::new(EINVAL));
    }
    let obj = get_object(id, token)?;
    let IpcObject::TimerFd(ref tfd) = *obj else {
        return Err(Error::new(EINVAL));
    };
    let now_mono = time::monotonic(token);
    let now_real = time::realtime(token);
    let old = {
        let mut st = tfd.lock(token.token());
        let prev = timerfd_remaining(&st, now_mono);
        let val_ns = (new_spec.it_value_sec as u128)
            .saturating_mul(1_000_000_000)
            .saturating_add(new_spec.it_value_nsec as u128);
        let int_ns = (new_spec.it_interval_sec as u128)
            .saturating_mul(1_000_000_000)
            .saturating_add(new_spec.it_interval_nsec as u128);
        if val_ns == 0 {
            st.expiry_mono_ns = None;
            st.interval_ns = 0;
        } else {
            let abstime = (flags & ferric_linux_abi::ipc::timerfd::TFD_TIMER_ABSTIME) != 0;
            let deadline = if abstime {
                match st.clock_id {
                    ClockId::Realtime | ClockId::RealtimeCoarse => {
                        let delta = val_ns.saturating_sub(now_real);
                        now_mono.saturating_add(delta)
                    }
                    _ => val_ns,
                }
            } else {
                now_mono.saturating_add(val_ns)
            };
            st.expiry_mono_ns = Some(deadline);
            st.interval_ns = int_ns;
            st.in_epoch = st.in_epoch.saturating_add(1);
        }
        prev
    };
    notify_object(id, EVENT_READ, token);
    Ok(old)
}

/// Reads the remaining time and interval of a `timerfd`.
pub fn timerfd_gettime(id: usize, token: &mut CleanLockToken) -> Result<ItimerSpec> {
    let obj = get_object(id, token)?;
    let IpcObject::TimerFd(ref tfd) = *obj else {
        return Err(Error::new(EINVAL));
    };
    let now_mono = time::monotonic(token);
    let st = tfd.lock(token.token());
    Ok(timerfd_remaining(&st, now_mono))
}

fn timerfd_remaining(st: &TimerFdState, now_mono: u128) -> ItimerSpec {
    let rem_ns = st
        .expiry_mono_ns
        .map_or(0, |exp| exp.saturating_sub(now_mono));
    ItimerSpec {
        it_interval_sec: (st.interval_ns / 1_000_000_000) as i64,
        it_interval_nsec: (st.interval_ns % 1_000_000_000) as i64,
        it_value_sec: (rem_ns / 1_000_000_000) as i64,
        it_value_nsec: (rem_ns % 1_000_000_000) as i64,
    }
}

/// Applies `fcntl(F_ADD_SEALS)` to a `memfd` handle.
pub fn memfd_add_seals(id: usize, seals: u32, token: &mut CleanLockToken) -> Result<()> {
    if (seals & !mf::F_SEAL_ALL) != 0 {
        return Err(Error::new(EINVAL));
    }
    let obj = get_object(id, token)?;
    let IpcObject::MemFd(ref mfd) = *obj else {
        return Err(Error::new(EINVAL));
    };
    let mut st = mfd.lock(token.token());
    if !st.allow_sealing || (st.seals & mf::F_SEAL_SEAL) != 0 {
        return Err(Error::new(EPERM));
    }
    if (seals & mf::F_SEAL_WRITE) != 0 && st.writable_map_pages.iter().any(|&c| c > 0) {
        return Err(Error::new(syscall::error::EBUSY));
    }
    st.seals |= seals;
    if (seals & mf::F_SEAL_EXEC) != 0 {
        st.noexec = true;
    }
    Ok(())
}

/// Queries `fcntl(F_GET_SEALS)` on a `memfd` handle.
pub fn memfd_get_seals(id: usize, token: &mut CleanLockToken) -> Result<u32> {
    let obj = get_object(id, token)?;
    let IpcObject::MemFd(ref mfd) = *obj else {
        return Err(Error::new(EINVAL));
    };
    Ok(mfd.lock(token.token()).seals)
}

/// Computes the current Linux `EPOLL*` readiness bitmask, optional next timer
/// deadline in monotonic ns, and directional `(in_epoch, out_epoch)` counters
/// (for `EPOLLET`) for a `LinuxIpc` handle.
pub fn poll_ipc_object(id: usize, token: &mut CleanLockToken) -> (u32, Option<u128>, u64, u64) {
    let Ok(obj) = get_object(id, token) else {
        return (ep::EPOLLERR, None, 0, 0);
    };
    match *obj {
        IpcObject::EventFd(ref efd) => {
            let st = efd.lock(token.token());
            let mut mask = 0u32;
            if st.counter > 0 {
                mask |= ep::EPOLLIN;
            }
            if st.counter < u64::MAX - 1 {
                mask |= ep::EPOLLOUT;
            }
            (mask, None, st.in_epoch, st.out_epoch)
        }
        IpcObject::TimerFd(ref tfd) => {
            let now = time::monotonic(token);
            let st = tfd.lock(token.token());
            match st.expiry_mono_ns {
                Some(exp) if now >= exp => (ep::EPOLLIN, None, st.in_epoch, 0),
                Some(exp) => (0, Some(exp), st.in_epoch, 0),
                None => (0, None, st.in_epoch, 0),
            }
        }
        IpcObject::SignalFd(ref sfd_m) => {
            let watch_mask = sfd_m.lock(token.token()).mask;
            let cur = context::current();
            let (priv_pend, shared) = {
                let g = cur.read(token.token());
                (g.linux.sigpending, g.linux.shared_pending.clone())
            };
            let shared_pend = shared.map_or(0, |q| q.read(token.token()).pending);
            let ready = if ((priv_pend | shared_pend) & watch_mask) != 0 {
                ep::EPOLLIN
            } else {
                0
            };
            (ready, None, SIGNAL_EVENT_EPOCH.load(Ordering::Acquire), 0)
        }
        IpcObject::MemFd(_) => (ep::EPOLLIN | ep::EPOLLOUT, None, 0, 0),
        IpcObject::Epoll(_) => (0, None, 0, 0),
        IpcObject::UnixSocket(ref sock_arc) => {
            let (
                listening,
                has_accept,
                has_recv,
                peer_closed,
                shut_rd,
                shut_wr,
                peer_opt,
                in_epoch,
                out_epoch,
            ) = {
                let st = sock_arc.state.lock(token.token());
                (
                    st.listening,
                    !st.accept_queue.is_empty(),
                    !st.recv_queue.is_empty(),
                    st.peer_closed,
                    st.shut_rd,
                    st.shut_wr,
                    st.peer.clone(),
                    st.in_epoch,
                    st.out_epoch,
                )
            };
            let mut mask = 0u32;
            if listening {
                if has_accept {
                    mask |= ep::EPOLLIN;
                }
                return (mask, None, in_epoch, out_epoch);
            }
            if has_recv || peer_closed || shut_rd {
                mask |= ep::EPOLLIN;
            }
            let peer_shut_rd = if let Some(ref peer) = peer_opt {
                let pst = peer.state.lock(token.token());
                if !shut_wr && !pst.shut_rd && pst.recv_bytes < UNIX_BUF_LIMIT {
                    mask |= ep::EPOLLOUT;
                }
                pst.shut_rd
            } else {
                if !shut_wr && !peer_closed {
                    mask |= ep::EPOLLOUT;
                }
                false
            };
            if peer_closed {
                mask |= ep::EPOLLRDHUP;
            }
            if peer_closed && peer_shut_rd {
                mask |= ep::EPOLLHUP;
            }
            (mask, None, in_epoch, out_epoch)
        }
    }
}

/// Checks that `id` is a valid, not-yet-bound `AF_UNIX` socket before creating
/// a filesystem entry for a pathname `bind(2)`.
pub fn check_unix_unbound(id: usize, token: &mut CleanLockToken) -> Result<()> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref sock_arc) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    if sock_arc.state.lock(token.token()).bound_addr.is_some() {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

/// Binds an `AF_UNIX` socket to `bind_key` (with display address `addr` and
/// optional pinned backing VFS socket inode description `bound_vfs_desc`).
pub fn unix_bind(
    id: usize,
    addr: UnixAddrKey,
    bind_key: UnixBindKey,
    bound_vfs_desc: Option<Arc<LockedFileDescription>>,
    token: &mut CleanLockToken,
) -> Result<()> {
    let obj = match get_object(id, token) {
        Ok(o) => o,
        Err(err) => {
            if let Some(d) = bound_vfs_desc {
                release_description(d, token);
            }
            return Err(err);
        }
    };
    let IpcObject::UnixSocket(ref sock_arc) = *obj else {
        if let Some(d) = bound_vfs_desc {
            release_description(d, token);
        }
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    {
        let st = sock_arc.state.lock(token.token());
        if st.bound_addr.is_some() {
            drop(st);
            if let Some(d) = bound_vfs_desc {
                release_description(d, token);
            }
            return Err(Error::new(EINVAL));
        }
    }
    {
        let mut table = UNIX_BINDINGS.write(token.token());
        if let Some(existing) = table.get(&bind_key)
            && existing.upgrade().is_some()
        {
            drop(table);
            if let Some(d) = bound_vfs_desc {
                release_description(d, token);
            }
            return Err(Error::new(syscall::error::EADDRINUSE));
        }
        table.insert(bind_key.clone(), Arc::downgrade(sock_arc));
    }
    let mut st = sock_arc.state.lock(token.token());
    st.bound_addr = Some(addr);
    st.bound_key = Some(bind_key);
    st.bound_vfs_desc = bound_vfs_desc;
    Ok(())
}

/// Marks a bound `AF_UNIX` stream/seqpacket socket as listening.
pub fn unix_listen(id: usize, backlog: i32, token: &mut CleanLockToken) -> Result<()> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref sock_arc) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    let mut st = sock_arc.state.lock(token.token());
    if st.sock_type == sock::SOCK_DGRAM {
        return Err(Error::new(EOPNOTSUPP));
    }
    if st.bound_addr.is_none() {
        return Err(Error::new(EINVAL));
    }
    st.listening = true;
    st.backlog = backlog.clamp(1, 128) as usize;
    Ok(())
}

/// Connects an `AF_UNIX` socket to a bound target `bind_key`.
pub fn unix_connect(
    id: usize,
    addr: UnixAddrKey,
    bind_key: UnixBindKey,
    token: &mut CleanLockToken,
) -> Result<()> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref client) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    let target = {
        let table = UNIX_BINDINGS.read(token.token());
        table
            .get(&bind_key)
            .and_then(Weak::upgrade)
            .ok_or(Error::new(ECONNREFUSED))?
    };
    let (client_type, client_cred) = {
        let cst = client.state.lock(token.token());
        if cst.listening {
            return Err(Error::new(EINVAL));
        }
        (cst.sock_type, cst.self_cred)
    };
    if client_type == sock::SOCK_DGRAM {
        let t_type = target.state.lock(token.token()).sock_type;
        if t_type != sock::SOCK_DGRAM {
            return Err(Error::new(syscall::error::EPROTOTYPE));
        }
        let mut cst = client.state.lock(token.token());
        cst.peer = Some(target);
        cst.peer_closed = false;
        return Ok(());
    }

    // Stream / Seqpacket handshake: create accepted server-side peer socket and
    // push it into the listener's accept queue.
    let (server_cred, listener_id) = {
        let lst = target.state.lock(token.token());
        if !lst.listening {
            return Err(Error::new(ECONNREFUSED));
        }
        if lst.sock_type != client_type {
            return Err(Error::new(syscall::error::EPROTOTYPE));
        }
        if lst.accept_queue.len() >= lst.backlog {
            return Err(Error::new(EAGAIN));
        }
        (lst.self_cred, target.id)
    };

    let server_id = next_id();
    let server_peer = Arc::new(UnixSocketInner {
        id: server_id,
        state: Mutex::new(UnixSockState {
            sock_type: client_type,
            bound_addr: Some(addr),
            bound_key: None,
            bound_vfs_desc: None,
            listening: false,
            backlog: 0,
            accept_queue: VecDeque::new(),
            peer: Some(Arc::clone(client)),
            recv_queue: VecDeque::new(),
            recv_bytes: 0,
            shut_rd: false,
            shut_wr: false,
            peer_closed: false,
            peer_cred: client_cred,
            self_cred: server_cred,
            in_epoch: 0,
            out_epoch: 0,
        }),
    });
    OBJECTS
        .write(token.token())
        .insert(server_id, Arc::new(IpcObject::UnixSocket(Arc::clone(&server_peer))));

    {
        let mut cst = client.state.lock(token.token());
        cst.peer = Some(Arc::clone(&server_peer));
        cst.peer_cred = server_cred;
        cst.peer_closed = false;
    }
    {
        let mut lst = target.state.lock(token.token());
        lst.accept_queue.push_back(server_peer);
        lst.in_epoch = lst.in_epoch.saturating_add(1);
    }
    notify_object(listener_id, EVENT_READ, token);
    notify_object(id, EVENT_WRITE, token);
    Ok(())
}

/// Accepts one pending connection from a listening `AF_UNIX` socket, returning
/// the new server-side object handle ID and optional peer address.
pub fn unix_accept(
    id: usize,
    nonblock: bool,
    token: &mut CleanLockToken,
) -> Result<(usize, Option<UnixAddrKey>)> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref listener) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    loop {
        let guard = listener.state.lock(token.token());
        let (mut st, mut subtoken) = guard.into_split();
        if !st.listening {
            return Err(Error::new(EINVAL));
        }
        if let Some(accepted) = st.accept_queue.pop_front() {
            let new_id = accepted.id;
            drop(st);
            let peer_opt = accepted.state.lock(token.token()).peer.clone();
            let peer_addr = peer_opt.and_then(|p| p.state.lock(token.token()).bound_addr.clone());
            return Ok((new_id, peer_addr));
        }
        if nonblock {
            return Err(Error::new(EAGAIN));
        }
        if !IPC_WAIT.wait(st, "unix_accept", &mut subtoken) {
            return Err(Error::new(EINTR));
        }
        if current_has_pending_linux_signal(None, token) {
            return Err(Error::new(EINTR));
        }
    }
}

/// Sends bytes and optional `SCM_RIGHTS` file descriptions over an `AF_UNIX` socket.
pub fn unix_send(
    id: usize,
    data: Vec<u8>,
    fds: Vec<Arc<LockedFileDescription>>,
    dest_key: Option<UnixBindKey>,
    nonblock: bool,
    token: &mut CleanLockToken,
) -> Result<usize> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref sock_arc) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    let (sock_type, sender_addr, shut_wr, peer_closed, peer_opt) = {
        let st = sock_arc.state.lock(token.token());
        (
            st.sock_type,
            st.bound_addr.clone(),
            st.shut_wr,
            st.peer_closed,
            st.peer.clone(),
        )
    };
    if shut_wr {
        return Err(Error::new(EPIPE));
    }
    let peer = if let Some(bind_key) = dest_key {
        if sock_type != sock::SOCK_DGRAM {
            return Err(Error::new(syscall::error::EISCONN));
        }
        UNIX_BINDINGS
            .read(token.token())
            .get(&bind_key)
            .and_then(Weak::upgrade)
            .ok_or(Error::new(ECONNREFUSED))?
    } else if let Some(p) = peer_opt {
        p
    } else if peer_closed {
        return Err(Error::new(EPIPE));
    } else {
        return Err(Error::new(ENOTCONN));
    };

    let data_len = data.len();
    let mut payload = Some((data, fds));
    loop {
        let guard = peer.state.lock(token.token());
        let (mut pst, mut subtoken) = guard.into_split();
        if pst.shut_rd {
            if let Some((_, dropped_fds)) = payload.take() {
                drop(pst);
                for d in dropped_fds {
                    release_description(d, token);
                }
            }
            return Err(Error::new(EPIPE));
        }
        if pst.recv_bytes.saturating_add(data_len) <= UNIX_BUF_LIMIT
            && pst.recv_queue.len() < UNIX_MSG_LIMIT
        {
            if let Some((msg_data, msg_fds)) = payload.take() {
                pst.recv_bytes = pst.recv_bytes.saturating_add(msg_data.len());
                pst.recv_queue.push_back(UnixMessage {
                    data: msg_data,
                    fds: msg_fds,
                    sender: sender_addr,
                });
                pst.in_epoch = pst.in_epoch.saturating_add(1);
            }
            let peer_id = peer.id;
            drop(pst);
            notify_object(peer_id, EVENT_READ, token);
            return Ok(data_len);
        }
        if nonblock {
            if let Some((_, dropped_fds)) = payload.take() {
                drop(pst);
                for d in dropped_fds {
                    release_description(d, token);
                }
            }
            return Err(Error::new(EAGAIN));
        }
        if !IPC_WAIT.wait(pst, "unix_send", &mut subtoken) {
            if let Some((_, dropped_fds)) = payload.take() {
                for d in dropped_fds {
                    release_description(d, token);
                }
            }
            return Err(Error::new(EINTR));
        }
        if current_has_pending_linux_signal(None, token) {
            if let Some((_, dropped_fds)) = payload.take() {
                for d in dropped_fds {
                    release_description(d, token);
                }
            }
            return Err(Error::new(EINTR));
        }
    }
}

/// Receives bytes and optional `SCM_RIGHTS` file descriptions from an `AF_UNIX`
/// socket. Returns `(bytes, fds, sender_addr, truncated)`.
pub fn unix_recv(
    id: usize,
    max_bytes: usize,
    peek: bool,
    nonblock: bool,
    token: &mut CleanLockToken,
) -> Result<(Vec<u8>, Vec<Arc<LockedFileDescription>>, Option<UnixAddrKey>, bool)> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref sock_arc) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    loop {
        let guard = sock_arc.state.lock(token.token());
        let (mut st, mut subtoken) = guard.into_split();
        let is_stream = st.sock_type == sock::SOCK_STREAM;
        if let Some(front) = st.recv_queue.front_mut() {
            if peek {
                let take = front.data.len().min(max_bytes);
                let out = front.data.get(..take).unwrap_or(&[]).to_vec();
                let trunc = !is_stream && front.data.len() > max_bytes;
                let sender = front.sender.clone();
                let fds = front.fds.clone();
                return Ok((out, fds, sender, trunc));
            }
            if !is_stream {
                let msg = st.recv_queue.pop_front().ok_or(Error::new(EAGAIN))?;
                st.recv_bytes = st.recv_bytes.saturating_sub(msg.data.len());
                let trunc = msg.data.len() > max_bytes;
                let out = if trunc {
                    msg.data.get(..max_bytes).unwrap_or(&[]).to_vec()
                } else {
                    msg.data
                };
                let peer_opt = st.peer.clone();
                drop(st);
                if let Some(peer) = peer_opt {
                    {
                        let mut pst = peer.state.lock(token.token());
                        pst.out_epoch = pst.out_epoch.saturating_add(1);
                    }
                    notify_object(peer.id, EVENT_WRITE, token);
                }
                return Ok((out, msg.fds, msg.sender, trunc));
            }

            // `SOCK_STREAM`: coalesce bytes until `max_bytes` is filled or
            // until the next queued message carries ancillary `SCM_RIGHTS` fds.
            let mut out = Vec::new();
            let mut fds = Vec::new();
            let mut sender = None;
            while out.len() < max_bytes {
                let Some(head) = st.recv_queue.front_mut() else {
                    break;
                };
                if !out.is_empty() && !head.fds.is_empty() {
                    break;
                }
                if sender.is_none() {
                    sender = head.sender.clone();
                }
                if fds.is_empty() && !head.fds.is_empty() {
                    fds = core::mem::take(&mut head.fds);
                }
                let rem = max_bytes.saturating_sub(out.len());
                if head.data.len() <= rem {
                    let msg = st.recv_queue.pop_front().ok_or(Error::new(EAGAIN))?;
                    st.recv_bytes = st.recv_bytes.saturating_sub(msg.data.len());
                    out.extend_from_slice(&msg.data);
                } else {
                    out.extend_from_slice(head.data.get(..rem).unwrap_or(&[]));
                    let _ = head.data.drain(..rem);
                    st.recv_bytes = st.recv_bytes.saturating_sub(rem);
                }
                if !fds.is_empty() {
                    break;
                }
            }
            let peer_opt = st.peer.clone();
            drop(st);
            if let Some(peer) = peer_opt {
                {
                    let mut pst = peer.state.lock(token.token());
                    pst.out_epoch = pst.out_epoch.saturating_add(1);
                }
                notify_object(peer.id, EVENT_WRITE, token);
            }
            return Ok((out, fds, sender, false));
        }

        if st.peer_closed || st.shut_rd {
            return Ok((Vec::new(), Vec::new(), None, false));
        }
        if st.sock_type != sock::SOCK_DGRAM && st.peer.is_none() {
            return Err(Error::new(ENOTCONN));
        }
        if nonblock {
            return Err(Error::new(EAGAIN));
        }
        if !IPC_WAIT.wait(st, "unix_recv", &mut subtoken) {
            return Err(Error::new(EINTR));
        }
        if current_has_pending_linux_signal(None, token) {
            return Err(Error::new(EINTR));
        }
    }
}

/// Shuts down reading and/or writing halves of an `AF_UNIX` socket.
pub fn unix_shutdown(id: usize, how: i32, token: &mut CleanLockToken) -> Result<()> {
    let obj = get_object(id, token)?;
    let IpcObject::UnixSocket(ref sock_arc) = *obj else {
        return Err(Error::new(syscall::error::ENOTSOCK));
    };
    let (sock_type, peer_opt) = {
        let mut st = sock_arc.state.lock(token.token());
        match how {
            sock::SHUT_RD => st.shut_rd = true,
            sock::SHUT_WR => st.shut_wr = true,
            sock::SHUT_RDWR => {
                st.shut_rd = true;
                st.shut_wr = true;
            }
            _ => return Err(Error::new(EINVAL)),
        }
        (st.sock_type, st.peer.clone())
    };
    if matches!(how, sock::SHUT_WR | sock::SHUT_RDWR)
        && let Some(peer) = peer_opt
    {
        {
            let mut pst = peer.state.lock(token.token());
            pst.peer_closed = true;
            pst.in_epoch = pst.in_epoch.saturating_add(1);
            // Linux reports an EPOLLOUT edge on peer `SHUT_WR` for stream and
            // sequenced-packet pairs, but not for datagram pairs (whose peer
            // remains writable without a state change on write-only shutdown).
            if how == sock::SHUT_RDWR || sock_type != sock::SOCK_DGRAM {
                pst.out_epoch = pst.out_epoch.saturating_add(1);
            }
        }
        notify_object(peer.id, EVENT_READ, token);
    }
    notify_object(id, EVENT_READ | EVENT_WRITE, token);
    Ok(())
}

/// Consumes one pending Linux signal matching `watch_mask` from the calling
/// thread or its thread-group `shared_pending`, returning `(signum, sender_pid)`.
fn dequeue_signalfd_signal(watch_mask: u64, token: &mut CleanLockToken) -> Option<(u32, u32)> {
    let cur = context::current();
    let shared_opt = {
        let mut g = cur.write(token.token());
        let avail = g.linux.sigpending & watch_mask;
        if avail != 0 {
            let bit_idx = avail.trailing_zeros();
            let signum = bit_idx.saturating_add(1);
            g.linux.sigpending &= !(1u64 << bit_idx);
            let sender = g
                .linux
                .sigpending_pid
                .get(bit_idx as usize)
                .copied()
                .unwrap_or(0);
            return Some((signum, sender as u32));
        }
        g.linux.shared_pending.clone()
    };
    if let Some(shared) = shared_opt {
        let mut qg = shared.write(token.token());
        let avail = qg.pending & watch_mask;
        if avail != 0 {
            let bit_idx = avail.trailing_zeros();
            let signum = bit_idx.saturating_add(1);
            qg.pending &= !(1u64 << bit_idx);
            let sender = qg.pending_pid.get(bit_idx as usize).copied().unwrap_or(0);
            return Some((signum, sender as u32));
        }
    }
    None
}

/// Kernel scheme serving `GlobalSchemes::LinuxIpc`.
pub struct LinuxIpcScheme;

impl KernelScheme for LinuxIpcScheme {
    fn kreadoff(
        &self,
        id: usize,
        buf: UserSliceWo,
        offset: u64,
        flags: u32,
        stored_flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let nonblock = ((flags | stored_flags) as usize & O_NONBLOCK) != 0;
        let obj = get_object(id, token)?;
        match *obj {
            IpcObject::EventFd(ref efd) => {
                if buf.len() < 8 {
                    return Err(Error::new(EINVAL));
                }
                loop {
                    let guard = efd.lock(token.token());
                    let (mut st, mut subtoken) = guard.into_split();
                    if st.counter > 0 {
                        let out = if st.semaphore {
                            st.counter = st.counter.saturating_sub(1);
                            1u64
                        } else {
                            let v = st.counter;
                            st.counter = 0;
                            v
                        };
                        st.out_epoch = st.out_epoch.saturating_add(1);
                        drop(st);
                        notify_object(id, EVENT_WRITE, token);
                        buf.copy_common_bytes_from_slice(&out.to_ne_bytes())?;
                        return Ok(8);
                    }
                    if nonblock {
                        return Err(Error::new(EAGAIN));
                    }
                    if !IPC_WAIT.wait(st, "eventfd_read", &mut subtoken) {
                        return Err(Error::new(EINTR));
                    }
                    if current_has_pending_linux_signal(None, token) {
                        return Err(Error::new(EINTR));
                    }
                }
            }
            IpcObject::TimerFd(ref tfd) => {
                if buf.len() < 8 {
                    return Err(Error::new(EINVAL));
                }
                loop {
                    let obs_gen = wait_generation(token);
                    let now = time::monotonic(token);
                    let wait_until = {
                        let mut st = tfd.lock(token.token());
                        match st.expiry_mono_ns {
                            None => None,
                            Some(exp) if now >= exp => {
                                let ticks = if st.interval_ns > 0 {
                                    let elapsed = now.saturating_sub(exp);
                                    let extra = elapsed / st.interval_ns;
                                    let count = extra.saturating_add(1);
                                    st.expiry_mono_ns =
                                        Some(exp.saturating_add(count.saturating_mul(st.interval_ns)));
                                    count as u64
                                } else {
                                    st.expiry_mono_ns = None;
                                    1u64
                                };
                                drop(st);
                                buf.copy_common_bytes_from_slice(&ticks.to_ne_bytes())?;
                                return Ok(8);
                            }
                            Some(exp) => Some(exp),
                        }
                    };
                    if nonblock {
                        return Err(Error::new(EAGAIN));
                    }
                    let _ = sleep_ipc_wait(obs_gen, wait_until, "timerfd_read", None, token)?;
                }
            }
            IpcObject::SignalFd(ref sfd_m) => {
                if buf.len() < sfd::SIGNALFD_SIGINFO_SIZE {
                    return Err(Error::new(EINVAL));
                }
                let watch_mask = sfd_m.lock(token.token()).mask;
                let uid = context::current().read(token.token()).euid;
                loop {
                    let obs_gen = wait_generation(token);
                    if let Some((signum, sender_pid)) = dequeue_signalfd_signal(watch_mask, token) {
                        let info = sfd::encode_siginfo(signum, sender_pid, uid);
                        buf.copy_common_bytes_from_slice(&info)?;
                        return Ok(sfd::SIGNALFD_SIGINFO_SIZE);
                    }
                    if nonblock {
                        return Err(Error::new(EAGAIN));
                    }
                    // Block on IPC_WAIT, ignoring signals watched by this signalfd
                    // when testing for EINTR interruption.
                    let cur_mask = context::current().read(token.token()).linux.sigmask;
                    let _ = sleep_ipc_wait(
                        obs_gen,
                        None,
                        "signalfd_read",
                        Some(cur_mask | watch_mask),
                        token,
                    )?;
                }
            }
            IpcObject::MemFd(ref mfd) => {
                let (size, frames) = {
                    let st = mfd.lock(token.token());
                    if offset >= st.size || buf.is_empty() {
                        return Ok(0);
                    }
                    let avail = st.size.saturating_sub(offset);
                    let to_read = (buf.len() as u64).min(avail) as usize;
                    let start_page = (offset as usize) / PAGE_SIZE;
                    let end_page = (offset as usize).saturating_add(to_read).div_ceil(PAGE_SIZE);
                    let slice = st
                        .frames
                        .get(start_page..end_page.min(st.frames.len()))
                        .unwrap_or(&[]);
                    (st.size, slice.to_vec())
                };
                let avail = size.saturating_sub(offset);
                let to_read = (buf.len() as u64).min(avail) as usize;
                let base_page = (offset as usize) / PAGE_SIZE;
                let mut done = 0usize;
                while done < to_read {
                    let pos = (offset as usize).saturating_add(done);
                    let page_idx = (pos / PAGE_SIZE).saturating_sub(base_page);
                    let page_off = pos % PAGE_SIZE;
                    let chunk = (PAGE_SIZE.saturating_sub(page_off)).min(to_read.saturating_sub(done));
                    let Some(frame_arc) = frames.get(page_idx) else {
                        break;
                    };
                    let frame_guard = frame_arc.lock(token.token());
                    let src = frame_guard
                        .bytes()
                        .get(page_off..page_off.saturating_add(chunk))
                        .ok_or(Error::new(EIO))?;
                    let dst = buf
                        .limit(done.saturating_add(chunk))
                        .and_then(|s| s.advance(done))
                        .ok_or(Error::new(EIO))?;
                    dst.copy_from_slice(src)?;
                    done = done.saturating_add(chunk);
                }
                Ok(done)
            }
            IpcObject::UnixSocket(_) => {
                let (data, fds, _, _) = unix_recv(id, buf.len(), false, nonblock, token)?;
                for d in fds {
                    release_description(d, token);
                }
                let n = data.len().min(buf.len());
                buf.copy_common_bytes_from_slice(data.get(..n).unwrap_or(&[]))?;
                Ok(n)
            }
            IpcObject::Epoll(_) => Err(Error::new(EINVAL)),
        }
    }

    fn read_kernel(
        &self,
        id: usize,
        buf: &mut [u8],
        offset: u64,
        _flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let obj = get_object(id, token)?;
        let IpcObject::MemFd(ref mfd) = *obj else {
            return Err(Error::new(EINVAL));
        };
        let (size, frames) = {
            let st = mfd.lock(token.token());
            if offset >= st.size || buf.is_empty() {
                return Ok(0);
            }
            let avail = st.size.saturating_sub(offset);
            let to_read = (buf.len() as u64).min(avail) as usize;
            let start_page = (offset as usize) / PAGE_SIZE;
            let end_page = (offset as usize).saturating_add(to_read).div_ceil(PAGE_SIZE);
            let slice = st
                .frames
                .get(start_page..end_page.min(st.frames.len()))
                .unwrap_or(&[]);
            (st.size, slice.to_vec())
        };
        let avail = size.saturating_sub(offset);
        let to_read = (buf.len() as u64).min(avail) as usize;
        let base_page = (offset as usize) / PAGE_SIZE;
        let mut done = 0usize;
        while done < to_read {
            let pos = (offset as usize).saturating_add(done);
            let page_idx = (pos / PAGE_SIZE).saturating_sub(base_page);
            let page_off = pos % PAGE_SIZE;
            let chunk = (PAGE_SIZE.saturating_sub(page_off)).min(to_read.saturating_sub(done));
            let Some(frame_arc) = frames.get(page_idx) else {
                break;
            };
            let frame_guard = frame_arc.lock(token.token());
            let src = frame_guard
                .bytes()
                .get(page_off..page_off.saturating_add(chunk))
                .ok_or(Error::new(EIO))?;
            let dst = buf
                .get_mut(done..done.saturating_add(chunk))
                .ok_or(Error::new(EIO))?;
            dst.copy_from_slice(src);
            done = done.saturating_add(chunk);
        }
        Ok(done)
    }

    fn kwriteoff(
        &self,
        id: usize,
        buf: UserSliceRo,
        offset: u64,
        flags: u32,
        stored_flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let nonblock = ((flags | stored_flags) as usize & O_NONBLOCK) != 0;
        let obj = get_object(id, token)?;
        match *obj {
            IpcObject::EventFd(ref efd) => {
                if buf.len() < 8 {
                    return Err(Error::new(EINVAL));
                }
                let mut raw = [0u8; 8];
                buf.copy_common_bytes_to_slice(&mut raw)?;
                let add = u64::from_ne_bytes(raw);
                if add == u64::MAX {
                    return Err(Error::new(EINVAL));
                }
                loop {
                    let guard = efd.lock(token.token());
                    let (mut st, mut subtoken) = guard.into_split();
                    if let Some(next) = st.counter.checked_add(add)
                        && next < u64::MAX
                    {
                        st.counter = next;
                        if add > 0 {
                            st.in_epoch = st.in_epoch.saturating_add(1);
                        }
                        drop(st);
                        notify_object(id, EVENT_READ, token);
                        return Ok(8);
                    }
                    if nonblock {
                        return Err(Error::new(EAGAIN));
                    }
                    if !IPC_WAIT.wait(st, "eventfd_write", &mut subtoken) {
                        return Err(Error::new(EINTR));
                    }
                    if current_has_pending_linux_signal(None, token) {
                        return Err(Error::new(EINTR));
                    }
                }
            }
            IpcObject::MemFd(ref mfd) => {
                let (mut st, mut subtoken) = mfd.lock(token.token()).into_split();
                if (st.seals & (mf::F_SEAL_WRITE | mf::F_SEAL_FUTURE_WRITE)) != 0 {
                    return Err(Error::new(EPERM));
                }
                let eff_offset = if ((flags | stored_flags) as usize & O_APPEND) != 0 {
                    st.size
                } else {
                    offset
                };
                let end = eff_offset
                    .checked_add(buf.len() as u64)
                    .ok_or(Error::new(ENOBUFS))?;
                if end > st.size && (st.seals & mf::F_SEAL_GROW) != 0 {
                    return Err(Error::new(EPERM));
                }
                if end > MEMFD_MAX_BYTES as u64 {
                    return Err(Error::new(ENOMEM));
                }
                let needed_pages = (end as usize).div_ceil(PAGE_SIZE);
                while st.frames.len() < needed_pages {
                    let frame = RaiiFrame::allocate().map_err(|_| Error::new(ENOMEM))?;
                    st.frames.push(Arc::new(Mutex::new(frame)));
                    st.all_map_pages.push(0);
                    st.writable_map_pages.push(0);
                }
                let mut done = 0usize;
                while done < buf.len() {
                    let pos = (eff_offset as usize).saturating_add(done);
                    let page_idx = pos / PAGE_SIZE;
                    let page_off = pos % PAGE_SIZE;
                    let chunk = (PAGE_SIZE.saturating_sub(page_off))
                        .min(buf.len().saturating_sub(done));
                    let frame_arc = st.frames.get(page_idx).ok_or(Error::new(EIO))?;
                    let mut frame_guard = frame_arc.lock(subtoken.token());
                    let dst = frame_guard
                        .bytes_mut()
                        .get_mut(page_off..page_off.saturating_add(chunk))
                        .ok_or(Error::new(EIO))?;
                    let src = buf
                        .limit(done.saturating_add(chunk))
                        .and_then(|s| s.advance(done))
                        .ok_or(Error::new(EIO))?;
                    src.copy_to_slice(dst)?;
                    done = done.saturating_add(chunk);
                }
                if end > st.size {
                    st.size = end;
                }
                Ok(done)
            }
            IpcObject::UnixSocket(_) => {
                let len = buf.len().min(UNIX_BUF_LIMIT);
                let mut data = alloc::vec![0u8; len];
                buf.copy_common_bytes_to_slice(&mut data)?;
                unix_send(id, data, Vec::new(), None, nonblock, token)
            }
            IpcObject::TimerFd(_) | IpcObject::SignalFd(_) | IpcObject::Epoll(_) => {
                Err(Error::new(EINVAL))
            }
        }
    }

    fn fsize(&self, id: usize, token: &mut CleanLockToken) -> Result<u64> {
        let obj = get_object(id, token)?;
        match *obj {
            IpcObject::MemFd(ref mfd) => Ok(mfd.lock(token.token()).size),
            _ => Ok(0),
        }
    }

    fn ftruncate_kernel(&self, id: usize, len: u64, token: &mut CleanLockToken) -> Result<()> {
        let len_usize = usize::try_from(len).map_err(|_| Error::new(ENOMEM))?;
        let obj = get_object(id, token)?;
        let IpcObject::MemFd(ref mfd) = *obj else {
            return Err(Error::new(EINVAL));
        };
        let (mut st, mut subtoken) = mfd.lock(token.token()).into_split();
        if len > st.size && (st.seals & mf::F_SEAL_GROW) != 0 {
            return Err(Error::new(EPERM));
        }
        if len < st.size && (st.seals & mf::F_SEAL_SHRINK) != 0 {
            return Err(Error::new(EPERM));
        }
        if len_usize > MEMFD_MAX_BYTES {
            return Err(Error::new(ENOMEM));
        }
        let needed_pages = len_usize.div_ceil(PAGE_SIZE);
        if needed_pages > st.frames.len() {
            while st.frames.len() < needed_pages {
                let frame = RaiiFrame::allocate().map_err(|_| Error::new(ENOMEM))?;
                st.frames.push(Arc::new(Mutex::new(frame)));
                st.all_map_pages.push(0);
                st.writable_map_pages.push(0);
            }
        } else {
            // Zero all truncated bytes in place first so any live `MAP_SHARED`
            // mappings immediately see zeroes and stay coherent if the memfd is
            // later grown again. Only free unmapped tail pages.
            let tail_off = len_usize % PAGE_SIZE;
            if tail_off != 0
                && let Some(last_arc) = st.frames.get(needed_pages.saturating_sub(1))
                && let mut last = last_arc.lock(subtoken.token())
                && let Some(tail) = last.bytes_mut().get_mut(tail_off..)
            {
                tail.fill(0);
            }
            for idx in needed_pages..st.frames.len() {
                if let Some(frame_arc) = st.frames.get(idx) {
                    frame_arc.lock(subtoken.token()).bytes_mut().fill(0);
                }
            }
            while st.frames.len() > needed_pages
                && st.all_map_pages.last().copied().unwrap_or(0) == 0
            {
                st.frames.pop();
                st.all_map_pages.pop();
                st.writable_map_pages.pop();
            }
        }
        st.size = len;
        Ok(())
    }

    fn kfmap(
        &self,
        id: usize,
        addr_space: &Arc<AddrSpaceWrapper>,
        map: &Map,
        _consume: bool,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let obj = get_object(id, token)?;
        let IpcObject::MemFd(ref mfd) = *obj else {
            return Err(Error::new(syscall::error::ENODEV));
        };
        if map.size == 0 || map.offset % PAGE_SIZE != 0 {
            return Err(Error::new(EINVAL));
        }
        let is_shared = map.flags.contains(MapFlags::MAP_SHARED);
        let is_write = map.flags.contains(MapFlags::PROT_WRITE);
        let is_exec = map.flags.contains(MapFlags::PROT_EXEC);

        // Enforce `MFD_NOEXEC_SEAL` / `F_SEAL_EXEC` BEFORE deferring `MAP_PRIVATE`
        // so executable mappings are rejected for both `MAP_SHARED` and `MAP_PRIVATE`.
        if is_exec && mfd.lock(token.token()).noexec {
            return Err(Error::new(EPERM));
        }
        if !is_shared {
            // Defer `MAP_PRIVATE` to `linux_mmap`'s private anonymous-copy path
            // (which reads via `read_kernel`) so writes and `fork` COW stay
            // isolated from the backing memfd.
            return Err(Error::new(EOPNOTSUPP));
        }
        let page_count = map.size.div_ceil(PAGE_SIZE);
        let start_page = map.offset / PAGE_SIZE;
        let end_page = start_page
            .checked_add(page_count)
            .ok_or(Error::new(ENOMEM))?;

        let desc = {
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut subtoken) = current.token_split();
            let mut files = context.files.read(subtoken.token());
            let (files, mut subtoken) = files.token_split();
            files
                .find_by_scheme(GlobalSchemes::LinuxIpc.scheme_id(), id, &mut subtoken)?
                .description
        };

        // Reserve per-page shared/writable mapping counts and clone `Arc` guards
        // under `mfd` so concurrent `ftruncate` or `F_SEAL_WRITE` cannot race.
        let (held_frames, frames): (Vec<Arc<Mutex<L2, RaiiFrame>>>, Vec<Frame>) = {
            let (mut st, mut subtoken) = mfd.lock(token.token()).into_split();
            if is_write && (st.seals & (mf::F_SEAL_WRITE | mf::F_SEAL_FUTURE_WRITE)) != 0 {
                drop(st);
                release_description(desc, token);
                return Err(Error::new(EPERM));
            }
            if end_page.saturating_mul(PAGE_SIZE) > MEMFD_MAX_BYTES {
                drop(st);
                release_description(desc, token);
                return Err(Error::new(ENOMEM));
            }
            while st.frames.len() < end_page {
                let frame = match RaiiFrame::allocate() {
                    Ok(f) => f,
                    Err(_) => {
                        drop(st);
                        release_description(desc, token);
                        return Err(Error::new(ENOMEM));
                    }
                };
                st.frames.push(Arc::new(Mutex::new(frame)));
                st.all_map_pages.push(0);
                st.writable_map_pages.push(0);
            }
            for p in start_page..end_page {
                if let Some(c) = st.all_map_pages.get_mut(p) {
                    *c = c.saturating_add(1);
                }
                if is_write && let Some(c) = st.writable_map_pages.get_mut(p) {
                    *c = c.saturating_add(1);
                }
            }
            let slice = st.frames.get(start_page..end_page).ok_or(Error::new(ENOMEM))?;
            let held: Vec<Arc<Mutex<L2, RaiiFrame>>> = slice.to_vec();
            let raw: Vec<Frame> = held
                .iter()
                .map(|f| f.lock(subtoken.token()).get())
                .collect();
            (held, raw)
        };

        let count = NonZeroUsize::new(frames.len()).ok_or(Error::new(EINVAL))?;
        let fixed = map.flags.contains(MapFlags::MAP_FIXED)
            || map.flags.contains(MapFlags::MAP_FIXED_NOREPLACE);
        let requested_page = if map.address != 0 || fixed {
            Some(Page::containing_address(VirtualAddress::new(map.address)))
        } else {
            None
        };
        let file_ref = GrantFileRef {
            description: desc,
            base_offset: map.offset,
        };

        let mut notify_files = UnmapVec::new();
        let mmap_res = {
            let mut lock_token = token.token();
            let mut guard = addr_space.acquire_write(lock_token.downgrade());
            guard
                .mmap(
                    addr_space,
                    requested_page,
                    count,
                    map.flags,
                    Some(&mut notify_files),
                    |base, flags, mapper, flusher| {
                        Grant::allocated_shared_with_file_ref(
                            &frames, base, flags, file_ref, mapper, flusher,
                        )
                    },
                )
                .map(|base| {
                    let pages = guard
                        .grants
                        .contains(base)
                        .map_or(0, |(_, info)| info.page_count());
                    PageSpan::new(base, pages)
                })
        };
        drop(held_frames);
        handle_notify_files(notify_files, token);
        match mmap_res {
            Ok(span) if span.count == frames.len() => Ok(span.base.start_address().data()),
            Ok(span) => {
                // Partial mapping installed: `addr_space.munmap` triggers `kfunmap`
                // for the mapped prefix; release the remaining unmapped tail counts.
                let mapped_pages = span.count;
                let notify = addr_space.munmap(span, false, token)?;
                handle_notify_files(notify, token);
                if mapped_pages < page_count {
                    let mut st = mfd.lock(token.token());
                    for p in start_page.saturating_add(mapped_pages)..end_page {
                        if let Some(c) = st.all_map_pages.get_mut(p) {
                            *c = c.saturating_sub(1);
                        }
                        if is_write && let Some(c) = st.writable_map_pages.get_mut(p) {
                            *c = c.saturating_sub(1);
                        }
                    }
                }
                Err(Error::new(ENOMEM))
            }
            Err(err) => {
                // Mapping rejected before grant installation (e.g. MAP_FIXED_NOREPLACE):
                // roll back our per-page mapping reservations.
                let mut st = mfd.lock(token.token());
                for p in start_page..end_page {
                    if let Some(c) = st.all_map_pages.get_mut(p) {
                        *c = c.saturating_sub(1);
                    }
                    if is_write && let Some(c) = st.writable_map_pages.get_mut(p) {
                        *c = c.saturating_sub(1);
                    }
                }
                let needed_pages = (st.size as usize).div_ceil(PAGE_SIZE);
                while st.frames.len() > needed_pages
                    && st.all_map_pages.last().copied().unwrap_or(0) == 0
                {
                    st.frames.pop();
                    st.all_map_pages.pop();
                    st.writable_map_pages.pop();
                }
                Err(err)
            }
        }
    }

    fn kfunmap(
        &self,
        id: usize,
        offset: usize,
        size: usize,
        flags: MunmapFlags,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        let Ok(obj) = get_object(id, token) else {
            return Ok(());
        };
        let IpcObject::MemFd(ref mfd) = *obj else {
            return Ok(());
        };
        if size == 0 {
            return Ok(());
        }
        let start_page = offset / PAGE_SIZE;
        let page_count = size.div_ceil(PAGE_SIZE);
        let end_page = start_page.saturating_add(page_count);
        let was_writable = flags.contains(MunmapFlags::NEEDS_SYNC);
        let mut st = mfd.lock(token.token());
        let cap = st.all_map_pages.len();
        for p in start_page..end_page.min(cap) {
            if let Some(c) = st.all_map_pages.get_mut(p) {
                *c = c.saturating_sub(1);
            }
            if was_writable && let Some(c) = st.writable_map_pages.get_mut(p) {
                *c = c.saturating_sub(1);
            }
        }
        let needed_pages = (st.size as usize).div_ceil(PAGE_SIZE);
        while st.frames.len() > needed_pages
            && st.all_map_pages.last().copied().unwrap_or(0) == 0
        {
            st.frames.pop();
            st.all_map_pages.pop();
            st.writable_map_pages.pop();
        }
        Ok(())
    }

    fn fstat_kernel(&self, id: usize, token: &mut CleanLockToken) -> Result<crate::scheme::KernelStat> {
        let obj = get_object(id, token)?;
        let (mode, size) = match *obj {
            IpcObject::MemFd(ref mfd) => (MODE_FILE | 0o666, mfd.lock(token.token()).size),
            IpcObject::UnixSocket(_) => (MODE_SOCK | 0o666, 0),
            IpcObject::EventFd(_)
            | IpcObject::TimerFd(_)
            | IpcObject::SignalFd(_)
            | IpcObject::Epoll(_) => (MODE_FIFO | 0o600, 0),
        };
        Ok(crate::scheme::KernelStat::plain(Stat {
            st_dev: GlobalSchemes::LinuxIpc.scheme_id().get() as u64,
            st_ino: id as u64,
            st_mode: mode,
            st_nlink: 1,
            st_size: size,
            st_blksize: PAGE_SIZE as u32,
            ..Default::default()
        }))
    }

    fn fpath_kernel(&self, id: usize, buf: &mut [u8], token: &mut CleanLockToken) -> Result<usize> {
        let obj = get_object(id, token)?;
        let label = match *obj {
            IpcObject::EventFd(_) => String::from("anon_inode:[eventfd]"),
            IpcObject::TimerFd(_) => String::from("anon_inode:[timerfd]"),
            IpcObject::SignalFd(_) => String::from("anon_inode:[signalfd]"),
            IpcObject::Epoll(_) => String::from("anon_inode:[eventpoll]"),
            IpcObject::MemFd(ref mfd) => format!("/memfd:{}", mfd.lock(token.token()).name),
            IpcObject::UnixSocket(_) => format!("socket:[{id}]"),
        };
        let bytes = label.as_bytes();
        let n = bytes.len().min(buf.len());
        if let Some(dst) = buf.get_mut(..n)
            && let Some(src) = bytes.get(..n)
        {
            dst.copy_from_slice(src);
        }
        Ok(n)
    }

    fn fevent(
        &self,
        id: usize,
        flags: EventFlags,
        token: &mut CleanLockToken,
    ) -> Result<EventFlags> {
        let (mask, _, _, _) = poll_ipc_object(id, token);
        let mut out = EventFlags::empty();
        if flags.contains(EVENT_READ) && (mask & (ep::EPOLLIN | ep::EPOLLHUP | ep::EPOLLERR)) != 0 {
            out |= EVENT_READ;
        }
        if flags.contains(EVENT_WRITE) && (mask & ep::EPOLLOUT) != 0 {
            out |= EVENT_WRITE;
        }
        Ok(out)
    }

    fn close(&self, id: usize, token: &mut CleanLockToken) -> Result<()> {
        let removed = OBJECTS.write(token.token()).remove(&id);
        let Some(obj) = removed else {
            return Ok(());
        };
        if let IpcObject::Epoll(ref ep_m) = *obj {
            let (mut st, mut subtoken) = ep_m.lock(token.token()).into_split();
            for interest in st.interests.values() {
                if let Some((s, n)) = interest.scheme_key {
                    unregister_scheme_watch(s, n, subtoken.token());
                }
            }
            st.interests.clear();
        }
        if let IpcObject::UnixSocket(ref sock_arc) = *obj {
            let (bound_key, bound_vfs_desc, peer_opt, queued_fds, accepted_ids) = {
                let mut st = sock_arc.state.lock(token.token());
                // Mark this endpoint unable to receive or send BEFORE draining
                // so any concurrent writer holding `peer` gets `EPIPE`.
                st.shut_rd = true;
                st.shut_wr = true;
                let _ = st.bound_addr.take();
                let bkey = st.bound_key.take();
                let vfs_desc = st.bound_vfs_desc.take();
                let peer = st.peer.take();
                let mut fds = Vec::new();
                while let Some(msg) = st.recv_queue.pop_front() {
                    fds.extend(msg.fds);
                }
                st.recv_bytes = 0;
                let mut acc_ids = Vec::new();
                while let Some(acc) = st.accept_queue.pop_front() {
                    acc_ids.push(acc.id);
                }
                (bkey, vfs_desc, peer, fds, acc_ids)
            };
            if let Some(bkey) = bound_key {
                let mut table = UNIX_BINDINGS.write(token.token());
                if let Some(entry) = table.get(&bkey)
                    && entry.upgrade().is_none_or(|a| Arc::ptr_eq(&a, sock_arc))
                {
                    table.remove(&bkey);
                }
            }
            // Release the pinned backing VFS socket inode ONLY AFTER removing
            // `bkey` from `UNIX_BINDINGS`, preventing inode-number recycling
            // races while the binding is still registered.
            if let Some(vfs_desc) = bound_vfs_desc {
                release_description(vfs_desc, token);
            }
            if let Some(peer) = peer_opt {
                {
                    let mut pst = peer.state.lock(token.token());
                    pst.peer_closed = true;
                    pst.in_epoch = pst.in_epoch.saturating_add(1);
                    pst.out_epoch = pst.out_epoch.saturating_add(1);
                }
                notify_object(peer.id, EVENT_READ | EVENT_WRITE, token);
            }
            for d in queued_fds {
                release_description(d, token);
            }
            for acc_id in accepted_ids {
                let _ = self.close(acc_id, token);
            }
        }
        event::unregister_file(GlobalSchemes::LinuxIpc.scheme_id(), id, token);
        notify_any_event_clean(token);
        Ok(())
    }
}
