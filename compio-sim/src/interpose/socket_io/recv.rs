//! `recv`, `recvfrom`, `recvmsg` and `recvmmsg` on a simulated socket.

use libc::{c_int, c_uint, c_void, mmsghdr, msghdr, size_t, sockaddr, socklen_t, ssize_t};
use socket2::SockAddr;

use super::{bytes_mut, count, is_simulated_socket, recv_on, slices_mut, unserved};
use crate::interpose::fds::write_sockaddr;
use crate::interpose::real;

/// `recv(2)`. On a simulated socket the world receives; see the module docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn recv(fd: c_int, buf: *mut c_void, len: size_t, flags: c_int) -> ssize_t {
    if is_simulated_socket(fd) {
        // SAFETY: the caller passes `len` writable bytes at `buf`.
        let mut bufs = [unsafe { bytes_mut(buf, len) }];
        if let Some(result) = recv_on("recv", fd, &mut bufs, &mut [], flags) {
            return count(result.map(|m| m.len));
        }
    }
    let real = real!(c"recv" as unsafe extern "C" fn(c_int, *mut c_void, size_t, c_int) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, flags) }
}

/// Writes the source of a received message to a C `sockaddr` buffer, or
/// sets its length to 0 when there is none.
///
/// # Safety
///
/// `addr` and `len` must be null, or valid as for `recvfrom`.
unsafe fn write_source(
    from: Option<&SockAddr>,
    addr: *mut sockaddr,
    len: *mut socklen_t,
) -> std::io::Result<()> {
    if addr.is_null() || len.is_null() {
        return Ok(());
    }
    match from {
        // SAFETY: as the caller promises.
        Some(from) => unsafe { write_sockaddr(from, addr, len) },
        None => {
            // SAFETY: as the caller promises.
            unsafe { *len = 0 };
            Ok(())
        }
    }
}

/// `recvfrom(2)`. On a simulated socket the world receives; see the module
/// docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn recvfrom(
    fd: c_int,
    buf: *mut c_void,
    len: size_t,
    flags: c_int,
    addr: *mut sockaddr,
    addr_len: *mut socklen_t,
) -> ssize_t {
    if is_simulated_socket(fd) {
        // SAFETY: the caller passes `len` writable bytes at `buf`.
        let mut bufs = [unsafe { bytes_mut(buf, len) }];
        if let Some(result) = recv_on("recvfrom", fd, &mut bufs, &mut [], flags) {
            return count(result.and_then(|m| {
                // SAFETY: the caller passes valid `addr` and `addr_len`, or null.
                unsafe { write_source(m.addr.as_ref(), addr, addr_len) }?;
                Ok(m.len)
            }));
        }
    }
    let real = real!(
        c"recvfrom"
            as unsafe extern "C" fn(
                c_int,
                *mut c_void,
                size_t,
                c_int,
                *mut sockaddr,
                *mut socklen_t,
            ) -> ssize_t
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, flags, addr, addr_len) }
}

/// `recvmsg(2)`. On a simulated socket the world receives; see the module
/// docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn recvmsg(fd: c_int, msg: *mut msghdr, flags: c_int) -> ssize_t {
    if !msg.is_null() && is_simulated_socket(fd) {
        // SAFETY: the caller passes a valid `msghdr`.
        let m = unsafe { &mut *msg };
        // SAFETY: its iovecs and control buffer are valid for writes.
        let mut bufs = unsafe { slices_mut(m.msg_iov, m.msg_iovlen) };
        // SAFETY: as above.
        let control = unsafe { bytes_mut(m.msg_control, m.msg_controllen) };
        if let Some(result) = recv_on("recvmsg", fd, &mut bufs, control, flags) {
            return count(result.and_then(|meta| {
                // SAFETY: its name is null or valid for its length.
                unsafe {
                    write_source(
                        meta.addr.as_ref(),
                        m.msg_name.cast(),
                        &raw mut m.msg_namelen,
                    )
                }?;
                m.msg_controllen = meta.control_len as _;
                m.msg_flags = meta.flags.bits() as c_int;
                Ok(meta.len)
            }));
        }
    }
    let real = real!(c"recvmsg" as unsafe extern "C" fn(c_int, *mut msghdr, c_int) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, msg, flags) }
}

/// `recvmmsg(2)`. On a simulated socket it is an escape.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn recvmmsg(
    fd: c_int,
    msgs: *mut mmsghdr,
    vlen: c_uint,
    flags: c_int,
    timeout: *mut libc::timespec,
) -> c_int {
    if is_simulated_socket(fd) {
        return unserved("recvmmsg", fd);
    }
    let real = real!(
        c"recvmmsg"
            as unsafe extern "C" fn(
                c_int,
                *mut mmsghdr,
                c_uint,
                c_int,
                *mut libc::timespec,
            ) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, msgs, vlen, flags, timeout) }
}
