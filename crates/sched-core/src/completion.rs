//! Scheme request completion and cancellation ownership.
//!
//! A scheme call has two owners while it is in flight: the kernel owns the
//! request's caller resources (credentials, address space, mappings, buffers),
//! and a scheme handler may hold a reference to the request while running or
//! blocked. [`SchemeRequest`] models that shared lifetime as one explicit,
//! host-testable state machine so a future waiter and a blocking adapter can
//! agree on exactly one terminal outcome and exactly one resource release.
//!
//! ```text
//!                    dispatch
//!   Pending ─────────────────────────► Dispatched ── complete ──► Completed ── release ──┐
//!      │                                  │    ▲                                            │
//!      │ cancel                           │    │ cancel / complete requested                 │
//!      ▼                                  │    │                                            ▼
//!   Cancelled ◄── acknowledge_cancel ─ CancelRequested                                   Released
//!      ▲                                     │                                            ▲
//!      │ handler_cancel                      │ handler_cancel                             │
//!      └─────────────────────────────────────┘                                            │
//!   Cancelled ─────────────────────────────────────────────────── release ────────────────┘
//! ```
//!
//! ## Invariants
//!
//! - **The kernel retains ownership while the handler is blocked.**
//!   [`SchemeRequest::owns_resources`] is true in every state except
//!   [`RequestState::Released`]. While a request is `Pending`, `Dispatched` or
//!   `CancelRequested`, [`SchemeRequest::release`] returns
//!   [`CompletionError::Outstanding`] rather than freeing storage the handler
//!   may still reference.
//! - **Cancellation before dispatch settles immediately.** A `Pending` request
//!   has no handler, so [`SchemeRequest::cancel`] moves it directly to
//!   `Cancelled`.
//! - **Cancellation after dispatch is acknowledged.** Cancelling a `Dispatched`
//!   request moves it to `CancelRequested`. The handler observes that state
//!   through [`SchemeRequest::cancel_requested`] and stops using the request
//!   before calling [`SchemeRequest::acknowledge_cancel`] (or
//!   [`SchemeRequest::handler_cancel`] when it aborts). Only then is the outcome
//!   committed as [`RequestOutcome::Cancelled`] and release permitted.
//! - **Exactly one outcome wins.** Completion and cancellation race through
//!   serialized transitions: the first accepted transition commits the outcome,
//!   and every contradictory or duplicate transition fails with a typed
//!   [`CompletionError`] (double complete, complete after cancel, cancel after
//!   complete, duplicate acknowledgement, and so on). Late replies after
//!   cancellation or release therefore cannot replace the winner or free
//!   resources a second time.
//! - **Ownership is released exactly once.** [`SchemeRequest::release`]
//!   succeeds once from `Completed` or `Cancelled`, moves to `Released` and
//!   rejects every later release with [`CompletionError::AlreadyReleased`].
//!   The committed outcome stays readable through [`SchemeRequest::outcome`]
//!   for a wake/resume path even after release.
//! - **Single owner.** [`SchemeRequest`] is deliberately not `Clone` or `Copy`:
//!   one value carries the release right, so cloning the handle cannot create a
//!   second successful release.
//!
//! The module is allocation-free, `no_std`, dependency-free and contains no
//! `unsafe`. It defines the request-scoped ownership protocol for issue
//! [#182]; the kernel's blocked scheme call path wraps it in
//! `crates/kernel/src/scheme/completion.rs`, and wiring ring futures,
//! cancellation messages and teardown remains follow-up work.
//!
//! [#182]: https://github.com/rexlunae/ferric-oxide/issues/182
//!
//! # Examples
//!
//! ```
//! use ferric_sched_core::completion::{
//!     CompletionError, RequestOutcome, RequestState, SchemeRequest,
//! };
//!
//! let mut request = SchemeRequest::new();
//! assert_eq!(request.state(), RequestState::Pending);
//! request.dispatch().expect("a pending request dispatches");
//!
//! // The handler is blocked; the kernel still owns the request's resources.
//! assert!(request.owns_resources());
//! assert_eq!(request.release(), Err(CompletionError::Outstanding));
//!
//! // The kernel requests cancellation; the handler observes and acknowledges it.
//! request.cancel().expect("a dispatched request accepts cancellation");
//! assert!(request.cancel_requested());
//! request
//!     .acknowledge_cancel()
//!     .expect("the handler acknowledges cancellation");
//! assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));
//!
//! request.release().expect("a settled request releases once");
//! assert_eq!(request.release(), Err(CompletionError::AlreadyReleased));
//! ```

