//! I/O through libc on a simulated socket: `send`, `recv` and their
//! relatives, `read` and `write` on a socket's fd, `shutdown`, and `accept`.
//!
//! A socket made through libc inside a simulation (see [`socket`](super::socket))
//! is a placeholder fd, not a kernel socket, so I/O that reached libc would
//! act on the placeholder and give wrong results. Instead:
//!
//! - `send`, `sendto`, `sendmsg`, `recv`, `recvfrom`, `recvmsg`, and `read`,
//!   `write`, `readv` and `writev` on a socket go to the world. A call blocks
//!   as on Linux while the packets it waits for are on the network (see
//!   `World::run_blocking`). If it would still block, only another task could
//!   unblock it, and none runs while the thread is blocked: the call is an
//!   escape named after it, whose report says to hand the socket to compio
//!   with `from_std`. With `MSG_DONTWAIT`, or on a socket open with
//!   `O_NONBLOCK`, it fails with `EAGAIN` instead.
//! - `shutdown` goes to the world.
//! - `accept` and `accept4` take a connection the listener has queued, and
//!   block the same way while one is on the network. The new socket gets a
//!   placeholder fd of its own. A listener open with `O_NONBLOCK` fails with
//!   `EAGAIN` instead of blocking, and `accept4` sets the new fd's
//!   `O_NONBLOCK` and `FD_CLOEXEC` from `SOCK_NONBLOCK` and `SOCK_CLOEXEC`.
//! - `sendmmsg` and `recvmmsg` on a simulated socket are escapes, pointing to
//!   `from_std` too.
//!
//! On any other fd every call goes to libc unchanged.

mod accept;
mod recv;
mod send;

use std::io::IoSlice;
use std::net::Shutdown;
use std::task::{Poll, Waker};

use compio::driver::op::{RecvFlags, SendFlags};
use compio::driver::sim::{OpCx, OpId, RecvMeta, SimHandle, SimWorld};
use libc::{c_int, c_void, iovec, size_t, sockaddr, socklen_t, ssize_t};
use socket2::SockAddr;

use crate::interpose::escape::{Verdict, check};
use crate::interpose::fds::{c_result, simulated_socket};
use crate::interpose::socket::read_sockaddr;
use crate::interpose::{real, set_errno};
use crate::world::World;

/// Whether a call may wait.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// It blocks until it completes, as a call on a blocking socket does.
    Block,
    /// It fails with `EAGAIN` instead: `MSG_DONTWAIT`, or a socket open with
    /// `O_NONBLOCK`.
    Never,
}

impl Wait {
    /// How a call with `flags` on `fd` waits.
    fn of(fd: c_int, flags: c_int) -> Self {
        if flags & libc::MSG_DONTWAIT != 0 || is_nonblocking(fd) {
            Wait::Never
        } else {
            Wait::Block
        }
    }
}

fn errno(code: c_int) -> std::io::Error {
    std::io::Error::from_raw_os_error(code)
}

/// The error of `call` on simulated socket `fd` that would block for good:
/// an escape, which fails the run unless it is allowed.
fn blocked(call: &'static str, fd: c_int) -> std::io::Error {
    let verdict = check(call, || {
        format!(
            "fd {fd}, a simulated socket: the call would wait for another task, which cannot run \
             while the thread blocks; hand the socket to compio with `from_std`"
        )
    });
    errno(if verdict == Verdict::Deny {
        libc::EPERM
    } else {
        libc::EAGAIN
    })
}

/// Serves `call` on the simulated socket behind `fd` with `op`, waiting as
/// `wait` says. `None` for any other fd, or outside a simulation.
fn serve<T>(
    call: &'static str,
    fd: c_int,
    wait: Wait,
    mut op: impl FnMut(&World, SimHandle, &mut OpCx<'_>) -> Poll<std::io::Result<T>>,
) -> Option<std::io::Result<T>> {
    simulated_socket(fd, |world, h| {
        if !world.is_socket(h) {
            return Err(errno(libc::ENOTSOCK));
        }
        match wait {
            Wait::Block => world
                .run_blocking(|cx| op(world, h, cx))
                .unwrap_or_else(|| Err(blocked(call, fd))),
            Wait::Never => {
                let id = OpId::new(u64::MAX - 1);
                let mut cx = OpCx::new(id, Waker::noop());
                match op(world, h, &mut cx) {
                    Poll::Ready(result) => result,
                    Poll::Pending => {
                        SimWorld::cancel(world, id);
                        Err(errno(libc::EAGAIN))
                    }
                }
            }
        }
    })
}

/// Whether `fd` is a simulated socket the caller may use.
fn is_simulated_socket(fd: c_int) -> bool {
    simulated_socket(fd, |world, h| Ok(world.is_socket(h))).is_some_and(|r| r.unwrap_or(true))
}

/// The C result of a call that returns a byte count.
fn count(result: std::io::Result<usize>) -> ssize_t {
    match result {
        // A count never exceeds the buffers or, with `MSG_TRUNC`, a
        // datagram, which `isize::MAX` caps.
        Ok(n) => n as ssize_t,
        Err(e) => {
            set_errno(e.raw_os_error().unwrap_or(libc::EIO));
            -1
        }
    }
}

fn send_flags(flags: c_int) -> SendFlags {
    SendFlags::from_bits_retain((flags & !(libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)) as u32)
}

fn recv_flags(flags: c_int) -> RecvFlags {
    RecvFlags::from_bits_retain((flags & !libc::MSG_DONTWAIT) as u32)
}

/// The `len` bytes at `buf`.
///
/// # Safety
///
/// `buf` must be valid for `len` bytes of reads, or `len` must be zero.
unsafe fn bytes<'a>(buf: *const c_void, len: usize) -> &'a [u8] {
    if buf.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: as the caller promises.
        unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) }
    }
}

