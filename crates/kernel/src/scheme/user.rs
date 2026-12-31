use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::{self, size_of, ManuallyDrop},
    num::NonZeroUsize,
};
use slab::Slab;
use syscall::{
    schemev2::{Cqe, CqeOpcode, Opcode, Sqe, SqeFlags},
    CallFlags, FmoveFdFlags, FobtainFdFlags, MunmapFlags, RecvFdFlags, SchemeSocketCall,
    SendFdFlags, StdFsCallKind, MAP_FIXED_NOREPLACE,
};

use crate::{
    context::{
        self,
        context::{bulk_insert_fds, HardBlockedReason},
        file::{FileDescription, FileDescriptor, InternalFlags, LockedFileDescription},
        memory::{
            handle_notify_files, AddrSpace, AddrSpaceWrapper, BorrowedFmapSource, Grant,
            GrantFileRef, MmapMode, PageSpan, UnmapVec, DANGLING,
        },
        reshare::Bounce,
        unblock_context, wakeup_context, BorrowedHtBuf, ContextLock, PreemptGuardL1, Status,
    },
    event,
    memory::{Frame, Page, VirtualAddress, PAGE_SIZE},
    scheme::SchemeId,
    sync::{CleanLockToken, LockToken, Mutex, RwLock, WaitQueue, L1},
    syscall::{
        data::{Map, StdFsCallMeta},
        error::*,
        flag::{EventFlags, MapFlags, EVENT_READ, O_NONBLOCK, PROT_READ},
        usercopy::{UserSlice, UserSliceRo, UserSliceRw, UserSliceWo},
    },
};

use super::{CallerCtx, FileHandle, KernelScheme, OpenResult, completion::BlockedCall};

pub struct UserInner {
    root_id: SchemeId,
    pub scheme_id: SchemeId,
    context: Weak<ContextLock>,
    todo: WaitQueue<Sqe>,

    // TODO: custom packed radix tree data structure
    states: Mutex<L1, Slab<State>>,
}

enum State {
    Waiting {
        context: Weak<ContextLock>,
        fds: Vec<Arc<LockedFileDescription>>,
        callee_responsible: PageSpan,
        completion: BlockedCall,
    },
    Responded(Response),
    Fmap(Weak<ContextLock>),
    Placeholder,
}

#[derive(Debug)]
enum Response {
    Regular(Result<usize>, u8, bool),
    Fd(Arc<LockedFileDescription>),
    MultipleFds(Option<Vec<Arc<LockedFileDescription>>>),
}

impl Response {
    fn into_regular(self) -> Result<usize> {
        match self {
            Response::Regular(res, _, _) => res,
            Response::Fd(_) | Response::MultipleFds(_) => Err(Error::new(EIO)),
        }
    }
}

const ONE: NonZeroUsize = match NonZeroUsize::new(1) {
    Some(one) => one,
    None => unreachable!(),
};

enum ParsedCqe {
    TriggerFevent {
        number: usize,
        flags: EventFlags,
    },
    RegularResponse {
        tag: u32,
        res: Result<usize>,
        extra0: u8,
    },
    ResponseWithFd {
        tag: u32,
        fd: usize,
    },
    ResponseWithMultipleFds {
        tag: u32,
        num_fds: usize,
    },
    ObtainFd {
        tag: u32,
        flags: FobtainFdFlags,
        dst_fd_or_ptr: usize,
    },
    ProvideMmap {
        tag: u32,
        offset: u64,
        base_addr: VirtualAddress,
        page_count: usize,
    },
    RespondAndNotifyOnDetach {
        tag: u32,
        res: Result<usize>,
        extra0: u8,
    },
}
impl ParsedCqe {
    fn parse_cqe(cqe: &Cqe) -> Result<Self> {
        Ok(
            match CqeOpcode::try_from_raw(cqe.flags & 0b111).ok_or(Error::new(EINVAL))? {
                CqeOpcode::RespondRegular => Self::RegularResponse {
                    tag: cqe.tag,
                    res: Error::demux(cqe.result as usize),
                    extra0: cqe.extra_raw[0],
                },
                CqeOpcode::RespondAndNotifyOnDetach => Self::RespondAndNotifyOnDetach {
                    tag: cqe.tag,
                    res: Error::demux(cqe.result as usize),
                    extra0: cqe.extra_raw[0],
                },
                CqeOpcode::RespondWithFd => Self::ResponseWithFd {
                    tag: cqe.tag,
                    fd: cqe.result as usize,
                },
                CqeOpcode::RespondWithMultipleFds => Self::ResponseWithMultipleFds {
                    tag: cqe.tag,
                    num_fds: cqe.result as usize,
                },
                CqeOpcode::SendFevent => Self::TriggerFevent {
                    number: cqe.result as usize,
                    flags: EventFlags::from_bits(cqe.tag as usize).ok_or(Error::new(EINVAL))?,
                },
                CqeOpcode::ObtainFd => Self::ObtainFd {
                    tag: cqe.tag,
                    flags: FobtainFdFlags::from_bits(cqe.extra() as usize)
                        .ok_or(Error::new(EINVAL))?,
                    dst_fd_or_ptr: cqe.result as usize,
                },
            },
        )
    }
}

/// Ferric Oxide: reads a `Cqe` from the scheme's buffer by its bytes, in `Cqe`'s `repr(C)` field
/// order (flags, extra, tag, result), so no raw copy into the struct is needed.
fn read_cqe(chunk: UserSliceRo) -> Result<Cqe> {
    const _: () = assert!(size_of::<Cqe>() == 16);
    let mut bytes = [0_u8; 16];
    chunk.copy_to_slice(&mut bytes)?;
    let [flags, e0, e1, e2, t0, t1, t2, t3, r0, r1, r2, r3, r4, r5, r6, r7] = bytes;
    Ok(Cqe {
        flags,
        extra_raw: [e0, e1, e2],
        tag: u32::from_ne_bytes([t0, t1, t2, t3]),
        result: u64::from_ne_bytes([r0, r1, r2, r3, r4, r5, r6, r7]),
    })
}

// Controls whether `UserScheme` calls should by default direct-switch to the scheme's context.
// Userspace has been tested to work quite well with this, and it does improve performance in
// macro-benchmarks (often ~5%), likely related to the avoidance of BTreeMap in the scheduler and
// some locking.
//
// The drawback is that it may interfere with the scheduler heuristics, such as the SYS_YIELD
// penalty. For example, if context A only has 10% of its timeslice remaining, and direct-switches
// to context B that happens to already be ready and in another hardware thread's run_queue, then
// context A would be scheduled for a shorter timeslice than necessary (although it would quickly
// re-push itself to the run_queue afterwards and likely be prioritized by EEVDF). On the other
// hand, direct switching doesn't modify scheduler state, and can only interfere with it either by
// locking or "being first" as described above.
//
// TODO: measure 2nd-order impacts such as e.g. cache usage, with perf counters
// TODO: Add kernel statistics measuring the percentage of UserScheme calls where direct switching
// was possible. The same should also be done for direct-switch-back.
const DEF_ALLOW_DIRECT_SWITCH: bool = true;

impl UserInner {
    pub fn new(root_id: SchemeId, scheme_id: SchemeId, context: Weak<ContextLock>) -> UserInner {
        UserInner {
            root_id,
            scheme_id,
            context,
            todo: WaitQueue::new(),
            states: Mutex::new(Slab::with_capacity(32)),
        }
    }

    fn next_id(&self, token: &mut CleanLockToken) -> Result<u32> {
        let idx = {
            let mut states = self.states.lock(token.token());
            states.insert(State::Placeholder)
        };

        // TODO: implement blocking?
        u32::try_from(idx).map_err(|_| Error::new(EAGAIN))
    }

    fn call(
        &self,
        ctx: CallerCtx,
        fds: Vec<Arc<LockedFileDescription>>,
        opcode: Opcode,
        args: impl Args,
        caller_responsible: &mut PageSpan,
        token: &mut CleanLockToken,
        allow_direct_switch: bool,
    ) -> Result<Response> {
        self.call_inner(
            fds,
            Sqe {
                opcode: opcode as u8,
                sqe_flags: SqeFlags::empty(),
                _rsvd: 0,
                tag: self.next_id(token)?,
                caller: ctx.pid as u64,
                args: {
                    let mut a = args.args();
                    a[5] = uid_gid_hack_merge([ctx.uid, ctx.gid]);
                    a
                },
            },
            caller_responsible,
            token,
            allow_direct_switch,
        )
    }

