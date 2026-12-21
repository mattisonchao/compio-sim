//! `send`, `sendto`, `sendmsg` and `sendmmsg` on a simulated socket.

use std::io::IoSlice;

use libc::{c_int, c_uint, c_void, mmsghdr, msghdr, size_t, sockaddr, socklen_t, ssize_t};

use super::{bytes, count, destination, is_simulated_socket, send_on, slices, unserved};
use crate::interpose::real;

/// `send(2)`. On a simulated socket the world sends; see the module docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn send(fd: c_int, buf: *const c_void, len: size_t, flags: c_int) -> ssize_t {
    // SAFETY: the caller passes `len` readable bytes at `buf`.
    let bufs = [IoSlice::new(unsafe { bytes(buf, len) })];
    if let Some(result) = send_on("send", fd, &bufs, &[], || Ok(None), flags) {
        return count(result);
    }
    let real =
        real!(c"send" as unsafe extern "C" fn(c_int, *const c_void, size_t, c_int) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, flags) }
}

/// `sendto(2)`. On a simulated socket the world sends; see the module docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sendto(
    fd: c_int,
    buf: *const c_void,
    len: size_t,
    flags: c_int,
    addr: *const sockaddr,
    addr_len: socklen_t,
) -> ssize_t {
    // SAFETY: the caller passes `len` readable bytes at `buf`.
    let bufs = [IoSlice::new(unsafe { bytes(buf, len) })];
    // SAFETY: the caller passes `addr_len` readable bytes at `addr`, or null.
    let to = || unsafe { destination(addr, addr_len) };
    if let Some(result) = send_on("sendto", fd, &bufs, &[], to, flags) {
        return count(result);
    }
    let real = real!(
        c"sendto"
            as unsafe extern "C" fn(
                c_int,
                *const c_void,
                size_t,
                c_int,
                *const sockaddr,
                socklen_t,
            ) -> ssize_t
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, flags, addr, addr_len) }
}

/// `sendmsg(2)`. On a simulated socket the world sends; see the module docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sendmsg(fd: c_int, msg: *const msghdr, flags: c_int) -> ssize_t {
    if !msg.is_null() && is_simulated_socket(fd) {
        // SAFETY: the caller passes a valid `msghdr`.
        let m = unsafe { *msg };
        // SAFETY: its iovecs and control buffer are valid.
        let bufs = unsafe { slices(m.msg_iov, m.msg_iovlen) };
        // SAFETY: as above.
        let control = unsafe { bytes(m.msg_control, m.msg_controllen) };
        // SAFETY: its name is null or valid for its length.
        let to = || unsafe { destination(m.msg_name.cast(), m.msg_namelen) };
        if let Some(result) = send_on("sendmsg", fd, &bufs, control, to, flags) {
            return count(result);
        }
    }
    let real = real!(c"sendmsg" as unsafe extern "C" fn(c_int, *const msghdr, c_int) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, msg, flags) }
}

/// `sendmmsg(2)`. On a simulated socket it is an escape.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sendmmsg(
    fd: c_int,
    msgs: *mut mmsghdr,
    vlen: c_uint,
    flags: c_int,
) -> c_int {
    if is_simulated_socket(fd) {
        return unserved("sendmmsg", fd);
    }
    let real =
        real!(c"sendmmsg" as unsafe extern "C" fn(c_int, *mut mmsghdr, c_uint, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, msgs, vlen, flags) }
}