use core::fmt;

/// Lifecycle state of one scheme request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RequestState {
    /// Created by the kernel but not yet handed to a scheme handler.
    Pending,
    /// Handed to a scheme handler, which may be running or blocked.
    Dispatched,
    /// A handler-owned request has been asked to cancel and must be observed
    /// and acknowledged before resources can be released.
    CancelRequested,
    /// The handler completed the request. The outcome is committed and
    /// resources remain owned until [`SchemeRequest::release`].
    Completed,
    /// The request was cancelled before dispatch, by its handler, or after the
    /// handler acknowledged a cancellation request. Resources remain owned
    /// until [`SchemeRequest::release`].
    Cancelled,
    /// Ownership was released exactly once. No further transition is allowed.
    Released,
}

/// Terminal outcome a wake/resume path observes for a settled request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RequestOutcome {
    /// The scheme handler produced a completion.
    Completed,
    /// The request was cancelled before it could complete.
    Cancelled,
}

/// Why a scheme request transition was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CompletionError {
    /// The request was already handed to a scheme handler.
    AlreadyDispatched,
    /// The request already completed; a duplicate completion or late
    /// cancellation is rejected.
    AlreadyCompleted,
    /// The request was already cancelled.
    AlreadyCancelled,
    /// A cancellation request is pending and the handler has not acknowledged
    /// it yet.
    CancelPending,
    /// The action requires a dispatched handler, but the request is still
    /// pending.
    NotDispatched,
    /// The handler acknowledged a cancellation that was not requested.
    NotCancelling,
    /// The request still owns resources or an outstanding handler, so release
    /// is not allowed.
    Outstanding,
    /// Ownership was already released exactly once.
    AlreadyReleased,
    /// No terminal outcome has been committed yet.
    NotSettled,
}

impl fmt::Display for CompletionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::AlreadyDispatched => "scheme request was already dispatched",
            Self::AlreadyCompleted => "scheme request already completed",
            Self::AlreadyCancelled => "scheme request was already cancelled",
            Self::CancelPending => "scheme request cancellation is still pending",
            Self::NotDispatched => "scheme request has not been dispatched to a handler",
            Self::NotCancelling => "scheme request has no cancellation to acknowledge",
            Self::Outstanding => "scheme request still owns resources and cannot be released",
            Self::AlreadyReleased => "scheme request ownership was already released",
            Self::NotSettled => "scheme request has no terminal outcome yet",
        };
        f.write_str(message)
    }
}

impl core::error::Error for CompletionError {}

/// Kernel ownership and completion state of one scheme request.
///
/// Create a request with [`SchemeRequest::new`], hand it to a handler with
/// [`SchemeRequest::dispatch`], settle it through completion or cancellation,
/// and release its resources once with [`SchemeRequest::release`]. The type is
/// the single owner of the release right and is deliberately not `Clone` or
/// `Copy`. See the [module documentation](self) for the state diagram and
/// invariants.
#[derive(Debug)]
pub struct SchemeRequest {
    state: RequestState,
    outcome: Option<RequestOutcome>,
}

impl Default for SchemeRequest {
    fn default() -> Self {
        Self::new()
    }
}

impl SchemeRequest {
    /// Creates a pending request owned by the kernel.
    ///
    /// No handler has seen the request and no outcome exists yet.
    pub const fn new() -> Self {
        Self {
            state: RequestState::Pending,
            outcome: None,
        }
    }

