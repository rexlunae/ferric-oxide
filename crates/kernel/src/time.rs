use crate::{
    sync::{CleanLockToken, Mutex, RwLock, L1},
    syscall::{
        data::TimeSpec,
        error::{Error, Result, EINVAL},
    },
};

pub const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Ferric Oxide: checks that a user-supplied time has a non-negative second
/// count and nanoseconds in `0..NANOS_PER_SEC`, so `TimeSpec::to_nanos` does
/// not turn a negative value into a time that never arrives.
///
/// # Errors
///
/// Returns `EINVAL` for any other value.
pub fn check_timespec(time: &TimeSpec) -> Result<()> {
    if time.tv_sec < 0 || time.tv_nsec < 0 || time.tv_nsec as u128 >= NANOS_PER_SEC {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

// TODO: seqlock?
/// Kernel start time, measured in nanoseconds since Unix epoch
pub static START: Mutex<L1, u128> = Mutex::new(0);
/// Kernel up time, measured in nanoseconds since `START_TIME`
pub static OFFSET: RwLock<L1, u128> = RwLock::new(0);

#[cfg(not(test))]
pub fn monotonic(token: &mut CleanLockToken) -> u128 {
    crate::arch::time::monotonic_absolute(token)
}

/// Reads the monotonic clock without an existing lock token.
///
/// Only callers that hold no ordered lock the clock source could take (the
/// one-shot timer arming path) use this. The continuous source reads hardware
/// counters; the fallback reads `time::OFFSET`, so the caller must not hold a
/// lock that read could need.
#[cfg(feature = "time_one_shot")]
pub fn monotonic_now() -> u128 {
    // SAFETY: the one-shot timer callers run with interrupts off and hold no
    // ordered lock that the monotonic clock source takes.
    let mut token = unsafe { CleanLockToken::new() };
    monotonic(&mut token)
}

/// Host tests have no hardware clock; keep scheduling timestamps deterministic.
#[cfg(test)]
pub fn monotonic(_token: &mut CleanLockToken) -> u128 {
    0
}

pub fn realtime(token: &mut CleanLockToken) -> u128 {
    let start = { *START.lock(token.token()) };
    let offset = { monotonic(token) };
    start + offset
}

pub fn monotonic_resolution() -> u128 {
    crate::arch::time::monotonic_resolution()
}

pub fn realtime_resolution() -> u128 {
    monotonic_resolution()
}

pub fn sys_update_time_offset(buf: &[u8], token: &mut CleanLockToken) -> Result<usize> {
    let start = <[u8; 16]>::try_from(buf).map_err(|_| Error::new(EINVAL))?;
    *START.lock(token.token()) = u128::from_ne_bytes(start);
    Ok(16)
}
