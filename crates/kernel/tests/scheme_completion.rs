//! Host tests for blocked scheme call completion ownership.
//!
//! Includes the kernel wrapper directly; context switching and scheme queues
//! are not emulated.

#[path = "../src/scheme/completion.rs"]
mod completion;

use self::completion::BlockedCall;
use ferric_sched_core::completion::CompletionError;

#[test]
fn blocked_call_keeps_ownership_until_handler_reply_and_releases_once() {
    let mut call = BlockedCall::dispatched();
    assert!(!call.cancel_requested());
    assert_eq!(call.release(), Err(CompletionError::Outstanding));

    call.settle_reply()
        .expect("handler reply completes the request");
    call.release().expect("settled request releases once");
    assert_eq!(call.release(), Err(CompletionError::AlreadyReleased));
}

#[test]
fn cancellation_waits_for_handler_reply_and_releases_once() {
    let mut call = BlockedCall::dispatched();
    call.request_cancel()
        .expect("dispatched call accepts cancellation");
    assert!(call.cancel_requested());
    assert_eq!(call.release(), Err(CompletionError::Outstanding));

    call.settle_reply()
        .expect("handler reply acknowledges cancellation");
    assert!(!call.cancel_requested());
    call.release()
        .expect("acknowledged cancellation releases once");
    assert_eq!(call.release(), Err(CompletionError::AlreadyReleased));
}

#[test]
fn stale_wakes_cannot_rearm_a_completed_or_released_call() {
    let mut completed = BlockedCall::dispatched();
    completed.settle_reply().expect("completion wins");
    assert_eq!(
        completed.request_cancel(),
        Err(CompletionError::AlreadyCompleted)
    );
    completed.release().expect("release after completion");
    assert_eq!(
        completed.request_cancel(),
        Err(CompletionError::AlreadyReleased)
    );
    assert_eq!(
        completed.settle_reply(),
        Err(CompletionError::AlreadyReleased)
    );

    let mut cancelled = BlockedCall::dispatched();
    cancelled
        .request_cancel()
        .expect("request cancellation");
    assert_eq!(
        cancelled.request_cancel(),
        Err(CompletionError::CancelPending)
    );
    cancelled
        .settle_reply()
        .expect("handler acknowledges cancellation");
    assert_eq!(
        cancelled.settle_reply(),
        Err(CompletionError::AlreadyCancelled)
    );
    cancelled.release().expect("release after cancellation");
    assert_eq!(
        cancelled.request_cancel(),
        Err(CompletionError::AlreadyReleased)
    );
    assert_eq!(
        cancelled.settle_reply(),
        Err(CompletionError::AlreadyReleased)
    );
}