    /// Returns the current lifecycle state.
    pub const fn state(&self) -> RequestState {
        self.state
    }

    /// Returns whether the kernel still owns the request's resources.
    ///
    /// True until [`Self::release`] succeeds. The handler may reference the
    /// request while it is `Dispatched` or `CancelRequested`, so ownership is
    /// kept even if the waiting future is dropped or a cancellation request is
    /// accepted.
    pub const fn owns_resources(&self) -> bool {
        !matches!(self.state, RequestState::Released)
    }

    /// Returns whether a dispatched handler has an unacknowledged cancellation
    /// request.
    ///
    /// A handler polls this to observe cancellation before acknowledging it
    /// with [`Self::acknowledge_cancel`] or aborting with
    /// [`Self::handler_cancel`].
    pub const fn cancel_requested(&self) -> bool {
        matches!(self.state, RequestState::CancelRequested)
    }

    /// Returns the terminal outcome once one is committed.
    ///
    /// Available in `Completed`, `Cancelled` and `Released`. The outcome
    /// remains observable after release so a wake/resume path can read it
    /// without touching released resources.
    ///
    /// # Errors
    ///
    /// Returns [`CompletionError::NotSettled`] while the request is `Pending`,
    /// `Dispatched` or `CancelRequested`.
    pub const fn outcome(&self) -> Result<RequestOutcome, CompletionError> {
        match self.outcome {
            Some(outcome) => Ok(outcome),
            None => Err(CompletionError::NotSettled),
        }
    }

    /// Hands a pending request to a scheme handler.
    ///
    /// The kernel keeps resource ownership after dispatch. The request stays
    /// outstanding until the handler completes it, aborts it, or acknowledges
    /// a cancellation request.
    ///
    /// # Errors
    ///
    /// - [`CompletionError::AlreadyDispatched`] if the request is already
    ///   dispatched.
    /// - [`CompletionError::CancelPending`] if cancellation was requested
    ///   while dispatched.
    /// - [`CompletionError::AlreadyCompleted`] or
    ///   [`CompletionError::AlreadyCancelled`] if the outcome is settled.
    /// - [`CompletionError::AlreadyReleased`] after release.
    pub fn dispatch(&mut self) -> Result<(), CompletionError> {
        match self.state {
            RequestState::Pending => {
                self.state = RequestState::Dispatched;
                Ok(())
            }
            RequestState::Dispatched => Err(CompletionError::AlreadyDispatched),
            RequestState::CancelRequested => Err(CompletionError::CancelPending),
            RequestState::Completed => Err(CompletionError::AlreadyCompleted),
            RequestState::Cancelled => Err(CompletionError::AlreadyCancelled),
            RequestState::Released => Err(CompletionError::AlreadyReleased),
        }
    }

    /// Completes a dispatched request from its scheme handler.
    ///
    /// Commits [`RequestOutcome::Completed`] exactly once. The caller releases
    /// resources later with [`Self::release`].
    ///
    /// # Errors
    ///
    /// - [`CompletionError::NotDispatched`] if the request is still pending.
    /// - [`CompletionError::CancelPending`] if cancellation was requested and
    ///   the handler has not acknowledged it; the handler must acknowledge the
    ///   cancellation instead.
    /// - [`CompletionError::AlreadyCompleted`] on a duplicate completion.
    /// - [`CompletionError::AlreadyCancelled`] if cancellation already won.
    /// - [`CompletionError::AlreadyReleased`] after release.
    pub fn complete(&mut self) -> Result<(), CompletionError> {
        match self.state {
            RequestState::Pending => Err(CompletionError::NotDispatched),
            RequestState::Dispatched => {
                self.settle(RequestOutcome::Completed);
                Ok(())
            }
            RequestState::CancelRequested => Err(CompletionError::CancelPending),
            RequestState::Completed => Err(CompletionError::AlreadyCompleted),
            RequestState::Cancelled => Err(CompletionError::AlreadyCancelled),
            RequestState::Released => Err(CompletionError::AlreadyReleased),
        }
    }

