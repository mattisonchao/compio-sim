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
//!   with `from_std`. With `MSG_DONTWAIT` it fails with `EAGAIN` instead.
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

use std::io::IoSlice;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::task::{Poll, Waker};

use compio::driver::op::{RecvFlags, SendFlags};
use compio::driver::sim::{self, OpCx, OpId, RecvMeta, SimHandle, SimWorld};
use libc::{c_int, c_uint, c_void, iovec, mmsghdr, msghdr, size_t, sockaddr, socklen_t, ssize_t};
use socket2::SockAddr;

use crate::interpose::escape::{Verdict, check};
use crate::interpose::fds::{c_result, simulated_socket, write_sockaddr};
use crate::interpose::socket::read_sockaddr;
use crate::interpose::{real, set_errno};
use crate::world::World;

/// Whether a call may wait.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// It blocks until it completes, as a call on a blocking socket does.
    Block,
    /// It fails with `EAGAIN` instead (`MSG_DONTWAIT`).
    Never,
}

impl Wait {
    fn of(flags: c_int) -> Self {
        if flags & libc::MSG_DONTWAIT != 0 {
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
        // A count never exceeds the buffers, which `isize::MAX` caps.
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
    serve(call, fd, Wait::of(flags), |world, h, cx| {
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
    serve(call, fd, Wait::of(flags), |world, h, cx| {
        SimWorld::recv_msg(world, cx, h, bufs, control, recv_flags(flags))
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
    // SAFETY: the caller passes `iovcnt` valid iovecs.
    let mut bufs = unsafe { slices_mut(iov, usize::try_from(iovcnt).unwrap_or(0)) };
    Some(count(
        recv_on("read", fd, &mut bufs, &mut [], 0)?.map(|m| m.len),
    ))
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
    // SAFETY: the caller passes `iovcnt` valid iovecs.
    let bufs = unsafe { slices(iov, usize::try_from(iovcnt).unwrap_or(0)) };
    Some(count(send_on("write", fd, &bufs, &[], || Ok(None), 0)?))
}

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
fn is_nonblocking(fd: c_int) -> bool {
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
    let accepted = serve("accept", fd, wait, |world, h, cx| {
        SimWorld::accept(world, cx, h)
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