    fn call_inner(
        &self,
        fds: Vec<Arc<LockedFileDescription>>,
        sqe: Sqe,
        caller_responsible: &mut PageSpan,
        token: &mut CleanLockToken,
        allow_direct_switch: bool,
    ) -> Result<Response> {
        {
            let current_context = context::current();
            {
                let mut context = current_context.write(token.token());
                // Ferric Oxide: a cancelled context (a ring worker whose ring closed) sends no
                // more requests; checked under the lock its cancellation takes.
                if context.cancelled {
                    drop(context);
                    // The tag's slot was taken by `next_id` (for `call` and `call_generic`
                    // alike); give it back, as a response would.
                    let _ = self.states.lock(token.token()).try_remove(sqe.tag as usize);
                    for description in fds {
                        crate::syscall::fs::release_description(description, token);
                    }
                    return Err(Error::new(EINTR));
                }
                context.block("UserInner::call");
            }
            {
                let mut states = self.states.lock(token.token());
                states[sqe.tag as usize] = State::Waiting {
                    context: Arc::downgrade(&current_context),
                    fds,
                    completion: BlockedCall::dispatched(),

                    // This is the part that the scheme handler will deallocate when responding. It
                    // starts as empty, so the caller can unmap it (optimal for TLB), but is populated
                    // the caller is interrupted by SIGKILL.
                    callee_responsible: PageSpan::empty(),
                };
            }
            // Ferric Oxide: the scheme.request tracepoint (`kernel.trace`).
            crate::trace::trace_event!(
                ferric_trace::kernel::SCHEME_REQUEST,
                self.scheme_id.get(),
                sqe.tag,
                sqe.opcode,
                sqe.caller,
                sqe.args[0],
                sqe.args[2],
            );
            self.todo.send(sqe, token);

            event::trigger(self.root_id, self.scheme_id.get(), EVENT_READ, token);
        }

        loop {
            // Ferric Oxide: not when the caller is the handler context itself (a process that
            // created the scheme on this thread and serves it from another): switching to
            // oneself returns at once, so the caller would spin here without ever blocking, and
            // the thread that serves the request could not run on this CPU.
            if allow_direct_switch
                && let Some(handler_context) = self.context.upgrade()
                && !context::is_current(&handler_context)
            {
                // Direct switching can fail if e.g. the target context is blocked or currently
                // scheduled.
                context::switch::direct_switch_to(handler_context, token);
            } else {
                context::switch(context::ScheduleReason::Block, token);
            }

            {
                let mut eintr_if_sigkill =
                    |callee_responsible: &mut PageSpan, token: &mut LockToken<L1>| {
                        // If SIGKILL was found without waiting for scheme, EINTR directly. In that
                        // case, data loss doesn't matter.
                        if context::current().read(token.token()).being_sigkilled {
                            // Callee must deallocate memory, rather than the caller. This is less optimal
                            // for TLB, but we don't really have any other choice. The scheme must be able
                            // to access the borrowed memory until it has responded to the request.
                            *callee_responsible =
                                mem::replace(caller_responsible, PageSpan::empty());

                            Err(Error::new(EINTR))
                        } else {
                            Ok(())
                        }
                    };

                let states = self.states.lock(token.token());
                let (mut states, mut token) = states.into_split();
                match states.get_mut(sqe.tag as usize) {
                    // invalid state
                    None => return Err(Error::new(EBADFD)),
                    Some(o) => match mem::replace(o, State::Placeholder) {
                        // signal wakeup while awaiting cancelation
                        State::Waiting {
                            completion,
                            mut callee_responsible,
                            context,
                            fds,
                        } if completion.cancel_requested() => {
                            let maybe_eintr =
                                eintr_if_sigkill(&mut callee_responsible, &mut token.token());
                            *o = State::Waiting {
                                completion,
                                callee_responsible,
                                context,
                                fds,
                            };

                            maybe_eintr?;

                            context::current()
                                .write(token.token())
                                .block("UserInner::call (woken up after cancelation request)");

                            // We do not want to drop the lock before blocking
                            // as if we get preempted in between we might miss a
                            // wakeup.
                            drop(states);
                        }
                        // spurious wakeup
                        State::Waiting {
                            mut completion,
                            fds,
                            context,
                            mut callee_responsible,
                        } => {
                            let maybe_eintr = eintr_if_sigkill(&mut callee_responsible, &mut token);
                            let current_context = context::current();

                            // Currently we treat all spurious wakeups to have the same behavior
                            // as signals (i.e., we send a cancellation request). It is not something
                            // that should happen, but it certainly can happen, for example if a context
                            // is awoken through its thread handle without setting any sig bits, or if the
                            // caller clears its own sig bits. If it actually is a signal, then it is the
                            // intended behavior.
                            if completion.request_cancel().is_err() {
                                // A stale wake cannot re-arm an already settled or
                                // released request under its old owner.
                                *o = State::Waiting {
                                    completion,
                                    fds,
                                    context,
                                    callee_responsible,
                                };
                                drop(states);
                                return Err(Error::new(EBADFD));
                            }

                            *o = State::Waiting {
                                completion,
                                fds,
                                context,
                                callee_responsible,
                            };

                            maybe_eintr?;

                            // We do not want to preempt between sending the
                            // cancellation and blocking again where we might
                            // miss a wakeup.
                            let mut preempt = PreemptGuardL1::new(&current_context, &mut token);
                            let token = preempt.token();

                            // Ferric Oxide: the scheme.cancel tracepoint (`kernel.trace`).
                            crate::trace::trace_event!(
                                ferric_trace::kernel::SCHEME_CANCEL,
                                self.scheme_id.get(),
                                sqe.tag,
                            );
                            self.todo.send_locked(
                                Sqe {
                                    opcode: Opcode::Cancel as u8,
                                    sqe_flags: SqeFlags::ONEWAY,
                                    tag: sqe.tag,
                                    ..Default::default()
                                },
                                token.token(),
                            );
                            event::trigger_locked(
                                self.root_id,
                                self.scheme_id.get(),
                                EVENT_READ,
                                token.token(),
                            );

                            // 1. If cancellation was requested and arrived
                            // before the scheme processed the request, an
                            // acknowledgement will be sent back after the
                            // cancellation is processed and we will be woken up
                            // again. State will be State::Responded then.
                            //
                            // 2. If cancellation was requested but the scheme
                            // already processed the request, we will receive
                            // the actual response next and woken up again.
                            // State will be State::Responded then.
                            context::current()
                                .write(token.token())
                                .block("UserInner::call (spurious wakeup)");
                            drop(states);
                        }

                        // invalid state
                        old_state @ (State::Placeholder | State::Fmap(_)) => {
                            *o = old_state;
                            return Err(Error::new(EBADFD));
                        }

                        State::Responded(response) => {
                            states.remove(sqe.tag as usize);
                            return Ok(response);
                        }
                    },
                }
            }
        }
    }

    /// Map a readable structure to the scheme's userspace and return the
    /// pointer
    #[must_use = "copying back to head/tail buffers can fail"]
    fn capture_user<const READ: bool, const WRITE: bool>(
        &self,
        buf: UserSlice<READ, WRITE>,
        token: &mut CleanLockToken,
    ) -> Result<CaptureGuard<READ, WRITE>> {
        UserInner::capture_inner(&self.context, buf, token)
    }
    fn copy_and_capture_tail(
        &self,
        buf: &[u8],
        token: &mut CleanLockToken,
    ) -> Result<CaptureGuard<false, false>> {
        if buf.is_empty() {
            return Ok(CaptureGuard {
                destroyed: false,
                base: DANGLING,
                len: 0,
                head: CopyInfo {
                    src: None,
                    dst: None,
                },
                tail: CopyInfo {
                    src: None,
                    dst: None,
                },
                span: PageSpan::empty(),
                middle: Bounce::none(),
                addrsp: None,
            });
        }
        let dst_addr_space = {
            Arc::clone(
                self.context
                    .upgrade()
                    .ok_or(Error::new(ENODEV))?
                    .read(token.token())
                    .addr_space()?,
            )
        };

        if buf.len() > PAGE_SIZE {
            return Err(Error::new(EINVAL));
        }
        let mut tail = BorrowedHtBuf::tail_locked(token.downgrade())?;
        let tail_frame = tail.frame();
        tail.buf_mut()[..buf.len()].copy_from_slice(buf);

        let is_pinned = true;
        let dst_page = {
            let mut lock_token = token.token();

            dst_addr_space
                .acquire_write(lock_token.downgrade())
                .mmap_anywhere(
                    &dst_addr_space,
                    ONE,
                    PROT_READ,
                    |dst_page, flags, mapper, flusher| {
                        Grant::allocated_shared_one_page(
                            tail_frame, dst_page, flags, mapper, flusher, is_pinned,
                        )
                    },
                )
        };
        let dst_page = match dst_page {
            Ok(page) => page,
            Err(error) => {
                tail.into_drop(token);
                return Err(error);
            }
        };

        let base = dst_page.start_address().data();
        let len = buf.len();

        Ok(CaptureGuard {
            base,
            len,
            destroyed: false,
            head: CopyInfo {
                src: Some(tail),
                dst: None,
            },
            tail: CopyInfo {
                src: None,
                dst: None,
            },
            span: {
                let (first_page, page_count, _offset) = page_range_containing(base, len);
                PageSpan::new(first_page, page_count)
            },
            middle: Bounce::none(),
            addrsp: Some(dst_addr_space),
        })
    }

    /// Maps a kernel-owned `BorrowedHtBuf` page (`len <= PAGE_SIZE`)
    /// read-write into the scheme daemon's address space, optionally seeded
    /// with `init` bytes, so kernel callers (such as the Linux ABI translator)
    /// can invoke scheme operations without touching user pages.
    #[cfg(feature = "linux_abi")]
    fn capture_kernel_rw(
        &self,
        len: usize,
        init: Option<&[u8]>,
        token: &mut CleanLockToken,
    ) -> Result<CaptureGuard<false, false>> {
        if len == 0 {
            return Ok(CaptureGuard {
                destroyed: false,
                base: DANGLING,
                len: 0,
                head: CopyInfo {
                    src: None,
                    dst: None,
                },
                tail: CopyInfo {
                    src: None,
                    dst: None,
                },
                span: PageSpan::empty(),
                middle: Bounce::none(),
                addrsp: None,
            });
        }
        if len > PAGE_SIZE {
            return Err(Error::new(EINVAL));
        }
        let dst_addr_space = {
            Arc::clone(
                self.context
                    .upgrade()
                    .ok_or(Error::new(ENODEV))?
                    .read(token.token())
                    .addr_space()?,
            )
        };
        let mut tail = BorrowedHtBuf::tail_locked(token.downgrade())?;
        let tail_frame = tail.frame();
        if let Some(slice) = tail.buf_mut().get_mut(..len) {
            slice.fill(0);
            if let Some(src) = init {
                let copy_len = src.len().min(len);
                if let (Some(d), Some(s)) = (slice.get_mut(..copy_len), src.get(..copy_len)) {
                    d.copy_from_slice(s);
                }
            }
        }

        let is_pinned = true;
        let dst_page = {
            let mut lock_token = token.token();
            dst_addr_space
                .acquire_write(lock_token.downgrade())
                .mmap_anywhere(
                    &dst_addr_space,
                    ONE,
                    MapFlags::PROT_READ | MapFlags::PROT_WRITE,
                    |dst_page, flags, mapper, flusher| {
                        Grant::allocated_shared_one_page(
                            tail_frame, dst_page, flags, mapper, flusher, is_pinned,
                        )
                    },
                )
        };
        let dst_page = match dst_page {
            Ok(page) => page,
            Err(error) => {
                tail.into_drop(token);
                return Err(error);
            }
        };

        let base = dst_page.start_address().data();
        Ok(CaptureGuard {
            base,
            len,
            destroyed: false,
            head: CopyInfo {
                src: Some(tail),
                dst: None,
            },
            tail: CopyInfo {
                src: None,
                dst: None,
            },
            span: {
                let (first_page, page_count, _offset) = page_range_containing(base, len);
                PageSpan::new(first_page, page_count)
            },
            middle: Bounce::none(),
            addrsp: Some(dst_addr_space),
        })
    }

    #[cfg(feature = "linux_abi")]
    fn capture_kernel_wo(
        &self,
        len: usize,
        token: &mut CleanLockToken,
    ) -> Result<CaptureGuard<false, false>> {
        if len == 0 {
            return Err(Error::new(EINVAL));
        }
        self.capture_kernel_rw(len, None, token)
    }

