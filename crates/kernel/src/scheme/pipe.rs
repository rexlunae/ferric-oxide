use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use syscall::{data::GlobalSchemes, CallFlags};

use hashbrown::{hash_map::DefaultHashBuilder, HashMap};

use crate::{
    context::{
        context::bulk_insert_fds,
        file::{InternalFlags, LockedFileDescription},
    },
    event,
    sync::{CleanLockToken, Mutex, RwLock, WaitCondition, L1},
    syscall::{
        data::Stat,
        error::{Error, Result, EAGAIN, EBADF, EINTR, EINVAL, ENOENT, EPIPE},
        flag::{EventFlags, EVENT_READ, EVENT_WRITE, MODE_FIFO, O_NONBLOCK},
        usercopy::{UserSliceRo, UserSliceRw, UserSliceWo},
    },
};

use super::{CallerCtx, KernelScheme, OpenResult, SchemeExt, StrOrBytes};

// TODO: Preallocate a number of scheme IDs, since there can only be *one* root namespace, and
// therefore only *one* pipe scheme.
static PIPE_NEXT_ID: AtomicUsize = AtomicUsize::new(0);

enum Handle {
    Pipe(Arc<Pipe>),
    SchemeRoot,
}

// TODO: SLOB?
static PIPES: RwLock<L1, HashMap<usize, Handle>> =
    RwLock::new(HashMap::with_hasher(DefaultHashBuilder::new()));

const MAX_QUEUE_SIZE: usize = 65536;

// In almost all places where Rust (and LLVM) uses pointers, they are limited to nonnegative isize,
// so this is fine.
const WRITE_NOT_READ_BIT: usize = 1;

fn from_raw_id(id: usize) -> (bool, usize) {
    (id & WRITE_NOT_READ_BIT != 0, id & !WRITE_NOT_READ_BIT)
}

pub fn pipe(token: &mut CleanLockToken) -> Result<(usize, usize)> {
    create_pipe(false, token)
}

/// Creates a pipe whose writer endpoint is already claimed by the caller (e.g.
/// Linux `pipe`/`pipe2`), preventing a subsequent native `dup(read_fd, "write")`
/// from creating an independent second writer.
#[cfg(feature = "linux_abi")]
pub fn pipe_pair(token: &mut CleanLockToken) -> Result<(usize, usize)> {
    create_pipe(true, token)
}

/// Creates a fresh handle reference to an existing pipe endpoint (for
/// reopening pipes via `/proc/self/fd/<n>` with independent open file flags).
#[cfg(feature = "linux_abi")]
pub fn reopen_end(id: usize, token: &mut CleanLockToken) -> Result<usize> {
    let (is_write_not_read, key) = from_raw_id(id);
    let pipe = PipeScheme::get_pipe(key, token)?;
    let _queue = pipe.queue.lock(token.token());
    if is_write_not_read {
        if !pipe.writer_is_alive.load(Ordering::SeqCst) {
            return Err(Error::new(EBADF));
        }
        pipe.writer_refs.fetch_add(1, Ordering::SeqCst);
    } else {
        if !pipe.reader_is_alive.load(Ordering::SeqCst) {
            return Err(Error::new(EBADF));
        }
        pipe.reader_refs.fetch_add(1, Ordering::SeqCst);
    }
    Ok(id)
}

fn create_pipe(writer_claimed: bool, token: &mut CleanLockToken) -> Result<(usize, usize)> {
    // Bit 0 is used for WRITE_NOT_READ_BIT
    let id = PIPE_NEXT_ID.fetch_add(2, Ordering::Relaxed);

    PIPES.write(token.token()).insert(
        id,
        Handle::Pipe(Arc::new(Pipe {
            queue: Mutex::new(VecDeque::new()),
            read_condition: WaitCondition::new(),
            write_condition: WaitCondition::new(),
            writer_is_alive: AtomicBool::new(true),
            reader_is_alive: AtomicBool::new(true),
            reader_refs: AtomicUsize::new(1),
            writer_refs: AtomicUsize::new(1),
            has_run_dup: AtomicBool::new(writer_claimed),
            fd_queue: Mutex::new(VecDeque::new()),
        })),
    );

    Ok((id, id | WRITE_NOT_READ_BIT))
}