/// The `len` bytes at `buf`, for writing.
///
/// # Safety
///
/// `buf` must be valid for `len` bytes of writes, or `len` must be zero.
unsafe fn bytes_mut<'a>(buf: *mut c_void, len: usize) -> &'a mut [u8] {
    if buf.is_null() || len == 0 {
        &mut []
    } else {
        // SAFETY: as the caller promises.
        unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), len) }
    }
}

/// The buffers of an iovec array.
///
/// # Safety
///
/// `iov` must hold `count` valid iovecs, or `count` must be zero.
unsafe fn slices<'a>(iov: *const iovec, count: usize) -> Vec<IoSlice<'a>> {
    if iov.is_null() {
        return Vec::new();
    }
    (0..count)
        .map(|i| {
            // SAFETY: as the caller promises.
            let v = unsafe { *iov.add(i) };
            // SAFETY: each iovec names valid memory.
            IoSlice::new(unsafe { bytes(v.iov_base, v.iov_len) })
        })
        .collect()
}

/// The buffers of an iovec array, for writing.
///
/// # Safety
///
/// As [`slices`], with the buffers valid for writes.
unsafe fn slices_mut<'a>(iov: *const iovec, count: usize) -> Vec<&'a mut [u8]> {
    if iov.is_null() {
        return Vec::new();
    }
    (0..count)
        .map(|i| {
            // SAFETY: as the caller promises.
            let v = unsafe { *iov.add(i) };
            // SAFETY: each iovec names valid, writable memory.
            unsafe { bytes_mut(v.iov_base, v.iov_len) }
        })
        .collect()
}

/// The destination of a `sendto` or `sendmsg`, if it names one.
///
/// # Safety
///
/// `addr` must be null or valid for `len` bytes of reads.
unsafe fn destination(addr: *const sockaddr, len: socklen_t) -> std::io::Result<Option<SockAddr>> {
    if addr.is_null() {
        return Ok(None);
    }
    // SAFETY: as the caller promises.
    unsafe { read_sockaddr(addr, len) }.map(Some)
}

