//! `sys/prctl.h` implementation.
//!
//! Non-POSIX Linux interface, see <https://www.man7.org/linux/man-pages/man2/prctl.2.html>.

use crate::platform::types::{c_int, c_ulong};
#[cfg(target_os = "linux")]
use crate::{error::ResultExt, platform::Sys};

/// Set parent-death signal of the calling process.
pub const PR_SET_PDEATHSIG: c_int = 1;
/// Get parent-death signal of the calling process.
pub const PR_GET_PDEATHSIG: c_int = 2;
/// Get dumpable flag of the calling process.
pub const PR_GET_DUMPABLE: c_int = 3;
/// Set dumpable flag of the calling process.
pub const PR_SET_DUMPABLE: c_int = 4;
/// Set the name of the calling thread (up to 16 bytes including NUL).
pub const PR_SET_NAME: c_int = 15;
/// Get the name of the calling thread.
pub const PR_GET_NAME: c_int = 16;
/// Set the calling thread's `no_new_privs` attribute.
pub const PR_SET_NO_NEW_PRIVS: c_int = 38;
/// Get the calling thread's `no_new_privs` attribute.
pub const PR_GET_NO_NEW_PRIVS: c_int = 39;

/// See <https://www.man7.org/linux/man-pages/man2/prctl.2.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn prctl(option: c_int, mut args: ...) -> c_int {
    let arg2 = unsafe { args.next_arg::<c_ulong>() };
    let arg3 = unsafe { args.next_arg::<c_ulong>() };
    let arg4 = unsafe { args.next_arg::<c_ulong>() };
    let arg5 = unsafe { args.next_arg::<c_ulong>() };
    #[cfg(target_os = "linux")]
    {
        unsafe { Sys::prctl(option, arg2, arg3, arg4, arg5) }.or_minus_one_errno()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (option, arg2, arg3, arg4, arg5);
        crate::platform::ERRNO.set(crate::header::errno::ENOSYS);
        -1
    }
}