    /// Requests cancellation from the kernel or request-owner side.
    ///
    /// A pending request has no handler and settles immediately as
    /// [`RequestOutcome::Cancelled`]. A dispatched request moves to
    /// `CancelRequested`: the handler may still be using caller buffers, so
    /// the outcome remains unsettled and release remains forbidden until the
    /// handler calls [`Self::acknowledge_cancel`] or
    /// [`Self::handler_cancel`].
    ///
    /// # Errors
    ///
    /// - [`CompletionError::CancelPending`] if cancellation was already
    ///   requested and is awaiting acknowledgement.
    /// - [`CompletionError::AlreadyCompleted`] if completion already won.
    /// - [`CompletionError::AlreadyCancelled`] if the request is already
    ///   cancelled.
    /// - [`CompletionError::AlreadyReleased`] after release.
    pub fn cancel(&mut self) -> Result<(), CompletionError> {
        match self.state {
            RequestState::Pending => {
                self.settle(RequestOutcome::Cancelled);
                Ok(())
            }
            RequestState::Dispatched => {
                self.state = RequestState::CancelRequested;
                Ok(())
            }
            RequestState::CancelRequested => Err(CompletionError::CancelPending),
            RequestState::Completed => Err(CompletionError::AlreadyCompleted),
            RequestState::Cancelled => Err(CompletionError::AlreadyCancelled),
            RequestState::Released => Err(CompletionError::AlreadyReleased),
        }
    }

    /// Cancels a dispatched request from the handler side.
    ///
    /// Used when the handler aborts its work or dies while it owns the request.
    /// It also settles a pending cancellation request because the handler has
    /// stopped using the request.
    ///
    /// # Errors
    ///
    /// - [`CompletionError::NotDispatched`] if the request is still pending.
    /// - [`CompletionError::AlreadyCompleted`] if completion already won.
    /// - [`CompletionError::AlreadyCancelled`] if cancellation already won.
    /// - [`CompletionError::AlreadyReleased`] after release.
    pub fn handler_cancel(&mut self) -> Result<(), CompletionError> {
        match self.state {
            RequestState::Pending => Err(CompletionError::NotDispatched),
            RequestState::Dispatched | RequestState::CancelRequested => {
                self.settle(RequestOutcome::Cancelled);
                Ok(())
            }
            RequestState::Completed => Err(CompletionError::AlreadyCompleted),
            RequestState::Cancelled => Err(CompletionError::AlreadyCancelled),
            RequestState::Released => Err(CompletionError::AlreadyReleased),
        }
    }

    /// Acknowledges a cancellation request after the handler observed it.
    ///
    /// A handler checks [`Self::cancel_requested`] and calls this once it has
    /// stopped using the request's resources. Commits
    /// [`RequestOutcome::Cancelled`].
    ///
    /// # Errors
    ///
    /// - [`CompletionError::NotDispatched`] if the request is still pending.
    /// - [`CompletionError::NotCancelling`] if no cancellation was requested.
    /// - [`CompletionError::AlreadyCompleted`] if completion already won.
    /// - [`CompletionError::AlreadyCancelled`] if the cancellation was already
    ///   settled.
    /// - [`CompletionError::AlreadyReleased`] after release.
    pub fn acknowledge_cancel(&mut self) -> Result<(), CompletionError> {
        match self.state {
            RequestState::Pending => Err(CompletionError::NotDispatched),
            RequestState::Dispatched => Err(CompletionError::NotCancelling),
            RequestState::CancelRequested => {
                self.settle(RequestOutcome::Cancelled);
                Ok(())
            }
            RequestState::Completed => Err(CompletionError::AlreadyCompleted),
            RequestState::Cancelled => Err(CompletionError::AlreadyCancelled),
            RequestState::Released => Err(CompletionError::AlreadyReleased),
        }
    }