pub fn get_pipe_stat(token: &mut CleanLockToken) -> usize {
    PIPES.read(token.token()).len()
}

/// Atomic vectored write onto a kernel pipe for Linux `writev(2)`.
///
/// Follows Linux `pipe(7)` / POSIX semantics under the pipe queue lock:
/// - Writes totaling at most `PIPE_BUF` (4096 bytes) are enqueued atomically:
///   nonblocking calls return `EAGAIN` without writing when the full vector
///   does not fit, and blocking calls wait for room rather than writing a
///   partial prefix.
/// - Larger writes make partial progress immediately in nonblocking mode, and
///   in blocking mode continue across queue waits until all bytes are enqueued
///   (notifying readers after each batch) or interrupted/faulted.
#[cfg(feature = "linux_abi")]
pub fn write_vectored(
    id: usize,
    slices: &[UserSliceRo],
    total_req: usize,
    fcntl_flags: u32,
    token: &mut CleanLockToken,
) -> Result<usize> {
    let (is_write_not_read, key) = from_raw_id(id);
    if !is_write_not_read {
        return Err(Error::new(EBADF));
    }
    let pipe = PipeScheme::get_pipe(key, token)?;

    const PIPE_BUF: usize = 4096;
    const TMPBUF_SIZE: usize = 512;

    let nonblock = fcntl_flags & O_NONBLOCK as u32 != 0;
    let mut slice_idx = 0usize;
    let mut slice_off = 0usize;
    let mut total_written = 0usize;

    loop {
        let vec = pipe.queue.lock(token.token());
        let (mut vec, mut token) = vec.into_split();

        if !pipe.reader_is_alive.load(Ordering::Relaxed) {
            return if total_written > 0 {
                Ok(total_written)
            } else {
                Err(Error::new(EPIPE))
            };
        }
        if total_req == 0 {
            return Ok(0);
        }

        let bytes_left = MAX_QUEUE_SIZE.saturating_sub(vec.len());
        if total_req <= PIPE_BUF && bytes_left < total_req {
            if nonblock {
                return Err(Error::new(EAGAIN));
            }
            if !pipe
                .write_condition
                .wait(vec, "PipeWrite::writev", &mut token)
            {
                return Err(Error::new(EINTR));
            }
            continue;
        }

        let mut remaining = core::cmp::min(bytes_left, total_req.saturating_sub(total_written));
        let mut tmp_buf = [0_u8; TMPBUF_SIZE];
        let mut batch_written = 0usize;
        let mut fault_err: Option<Error> = None;

        'outer: while remaining > 0 {
            let Some(slice) = slices.get(slice_idx) else {
                break;
            };
            let avail = slice.len().saturating_sub(slice_off);
            if avail == 0 {
                slice_idx = slice_idx.saturating_add(1);
                slice_off = 0;
                continue;
            }
            let take = core::cmp::min(remaining, avail);
            let Some(sub) = slice.advance(slice_off).and_then(|s| s.limit(take)) else {
                break;
            };
            for chunk in sub.in_variable_chunks(TMPBUF_SIZE) {
                let chunk_byte_count = match chunk.copy_common_bytes_to_slice(&mut tmp_buf) {
                    Ok(c) => c,
                    Err(error) => {
                        fault_err = Some(error);
                        break 'outer;
                    }
                };
                if let Some(bytes) = tmp_buf.get(..chunk_byte_count) {
                    vec.extend(bytes);
                }
                slice_off = slice_off.saturating_add(chunk_byte_count);
                batch_written = batch_written.saturating_add(chunk_byte_count);
                total_written = total_written.saturating_add(chunk_byte_count);
                remaining = remaining.saturating_sub(chunk_byte_count);
            }
            if slice_off >= slice.len() {
                slice_idx = slice_idx.saturating_add(1);
                slice_off = 0;
            }
        }

        if batch_written > 0 {
            event::trigger_locked(
                GlobalSchemes::Pipe.scheme_id(),
                key,
                EVENT_READ,
                token.token(),
            );
            pipe.read_condition.notify_locked(token.token());
        }

        if let Some(error) = fault_err {
            return if total_written > 0 {
                Ok(total_written)
            } else {
                Err(error)
            };
        }

        if total_written >= total_req {
            return Ok(total_written);
        }
        if nonblock {
            return if total_written > 0 {
                Ok(total_written)
            } else {
                Err(Error::new(EAGAIN))
            };
        }
        if !pipe
            .write_condition
            .wait(vec, "PipeWrite::writev", &mut token)
        {
            return if total_written > 0 {
                Ok(total_written)
            } else {
                Err(Error::new(EINTR))
            };
        }
    }
}

