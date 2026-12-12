//! `sys/timerfd.h` implementation.
//!
//! Non-POSIX Linux interface, see <https://www.man7.org/linux/man-pages/man2/timerfd_create.2.html>.

#[cfg(target_os = "linux")]
use crate::{error::ResultExt, platform::Sys};
use crate::{
    header::{
        fcntl::{O_CLOEXEC, O_NONBLOCK},
        time::itimerspec,
    },
    platform::types::{c_int, clockid_t},
};

/// Set the close-on-exec (`FD_CLOEXEC`) flag on the new timerfd descriptor.
pub const TFD_CLOEXEC: c_int = O_CLOEXEC;
/// Set the `O_NONBLOCK` file status flag on the new timerfd descriptor.
pub const TFD_NONBLOCK: c_int = O_NONBLOCK;
/// Interpret `new_value->it_value` as an absolute value on the timer's clock.
pub const TFD_TIMER_ABSTIME: c_int = 1 << 0;
/// Cancel the timer if the real-time clock undergoes a discontinuous change.
pub const TFD_TIMER_CANCEL_ON_SET: c_int = 1 << 1;

/// See <https://www.man7.org/linux/man-pages/man2/timerfd_create.2.html>.
#[unsafe(no_mangle)]
pub extern "C" fn timerfd_create(clockid: clockid_t, flags: c_int) -> c_int {
    #[cfg(target_os = "linux")]
    {
        Sys::timerfd_create(clockid, flags).or_minus_one_errno()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (clockid, flags);
        crate::platform::ERRNO.set(crate::header::errno::ENOSYS);
        -1
    }
}

/// See <https://www.man7.org/linux/man-pages/man2/timerfd_settime.2.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn timerfd_settime(
    fd: c_int,
    flags: c_int,
    new_value: *const itimerspec,
    old_value: *mut itimerspec,
) -> c_int {
    #[cfg(target_os = "linux")]
    {
        unsafe { Sys::timerfd_settime(fd, flags, new_value, old_value) }
            .map(|()| 0)
            .or_minus_one_errno()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, flags, new_value, old_value);
        crate::platform::ERRNO.set(crate::header::errno::ENOSYS);
        -1
    }
}

/// See <https://www.man7.org/linux/man-pages/man2/timerfd_gettime.2.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn timerfd_gettime(fd: c_int, curr_value: *mut itimerspec) -> c_int {
    #[cfg(target_os = "linux")]
    {
        unsafe { Sys::timerfd_gettime(fd, curr_value) }
            .map(|()| 0)
            .or_minus_one_errno()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, curr_value);
        crate::platform::ERRNO.set(crate::header::errno::ENOSYS);
        -1
    }
}
