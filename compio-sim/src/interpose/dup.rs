//! Duplicates of simulated sockets' fds: `dup`, `dup2`, `dup3`, and
//! `fcntl` with `F_DUPFD` or `F_DUPFD_CLOEXEC` (which std's `try_clone`
//! uses).
//!
//! A simulated socket's fd is a placeholder of the simulation driver. libc
//! makes the duplicate, so the new number, `F_DUPFD`'s minimum and the
//! `CLOEXEC` flag keep their libc semantics; the driver then records the new
//! fd as another placeholder of the same socket. Options set and data sent
//! through either fd reach the one socket, and the world hears of the close
//! only when the last fd is closed: the interposed `close` keeps the socket's
//! address while another fd refers to it.
//!
//! A duplicate of any other fd is only libc's.

use libc::c_int;

use crate::interpose::fds::{forget, may_be_placeholder, simulated_socket};
use crate::interpose::real;

/// Records `new`, which libc just made as a duplicate of `fd`, as another
/// fd of the same simulated socket when `fd` is one of the caller's.
pub(super) fn duplicated(fd: c_int, new: c_int) {
    if new >= 0 && new != fd && may_be_placeholder(fd) {
        let _ = simulated_socket(fd, |_, _| compio::driver::sim::share_fd(fd, new));
    }
}

/// `dup(2)`. A duplicate of a simulated socket's fd refers to the same
/// socket, as on Linux.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup(fd: c_int) -> c_int {
    let real = real!(c"dup" as unsafe extern "C" fn(c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    let new = unsafe { real(fd) };
    duplicated(fd, new);
    new
}

/// `dup2` or `dup3`, made by `call`: a duplicate of `fd` as [`dup`] makes,
/// numbered `new`. A simulated socket that `new` named is closed first, as
/// the interposed `close` closes it.
fn dup_onto(fd: c_int, new: c_int, call: impl FnOnce() -> c_int) -> c_int {
    // Decided before the call: afterwards `new` names `fd`'s pipe.
    let replaced = new != fd && may_be_placeholder(new);
    let result = call();
    if result < 0 {
        return result;
    }
    if replaced {
        // Until the driver hears of the duplicate, `new` still stands for the
        // socket it replaced, whose address goes now unless another fd still
        // refers to it.
        let _ = simulated_socket(new, |world, h| {
            if !compio::driver::sim::has_other_fds(new)? {
                world.release_on_close(h);
            }
            Ok(())
        });
    }
    forget(new);
    duplicated(fd, result);
    if replaced {
        // The driver looks for closed placeholders only after a report.
        compio::driver::sim::report_close();
    }
    result
}

/// `dup2(2)`; see [`dup`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup2(fd: c_int, new: c_int) -> c_int {
    let real = real!(c"dup2" as unsafe extern "C" fn(c_int, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    dup_onto(fd, new, || unsafe { real(fd, new) })
}

/// `dup3(2)`; see [`dup`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup3(fd: c_int, new: c_int, flags: c_int) -> c_int {
    let real = real!(c"dup3" as unsafe extern "C" fn(c_int, c_int, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    dup_onto(fd, new, || unsafe { real(fd, new, flags) })
}

/// Whether the `fcntl` command `cmd` makes a duplicate.
pub(super) fn is_dup(cmd: c_int) -> bool {
    cmd == libc::F_DUPFD || cmd == libc::F_DUPFD_CLOEXEC
}
