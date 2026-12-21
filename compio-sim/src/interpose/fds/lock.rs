//! File locks on any fd: `flock`, and the lock commands of `fcntl`.

use libc::{c_int, c_ulong};

use crate::interpose::escape::{Verdict, check, deny};
use crate::interpose::real;

/// `flock(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn flock(fd: c_int, op: c_int) -> c_int {
    if check("lock", || format!("flock on fd {fd}")) == Verdict::Deny {
        return deny();
    }
    let real = real!(c"flock" as unsafe extern "C" fn(c_int, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, op) }
}

// `fcntl` is variadic in C, and its third argument is an int or a pointer.
// On the Linux targets compio-sim supports, either travels in the same
// register as a fixed `unsigned long`, which is forwarded unchanged.

/// Whether `cmd` takes or tests a file lock.
fn is_lock(cmd: c_int) -> bool {
    matches!(
        cmd,
        libc::F_GETLK
            | libc::F_SETLK
            | libc::F_SETLKW
            | libc::F_OFD_GETLK
            | libc::F_OFD_SETLK
            | libc::F_OFD_SETLKW
    )
}

/// `fcntl(2)`. Only lock commands can escape. `F_DUPFD` and
/// `F_DUPFD_CLOEXEC` of a simulated socket's fd make another fd of the same
/// socket; see [`dup`](crate::interpose::dup).
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fcntl(fd: c_int, cmd: c_int, arg: c_ulong) -> c_int {
    if is_lock(cmd) && check("lock", || format!("fcntl on fd {fd}")) == Verdict::Deny {
        return deny();
    }
    let real = real!(c"fcntl" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(fd, cmd, arg) };
    if crate::interpose::dup::is_dup(cmd) {
        crate::interpose::dup::duplicated(fd, result);
    }
    result
}

/// `fcntl64(2)`, which glibc's headers call for `fcntl` with 64-bit offsets.
/// Only lock commands can escape; duplicates are made as [`fcntl`] makes
/// them.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fcntl64(fd: c_int, cmd: c_int, arg: c_ulong) -> c_int {
    if is_lock(cmd) && check("lock", || format!("fcntl on fd {fd}")) == Verdict::Deny {
        return deny();
    }
    let real = real!(c"fcntl64" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(fd, cmd, arg) };
    if crate::interpose::dup::is_dup(cmd) {
        crate::interpose::dup::duplicated(fd, result);
    }
    result
}