    // TODO: Use an address space Arc over a context Arc. While contexts which share address spaces
    // still can access borrowed scheme pages, it would both be cleaner and would handle the case
    // where the initial context is closed.
    /// Capture a buffer owned by userspace, mapping it contiguously onto scheme memory.
    // TODO: Hypothetical accept_head_leak, accept_tail_leak options might be useful for
    // libc-controlled buffer pools.
    fn capture_inner<const READ: bool, const WRITE: bool>(
        context_weak: &Weak<ContextLock>,
        user_buf: UserSlice<READ, WRITE>,
        token: &mut CleanLockToken,
    ) -> Result<CaptureGuard<READ, WRITE>> {
        let mut map_flags = MapFlags::empty();
        map_flags.set(MapFlags::PROT_READ, READ);
        map_flags.set(MapFlags::PROT_WRITE, WRITE);

        if user_buf.is_empty() {
            // NOTE: Rather than returning NULL, we return a dummy dangling address, which
            // happens to be non-canonical on x86. This relieves scheme handlers from having to
            // check the length before e.g. creating nonnull Rust references (when an empty length
            // still requires a nonnull but possibly dangling pointer, and this has in practice
            // made nulld erroneously confuse an empty Some("") with None (invalid UTF-8), due to
            // enum layout optimization, as the pointer was null and not dangling). A good choice
            // is thus to simply set the most-significant bit to be compatible with all alignments.
            return Ok(CaptureGuard {
                destroyed: false,
                base: DANGLING,
                len: 0,
                head: CopyInfo {
                    src: None,
                    dst: None,
                },
                tail: CopyInfo {
                    src: None,
                    dst: None,
                },
                span: PageSpan::empty(),
                middle: Bounce::none(),
                addrsp: None,
            });
        }

        let cur_space_lock = AddrSpace::current()?;
        let dst_space_lock = {
            match context_weak.upgrade() {
                Some(ctx) => {
                    if context::is_current(&ctx) {
                        // Will bail below this code
                        Arc::clone(&cur_space_lock)
                    } else {
                        Arc::clone(ctx.read(token.token()).addr_space()?)
                    }
                }
                None => return Err(Error::new(ESRCH)),
            }
        };

        if Arc::ptr_eq(&dst_space_lock, &cur_space_lock) {
            // Same address space, no need to remap anything!
            return Ok(CaptureGuard {
                destroyed: false,
                base: user_buf.addr(),
                len: user_buf.len(),
                head: CopyInfo {
                    src: None,
                    dst: None,
                },
                tail: CopyInfo {
                    src: None,
                    dst: None,
                },
                span: PageSpan::empty(),
                middle: Bounce::none(),
                addrsp: Some(dst_space_lock),
            });
        }

        let (src_page, page_count, offset) = page_range_containing(user_buf.addr(), user_buf.len());

        let align_offset = if offset == 0 { 0 } else { PAGE_SIZE - offset };
        let (head_part_of_buf, middle_tail_part_of_buf) = user_buf
            .split_at(core::cmp::min(align_offset, user_buf.len()))
            .expect("split must succeed");

        let middle_page_count = middle_tail_part_of_buf.len() / PAGE_SIZE;
        let tail_size = middle_tail_part_of_buf.len() % PAGE_SIZE;

        let (middle_part_of_buf, tail_part_of_buf) = middle_tail_part_of_buf
            .split_at(middle_page_count * PAGE_SIZE)
            .expect("split must succeed");

        // Ferric Oxide: a buffer the caller only borrows itself (a scheme passing on the
        // buffer of a request it serves) is copied, not borrowed again (context/reshare.rs).
        let middle_bounce = {
            let src_middle = if head_part_of_buf.is_empty() {
                src_page
            } else {
                src_page.next()
            };
            let middle_span = PageSpan::new(src_middle, middle_page_count);
            let borrowed = middle_page_count != 0 && {
                let mut lock_token = token.token();
                let guard = cur_space_lock.acquire_read(lock_token.downgrade());
                crate::context::reshare::span_has_pinned_borrow(&guard, middle_span)
            };
            if borrowed {
                Bounce::capture(middle_part_of_buf)?
            } else {
                Bounce::none()
            }
        };

        let head_len = core::cmp::min(PAGE_SIZE - offset, user_buf.len());

        // Keep acquired buffers and the mapped prefix outside the fallible
        // preparation scope. Its map lock must be gone before explicit cleanup.
        let mut head_buf_opt = None;
        let mut tail_buf_opt = None;
        let mut mapped_base = None;
        let mut mapped_count = 0_usize;
        let result = (|| -> Result<usize> {
            if !head_part_of_buf.is_empty() {
                // FIXME: Signal context can probably recursively use head/tail.
                let array = head_buf_opt.insert(BorrowedHtBuf::head_locked(token.downgrade())?);
                if READ {
                    array.buf_mut()[..offset].fill(0_u8);
                    array.buf_mut()[offset + head_len..].fill(0_u8);
                    let slice = &mut array.buf_mut()[offset..][..head_len];

                    head_part_of_buf
                        .reinterpret_unchecked::<true, false>()
                        .copy_to_slice(slice)?;
                } else {
                    array.buf_mut().fill(0_u8);
                }
            }

            if !tail_part_of_buf.is_empty() {
                // FIXME: Signal context can probably recursively use head/tail.
                let array = tail_buf_opt.insert(BorrowedHtBuf::tail_locked(token.downgrade())?);

                if READ {
                    let (to_copy, to_zero) = array.buf_mut().split_at_mut(tail_size);
                    to_zero.fill(0_u8);

                    // FIXME: remove reinterpret_unchecked
                    tail_part_of_buf
                        .reinterpret_unchecked::<true, false>()
                        .copy_to_slice(to_copy)?;
                } else {
                    array.buf_mut().fill(0_u8);
                }
            }

            let mut dst_space_guard = dst_space_lock.acquire_write(token.downgrade());
            let (dst_space, _token_split) = dst_space_guard.token_split();

            let free_span = dst_space
                .grants
                .find_free(dst_space.mmap_min, page_count)
                .ok_or(Error::new(ENOMEM))?;
            mapped_base = Some(free_span.base);

            if let Some(array) = head_buf_opt.as_ref() {
                let frame = array.frame();
                dst_space.mmap(
                    &dst_space_lock,
                    Some(free_span.base),
                    ONE,
                    map_flags | MAP_FIXED_NOREPLACE,
                    None,
                    move |dst_page, page_flags, mapper, flusher| {
                        let is_pinned = true;
                        Grant::allocated_shared_one_page(
                            frame, dst_page, page_flags, mapper, flusher, is_pinned,
                        )
                    },
                )?;

                mapped_count = mapped_count.saturating_add(1);
            }
            let (first_middle_dst_page, first_middle_src_page) = if !head_part_of_buf.is_empty() {
                (free_span.base.next(), src_page.next())
            } else {
                (free_span.base, src_page)
            };

            if let Some(middle_page_count) = NonZeroUsize::new(middle_page_count)
                && !middle_bounce.is_empty()
            {
                // Ferric Oxide: the copy, pinned like a borrow.
                let frames = middle_bounce.frames();
                dst_space.mmap(
                    &dst_space_lock,
                    Some(first_middle_dst_page),
                    middle_page_count,
                    map_flags | MAP_FIXED_NOREPLACE,
                    None,
                    |dst_page, page_flags, mapper, flusher| {
                        let is_pinned = true;
                        Grant::allocated_shared(
                            &frames, dst_page, page_flags, mapper, flusher, is_pinned,
                        )
                    },
                )?;
                // `allocated_shared` maps fewer pages when the page tables run out part way. A
                // partly mapped buffer must not reach the scheme: undo the head and what was
                // mapped of the middle, and fail as the other mappings here do.
                let mapped = dst_space
                    .grants
                    .contains(first_middle_dst_page)
                    .map_or(0, |(_, info)| info.page_count());
                mapped_count = mapped_count.saturating_add(mapped);
                if mapped != middle_page_count.get() {
                    return Err(Error::new(ENOMEM));
                }
            } else if let Some(middle_page_count) = NonZeroUsize::new(middle_page_count) {
                dst_space.mmap(
                    &dst_space_lock,
                    Some(first_middle_dst_page),
                    middle_page_count,
                    map_flags | MAP_FIXED_NOREPLACE,
                    None,
                    move |dst_page, _, mapper, flusher| {
                        let eager = true;

                        // It doesn't make sense to allow a context, that has borrowed non-RAM physical
                        // memory, to DIRECTLY do scheme calls onto that memory.
                        //
                        // (TODO: Maybe there are some niche use cases for that, possibly PCI transfer
                        // BARs, but it doesn't make sense yet.)
                        let allow_phys = false;

                        // Deny any attempts by the scheme, to unmap these temporary pages. The only way to
                        // unmap them is to respond to the scheme socket.
                        let is_pinned_userscheme_borrow = true;

                        // TODO: Not a Lock ordering violation
                        // we've checked Arc::ptr_eq(&dst_space_lock, &cur_space_lock) before,
                        // but it's difficult to apply cur_space_lock.arquire_rewrite
                        let mut token = unsafe { CleanLockToken::new() };
                        let mut cur_space_guard =
                            unsafe { cur_space_lock.acquire_rewrite(token.downgrade()) };
                        Grant::borrow(
                            Arc::clone(&cur_space_lock),
                            &mut cur_space_guard,
                            first_middle_src_page,
                            dst_page,
                            middle_page_count.get(),
                            map_flags,
                            mapper,
                            flusher,
                            eager,
                            allow_phys,
                            is_pinned_userscheme_borrow,
                        )
                    },
                )?;
                mapped_count = mapped_count.saturating_add(middle_page_count.get());
            }

            if let Some(array) = tail_buf_opt.as_ref() {
                let tail_dst_page = first_middle_dst_page.next_by(middle_page_count);
                let frame = array.frame();

                dst_space.mmap(
                    &dst_space_lock,
                    Some(tail_dst_page),
                    ONE,
                    map_flags | MAP_FIXED_NOREPLACE,
                    None,
                    move |dst_page, page_flags, mapper, flusher| {
                        let is_pinned = true;
                        Grant::allocated_shared_one_page(
                            frame, dst_page, page_flags, mapper, flusher, is_pinned,
                        )
                    },
                )?;

                mapped_count = mapped_count.saturating_add(1);
            }

            Ok(free_span.base.start_address().data() + offset)
        })();

        let capture = CaptureGuard {
            destroyed: false,
            // A failed admission has no output to copy back. Release only its
            // mapped prefix and acquired buffers, after dropping the map lock.
            base: result.as_ref().copied().unwrap_or(DANGLING),
            len: user_buf.len(),
            head: CopyInfo {
                src: head_buf_opt,
                dst: (WRITE && !head_part_of_buf.is_empty())
                    .then_some(head_part_of_buf.reinterpret_unchecked()),
            },
            tail: CopyInfo {
                src: tail_buf_opt,
                dst: (WRITE && !tail_part_of_buf.is_empty())
                    .then_some(tail_part_of_buf.reinterpret_unchecked()),
            },
            middle: middle_bounce,
            span: PageSpan::new(mapped_base.unwrap_or(src_page), mapped_count),
            addrsp: Some(dst_space_lock),
        };
        match result {
            Ok(_) => Ok(capture),
            Err(error) => {
                capture.release(token)?;
                Err(error)
            }
        }
    }