/// Sends `bufs` on simulated socket `fd`; `None` for any other fd.
fn send_on(
    call: &'static str,
    fd: c_int,
    bufs: &[IoSlice<'_>],
    control: &[u8],
    to: impl Fn() -> std::io::Result<Option<SockAddr>>,
    flags: c_int,
) -> Option<std::io::Result<usize>> {
    serve(call, fd, Wait::of(fd, flags), |world, h, cx| {
        let to = to()?;
        SimWorld::send_msg(world, cx, h, bufs, control, to.as_ref(), send_flags(flags))
    })
}

/// Receives into `bufs` from simulated socket `fd`; `None` for any other fd.
fn recv_on(
    call: &'static str,
    fd: c_int,
    bufs: &mut [&mut [u8]],
    control: &mut [u8],
    flags: c_int,
) -> Option<std::io::Result<RecvMeta>> {
    let wait = Wait::of(fd, flags);
    // A call that may not wait returns what has arrived, `MSG_WAITALL` or not.
    let flags = if wait == Wait::Never {
        flags & !libc::MSG_WAITALL
    } else {
        flags
    };
    serve(call, fd, wait, |world, h, cx| {
        // A call that may not wait says so: on a datagram socket shut down
        // for reading it finds nothing (`EAGAIN`) where a waiting one ends.
        let dontwait = if wait == Wait::Never {
            libc::MSG_DONTWAIT as u32
        } else {
            0
        };
        let flags = RecvFlags::from_bits_retain(recv_flags(flags).bits() | dontwait);
        SimWorld::recv_msg(world, cx, h, bufs, control, flags)
    })
}

/// `read` on simulated socket `fd`, for the `read` hook; `None` for any
/// other fd.
///
/// # Safety
///
/// As for libc's `read`.
pub(super) unsafe fn read(fd: c_int, buf: *mut c_void, len: size_t) -> Option<ssize_t> {
    if fd <= 2 || !is_simulated_socket(fd) {
        return None;
    }
    // SAFETY: the caller passes `len` writable bytes at `buf`.
    let mut bufs = [unsafe { bytes_mut(buf, len) }];
    Some(count(
        recv_on("read", fd, &mut bufs, &mut [], 0)?.map(|m| m.len),
    ))
}

/// `readv` on simulated socket `fd`; see [`read`].
///
/// # Safety
///
/// As for libc's `readv`.
pub(super) unsafe fn readv(fd: c_int, iov: *const iovec, iovcnt: c_int) -> Option<ssize_t> {
    if fd <= 2 || !is_simulated_socket(fd) {
        return None;
    }
    let Some(iovcnt) = iov_count(iovcnt) else {
        return Some(count(Err(errno(libc::EINVAL))));
    };
    // SAFETY: the caller passes `iovcnt` valid iovecs.
    let mut bufs = unsafe { slices_mut(iov, iovcnt) };
    Some(count(
        recv_on("read", fd, &mut bufs, &mut [], 0)?.map(|m| m.len),
    ))
}

/// The number of iovecs a `readv` or `writev` takes: from 0 to `IOV_MAX`
/// (1024), as on Linux, which fails any other count with `EINVAL` before it
/// reads the array.
fn iov_count(iovcnt: c_int) -> Option<usize> {
    const IOV_MAX: usize = 1024;
    usize::try_from(iovcnt).ok().filter(|n| *n <= IOV_MAX)
}

/// `write` on simulated socket `fd`; see [`read`].
///
/// # Safety
///
/// As for libc's `write`.
pub(super) unsafe fn write(fd: c_int, buf: *const c_void, len: size_t) -> Option<ssize_t> {
    if fd <= 2 || !is_simulated_socket(fd) {
        return None;
    }
    // SAFETY: the caller passes `len` readable bytes at `buf`.
    let bufs = [IoSlice::new(unsafe { bytes(buf, len) })];
    Some(count(send_on("write", fd, &bufs, &[], || Ok(None), 0)?))
}

/// `writev` on simulated socket `fd`; see [`read`].
///
/// # Safety
///
/// As for libc's `writev`.
pub(super) unsafe fn writev(fd: c_int, iov: *const iovec, iovcnt: c_int) -> Option<ssize_t> {
    if fd <= 2 || !is_simulated_socket(fd) {
        return None;
    }
    let Some(iovcnt) = iov_count(iovcnt) else {
        return Some(count(Err(errno(libc::EINVAL))));
    };
    // SAFETY: the caller passes `iovcnt` valid iovecs.
    let bufs = unsafe { slices(iov, iovcnt) };
    Some(count(send_on("write", fd, &bufs, &[], || Ok(None), 0)?))
}

/// `shutdown(2)`. On a simulated socket the world shuts it down.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn shutdown(fd: c_int, how: c_int) -> c_int {
    let simulated = serve("shutdown", fd, Wait::Never, |world, h, cx| {
        let how = match how {
            libc::SHUT_RD => Shutdown::Read,
            libc::SHUT_WR => Shutdown::Write,
            libc::SHUT_RDWR => Shutdown::Both,
            _ => return Poll::Ready(Err(errno(libc::EINVAL))),
        };
        SimWorld::shutdown(world, cx, h, how)
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(c"shutdown" as unsafe extern "C" fn(c_int, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, how) }
}

/// The result of a call on a simulated socket that the world cannot serve:
/// an escape, and `-1` with `errno` set.
fn unserved(call: &'static str, fd: c_int) -> c_int {
    let verdict = check(call, || {
        format!("fd {fd}, a simulated socket: hand it to compio with `from_std` first")
    });
    set_errno(if verdict == Verdict::Deny {
        libc::EPERM
    } else {
        libc::EOPNOTSUPP
    });
    -1
}

/// Whether `fd` is open with `O_NONBLOCK`. A simulated socket's placeholder
/// carries the socket's blocking mode, which `socket`, `accept4`,
/// `fcntl(F_SETFL)` and `ioctl(FIONBIO)` set as on a real socket.
pub(super) fn is_nonblocking(fd: c_int) -> bool {
    let real = real!(c"fcntl" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: `F_GETFL` takes no argument and only reads the fd's flags.
    let flags = unsafe { real(fd, libc::F_GETFL) };
    flags >= 0 && flags & libc::O_NONBLOCK != 0
}

/// Sets the blocking mode and close-on-exec flag of a new placeholder fd as
/// `SOCK_NONBLOCK` and `SOCK_CLOEXEC` in `flags` say, as `socket` and
/// `accept4` do.
pub(super) fn set_socket_flags(fd: c_int, flags: c_int) -> std::io::Result<()> {
    let real = real!(c"fcntl" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: `F_GETFL` takes no argument and only reads the fd's flags.
    let status = unsafe { real(fd, libc::F_GETFL) };
    if status < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let status = if flags & libc::SOCK_NONBLOCK != 0 {
        status | libc::O_NONBLOCK
    } else {
        status & !libc::O_NONBLOCK
    };
    let cloexec = if flags & libc::SOCK_CLOEXEC != 0 {
        libc::FD_CLOEXEC
    } else {
        0
    };
    // SAFETY: `F_SETFL` takes an int and changes only the fd's status flags.
    if unsafe { real(fd, libc::F_SETFL, status) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `F_SETFD` takes an int and changes only the fd's descriptor
    // flags.
    if unsafe { real(fd, libc::F_SETFD, cloexec) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