    /// Releases the request's resources exactly once.
    ///
    /// Allowed only after a terminal outcome (`Completed` or `Cancelled`).
    /// Returns `Ok(())` once and moves to `Released`; the outcome stays
    /// readable through [`Self::outcome`]. A later release or handler action
    /// returns [`CompletionError::AlreadyReleased`].
    ///
    /// # Errors
    ///
    /// - [`CompletionError::Outstanding`] while the request is `Pending`,
    ///   `Dispatched` or `CancelRequested`; its resources are still owned.
    /// - [`CompletionError::AlreadyReleased`] on a duplicate release.
    pub fn release(&mut self) -> Result<(), CompletionError> {
        match self.state {
            RequestState::Completed | RequestState::Cancelled => {
                self.state = RequestState::Released;
                Ok(())
            }
            RequestState::Pending | RequestState::Dispatched | RequestState::CancelRequested => {
                Err(CompletionError::Outstanding)
            }
            RequestState::Released => Err(CompletionError::AlreadyReleased),
        }
    }

    fn settle(&mut self, outcome: RequestOutcome) {
        self.state = match outcome {
            RequestOutcome::Completed => RequestState::Completed,
            RequestOutcome::Cancelled => RequestState::Cancelled,
        };
        self.outcome = Some(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_retains_ownership_while_handler_is_blocked() {
        let mut request = SchemeRequest::new();
        assert_eq!(request.state(), RequestState::Pending);
        assert!(request.owns_resources());
        assert_eq!(request.outcome(), Err(CompletionError::NotSettled));
        assert_eq!(request.release(), Err(CompletionError::Outstanding));

        request.dispatch().expect("pending request dispatches");
        assert_eq!(request.state(), RequestState::Dispatched);
        // The handler may be blocked indefinitely. The kernel must keep the
        // request's resources owned and must not expose an outcome yet.
        assert!(request.owns_resources());
        assert_eq!(request.outcome(), Err(CompletionError::NotSettled));
        assert_eq!(request.release(), Err(CompletionError::Outstanding));

        request.complete().expect("handler completes the request");
        assert!(request.owns_resources());
        assert_eq!(request.outcome(), Ok(RequestOutcome::Completed));
        assert_eq!(request.release(), Ok(()));
        assert!(!request.owns_resources());
        assert_eq!(request.state(), RequestState::Released);
    }

    #[test]
    fn cancellation_before_dispatch_settles_immediately() {
        let mut request = SchemeRequest::new();
        request.cancel().expect("pending request cancels");
        assert_eq!(request.state(), RequestState::Cancelled);
        assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));
        assert!(!request.cancel_requested());
        assert!(request.owns_resources());
        assert_eq!(request.dispatch(), Err(CompletionError::AlreadyCancelled));
        assert_eq!(request.complete(), Err(CompletionError::AlreadyCancelled));
        assert_eq!(request.release(), Ok(()));
        assert_eq!(request.release(), Err(CompletionError::AlreadyReleased));
    }