    pub fn read(&self, buf: UserSliceWo, flags: u32, token: &mut CleanLockToken) -> Result<usize> {
        // If O_NONBLOCK is used, do not block
        let nonblock = flags & O_NONBLOCK as u32 != 0;

        match self
            .todo
            .receive_into_user(buf, !nonblock, "UserInner::read (v2)", token)
        {
            // If we received requests, return them to the scheme handler
            Ok(byte_count) => {
                // Ferric Oxide: the scheme.sqe_deliver tracepoint (`kernel.trace`, debug
                // level, for the I/O path). The record count is `byte_count` over the Sqe
                // size: `receive_into_user` copies whole records only, and returns 0 for an
                // empty buffer.
                if byte_count > 0 {
                    crate::trace::trace_event!(
                        ferric_trace::kernel::SCHEME_SQE_DELIVER,
                        self.scheme_id.get(),
                        byte_count / size_of::<Sqe>(),
                        byte_count,
                    );
                }
                Ok(byte_count)
            }
            // If there were no requests and O_NONBLOCK was used (EAGAIN), or some other error
            // occurred, return that.
            Err(error) => Err(error),
        }
    }

    pub fn write(&self, buf: UserSliceRo, token: &mut CleanLockToken) -> Result<usize> {
        let mut bytes_read = 0;
        for chunk in buf.in_exact_chunks(size_of::<Cqe>()) {
            match read_cqe(chunk)
                .and_then(|cqe| ParsedCqe::parse_cqe(&cqe))
                .and_then(|p| self.handle_parsed(&p, token))
            {
                Ok(()) => bytes_read += size_of::<Cqe>(),
                Err(_) if bytes_read > 0 => break,
                Err(error) => return Err(error),
            }
        }
        // This batch includes control CQEs as well as request responses.
        if bytes_read > 0 {
            crate::trace::trace_event!(
                ferric_trace::kernel::SCHEME_CQE_RECEIVE,
                self.scheme_id.get(),
                bytes_read / size_of::<Cqe>(),
                bytes_read,
            );
        }
        Ok(bytes_read)
    }
    pub fn request_fmap(
        &self,
        id: usize,
        _offset: u64,
        required_page_count: usize,
        flags: MapFlags,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        crate::info!("REQUEST FMAP");

        let tag = self.next_id(token)?;
        {
            let mut states = self.states.lock(token.token());
            states[tag as usize] = State::Fmap(Arc::downgrade(&context::current()));
        }

        self.todo.send(
            Sqe {
                opcode: Opcode::RequestMmap as u8,
                sqe_flags: SqeFlags::empty(),
                _rsvd: 0,
                tag,
                args: [
                    id as u64,
                    flags.bits() as u64,
                    required_page_count as u64,
                    0,
                    0,
                    uid_gid_hack_merge(current_uid_gid(token)),
                ],
                caller: { context::current().read(token.token()).pid as u64 },
            },
            token,
        );
        event::trigger(self.root_id, self.scheme_id.get(), EVENT_READ, token);

        Ok(())
    }
    fn handle_parsed(&self, cqe: &ParsedCqe, token: &mut CleanLockToken) -> Result<()> {
        match *cqe {
            ParsedCqe::RegularResponse { tag, res, extra0 } => {
                self.respond(tag, Response::Regular(res, extra0, false), token)?
            }
            ParsedCqe::RespondAndNotifyOnDetach { tag, res, extra0 } => {
                self.respond(tag, Response::Regular(res, extra0, true), token)?
            }
            ParsedCqe::ResponseWithFd { tag, fd } => self.respond(
                tag,
                Response::Fd({
                    {
                        let current_lock = context::current();
                        let mut current = current_lock.read(token.token());
                        let (context, mut token) = current.token_split();
                        context.remove_file(FileHandle::from(fd), &mut token)
                    }
                    .ok_or(Error::new(EINVAL))?
                    .description
                }),
                token,
            )?,
            ParsedCqe::ResponseWithMultipleFds { tag, num_fds: _ } => {
                self.respond(tag, Response::MultipleFds(None), token)?;
            }
            ParsedCqe::ObtainFd {
                tag,
                flags: _,
                dst_fd_or_ptr,
            } => {
                let description = {
                    match self
                        .states
                        .lock(token.token())
                        .get_mut(tag as usize)
                        .ok_or(Error::new(EINVAL))?
                    {
                        &mut State::Waiting { ref mut fds, .. } => {
                            if fds.is_empty() {
                                return Err(Error::new(ENOENT));
                            }
                            fds.remove(0)
                        }
                        _ => return Err(Error::new(ENOENT)),
                    }
                };

                // FIXME: Description can leak if there is no additional file table space.
                let current_lock = context::current();
                let mut current = current_lock.read(token.token());
                let (context, mut token) = current.token_split();
                context.insert_file(
                    FileHandle::from(dst_fd_or_ptr),
                    FileDescriptor { description },
                    &mut token,
                );
            }
            ParsedCqe::ProvideMmap {
                tag,
                offset,
                base_addr,
                page_count,
            } => {
                crate::info!(
                    "PROVIDE_MAP {:x} {:x} {:?} {:x}",
                    tag,
                    offset,
                    base_addr,
                    page_count
                );

                if offset % PAGE_SIZE as u64 != 0 {
                    return Err(Error::new(EINVAL));
                }

                if base_addr.data() % PAGE_SIZE != 0 {
                    return Err(Error::new(EINVAL));
                }

                if page_count != 1 {
                    return Err(Error::new(EINVAL));
                }

                // Ferric Oxide: a scheme cannot provide a page it only borrows
                // (context/reshare.rs). Checked before the waiting mmap is taken off.
                {
                    let space = AddrSpace::current()?;
                    let mut lock_token = token.token();
                    let guard = space.acquire_read(lock_token.downgrade());
                    let page = PageSpan::new(Page::containing_address(base_addr), 1);
                    crate::context::reshare::check_span(&guard, page)?;
                }

                let context = {
                    let mut states = self.states.lock(token.token());
                    match states.get_mut(tag as usize) {
                        Some(o) => match mem::replace(o, State::Placeholder) {
                            // invalid state
                            State::Placeholder => {
                                return Err(Error::new(EBADFD));
                            }
                            // invalid kernel to scheme call
                            old_state @ (State::Waiting { .. } | State::Responded(_)) => {
                                *o = old_state;
                                return Err(Error::new(EINVAL));
                            }
                            State::Fmap(context) => {
                                states.remove(tag as usize);
                                context
                            }
                        },
                        None => return Err(Error::new(EINVAL)),
                    }
                };

                let context_lock = context.upgrade().ok_or(Error::new(ESRCH))?;

                let mut lock_token = token.token();
                let mut wake = (false, None);
                let (frame, _) = AddrSpace::current()?
                    .acquire_read(lock_token.downgrade())
                    .table
                    .utable
                    .translate(base_addr)
                    .ok_or(Error::new(EFAULT))?;

                {
                    let mut context = context_lock.write(token.token());
                    let waiting = context.fmap_ret.provide(Frame::containing(frame));
                    if waiting
                        && matches!(
                            context.status,
                            Status::HardBlocked {
                                reason: HardBlockedReason::AwaitingMmap { .. },
                            }
                        )
                    {
                        context.status = Status::Runnable;
                        wake = (true, context.cpu_id);
                    }
                }
                if wake.0 {
                    wakeup_context(&context_lock, wake.1, &mut token.downgrade());
                }
            }
            ParsedCqe::TriggerFevent { number, flags } => {
                event::trigger(self.scheme_id, number, flags, token)
            }
        }
        Ok(())
    }
    fn respond(&self, tag: u32, mut response: Response, token: &mut CleanLockToken) -> Result<()> {
        let to_close: Vec<FileDescription>;

        {
            let mut states_lock = self.states.lock(token.token());
            let (states, mut lock_token) = states_lock.token_split();
            match states.get_mut(tag as usize) {
                Some(o) => match mem::replace(o, State::Placeholder) {
                    // invalid state
                    State::Placeholder => return Err(Error::new(EBADFD)),
                    // invalid scheme to kernel call
                    old_state @ (State::Responded(_) | State::Fmap(_)) => {
                        *o = old_state;
                        return Err(Error::new(EINVAL));
                    }

                    State::Waiting {
                        context,
                        fds,
                        mut completion,
                        callee_responsible,
                    } => {
                        let canceling = completion.cancel_requested();
                        // Convert ECANCELED to EINTR if a request was being canceled (currently always
                        // due to signals).
                        if let Response::Regular(ref mut res, _, _) = response
                            && canceling
                            && *res == Err(Error::new(ECANCELED))
                        {
                            *res = Err(Error::new(EINTR));
                        }

                        // TODO: Require ECANCELED?
                        if let Response::Regular(ref mut res, _, _) = response
                            && !canceling
                            && *res == Err(Error::new(EINTR))
                        {
                            // EINTR is valid after cancelation has been requested, but not otherwise.
                            // This is because the userspace signal trampoline will be invoked after a
                            // syscall returns EINTR.
                            *res = Err(Error::new(EIO));
                        }

                        // A handler reply settles completion, or acknowledges the
                        // caller's cancellation request, before ownership is
                        // released exactly once. A stale reply is rejected and
                        // the waiting state is restored.
                        if completion
                            .settle_reply()
                            .and_then(|()| completion.release())
                            .is_err()
                        {
                            *o = State::Waiting {
                                context,
                                fds,
                                completion,
                                callee_responsible,
                            };
                            return Err(Error::new(EBADFD));
                        }

                        // Ferric Oxide: the scheme.response tracepoint (`kernel.trace`), only
                        // for a CQE answering a waiting request, with the result as normalized
                        // above.
                        crate::trace::trace_event!(
                            ferric_trace::kernel::SCHEME_RESPONSE,
                            self.scheme_id.get(),
                            tag,
                            match &response {
                                Response::Regular(res, _, _) => Error::mux(*res),
                                Response::Fd(_) | Response::MultipleFds(_) => 0,
                            },
                            crate::context::current().read(lock_token.token()).pid,
                        );

                        if let Response::MultipleFds(ref mut response_fds) = response {
                            *response_fds = Some(fds);
                            to_close = Vec::new();
                        } else {
                            to_close = fds
                                .into_iter()
                                .filter_map(|f| Arc::try_unwrap(f).ok())
                                .map(RwLock::into_inner)
                                .collect();
                        }

                        match context.upgrade() {
                            Some(context) => {
                                *o = State::Responded(response);
                                unblock_context(&context, &mut lock_token.token().downgrade());
                            }
                            _ => {
                                states.remove(tag as usize);
                            }
                        }

                        drop(states_lock);

                        if !callee_responsible.is_empty() {
                            let unpin = true;
                            let res =
                                AddrSpace::current()?.munmap(callee_responsible, unpin, token)?;
                            handle_notify_files(res, token);
                        }
                    }
                },
                // invalid state
                None => return Err(Error::new(EBADFD)),
            }
        }

        for fd in to_close {
            let _ = fd.try_close(token);
        }
        Ok(())
    }

