//! Completion ownership for a blocked kernel-to-user scheme call.
//!
//! [`UserInner::call_inner`](crate::scheme::user::UserInner) parks the calling context
//! while a scheme handler owns the request.
//! [`BlockedCall`](crate::scheme::completion::BlockedCall) binds the shared
//! [`ferric_sched_core::completion::SchemeRequest`] ownership state machine to
//! that path: dispatch hands the request to the handler, a caller wake or
//! signal moves it to `CancelRequested`, and the handler's reply completes or
//! acknowledges cancellation before ownership is released exactly once. A
//! retained or blocked handler keeps the request owned, and a stale wake that
//! arrives after release is rejected instead of resuming the caller under an
//! old owner.

#![forbid(unsafe_code)]

use ferric_sched_core::completion::{CompletionError, SchemeRequest};

/// One blocked scheme call's completion ownership.
///
/// Created with [`Self::dispatched`] immediately before the request enters the
/// scheme queue. The wrapper is not `Clone`; one value carries the release
/// right, matching the kernel's single state slot for a request tag.
#[derive(Debug)]
pub(crate) struct BlockedCall {
    request: SchemeRequest,
}

impl BlockedCall {
    /// Creates an owned request and hands it to the scheme handler queue.
    pub(crate) fn dispatched() -> Self {
        let mut request = SchemeRequest::new();
        request
            .dispatch()
            .expect("a newly created scheme request is pending and dispatches");
        Self { request }
    }

    /// Returns whether the blocked caller requested cancellation.
    ///
    /// The reply path uses this to normalize a canceled handler's `ECANCELED`
    /// response and to require handler acknowledgement.
    pub(crate) fn cancel_requested(&self) -> bool {
        self.request.cancel_requested()
    }

    /// Requests cancellation after the request was handed to the handler.
    ///
    /// A stale wake on an already settled or released request returns a typed
    /// error instead of re-entering the canceled state under an old owner.
    ///
    /// # Errors
    ///
    /// Returns the state machine's [`CompletionError`] when the request cannot
    /// accept cancellation in its current state.
    pub(crate) fn request_cancel(&mut self) -> Result<(), CompletionError> {
        self.request.cancel()
    }

    /// Settles the handler's reply, acknowledging cancellation when requested.
    ///
    /// # Errors
    ///
    /// Returns the underlying [`CompletionError`] when the request is not in a
    /// state a handler reply can settle (for example after release).
    pub(crate) fn settle_reply(&mut self) -> Result<(), CompletionError> {
        if self.request.cancel_requested() {
            self.request.acknowledge_cancel()
        } else {
            self.request.complete()
        }
    }

    /// Releases the request's ownership exactly once after a settled reply.
    ///
    /// # Errors
    ///
    /// Returns [`CompletionError::Outstanding`] before a reply settles the
    /// request and [`CompletionError::AlreadyReleased`] on a duplicate release.
    pub(crate) fn release(&mut self) -> Result<(), CompletionError> {
        self.request.release()
    }
}
