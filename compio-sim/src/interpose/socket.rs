//! `socket`, `bind`, `listen` and `connect` through libc, as `socket2` and
//! `std::net` make them.
//!
//! Inside a simulation, `socket` for an IPv4, IPv6 or Unix stream or
//! datagram socket creates a simulated socket and returns its placeholder fd,
//! just as compio does; the socket belongs to the calling process. `bind`,
//! `listen` and `connect` on such an fd go to the world, with the same
//! address rules as compio's ops. A socket can then be set up through libc
//! (`SO_REUSEPORT`, `IPV6_V6ONLY`, a reuseport program; see
//! [`fds`]) and handed to compio with `from_std`.
//!
//! Any other kind of socket (`AF_NETLINK`, `SOCK_RAW`, ...) would reach the
//! kernel, and is an escape as before. So are `bind` and `connect` on a real
//! fd made inside the simulation. Outside a simulation every call goes to
//! libc unchanged.

use std::os::fd::{AsRawFd, IntoRawFd};

use compio::driver::sim;
use libc::{c_int, sockaddr, socklen_t};
use socket2::{SockAddr, SockAddrStorage};

use crate::interpose::escape::{Verdict, check, deny};
use crate::interpose::fds::{self, c_result, simulated_socket};
use crate::interpose::socket_io::is_nonblocking;
use crate::interpose::{is_internal, real, set_errno};
use crate::world::net;

/// Whether the world models sockets of `domain` and `ty` (flags included).
fn simulates(domain: c_int, ty: c_int) -> bool {
    let kind = ty & !(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC);
    [libc::AF_INET, libc::AF_INET6, libc::AF_UNIX].contains(&domain)
        && [libc::SOCK_STREAM, libc::SOCK_DGRAM].contains(&kind)
}

/// Creates a simulated socket, returning its placeholder fd or -1 with
/// `errno` set. `None` outside a simulation, or for a socket the world does
/// not model.
#[allow(
    clippy::disallowed_methods,
    reason = "libc hooks must not unwind into C"
)]
fn simulated_new(domain: c_int, ty: c_int, protocol: c_int) -> Option<c_int> {
    if is_internal() || std::thread::panicking() || !simulates(domain, ty) {
        return None;
    }
    // Never unwind into C.
    std::panic::catch_unwind(|| {
        crate::context::current()?;
        sim::world()?;
        // The placeholder carries the socket's blocking mode and close-on-exec
        // flag, as `socket` sets them, so `accept` can tell a non-blocking
        // listener and a program reads them back as it set them.
        let made = sim::new_socket(domain, ty, protocol).and_then(|fd| {
            super::socket_io::set_socket_flags(fd.as_raw_fd(), ty)?;
            Ok(fd)
        });
        Some(match made {
            Ok(fd) => fd.into_raw_fd(),
            Err(e) => {
                set_errno(e.raw_os_error().unwrap_or(libc::EINVAL));
                -1
            }
        })
    })
    .ok()
    .flatten()
}

/// The socket address of `len` bytes at `addr`, as the kernel copies it in.
///
/// # Safety
///
/// `addr` must be null or valid for `len` bytes of reads.
pub(super) unsafe fn read_sockaddr(
    addr: *const sockaddr,
    len: socklen_t,
) -> std::io::Result<SockAddr> {
    let mut storage = SockAddrStorage::zeroed();
    if len > storage.size_of() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    if addr.is_null() {
        return Err(std::io::Error::from_raw_os_error(libc::EFAULT));
    }
    // SAFETY: the caller passes `len` readable bytes at `addr`, and the
    // storage has room for them (checked above).
    unsafe {
        std::ptr::copy_nonoverlapping(
            addr.cast::<u8>(),
            std::ptr::from_mut(&mut storage).cast::<u8>(),
            len as usize,
        );
    }
    // SAFETY: the storage holds the `len` bytes of the caller's address, and
    // the rest is zero.
    Ok(unsafe { SockAddr::new(storage, len) })
}

/// `socket(2)`. Creates a simulated socket inside a simulation; see the
/// module docs.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int {
    if let Some(fd) = simulated_new(domain, ty, protocol) {
        return fd;
    }
    let verdict = check("socket", String::new);
    if verdict == Verdict::Deny {
        return deny();
    }
    let real = real!(c"socket" as unsafe extern "C" fn(c_int, c_int, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    let fd = unsafe { real(domain, ty, protocol) };
    fds::created(verdict, fd);
    fd
}

/// `bind(2)`. On a simulated socket the world binds it.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bind(fd: c_int, addr: *const sockaddr, len: socklen_t) -> c_int {
    let simulated = simulated_socket(fd, |_, _| {
        // SAFETY: the caller passes `len` readable bytes at `addr`.
        let addr = unsafe { read_sockaddr(addr, len) }?;
        sim::bind_now(fd, &addr)
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    if check("bind", String::new) == Verdict::Deny {
        return deny();
    }
    let real = real!(c"bind" as unsafe extern "C" fn(c_int, *const sockaddr, socklen_t) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}

/// `listen(2)`. On a simulated socket the world makes it listen; on any
/// other fd it goes to libc.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn listen(fd: c_int, backlog: c_int) -> c_int {
    if let Some(result) = simulated_socket(fd, |_, _| sim::listen_now(fd, backlog)) {
        return c_result(result);
    }
    let real = real!(c"listen" as unsafe extern "C" fn(c_int, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, backlog) }
}

/// `connect(2)`. On a simulated socket the world connects it. A TCP connect
/// blocks the simulation until the handshake ends (see
/// `World::connect_blocking`), unless the socket is open with `O_NONBLOCK`:
/// then it fails with `EINPROGRESS` and the handshake goes on, as on Linux.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn connect(fd: c_int, addr: *const sockaddr, len: socklen_t) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        // SAFETY: the caller passes `len` readable bytes at `addr`.
        let addr = unsafe { read_sockaddr(addr, len) }?;
        if is_nonblocking(fd) {
            world.with_state(|st| net::connect_nonblocking(st, h, &addr))
        } else {
            world.connect_blocking(h, &addr)
        }
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    if check("connect", String::new) == Verdict::Deny {
        return deny();
    }
    let real =
        real!(c"connect" as unsafe extern "C" fn(c_int, *const sockaddr, socklen_t) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}