    #[test]
    fn cancellation_after_dispatch_waits_for_handler_to_observe() {
        let mut request = SchemeRequest::new();
        request.dispatch().expect("dispatch to handler");

        request
            .cancel()
            .expect("dispatched request accepts cancellation");
        assert_eq!(request.state(), RequestState::CancelRequested);
        assert!(request.cancel_requested());
        assert!(request.owns_resources());
        assert_eq!(request.outcome(), Err(CompletionError::NotSettled));
        assert_eq!(request.release(), Err(CompletionError::Outstanding));

        // The handler observes cancellation and must not complete afterward.
        assert!(request.cancel_requested());
        assert_eq!(request.complete(), Err(CompletionError::CancelPending));

        request
            .acknowledge_cancel()
            .expect("handler acknowledges cancellation");
        assert!(!request.cancel_requested());
        assert_eq!(request.state(), RequestState::Cancelled);
        assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));
        assert_eq!(request.release(), Ok(()));
        assert_eq!(request.release(), Err(CompletionError::AlreadyReleased));
    }

    #[test]
    fn handler_can_cancel_a_dispatched_request() {
        let mut request = SchemeRequest::new();
        request.dispatch().expect("dispatch to handler");
        request
            .handler_cancel()
            .expect("handler cancels its own work");
        assert_eq!(request.state(), RequestState::Cancelled);
        assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));
        assert_eq!(request.complete(), Err(CompletionError::AlreadyCancelled));
        assert_eq!(request.cancel(), Err(CompletionError::AlreadyCancelled));
        assert_eq!(request.release(), Ok(()));
        assert_eq!(request.release(), Err(CompletionError::AlreadyReleased));
    }

    #[test]
    fn handler_cancel_also_settles_a_pending_cancellation() {
        let mut request = SchemeRequest::new();
        request.dispatch().expect("dispatch to handler");
        request.cancel().expect("request cancellation");
        assert!(request.cancel_requested());
        request
            .handler_cancel()
            .expect("aborting handler settles cancellation");
        assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));
        assert_eq!(
            request.acknowledge_cancel(),
            Err(CompletionError::AlreadyCancelled)
        );
        assert_eq!(request.release(), Ok(()));
    }

    #[test]
    fn completion_racing_cancellation_has_one_winner_and_one_release() {
        // Completion arrives first: completion wins, cancellation is rejected.
        let mut completed_first = SchemeRequest::new();
        completed_first.dispatch().expect("dispatch to handler");
        completed_first
            .complete()
            .expect("completion wins the race");
        assert_eq!(
            completed_first.cancel(),
            Err(CompletionError::AlreadyCompleted)
        );
        assert_eq!(
            completed_first.handler_cancel(),
            Err(CompletionError::AlreadyCompleted)
        );
        assert_eq!(
            completed_first.outcome(),
            Ok(RequestOutcome::Completed),
            "only the winner commits an outcome"
        );
        assert_eq!(release_once(&mut completed_first), 1);

        // Cancellation arrives first: cancellation wins, late completion is rejected.
        let mut cancelled_first = SchemeRequest::new();
        cancelled_first.dispatch().expect("dispatch to handler");
        cancelled_first
            .cancel()
            .expect("cancellation wins the race");
        assert_eq!(
            cancelled_first.complete(),
            Err(CompletionError::CancelPending)
        );
        cancelled_first
            .acknowledge_cancel()
            .expect("handler acknowledges the winning cancellation");
        assert_eq!(
            cancelled_first.complete(),
            Err(CompletionError::AlreadyCancelled)
        );
        assert_eq!(
            cancelled_first.outcome(),
            Ok(RequestOutcome::Cancelled),
            "only the winner commits an outcome"
        );
        assert_eq!(release_once(&mut cancelled_first), 1);
    }

    #[test]
    fn invalid_transitions_return_typed_errors() {
        let mut request = SchemeRequest::new();
        assert_eq!(request.complete(), Err(CompletionError::NotDispatched));
        assert_eq!(
            request.handler_cancel(),
            Err(CompletionError::NotDispatched)
        );
        assert_eq!(
            request.acknowledge_cancel(),
            Err(CompletionError::NotDispatched)
        );

        request.dispatch().expect("dispatch to handler");
        assert_eq!(request.dispatch(), Err(CompletionError::AlreadyDispatched));
        assert_eq!(
            request.acknowledge_cancel(),
            Err(CompletionError::NotCancelling)
        );
        assert_eq!(request.release(), Err(CompletionError::Outstanding));

        request.cancel().expect("request cancellation");
        assert_eq!(request.cancel(), Err(CompletionError::CancelPending));
        assert_eq!(request.dispatch(), Err(CompletionError::CancelPending));
        request
            .acknowledge_cancel()
            .expect("handler acknowledges cancellation");
        assert_eq!(
            request.acknowledge_cancel(),
            Err(CompletionError::AlreadyCancelled)
        );
        assert_eq!(request.cancel(), Err(CompletionError::AlreadyCancelled));
        assert_eq!(request.complete(), Err(CompletionError::AlreadyCancelled));
        request.release().expect("release after cancellation");

        // Double release and every action after release are rejected.
        assert_eq!(request.release(), Err(CompletionError::AlreadyReleased));
        assert_eq!(request.complete(), Err(CompletionError::AlreadyReleased));
        assert_eq!(request.cancel(), Err(CompletionError::AlreadyReleased));
        assert_eq!(request.dispatch(), Err(CompletionError::AlreadyReleased));
        assert_eq!(
            request.acknowledge_cancel(),
            Err(CompletionError::AlreadyReleased)
        );
        assert_eq!(
            request.handler_cancel(),
            Err(CompletionError::AlreadyReleased)
        );
        assert_eq!(request.state(), RequestState::Released);

        // Double complete is rejected separately.
        let mut completed = SchemeRequest::new();
        completed.dispatch().expect("dispatch to handler");
        completed.complete().expect("complete once");
        assert_eq!(completed.complete(), Err(CompletionError::AlreadyCompleted));
        completed.release().expect("release once");
        assert_eq!(completed.complete(), Err(CompletionError::AlreadyReleased));
    }

    #[test]
    fn wake_or_resume_observes_the_final_outcome() {
        // A resumed waiter reads completion before and after release.
        let mut request = SchemeRequest::new();
        request.dispatch().expect("dispatch to handler");
        assert_eq!(request.outcome(), Err(CompletionError::NotSettled));
        request.complete().expect("handler completes");
        assert_eq!(request.outcome(), Ok(RequestOutcome::Completed));
        request.release().expect("release once");
        assert_eq!(request.outcome(), Ok(RequestOutcome::Completed));

        // A resumed waiter reads cancellation only after handler acknowledgement.
        let mut cancelled = SchemeRequest::new();
        cancelled.dispatch().expect("dispatch to handler");
        cancelled.cancel().expect("request cancellation");
        assert_eq!(cancelled.outcome(), Err(CompletionError::NotSettled));
        cancelled
            .acknowledge_cancel()
            .expect("handler acknowledges cancellation");
        assert_eq!(cancelled.outcome(), Ok(RequestOutcome::Cancelled));
        cancelled.release().expect("release once");
        assert_eq!(cancelled.outcome(), Ok(RequestOutcome::Cancelled));
    }

    #[test]
    fn acceptance_exactly_once_completion_and_safe_late_reply_cleanup() {
        // Mirrors issue #182 acceptance: exactly-once completion, no release of
        // an outstanding request, and safe cleanup after late replies.
        let mut request = SchemeRequest::new();
        request.dispatch().expect("dispatch to handler");
        assert!(
            request.owns_resources(),
            "kernel keeps ownership while the handler is blocked"
        );

        request.cancel().expect("request cancellation");
        assert!(request.cancel_requested(), "handler observes cancellation");
        assert_eq!(
            request.release(),
            Err(CompletionError::Outstanding),
            "no release while the handler still owns the request"
        );

        request
            .acknowledge_cancel()
            .expect("handler acknowledges cancellation");
        assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));

        // A late handler completion cannot replace the committed cancellation
        // or free resources early.
        assert_eq!(request.complete(), Err(CompletionError::AlreadyCancelled));
        assert!(request.owns_resources());
        assert_eq!(release_once(&mut request), 1);
        assert_eq!(request.outcome(), Ok(RequestOutcome::Cancelled));

        // Late duplicate replies and cancels after release are typed errors.
        assert_eq!(request.complete(), Err(CompletionError::AlreadyReleased));
        assert_eq!(request.cancel(), Err(CompletionError::AlreadyReleased));
        assert_eq!(request.release(), Err(CompletionError::AlreadyReleased));
    }

    fn release_once(request: &mut SchemeRequest) -> usize {
        let mut releases = 0;
        for _ in 0..2 {
            if request.release().is_ok() {
                releases += 1;
            }
        }
        assert_eq!(request.state(), RequestState::Released);
        releases
    }
}
