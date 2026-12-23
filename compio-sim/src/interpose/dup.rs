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

use crate::interpose::fds::{forget, may_be_placeholder, release_on_close, simulated_socket};
use crate::interpose::{in_forked_child, real};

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
    if in_forked_child() {
        return call();
    }
    // Decided before the call: afterwards `new` names `fd`'s pipe, and the
    // driver no longer takes it for the socket it replaced.
    let replaced = new != fd && may_be_placeholder(new);
    // The socket `new` named loses its address unless another fd still
    // refers to it.
    let last_fd_of = if replaced {
        simulated_socket(new, |_, h| {
            Ok((h, compio::driver::sim::has_other_fds(new)?))
        })
        .and_then(Result::ok)
        .and_then(|(h, others)| (!others).then_some(h))
    } else {
        None
    };
    let result = call();
    if result < 0 {
        return result;
    }
    if let Some(handle) = last_fd_of {
        release_on_close(handle);
    }
    forget(new);
    duplicated(fd, result);
    if replaced {
        // The driver looks for closed placeholders only after a report, and
        // then only at the number it names.
        compio::driver::sim::report_close_fd(new);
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