    pub fn fevent(&self, flags: EventFlags, token: &mut CleanLockToken) -> Result<EventFlags> {
        // TODO: Should the root scheme also suppress events if `flags` does not contain
        // `EVENT_READ`?
        Ok(if self.todo.is_currently_empty(token) {
            EventFlags::empty()
        } else {
            EventFlags::EVENT_READ.intersection(flags)
        })
    }

    fn fmap_inner(
        &self,
        dst_addr_space: Arc<AddrSpaceWrapper>,
        file: usize,
        map: &Map,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let unaligned_size = map.size;

        if unaligned_size == 0 {
            return Err(Error::new(EINVAL));
        }

        let page_count = unaligned_size.div_ceil(PAGE_SIZE);

        if !map.address.is_multiple_of(PAGE_SIZE) {
            return Err(Error::new(EINVAL));
        };

        let fixed = map.flags.contains(MapFlags::MAP_FIXED)
            || map.flags.contains(MapFlags::MAP_FIXED_NOREPLACE);

        // Ferric Oxide: the mapping has to stay in user space. `AddrSpace::mmap` refuses such
        // spans, but the size and, with `MAP_FIXED`, the address come straight from user space,
        // and the syscall fuzzer reached this path with an address of 0xffff_ffff_ffff_f000.
        // Reject it here as well, before the scheme is asked to prepare anything.
        let Some(mapped_size) = page_count.checked_mul(PAGE_SIZE) else {
            return Err(Error::new(EINVAL));
        };
        if mapped_size > crate::USER_END_OFFSET {
            return Err(Error::new(EINVAL));
        }
        if fixed && PageSpan::validate(VirtualAddress::new(map.address), mapped_size).is_none() {
            return Err(Error::new(EINVAL));
        }

        let dst_base = (map.address != 0 || fixed)
            .then_some(Page::containing_address(VirtualAddress::new(map.address)));

        if !map.offset.is_multiple_of(PAGE_SIZE) {
            return Err(Error::new(EINVAL));
        }

        let src_address_space = {
            Arc::clone(
                self.context
                    .upgrade()
                    .ok_or(Error::new(ENODEV))?
                    .read(token.token())
                    .addr_space()?,
            )
        };
        if Arc::ptr_eq(&src_address_space, &dst_addr_space) {
            return Err(Error::new(EBUSY));
        }

        let (ctx, desc) = {
            let current_lock = context::current();
            let mut current = current_lock.read(token.token());
            let (context, mut token) = current.token_split();
            let mut files = context.files.read(token.token());
            let (files, mut token) = files.token_split();
            let desc = files.find_by_scheme(self.scheme_id, file, &mut token)?;
            (context.caller_ctx(), desc.description)
        };

        let response = self.call(
            ctx,
            Vec::new(),
            Opcode::MmapPrep,
            [
                file as u64,
                unaligned_size as u64,
                map.flags.bits() as u64,
                map.offset as u64,
            ],
            &mut PageSpan::empty(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        )?;

        // TODO: I've previously tested that this works, but because the scheme trait all of
        // Redox's schemes currently rely on doesn't allow one-way messages, there's no current
        // code using it.

        //let mapping_is_lazy = map.flags.contains(MapFlags::MAP_LAZY);
        let mapping_is_lazy = false;

        let base_page_opt = (!mapping_is_lazy).then_some(response.into_regular()?);

        let file_ref = GrantFileRef {
            description: desc,
            base_offset: map.offset,
        };

        let mut abort_flags = MunmapFlags::empty();
        abort_flags.set(
            MunmapFlags::NEEDS_SYNC,
            map.flags
                .contains(MapFlags::MAP_SHARED | MapFlags::PROT_WRITE),
        );

        let mut lock_token = token.token();
        let src = match base_page_opt {
            Some(base_addr) => Some({
                if base_addr % PAGE_SIZE != 0 {
                    let abort_ctx = context::current().read(token.token()).caller_ctx();
                    let _ = self.call(
                        abort_ctx,
                        Vec::new(),
                        Opcode::Munmap,
                        [
                            file as u64,
                            unaligned_size as u64,
                            abort_flags.bits() as u64,
                            map.offset as u64,
                        ],
                        &mut PageSpan::empty(),
                        token,
                        DEF_ALLOW_DIRECT_SWITCH,
                    );
                    return Err(Error::new(EINVAL));
                }
                let addr_space_lock = &src_address_space;
                BorrowedFmapSource {
                    src_base: Page::containing_address(VirtualAddress::new(base_addr)),
                    addr_space_lock,
                    addr_space_guard: addr_space_lock.acquire_write(lock_token.downgrade()),
                    mode: if map.flags.contains(MapFlags::MAP_SHARED) {
                        MmapMode::Shared
                    } else {
                        MmapMode::Cow
                    },
                }
            }),
            None => None,
        };

        let page_count_nz = NonZeroUsize::new(page_count).expect("already validated map.size != 0");
        let mut notify_files = UnmapVec::new();
        // TODO: Not a Lock ordering violation
        // we've checked Arc::ptr_eq(&src_address_space, &dst_addr_space) before,
        // but it's difficult to apply src.arquire_rewrite
        let mut clean_token = unsafe { CleanLockToken::new() };
        let mmap_res = {
            dst_addr_space.acquire_write(clean_token.downgrade()).mmap(
                &dst_addr_space,
                dst_base,
                page_count_nz,
                map.flags,
                Some(&mut notify_files),
                |dst_base, flags, mapper, flusher| {
                    Grant::borrow_fmap(
                        PageSpan::new(dst_base, page_count),
                        flags,
                        file_ref,
                        src,
                        &dst_addr_space,
                        mapper,
                        flusher,
                    )
                },
            )
        };
        let dst_base = match mmap_res {
            Ok(base) => base,
            Err(err) => {
                // Undo the scheme's `MmapPrep` reservation when installing the
                // grant fails (e.g. `MAP_FIXED_NOREPLACE` conflict or OOM).
                let abort_ctx = context::current().read(token.token()).caller_ctx();
                let _ = self.call(
                    abort_ctx,
                    Vec::new(),
                    Opcode::Munmap,
                    [
                        file as u64,
                        unaligned_size as u64,
                        abort_flags.bits() as u64,
                        map.offset as u64,
                    ],
                    &mut PageSpan::empty(),
                    token,
                    DEF_ALLOW_DIRECT_SWITCH,
                );
                return Err(err);
            }
        };

        handle_notify_files(notify_files, token);

        Ok(dst_base.start_address().data())
    }

    pub fn call_fdwrite(
        &self,
        descs: Vec<Arc<LockedFileDescription>>,
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        if metadata.is_empty() {
            return Err(Error::new(EINVAL));
        }
        let Some(verb) = SchemeSocketCall::try_from_raw(metadata[0] as usize) else {
            return Err(Error::new(EINVAL));
        };

        match verb {
            SchemeSocketCall::MoveFd => {
                if metadata.len() != 2 {
                    return Err(Error::new(EINVAL));
                }
                let mut movefd_flags = FmoveFdFlags::empty();
                if flags.contains(CallFlags::FD_EXCLUSIVE) {
                    movefd_flags |= FmoveFdFlags::EXCLUSIVE;
                }
                if flags.contains(CallFlags::FD_CLONE) {
                    movefd_flags |= FmoveFdFlags::CLONE;
                }
                self.handle_movefd(descs, metadata[1] as usize, movefd_flags, token)
            }
            _ => Err(Error::new(EINVAL)),
        }
    }

    fn handle_movefd(
        &self,
        descs: Vec<Arc<LockedFileDescription>>,
        request_id: usize,
        _flags: FmoveFdFlags,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let num_fds = descs.len();
        match self
            .states
            .lock(token.token())
            .get_mut(request_id)
            .ok_or(Error::new(EINVAL))?
        {
            &mut State::Waiting { ref mut fds, .. } => *fds = descs,
            _ => return Err(Error::new(ENOENT)),
        };

        Ok(num_fds)
    }

    pub fn call_fdread(
        &self,
        payload: UserSliceRw,
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        if metadata.is_empty() {
            return Err(Error::new(EINVAL));
        }
        // Gate the per-call diagnostic behind `syscall_debug` (`kernel.syscall_debug`,
        // default off, "very noisy; for debugging only"): it is on the hot path of every
        // scheme `fread`, and the `debug!` macro serializes unconditionally on ARM64/riscv64.
        #[cfg(feature = "syscall_debug")]
        crate::debug!(
            "call_fdread: payload: {} metadata: {}",
            payload.len(),
            metadata.len()
        );

        let Some(verb) = SchemeSocketCall::try_from_raw(metadata[0] as usize) else {
            return Err(Error::new(EINVAL));
        };

        match verb {
            SchemeSocketCall::ObtainFd => {
                if metadata.len() != 2 {
                    return Err(Error::new(EINVAL));
                }
                let mut obtainfd_flags = FobtainFdFlags::empty();
                if flags.contains(CallFlags::FD_UPPER) {
                    obtainfd_flags |= FobtainFdFlags::UPPER_TBL;
                }
                if flags.contains(CallFlags::FD_EXCLUSIVE) {
                    obtainfd_flags |= FobtainFdFlags::EXCLUSIVE;
                }
                self.handle_obtainfd(payload, metadata[1] as usize, obtainfd_flags, token)
            }
            _ => Err(Error::new(EINVAL)),
        }
    }

    fn handle_obtainfd(
        &self,
        payload: UserSliceRw,
        request_id: usize,
        _flags: FobtainFdFlags,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let descriptions = match self
            .states
            .lock(token.token())
            .get_mut(request_id)
            .ok_or(Error::new(EINVAL))?
        {
            &mut State::Waiting { ref mut fds, .. } => mem::take(fds),
            _ => return Err(Error::new(ENOENT)),
        };

        let mut token = token.downgrade();
        let num_fds = bulk_insert_fds(descriptions, payload, &mut token.token())?;

        Ok(num_fds)
    }

    pub fn into_drop(self, token: &mut CleanLockToken) {
        self.todo.condition.into_drop(token);
    }
}
pub struct CaptureGuard<const READ: bool, const WRITE: bool> {
    destroyed: bool,
    base: usize,
    len: usize,
    span: PageSpan,

    head: CopyInfo<READ, WRITE>,
    tail: CopyInfo<READ, WRITE>,
    /// Ferric Oxide: the copied middle pages of a buffer the caller only borrows.
    middle: Bounce,
    addrsp: Option<Arc<AddrSpaceWrapper>>,
}
impl<const READ: bool, const WRITE: bool> CaptureGuard<READ, WRITE> {
    fn base(&self) -> usize {
        self.base
    }
    fn len(&self) -> usize {
        self.len
    }
    fn span(&mut self) -> &mut PageSpan {
        &mut self.span
    }
}
struct CopyInfo<const READ: bool, const WRITE: bool> {
    src: Option<BorrowedHtBuf>,

