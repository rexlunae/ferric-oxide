//! `sys/eventfd.h` implementation.
//!
//! Non-POSIX Linux interface, see <https://www.man7.org/linux/man-pages/man2/eventfd.2.html>.

#[cfg(target_os = "linux")]
use crate::error::ResultExt;
use crate::{
    header::fcntl::{O_CLOEXEC, O_NONBLOCK},
    platform::{
        Pal, Sys,
        types::{c_int, c_uint},
    },
};

/// 64-bit counter type read from and written to an eventfd descriptor.
pub type eventfd_t = u64;

/// Provide semaphore-like semantics for reads from the eventfd descriptor.
pub const EFD_SEMAPHORE: c_int = 1;
/// Set the close-on-exec (`FD_CLOEXEC`) flag on the new eventfd descriptor.
pub const EFD_CLOEXEC: c_int = O_CLOEXEC;
/// Set the `O_NONBLOCK` file status flag on the new eventfd descriptor.
pub const EFD_NONBLOCK: c_int = O_NONBLOCK;

/// See <https://www.man7.org/linux/man-pages/man2/eventfd.2.html>.
#[unsafe(no_mangle)]
pub extern "C" fn eventfd(initval: c_uint, flags: c_int) -> c_int {
    #[cfg(target_os = "linux")]
    {
        Sys::eventfd(initval, flags).or_minus_one_errno()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (initval, flags);
        crate::platform::ERRNO.set(crate::header::errno::ENOSYS);
        -1
    }
}

/// See <https://www.man7.org/linux/man-pages/man2/eventfd.2.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eventfd_read(fd: c_int, value: *mut eventfd_t) -> c_int {
    let mut buf = [0u8; core::mem::size_of::<eventfd_t>()];
    match Sys::read(fd, &mut buf) {
        Ok(n) if n == buf.len() => {
            unsafe {
                *value = eventfd_t::from_ne_bytes(buf);
            }
            0
        }
        Ok(_) => {
            crate::platform::ERRNO.set(crate::header::errno::EINVAL);
            -1
        }
        Err(e) => {
            crate::platform::ERRNO.set(e.0);
            -1
        }
    }
}

/// See <https://www.man7.org/linux/man-pages/man2/eventfd.2.html>.
#[unsafe(no_mangle)]
pub extern "C" fn eventfd_write(fd: c_int, value: eventfd_t) -> c_int {
    let buf = value.to_ne_bytes();
    match Sys::write(fd, &buf) {
        Ok(n) if n == buf.len() => 0,
        Ok(_) => {
            crate::platform::ERRNO.set(crate::header::errno::EINVAL);
            -1
        }
        Err(e) => {
            crate::platform::ERRNO.set(e.0);
            -1
        }
    }
}
