//! `accept` and `accept4` on a simulated listener.

use std::os::fd::{AsRawFd, IntoRawFd};

use compio::driver::sim::{self, SimWorld};
use libc::{c_int, sockaddr, socklen_t};

use super::{Wait, errno, is_nonblocking, is_simulated_socket, serve, set_socket_flags};
use crate::interpose::fds::write_sockaddr;
use crate::interpose::{real, set_errno};
use crate::world::net;

/// `accept4` on simulated listener `fd`: takes a queued connection, blocking
/// while one is on its way, and returns its new placeholder fd with the
/// peer's address written out. `None` for any other fd.
///
/// # Safety
///
/// `addr` and `len` must be null, or valid as `accept4` takes them.
#[allow(
    clippy::disallowed_methods,
    reason = "libc hooks must not unwind into C"
)]
unsafe fn accept_on(
    fd: c_int,
    addr: *mut sockaddr,
    len: *mut socklen_t,
    flags: c_int,
) -> Option<c_int> {
    if !is_simulated_socket(fd) {
        return None;
    }
    if flags & !(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC) != 0 {
        set_errno(libc::EINVAL);
        return Some(-1);
    }
    let wait = if is_nonblocking(fd) {
        Wait::Never
    } else {
        Wait::Block
    };
    let accepted = serve("accept", fd, wait, |world, h, cx| match wait {
        Wait::Block => SimWorld::accept(world, cx, h),
        Wait::Never => world.with_state(|st| net::accept_nonblocking(st, cx, h)),
    })?;
    let result = accepted.and_then(|(conn, from)| {
        // Never unwind into C.
        let placeholder = std::panic::catch_unwind(|| sim::new_fd(conn))
            .unwrap_or_else(|_| Err(errno(libc::EMFILE)))?;
        set_socket_flags(placeholder.as_raw_fd(), flags)?;
        if !addr.is_null() {
            // SAFETY: as the caller promises.
            unsafe { write_sockaddr(&from, addr, len) }?;
        }
        Ok(placeholder.into_raw_fd())
    });
    Some(match result {
        Ok(new) => new,
        Err(e) => {
            set_errno(e.raw_os_error().unwrap_or(libc::EIO));
            -1
        }
    })
}

/// `accept(2)`. On a simulated listener the world serves it: a queued
/// connection is returned at once, and the call blocks only while a
/// connection is on its way; see the module docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn accept(fd: c_int, addr: *mut sockaddr, len: *mut socklen_t) -> c_int {
    // SAFETY: as for this function.
    if let Some(result) = unsafe { accept_on(fd, addr, len, 0) } {
        return result;
    }
    let real =
        real!(c"accept" as unsafe extern "C" fn(c_int, *mut sockaddr, *mut socklen_t) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}

/// `accept4(2)`; see [`accept`]. `SOCK_NONBLOCK` and `SOCK_CLOEXEC` set the
/// new fd's flags.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn accept4(
    fd: c_int,
    addr: *mut sockaddr,
    len: *mut socklen_t,
    flags: c_int,
) -> c_int {
    // SAFETY: as for this function.
    if let Some(result) = unsafe { accept_on(fd, addr, len, flags) } {
        return result;
    }
    let real = real!(
        c"accept4" as unsafe extern "C" fn(c_int, *mut sockaddr, *mut socklen_t, c_int) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len, flags) }
}