    // TODO
    dst: Option<UserSlice<true, true>>,
}
impl<const READ: bool, const WRITE: bool> CaptureGuard<READ, WRITE> {
    fn release_inner_drop(&mut self, token: &mut CleanLockToken) -> Result<()> {
        let mut res = Ok(());
        let unpin = true;
        if let Some(addrsp) = self.addrsp.take() {
            if !self.span.is_empty() {
                res = addrsp.munmap(self.span, unpin, token).map(|res| {
                    handle_notify_files(res, token);
                });
            }
            if let Some(addrsp) = Arc::into_inner(addrsp) {
                addrsp.into_drop(token);
            }
        }
        if let Some(src) = self.head.src.take() {
            src.into_drop(token);
        }
        if let Some(src) = self.tail.src.take() {
            src.into_drop(token);
        }
        // Ferric Oxide: unmapped above, so the copy's frames can go (`release` forgets self).
        drop(mem::take(&mut self.middle));
        res
    }
    fn release_inner(&mut self, token: &mut CleanLockToken) -> Result<()> {
        if self.destroyed {
            return self.release_inner_drop(token);
        }
        self.destroyed = true;

        if self.base == DANGLING {
            return self.release_inner_drop(token);
        }

        // TODO: Encode src and dst better using const generics.
        if let CopyInfo {
            src: Some(ref src),
            dst: Some(ref mut dst),
        } = self.head
        {
            dst.copy_from_slice(&src.buf()[self.base % PAGE_SIZE..][..dst.len()])?;
        }
        if let CopyInfo {
            src: Some(ref src),
            dst: Some(ref mut dst),
        } = self.tail
        {
            dst.copy_from_slice(&src.buf()[..dst.len()])?;
        }
        // Ferric Oxide: see `capture_inner`.
        self.middle.write_back()?;
        self.release_inner_drop(token)
    }
    /// Copies back results and explicitly releases the captured resources.
    ///
    /// # Errors
    /// Returns a copy-back or unmapping error after attempting resource cleanup.
    /// A failed explicit release does not invoke the unexpected-Drop diagnostic.
    pub fn release(mut self, token: &mut CleanLockToken) -> Result<()> {
        let result = self.release_inner(token);
        // Copy-back can fault before release_inner reaches resource cleanup.
        // Explicit release still owns cleanup on that error path; it must not
        // invoke the unexpected-Drop diagnostic when returning the errno.
        let cleanup = self.release_inner_drop(token);

        // Safe to ignore as we're already dropped all that need drop
        let _ = ManuallyDrop::new(self);
        result.and(cleanup)
    }

    /// Unmaps the scheme-visible page first, copies `copy_len` bytes from the
    /// kernel-owned `head` buffer into `dst`, and releases the frame cleanly.
    #[cfg(feature = "linux_abi")]
    pub fn release_copy_to(
        mut self,
        dst: &mut [u8],
        copy_len: usize,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        self.destroyed = true;
        let mut unmap_res = Ok(());
        if let Some(addrsp) = self.addrsp.take() {
            let unpin = true;
            if !self.span.is_empty() {
                unmap_res = addrsp.munmap(self.span, unpin, token).map(|res| {
                    handle_notify_files(res, token);
                });
            }
            if let Some(addrsp) = Arc::into_inner(addrsp) {
                addrsp.into_drop(token);
            }
        }
        if let Some(src) = self.head.src.take() {
            let n = copy_len.min(dst.len()).min(self.len);
            if let (Some(d), Some(s)) = (dst.get_mut(..n), src.buf().get(..n)) {
                d.copy_from_slice(s);
            }
            src.into_drop(token);
        }
        if let Some(src) = self.tail.src.take() {
            src.into_drop(token);
        }
        drop(mem::take(&mut self.middle));
        let _ = ManuallyDrop::new(self);
        unmap_res
    }
}
impl<const READ: bool, const WRITE: bool> Drop for CaptureGuard<READ, WRITE> {
    fn drop(&mut self) {
        let mut token = unsafe { CleanLockToken::new() };
        let _ = self.release_inner(&mut token);
        #[cfg(feature = "drop_panic")]
        {
            panic!("CaptureGuard dropped");
        }
    }
}
/// base..base+size => page..page+page_count*PAGE_SIZE, offset
fn page_range_containing(base: usize, size: usize) -> (Page, usize, usize) {
    let first_page = Page::containing_address(VirtualAddress::new(base));
    let offset = base - first_page.start_address().data();

    (first_page, (size + offset).div_ceil(PAGE_SIZE), offset)
}

/// `UserInner` has to be wrapped
#[derive(Clone)]
pub struct UserScheme {
    pub(crate) inner: Arc<UserInner>,
}

impl UserScheme {
    pub fn new(inner: Arc<UserInner>) -> UserScheme {
        UserScheme { inner }
    }