pub struct PipeScheme;

impl PipeScheme {
    fn get_pipe(key: usize, token: &mut CleanLockToken) -> Result<Arc<Pipe>> {
        PIPES
            .read(token.token())
            .get(&key)
            .and_then(|handle| match handle {
                Handle::Pipe(pipe) => Some(Arc::clone(pipe)),
                _ => None,
            })
            .ok_or(Error::new(EBADF))
    }
}

impl KernelScheme for PipeScheme {
    fn scheme_root(&self, token: &mut CleanLockToken) -> Result<usize> {
        let id = PIPE_NEXT_ID.fetch_add(2, Ordering::Relaxed);
        PIPES.write(token.token()).insert(id, Handle::SchemeRoot);
        Ok(id)
    }
    fn fevent(
        &self,
        id: usize,
        flags: EventFlags,
        token: &mut CleanLockToken,
    ) -> Result<EventFlags> {
        let (is_writer_not_reader, key) = from_raw_id(id);
        let pipe = Self::get_pipe(key, token)?;

        let mut ready = EventFlags::empty();

        if is_writer_not_reader
            && flags.contains(EVENT_WRITE)
            && (pipe.queue.lock(token.token()).len() < MAX_QUEUE_SIZE
                || !pipe.reader_is_alive.load(Ordering::Acquire))
        {
            ready |= EventFlags::EVENT_WRITE;
        }
        if !is_writer_not_reader
            && flags.contains(EVENT_READ)
            && (!pipe.queue.lock(token.token()).is_empty()
                || !pipe.writer_is_alive.load(Ordering::Acquire))
        {
            ready |= EventFlags::EVENT_READ;
        }

        Ok(ready)
    }

    fn close(&self, id: usize, token: &mut CleanLockToken) -> Result<()> {
        let (is_write_not_read, key) = from_raw_id(id);

        let pipe = Self::get_pipe(key, token)?;
        let scheme_id = GlobalSchemes::Pipe.scheme_id();

        // Update endpoint liveness and notify waiters under `pipe.queue` so a
        // reader or writer checking liveness under `pipe.queue` cannot miss the
        // close wakeup before registering on its WaitCondition.
        let can_remove = {
            let queue = pipe.queue.lock(token.token());
            let (_queue, mut subtoken) = queue.into_split();
            if is_write_not_read {
                let prev = pipe.writer_refs.fetch_sub(1, Ordering::SeqCst);
                if prev <= 1 {
                    pipe.writer_is_alive.store(false, Ordering::SeqCst);
                    event::trigger_locked(scheme_id, key, EVENT_READ, subtoken.token());
                    pipe.read_condition.notify_locked(subtoken.token());
                    !pipe.reader_is_alive.load(Ordering::SeqCst)
                } else {
                    false
                }
            } else {
                let prev = pipe.reader_refs.fetch_sub(1, Ordering::SeqCst);
                if prev <= 1 {
                    pipe.reader_is_alive.store(false, Ordering::SeqCst);
                    event::trigger_locked(
                        scheme_id,
                        key | WRITE_NOT_READ_BIT,
                        EVENT_WRITE,
                        subtoken.token(),
                    );
                    pipe.write_condition.notify_locked(subtoken.token());
                    !pipe.writer_is_alive.load(Ordering::SeqCst)
                } else {
                    false
                }
            }
        };

        if can_remove {
            let handle = PIPES.write(token.token()).remove(&key);
            if let Some(Handle::Pipe(pipe)) = handle
                && let Some(pipe) = Arc::into_inner(pipe)
            {
                {
                    pipe.read_condition.into_drop(token);
                }
                {
                    pipe.write_condition.into_drop(token);
                }
            }
        }

        if let Some(pipe) = Arc::into_inner(pipe) {
            {
                pipe.read_condition.into_drop(token);
            }
            {
                pipe.write_condition.into_drop(token);
            }
        }

        Ok(())
    }