    fn call_generic<const READ: bool, const WRITE: bool>(
        &self,
        opcode: Opcode,
        fds: &[usize],
        slice: UserSlice<READ, WRITE>,
        metadata: &[u64],
        mut on_response: impl FnMut(bool, &mut CleanLockToken),
        allow_direct_switch: bool,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let inner = self.inner.clone();

        let mut address = inner.capture_user(slice, token)?;
        let ctx = { context::current().read(token.token()).caller_ctx() };

        let mut sqe_flags = SqeFlags::empty();
        let mut last_arg = 0;
        if fds.len() == 2 {
            sqe_flags |= SqeFlags::MULTIPLE_IDS;
            last_arg = fds[1] as u64;
        } else if fds.len() > 2 || fds.is_empty() {
            return Err(Error::new(EINVAL));
        }

        let mut sqe = Sqe {
            opcode: opcode as u8,
            sqe_flags,
            _rsvd: 0,
            tag: inner.next_id(token)?,
            caller: ctx.pid as u64,
            args: [
                fds[0] as u64,
                address.base() as u64,
                address.len() as u64,
                0,
                0,
                last_arg,
            ],
        };

        if fds.len() == 2 {
            let dst = &mut sqe.args[3..5];
            let len = dst.len().min(metadata.len());
            dst[..len].copy_from_slice(&metadata[..len]);
        } else {
            let dst = &mut sqe.args[3..];
            let len = dst.len().min(metadata.len());
            dst[..len].copy_from_slice(&metadata[..len]);
        }

        match inner.call_inner(Vec::new(), sqe, address.span(), token, allow_direct_switch) {
            Ok(Response::Regular(res, _, notify_on_detach)) => {
                address.release(token)?;
                on_response(notify_on_detach, token);
                res
            }
            Ok(_) => {
                let _ = address.release(token);
                Err(Error::new(EIO))
            }
            Err(e) => {
                let _ = address.release(token);
                Err(e)
            }
        }
    }
}

impl KernelScheme for UserScheme {
    fn kopenat(
        &self,
        file: usize,
        path: super::StrOrBytes,
        flags: usize,
        fcntl_flags: u32,
        ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<OpenResult> {
        let mut address = self.inner.copy_and_capture_tail(path.as_bytes(), token)?;
        let result = self.inner.call(
            ctx,
            Vec::new(),
            Opcode::OpenAt,
            [file, address.base(), address.len(), flags, fcntl_flags as _],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );

        address.release(token)?;

        match result? {
            Response::Regular(res, fl, _) => Ok({
                let fd = res?;
                OpenResult::SchemeLocal(
                    fd,
                    InternalFlags::from_extra0(fl).ok_or(Error::new(EINVAL))?,
                )
            }),
            Response::Fd(desc) => Ok(OpenResult::External(desc)),
            Response::MultipleFds(_) => Err(Error::new(EIO)),
        }
    }

    fn unlinkat(
        &self,
        file: usize,
        path: &str,
        flags: usize,
        ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        let mut address = self.inner.copy_and_capture_tail(path.as_bytes(), token)?;
        match self.inner.call(
            ctx,
            Vec::new(),
            Opcode::UnlinkAt,
            [file, address.base(), address.len(), flags],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        ) {
            Ok(res) => {
                address.release(token)?;
                res.into_regular()
            }
            Err(e) => {
                let _ = address.release(token);
                Err(e)
            }
        }?;
        Ok(())
    }

    fn fsize(&self, file: usize, token: &mut CleanLockToken) -> Result<u64> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        self.inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fsize,
                [file],
                &mut PageSpan::empty(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular()
            .map(|o| o as u64)
    }

    fn fchown(&self, file: usize, uid: u32, gid: u32, token: &mut CleanLockToken) -> Result<()> {
        {
            let ctx = context::current();
            let cx = &ctx.read(token.token());
            // Ferric Oxide: allow UNCHANGED (-1) for either ID (`super::chown`).
            if !super::chown::chown_allowed(cx.euid, cx.egid, uid, gid) {
                return Err(Error::new(EPERM));
            }
        }

        let ctx = { context::current().read(token.token()).caller_ctx() };
        self.inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fchown,
                [file, uid as usize, gid as usize],
                &mut PageSpan::empty(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular()?;
        Ok(())
    }

    fn fcntl(
        &self,
        file: usize,
        cmd: usize,
        arg: usize,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        self.inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fcntl,
                [file, cmd, arg],
                &mut PageSpan::empty(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular()
    }

    fn fevent(
        &self,
        file: usize,
        flags: EventFlags,
        token: &mut CleanLockToken,
    ) -> Result<EventFlags> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        self.inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fevent,
                [file, flags.bits()],
                &mut PageSpan::empty(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular()
            .map(EventFlags::from_bits_truncate)
    }

    fn flink(
        &self,
        file: usize,
        path: &str,
        ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        let mut address = self.inner.copy_and_capture_tail(path.as_bytes(), token)?;
        match self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Flink,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        ) {
            Ok(res) => {
                address.release(token)?;
                res.into_regular()
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }?;
        Ok(())
    }

    fn frename(
        &self,
        file: usize,
        path: &str,
        ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        let mut address = self.inner.copy_and_capture_tail(path.as_bytes(), token)?;
        match self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Frename,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        ) {
            Ok(res) => {
                address.release(token)?;
                res.into_regular()
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }?;
        Ok(())
    }

    fn fsync(&self, file: usize, token: &mut CleanLockToken) -> Result<()> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        self.inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fsync,
                [file],
                &mut PageSpan::empty(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular()?;
        Ok(())
    }

    fn close(&self, id: usize, token: &mut CleanLockToken) -> Result<()> {
        // Ferric Oxide: the handle number may be reused, so it is no longer attached.
        #[cfg(feature = "page_cache")]
        super::pcache::closed(&self.inner, id);
        self.inner.todo.send(
            Sqe {
                opcode: Opcode::CloseMsg as u8,
                sqe_flags: SqeFlags::empty(),
                _rsvd: 0,
                tag: 0,
                args: [id as u64, 0, 0, 0, 0, 0],
                caller: 0, // TODO?
            },
            token,
        );

        event::trigger(
            self.inner.root_id,
            self.inner.scheme_id.get(),
            EVENT_READ,
            token,
        );

        Ok(())
    }

    fn detach(&self, id: usize, token: &mut CleanLockToken) -> Result<()> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        self.inner.todo.send(
            Sqe {
                opcode: Opcode::Detach as u8,
                sqe_flags: SqeFlags::empty(),
                _rsvd: 0,
                tag: 0,
                args: [id as u64, 0, 0, 0, 0, 0],
                caller: ctx.pid as u64,
            },
            token,
        );
        event::trigger(
            self.inner.root_id,
            self.inner.scheme_id.get(),
            EVENT_READ,
            token,
        );
        Ok(())
    }

    fn kdup(
        &self,
        file: usize,
        buf: UserSliceRo,
        ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<OpenResult> {
        let inner = self.inner.clone();
        let mut address = inner.capture_user(buf, token)?;
        let result = inner.call(
            ctx,
            Vec::new(),
            Opcode::Dup,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );

        address.release(token)?;

        match result? {
            Response::Regular(res, fl, _) => Ok({
                let fd = res?;
                OpenResult::SchemeLocal(
                    fd,
                    InternalFlags::from_extra0(fl).ok_or(Error::new(EINVAL))?,
                )
            }),
            Response::Fd(desc) => Ok(OpenResult::External(desc)),
            Response::MultipleFds(_) => Err(Error::new(EIO)),
        }
    }
    fn kfpath(&self, file: usize, buf: UserSliceWo, token: &mut CleanLockToken) -> Result<usize> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_user(buf, token)?;
        let result = self
            .inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fpath,
                [file, address.base(), address.len()],
                address.span(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular();
        address.release(token)?;
        result
    }

    fn kreadoff(
        &self,
        file: usize,
        buf: UserSliceWo,
        offset: u64,
        call_flags: u32,
        _stored_flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        // Ferric Oxide: a description the file system attached to a page cache object is read
        // from the cache (`kernel.pcache`).
        #[cfg(feature = "page_cache")]
        if let Some(result) = super::pcache::read_attached(&self.inner, file, buf, offset, token) {
            return result;
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };

        let mut address = self.inner.capture_user(buf, token)?;
        let result = self
            .inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Read,
                [
                    file as u64,
                    address.base() as u64,
                    address.len() as u64,
                    offset,
                    u64::from(call_flags),
                ],
                address.span(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular();
        address.release(token)?;

        result
    }

    fn kwriteoff(
        &self,
        file: usize,
        buf: UserSliceRo,
        offset: u64,
        call_flags: u32,
        _stored_flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        // Ferric Oxide: a description the file system attached to a page cache object for
        // writing may be written into the cache (`kernel.pcache`, `page_cache_writeback`).
        #[cfg(feature = "page_cache_writeback")]
        if let Some(result) =
            super::pcache::write_attached(&self.inner, file, buf, offset, call_flags, token)
        {
            return result;
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };

        let mut address = self.inner.capture_user(buf, token)?;
        let result = self
            .inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Write,
                [
                    file as u64,
                    address.base() as u64,
                    address.len() as u64,
                    offset,
                    u64::from(call_flags),
                ],
                address.span(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular();
        address.release(token)?;

        result
    }
    fn getdents(
        &self,
        _file: usize,
        _buf: UserSliceWo,
        _header_size: u16,
        _opaque_id_start: u64,
        _token: &mut CleanLockToken,
    ) -> Result<usize> {
        // SYS_FSTATVFS has been removed, so this should be unreachable for UserScheme which
        // overrides translate_stdfscall
        crate::error!("getdents should be unreachable for UserScheme");
        Err(Error::new(EBADFD))
    }
    fn kfstat(&self, file: usize, stat: UserSliceWo, token: &mut CleanLockToken) -> Result<()> {
        // Ferric Oxide: redox-scheme asserts that the buffer holds a whole Stat, so a short
        // buffer from any process would panic the daemon serving the file (the root file system,
        // say). Refuse it here, where every user scheme is covered.
        if stat.len() < size_of::<syscall::Stat>() {
            return Err(Error::new(EINVAL));
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_user(stat, token)?;
        let result = self
            .inner
            .call(
                ctx,
                Vec::new(),
                Opcode::Fstat,
                [file, address.base(), address.len()],
                address.span(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular();
        address.release(token)?;
        result.map(|_| ())
    }
    fn kfstatvfs(
        &self,
        _file: usize,
        _stat: UserSliceWo,
        _token: &mut CleanLockToken,
    ) -> Result<()> {
        // SYS_FSTATVFS has been removed, so this should be unreachable for UserScheme which
        // overrides translate_stdfscall
        crate::error!("kfstatvfs should be unreachable for UserScheme");
        Err(Error::new(EBADFD))
    }
    fn kfmap(
        &self,
        file: usize,
        addr_space: &Arc<AddrSpaceWrapper>,
        map: &Map,
        _consume: bool,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        self.inner
            .fmap_inner(Arc::clone(addr_space), file, map, token)
    }
    fn kfunmap(
        &self,
        number: usize,
        offset: usize,
        size: usize,
        flags: MunmapFlags,
        token: &mut CleanLockToken,
    ) -> Result<()> {
        let inner = self.inner.clone();

        let ctx = { context::current().read(token.token()).caller_ctx() };
        let res = inner.call(
            ctx,
            Vec::new(),
            Opcode::Munmap,
            [number, size, flags.bits(), offset],
            &mut PageSpan::empty(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        )?;

        res.into_regular()?;
        Ok(())
    }
    fn kcall(
        &self,
        fds: &[usize],
        payload: UserSliceRw,
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let allow_direct_switch =
            flags.contains(CallFlags::ALLOW_DIRECT_SWITCH) || DEF_ALLOW_DIRECT_SWITCH;

        if flags.contains(CallFlags::READ) {
            self.call_generic(
                Opcode::Call,
                fds,
                payload,
                metadata,
                |_, _| {},
                allow_direct_switch,
                token,
            )
        } else {
            let ro_slice = payload.reinterpret_unchecked::<true, false>();
            self.call_generic(
                Opcode::Call,
                fds,
                ro_slice,
                metadata,
                |_, _| {},
                allow_direct_switch,
                token,
            )
        }
    }
    fn kstdfscall(
        &self,
        fds: &[usize],
        kind: StdFsCallKind,
        desc: Arc<LockedFileDescription>,
        payload: UserSliceRw,
        flags: CallFlags,
        metadata: StdFsCallMeta,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        // Ferric Oxide: redox-scheme asserts that a GetLock payload is two u64s, so check it
        // here rather than let any caller panic the daemon (see kfstat).
        if kind == StdFsCallKind::GetLock && payload.len() != size_of::<[u64; 2]>() {
            return Err(Error::new(EINVAL));
        }
        let allow_direct_switch =
            flags.contains(CallFlags::ALLOW_DIRECT_SWITCH) || DEF_ALLOW_DIRECT_SWITCH;

        let on_response = |notify_on_detach: bool, token: &mut CleanLockToken| {
            desc.write(token.token())
                .internal_flags
                .set(InternalFlags::NOTIFY_ON_NEXT_DETACH, notify_on_detach);
        };

        if flags.contains(CallFlags::READ) {
            self.call_generic(
                Opcode::StdFsCall,
                fds,
                payload,
                &metadata,
                on_response,
                allow_direct_switch,
                token,
            )
        } else {
            let ro_slice = payload.reinterpret_unchecked::<true, false>();
            self.call_generic(
                Opcode::StdFsCall,
                fds,
                ro_slice,
                &metadata,
                on_response,
                allow_direct_switch,
                token,
            )
        }
    }

    fn kfdwrite(
        &self,
        number: usize,
        descs: Vec<Arc<LockedFileDescription>>,
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let inner = self.inner.clone();

        let mut sendfd_flags = SendFdFlags::empty();
        if flags.contains(CallFlags::FD_EXCLUSIVE) {
            sendfd_flags |= SendFdFlags::EXCLUSIVE;
        }

        let ctx = { context::current().read(token.token()).caller_ctx() };
        let len = descs.len();
        inner
            .call(
                ctx,
                descs,
                Opcode::Sendfd,
                [
                    number,
                    sendfd_flags.bits(),
                    *metadata.first().unwrap_or(&0) as usize,
                    len,
                ],
                &mut PageSpan::empty(),
                token,
                DEF_ALLOW_DIRECT_SWITCH,
            )?
            .into_regular()
    }
    fn kfdread(
        &self,
        id: usize,
        payload: UserSliceRw,
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let inner = self.inner.clone();
        if !payload.len().is_multiple_of(size_of::<usize>()) {
            return Err(Error::new(EINVAL));
        }

        let mut recvfd_flags = RecvFdFlags::empty();
        if flags.contains(CallFlags::FD_UPPER) {
            recvfd_flags |= RecvFdFlags::UPPER_TBL;
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let len = payload.len() / size_of::<usize>();
        let res = inner.call(
            ctx,
            Vec::new(),
            Opcode::Recvfd,
            [
                id,
                recvfd_flags.bits(),
                len,
                *metadata.first().unwrap_or(&0) as usize,
                *metadata.get(1).unwrap_or(&0) as usize,
            ],
            &mut PageSpan::empty(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        )?;

        let descriptions_opt = match res {
            Response::Regular(res, _, _) => {
                return match res {
                    Ok(_) => Err(Error::new(EIO)),
                    Err(e) => Err(e),
                }
            }
            Response::Fd(_) => return Err(Error::new(EIO)),
            Response::MultipleFds(fds) => fds,
        };

        let mut token = token.downgrade();
        let num_fds = if let Some(descriptions) = descriptions_opt {
            bulk_insert_fds(descriptions, payload, &mut token)?
        } else {
            0
        };

        Ok(num_fds)
    }

    fn translate_std_fs_call(
        &self,
        fds: &[usize],
        desc: Arc<LockedFileDescription>,
        payload: UserSliceRw,
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let &[kind, arg1, arg2, ..] = metadata else {
            return Err(Error::new(EINVAL));
        };
        let Some(kind) = StdFsCallKind::try_from_raw(kind as u8) else {
            return Err(Error::new(EOPNOTSUPP));
        };
        let metadata = StdFsCallMeta::new(kind, arg1, arg2);
        self.kstdfscall(fds, kind, desc, payload, flags, metadata, token)
    }

    #[cfg(feature = "linux_abi")]
    fn fstat_kernel(
        &self,
        file: usize,
        token: &mut CleanLockToken,
    ) -> Result<crate::scheme::KernelStat> {
        let mut st = syscall::data::Stat::default();
        let stat_len = size_of::<syscall::data::Stat>();
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_kernel_wo(stat_len, token)?;
        let call_res = self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Fstat,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        match call_res.and_then(Response::into_regular) {
            Ok(_) => {
                address.release_copy_to(&mut st, stat_len, token)?;
                let raw_dev = st.st_dev;
                st.st_dev = self.inner.scheme_id.get() as u64;
                let rdev = match st.st_mode & syscall::flag::MODE_TYPE {
                    syscall::flag::MODE_CHR | 0x6000 => raw_dev,
                    _ => 0,
                };
                Ok(crate::scheme::KernelStat { stat: st, rdev })
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }
    }

    #[cfg(feature = "linux_abi")]
    fn fstatvfs_kernel(
        &self,
        file: usize,
        token: &mut CleanLockToken,
    ) -> Result<syscall::data::StatVfs> {
        let mut st = syscall::data::StatVfs::default();
        let st_len = size_of::<syscall::data::StatVfs>();
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_kernel_wo(st_len, token)?;
        let call_res = self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Fstatvfs,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        match call_res.and_then(Response::into_regular) {
            Ok(_) => {
                address.release_copy_to(&mut st, st_len, token)?;
                Ok(st)
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }
    }

    #[cfg(feature = "linux_abi")]
    fn fpath_kernel(
        &self,
        file: usize,
        buf: &mut [u8],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let req_len = buf.len().min(PAGE_SIZE);
        if req_len == 0 {
            return Ok(0);
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_kernel_wo(req_len, token)?;
        let call_res = self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Fpath,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        match call_res.and_then(Response::into_regular) {
            Ok(n) => {
                address.release_copy_to(buf, n, token)?;
                Ok(n.min(req_len))
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }
    }

    #[cfg(feature = "linux_abi")]
    fn read_kernel(
        &self,
        file: usize,
        buf: &mut [u8],
        offset: u64,
        flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let req_len = buf.len().min(PAGE_SIZE);
        if req_len == 0 {
            return Ok(0);
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_kernel_wo(req_len, token)?;
        let call_res = self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Read,
            [
                file as u64,
                address.base() as u64,
                address.len() as u64,
                offset,
                u64::from(flags),
            ],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        match call_res.and_then(Response::into_regular) {
            Ok(n) => {
                address.release_copy_to(buf, n, token)?;
                Ok(n.min(req_len))
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }
    }

    #[cfg(feature = "linux_abi")]
    fn getdents_kernel(
        &self,
        file: usize,
        buf: &mut [u8],
        header_size: u16,
        opaque_id_start: u64,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let req_len = buf.len().min(PAGE_SIZE);
        if req_len == 0 {
            return Ok(0);
        }
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_kernel_wo(req_len, token)?;
        let meta = StdFsCallMeta::new(
            StdFsCallKind::Getdents,
            opaque_id_start,
            u64::from(header_size),
        );
        let sqe = Sqe {
            opcode: Opcode::StdFsCall as u8,
            sqe_flags: SqeFlags::empty(),
            _rsvd: 0,
            tag: match self.inner.next_id(token) {
                Ok(t) => t,
                Err(err) => {
                    let _ = address.release(token);
                    return Err(err);
                }
            },
            caller: ctx.pid as u64,
            args: [
                file as u64,
                address.base() as u64,
                address.len() as u64,
                meta[0],
                meta[1],
                meta[2],
            ],
        };
        let call_res = self.inner.call_inner(
            Vec::new(),
            sqe,
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        match call_res.and_then(Response::into_regular) {
            Ok(n) => {
                address.release_copy_to(buf, n, token)?;
                Ok(n.min(req_len))
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }
    }

    #[cfg(feature = "linux_abi")]
    fn ftruncate_kernel(&self, file: usize, len: u64, token: &mut CleanLockToken) -> Result<()> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let meta = StdFsCallMeta::new(StdFsCallKind::Ftruncate, len, 0);
        let sqe = Sqe {
            opcode: Opcode::StdFsCall as u8,
            sqe_flags: SqeFlags::empty(),
            _rsvd: 0,
            tag: self.inner.next_id(token)?,
            caller: ctx.pid as u64,
            args: [file as u64, DANGLING as u64, 0, meta[0], meta[1], meta[2]],
        };
        let res = self.inner.call_inner(
            Vec::new(),
            sqe,
            &mut PageSpan::empty(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        )?;
        res.into_regular()?;
        Ok(())
    }

    #[cfg(feature = "linux_abi")]
    fn fchmod_kernel(&self, file: usize, mode: u16, token: &mut CleanLockToken) -> Result<()> {
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let meta = StdFsCallMeta::new(StdFsCallKind::Fchmod, u64::from(mode), 0);
        let sqe = Sqe {
            opcode: Opcode::StdFsCall as u8,
            sqe_flags: SqeFlags::empty(),
            _rsvd: 0,
            tag: self.inner.next_id(token)?,
            caller: ctx.pid as u64,
            args: [file as u64, DANGLING as u64, 0, meta[0], meta[1], meta[2]],
        };
        let res = self.inner.call_inner(
            Vec::new(),
            sqe,
            &mut PageSpan::empty(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        )?;
        res.into_regular()?;
        Ok(())
    }

    #[cfg(feature = "linux_abi")]
    fn futimens_kernel(
        &self,
        file: usize,
        times: &[syscall::data::TimeSpec; 2],
        token: &mut CleanLockToken,
    ) -> Result<()> {
        const _: () = assert!(core::mem::size_of::<syscall::data::TimeSpec>() == 16);
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let meta = StdFsCallMeta::new(StdFsCallKind::Futimens, 0, 0);
        // Serialize explicitly into a zero-initialized buffer so the 4 bytes of
        // trailing struct padding in each `TimeSpec` never leak stack contents.
        let mut raw = [0u8; 32];
        for (slot, ts) in raw.chunks_exact_mut(16).zip(times.iter()) {
            let (sec_dst, rest) = slot.split_at_mut(8);
            sec_dst.copy_from_slice(&ts.tv_sec.to_ne_bytes());
            if let Some(nsec_dst) = rest.get_mut(..4) {
                nsec_dst.copy_from_slice(&ts.tv_nsec.to_ne_bytes());
            }
        }
        let mut address = self.inner.copy_and_capture_tail(&raw, token)?;
        let sqe = Sqe {
            opcode: Opcode::StdFsCall as u8,
            sqe_flags: SqeFlags::empty(),
            _rsvd: 0,
            tag: self.inner.next_id(token)?,
            caller: ctx.pid as u64,
            args: [
                file as u64,
                address.base() as u64,
                address.len() as u64,
                meta[0],
                meta[1],
                meta[2],
            ],
        };
        let call_res = self.inner.call_inner(
            Vec::new(),
            sqe,
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        address.release(token)?;
        call_res?.into_regular()?;
        Ok(())
    }

    #[cfg(feature = "linux_abi")]
    fn write_kernel(
        &self,
        file: usize,
        buf: &[u8],
        offset: u64,
        flags: u32,
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let req_len = buf.len().min(PAGE_SIZE);
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.copy_and_capture_tail(&buf[..req_len], token)?;
        let call_res = self.inner.call(
            ctx,
            Vec::new(),
            Opcode::Write,
            [
                file,
                address.base(),
                address.len(),
                offset as usize,
                flags as usize,
            ],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        address.release(token)?;
        call_res?.into_regular()
    }

    #[cfg(feature = "linux_abi")]
    fn dup_kernel(
        &self,
        file: usize,
        buf: &[u8],
        ctx: CallerCtx,
        token: &mut CleanLockToken,
    ) -> Result<OpenResult> {
        let inner = self.inner.clone();
        let mut address = inner.copy_and_capture_tail(buf, token)?;
        let result = inner.call(
            ctx,
            Vec::new(),
            Opcode::Dup,
            [file, address.base(), address.len()],
            address.span(),
            token,
            DEF_ALLOW_DIRECT_SWITCH,
        );
        address.release(token)?;
        match result? {
            Response::Regular(res, fl, _) => Ok({
                let fd = res?;
                OpenResult::SchemeLocal(
                    fd,
                    InternalFlags::from_extra0(fl).ok_or(Error::new(EINVAL))?,
                )
            }),
            Response::Fd(desc) => Ok(OpenResult::External(desc)),
            Response::MultipleFds(_) => Err(Error::new(EIO)),
        }
    }

    #[cfg(feature = "linux_abi")]
    fn call_kernel(
        &self,
        id: usize,
        buf: &mut [u8],
        flags: CallFlags,
        metadata: &[u64],
        token: &mut CleanLockToken,
    ) -> Result<usize> {
        let len = buf.len();
        if len > PAGE_SIZE {
            return Err(Error::new(EINVAL));
        }
        let init = if !buf.is_empty() && flags.contains(CallFlags::WRITE) {
            Some(&*buf)
        } else {
            None
        };
        let ctx = { context::current().read(token.token()).caller_ctx() };
        let mut address = self.inner.capture_kernel_rw(len, init, token)?;
        let tag = match self.inner.next_id(token) {
            Ok(t) => t,
            Err(err) => {
                let _ = address.release(token);
                return Err(err);
            }
        };
        let sqe = Sqe {
            opcode: Opcode::Call as u8,
            sqe_flags: SqeFlags::empty(),
            _rsvd: 0,
            tag,
            caller: ctx.pid as u64,
            args: [
                id as u64,
                address.base() as u64,
                address.len() as u64,
                *metadata.first().unwrap_or(&0),
                *metadata.get(1).unwrap_or(&0),
                *metadata.get(2).unwrap_or(&0),
            ],
        };
        let allow_direct_switch =
            flags.contains(CallFlags::ALLOW_DIRECT_SWITCH) || DEF_ALLOW_DIRECT_SWITCH;
        let call_res =
            self.inner
                .call_inner(Vec::new(), sqe, address.span(), token, allow_direct_switch);
        match call_res.and_then(Response::into_regular) {
            Ok(ret) => {
                if !buf.is_empty() && flags.contains(CallFlags::READ) {
                    address.release_copy_to(buf, len, token)?;
                } else {
                    address.release(token)?;
                }
                Ok(ret)
            }
            Err(err) => {
                let _ = address.release(token);
                Err(err)
            }
        }
    }
}

trait Args: Copy {
    fn args(self) -> [u64; 6];
}
impl<const N: usize> Args for [u64; N] {
    fn args(self) -> [u64; 6] {
        const { assert!(N <= 6) };
        core::array::from_fn(|i| self.get(i).copied().unwrap_or(0))
    }
}
impl<const N: usize> Args for [usize; N] {
    fn args(self) -> [u64; 6] {
        self.map(|s| s as u64).args()
    }
}

// TODO: Find a better way to do authentication. No scheme call currently uses arg 5 but this will
// likely change. Ideally this mechanism would also allow the scheme to query the supplementary
// group list.
fn uid_gid_hack_merge([uid, gid]: [u32; 2]) -> u64 {
    u64::from(uid) | (u64::from(gid) << 32)
}
fn current_uid_gid(token: &mut CleanLockToken) -> [u32; 2] {
    let ctx = context::current();
    let p = &ctx.read(token.token());
    [p.euid, p.egid]
}