    fn kdup(
        &self,
        old_id: usize,
        user_buf: UserSliceRo,
        _ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<OpenResult> {
        let (is_writer_not_reader, key) = from_raw_id(old_id);

        if is_writer_not_reader {
            return Err(Error::new(EBADF));
        }

        let mut buf = [0_u8; 5];

        if user_buf.copy_common_bytes_to_slice(&mut buf)? < 5 || buf != *b"write" {
            return Err(Error::new(EINVAL));
        }

        let pipe = Self::get_pipe(key, token)?;

        if pipe.has_run_dup.swap(true, Ordering::SeqCst) {
            return Err(Error::new(EBADF));
        }

        Ok(OpenResult::SchemeLocal(
            key | WRITE_NOT_READ_BIT,
            InternalFlags::empty(),
        ))
    }
    fn kopenat(
        &self,
        id: usize,
        user_buf: StrOrBytes,
        _flags: usize,
        _fcntl_flags: u32,
        _ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<OpenResult> {
        let (_, key) = from_raw_id(id);

        {
            let guard = PIPES.read(token.token());
            if let Some(Handle::SchemeRoot) = guard.get(&key) {
            } else if let Some(Handle::Pipe(pipe_arc)) = guard.get(&key) {
                let pipe = Arc::clone(pipe_arc);
                drop(guard);

                if user_buf.as_bytes() != b"write" {
                    return Err(Error::new(EINVAL));
                }

                if pipe.has_run_dup.swap(true, Ordering::SeqCst) {
                    return Err(Error::new(EBADF));
                }

                return Ok(OpenResult::SchemeLocal(
                    key | WRITE_NOT_READ_BIT,
                    InternalFlags::empty(),
                ));
            } else {
                return Err(Error::new(EBADF));
            }
        }

        let path = user_buf.as_str().or(Err(Error::new(EINVAL)))?;
        match path.trim_start_matches('/') {
            "" => (),
            "scheme-root" => {
                let id = PIPE_NEXT_ID.fetch_add(2, Ordering::Relaxed);
                PIPES.write(token.token()).insert(id, Handle::SchemeRoot);
                return Ok(OpenResult::SchemeLocal(id, InternalFlags::empty()));
            }
            _ => return Err(Error::new(ENOENT)),
        };

        let (read_id, _) = pipe(token)?;

        Ok(OpenResult::SchemeLocal(read_id, InternalFlags::empty()))
    }

    fn kread(
        &self,
        id: usize,
        user_buf: UserSliceWo,
        fcntl_flags: u32,
        _stored_flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let (is_write_not_read, key) = from_raw_id(id);

        if is_write_not_read {
            return Err(Error::new(EBADF));
        }
        let pipe = Self::get_pipe(key, token)?;

        loop {
            let vec = pipe.queue.lock(token.token());
            let (mut vec, mut token) = vec.into_split();

            let (s1, s2) = vec.as_slices();
            let s1_count = core::cmp::min(user_buf.len(), s1.len());

            let (s1_dst, s2_buf) = user_buf
                .split_at(s1_count)
                .expect("s1_count <= user_buf.len()");
            s1_dst.copy_from_slice(&s1[..s1_count])?;

            let s2_count = core::cmp::min(s2_buf.len(), s2.len());
            s2_buf
                .limit(s2_count)
                .expect("s2_count <= s2_buf.len()")
                .copy_from_slice(&s2[..s2_count])?;

            let bytes_read = s1_count + s2_count;
            let _ = vec.drain(..bytes_read);

            if bytes_read > 0 {
                event::trigger_locked(
                    GlobalSchemes::Pipe.scheme_id(),
                    key | WRITE_NOT_READ_BIT,
                    EVENT_WRITE,
                    token.token(),
                );
                pipe.write_condition.notify_locked(token.token());

                return Ok(bytes_read);
            } else if user_buf.is_empty() {
                return Ok(0);
            }

            if !pipe.writer_is_alive.load(Ordering::SeqCst) {
                return Ok(0);
            } else if fcntl_flags & O_NONBLOCK as u32 != 0 {
                return Err(Error::new(EAGAIN));
            } else if !pipe.read_condition.wait(vec, "PipeRead::read", &mut token) {
                return Err(Error::new(EINTR));
            }
        }
    }
    fn kwrite(
        &self,
        id: usize,
        user_buf: UserSliceRo,
        fcntl_flags: u32,
        _stored_flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let (is_write_not_read, key) = from_raw_id(id);

        if !is_write_not_read {
            return Err(Error::new(EBADF));
        }
        let pipe = Self::get_pipe(key, token)?;

        loop {
            let vec = pipe.queue.lock(token.token());
            let (mut vec, mut token) = vec.into_split();

            if !pipe.reader_is_alive.load(Ordering::Relaxed) {
                return Err(Error::new(EPIPE));
            }

            const PIPE_BUF: usize = 4096;
            let bytes_left = MAX_QUEUE_SIZE.saturating_sub(vec.len());
            // POSIX/Linux pipe(7): writes <= PIPE_BUF are atomic — either the
            // entire buffer fits or wait (blocking) / return EAGAIN (nonblock).
            if !user_buf.is_empty() && user_buf.len() <= PIPE_BUF && bytes_left < user_buf.len() {
                if fcntl_flags & O_NONBLOCK as u32 != 0 {
                    return Err(Error::new(EAGAIN));
                }
                if !pipe
                    .write_condition
                    .wait(vec, "PipeWrite::write", &mut token)
                {
                    return Err(Error::new(EINTR));
                }
                continue;
            }
            let bytes_to_write = core::cmp::min(bytes_left, user_buf.len());
            let src_buf = user_buf
                .limit(bytes_to_write)
                .expect("bytes_to_write <= user_buf.len()");

            const TMPBUF_SIZE: usize = 512;
            let mut tmp_buf = [0_u8; TMPBUF_SIZE];

            let mut bytes_written = 0;

            // TODO: Modify VecDeque so that the unwritten portions can be accessed directly?
            for (idx, chunk) in src_buf.in_variable_chunks(TMPBUF_SIZE).enumerate() {
                let chunk_byte_count = match chunk.copy_common_bytes_to_slice(&mut tmp_buf) {
                    Ok(c) => c,
                    Err(_) if idx > 0 => break,
                    Err(error) => return Err(error),
                };
                vec.extend(&tmp_buf[..chunk_byte_count]);
                bytes_written += chunk_byte_count;
            }

            if bytes_written > 0 {
                event::trigger_locked(
                    GlobalSchemes::Pipe.scheme_id(),
                    key,
                    EVENT_READ,
                    token.token(),
                );
                pipe.read_condition.notify_locked(token.token());

                return Ok(bytes_written);
            } else if user_buf.is_empty() {
                return Ok(0);
            }

            if fcntl_flags & O_NONBLOCK as u32 != 0 {
                return Err(Error::new(EAGAIN));
            } else if !pipe
                .write_condition
                .wait(vec, "PipeWrite::write", &mut token)
            {
                return Err(Error::new(EINTR));
            }
        }
    }
    fn kfpath(&self, _id: usize, buf: UserSliceWo, _token: &mut CleanLockToken) -> Result<usize> {
        //TODO: construct useful path?
        buf.copy_common_bytes_from_slice("/scheme/pipe/".as_bytes())
    }
    fn kfstat(&self, _id: usize, buf: UserSliceWo, _token: &mut CleanLockToken) -> Result<()> {
        buf.copy_exactly(&Stat {
            st_mode: MODE_FIFO | 0o666,
            ..Default::default()
        })?;

        Ok(())
    }
    #[cfg(feature = "linux_abi")]
    fn fstat_kernel(&self, _id: usize, _token: &mut CleanLockToken) -> Result<crate::scheme::KernelStat> {
        Ok(crate::scheme::KernelStat::plain(Stat {
            st_dev: GlobalSchemes::Pipe.scheme_id().get() as u64,
            st_mode: MODE_FIFO | 0o666,
            ..Default::default()
        }))
    }
    fn kfdwrite(
        &self,
        id: usize,
        mut descs: Vec<Arc<LockedFileDescription>>,
        _flags: CallFlags,
        _metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let (is_write_not_read, key) = from_raw_id(id);

        if !is_write_not_read {
            return Err(Error::new(EBADF));
        }
        let pipe = match Self::get_pipe(key, token) {
            Ok(p) => p,
            Err(e) => {
                return Err(e);
            }
        };

        loop {
            let vec = pipe.fd_queue.lock(token.token());
            let (mut vec, mut token) = vec.into_split();

            if !pipe.reader_is_alive.load(Ordering::Relaxed) {
                return Err(Error::new(EPIPE));
            }
            if descs.is_empty() {
                return Ok(0);
            }

            let before_len = vec.len();

            for desc in descs.drain(..) {
                if vec.len() < crate::context::CONTEXT_MAX_FILES {
                    vec.push_back(desc);
                } else {
                    break;
                }
            }

            let fds_written = vec.len() - before_len;

            if fds_written > 0 {
                event::trigger_locked(
                    GlobalSchemes::Pipe.scheme_id(),
                    key,
                    EVENT_READ,
                    token.token(),
                );
                pipe.read_condition.notify_locked(token.token());

                return Ok(fds_written);
            }

            if !pipe
                .write_condition
                .wait(vec, "PipeWrite::write", &mut token)
            {
                return Err(Error::new(EINTR));
            }
        }
    }
    fn kfdread(
        &self,
        id: usize,
        payload: UserSliceRw,
        flags: CallFlags,
        _metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let (is_write_not_read, key) = from_raw_id(id);

        if is_write_not_read {
            return Err(Error::new(EBADF));
        }
        let pipe = match Self::get_pipe(key, token) {
            Ok(p) => p,
            Err(e) => {
                return Err(e);
            }
        };

        if payload.is_empty() {
            return Ok(0);
        }

        loop {
            let vec = pipe.fd_queue.lock(token.token());
            let (mut vec, mut token) = vec.into_split();

            let fds_available = vec.len();
            let max_fds_read = payload.len() / size_of::<usize>();
            let fds_to_read = core::cmp::min(fds_available, max_fds_read);
            if fds_to_read > 0 {
                let fds_to_transfer: Vec<_> = vec.drain(..fds_to_read).collect();

                if flags.contains(CallFlags::FD_UPPER) {
                    bulk_insert_fds(fds_to_transfer, payload, &mut token)?;
                }
                event::trigger_locked(
                    GlobalSchemes::Pipe.scheme_id(),
                    key | WRITE_NOT_READ_BIT,
                    EVENT_WRITE,
                    token.token(),
                );
                pipe.write_condition.notify_locked(token.token());

                return Ok(fds_to_read);
            }

            if !pipe.writer_is_alive.load(Ordering::SeqCst) {
                return Ok(0);
            } else if !pipe.read_condition.wait(vec, "PipeRead::read", &mut token) {
                return Err(Error::new(EINTR));
            }
        }
    }
}

pub struct Pipe {
    read_condition: WaitCondition, // signals whether there are available bytes to read
    write_condition: WaitCondition, // signals whether there is room for additional bytes
    queue: Mutex<L1, VecDeque<u8>>,
    reader_is_alive: AtomicBool, // starts set, unset when last reader closes
    writer_is_alive: AtomicBool, // starts set, unset when last writer closes
    reader_refs: AtomicUsize,
    writer_refs: AtomicUsize,
    has_run_dup: AtomicBool,
    fd_queue: Mutex<L1, VecDeque<Arc<LockedFileDescription>>>,
}
