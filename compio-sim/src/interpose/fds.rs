//! I/O and locks on real fds made inside a simulation.
//!
//! The interposed `open64`, `openat`, `openat64`, `socket` and `socketpair`
//! record the fds they create inside a simulation when the escape is let
//! through (allowed or only warned about); `close` forgets them. Reads and
//! writes on a recorded fd are escapes of their own (`read`, `write`). Every
//! other fd passes: stdin, stdout and stderr, the simulation driver's
//! placeholder and epoll fds, and fds opened outside any simulation. While
//! no fd is recorded, the I/O functions only load one counter.
//!
//! File locks (`flock`, and `fcntl` lock commands) are escapes on any fd.
//!
//! `posix_fadvise` on a simulated file changes nothing; the disk counts it
//! and records the advice in its trace. On any other fd it goes to libc.
//!
//! `setsockopt`, `getsockopt`, `getsockname` and `getpeername` on a simulated
//! socket reach the world, so options and addresses read or set through
//! `socket2` or `libc` on compio's fd work as on a real socket. Each simulated
//! process sees only its own sockets this way; another's fail with `EBADF`.

// libc hooks run on any thread, so the fds they record sit behind a lock,
// and they must never unwind into C.
#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "libc hooks run on any thread and must not unwind into C"
)]

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use compio::driver::sim::SimWorld;
use libc::{c_int, c_ulong, c_void, iovec, off_t, off64_t, size_t, sockaddr, socklen_t, ssize_t};

use crate::interpose::escape::{Verdict, check, deny};
use crate::interpose::{real, set_errno};

// The real fds made inside a simulation and not yet closed. fd numbers are
// process-wide, so this is too.
static RECORDED: Mutex<BTreeSet<c_int>> = Mutex::new(BTreeSet::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn recorded() -> std::sync::MutexGuard<'static, BTreeSet<c_int>> {
    RECORDED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records `fd`, just made by a call with `verdict`, if it was made inside a
/// simulation.
pub(super) fn created(verdict: Verdict, fd: c_int) {
    if verdict == Verdict::Let && fd >= 0 {
        let mut fds = recorded();
        if fds.insert(fd) {
            COUNT.store(fds.len(), Ordering::Release);
        }
    }
}

pub(super) fn forget(fd: c_int) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut fds = recorded();
    if fds.remove(&fd) {
        COUNT.store(fds.len(), Ordering::Release);
    }
}

/// Whether I/O `call` on `fd` may go to libc.
pub(super) fn io_allowed(call: &'static str, fd: c_int) -> bool {
    if COUNT.load(Ordering::Acquire) == 0 || fd <= 2 || !recorded().contains(&fd) {
        return true;
    }
    check(call, || format!("fd {fd}")) != Verdict::Deny
}

/// `close(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn close(fd: c_int) -> c_int {
    // A simulated socket's address goes before close returns, as Linux's
    // does, unless another fd still refers to the socket; the driver reports
    // the rest of the close when it next runs.
    let placeholder = may_be_placeholder(fd);
    if placeholder {
        let _ = simulated_socket(fd, |world, h| {
            if !compio::driver::sim::has_other_fds(fd)? {
                world.release_on_close(h);
            }
            Ok(())
        });
    }
    forget(fd);
    let real = real!(c"close" as unsafe extern "C" fn(c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(fd) };
    if placeholder {
        // The driver looks for closed placeholders only after a report.
        compio::driver::sim::report_close();
    }
    result
}

/// Whether `fd` may be a placeholder of the simulation driver, which is the
/// read end of a pipe and so open read-only.
///
/// The driver closes fds of its own while it holds its fd table: the write
/// ends that keep each placeholder's pipe alive, dropped as it reaps a closed
/// placeholder. Looking such an fd up in the table from this hook would
/// borrow the table again. A write end is open write-only, so it is told
/// apart here with no lookup; so is any fd that is not open at all.
pub(super) fn may_be_placeholder(fd: c_int) -> bool {
    if fd <= 2 {
        return false;
    }
    let real = real!(c"fcntl" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: `F_GETFL` takes no argument and only reads the fd's flags.
    let flags = unsafe { real(fd, libc::F_GETFL) };
    flags >= 0 && flags & libc::O_ACCMODE == libc::O_RDONLY
}

fn io_denied() -> ssize_t {
    deny() as ssize_t
}

/// `read(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn read(fd: c_int, buf: *mut c_void, len: size_t) -> ssize_t {
    // SAFETY: as for this function.
    if let Some(n) = unsafe { super::socket_io::read(fd, buf, len) } {
        return n;
    }
    if !io_allowed("read", fd) {
        return io_denied();
    }
    let real = real!(c"read" as unsafe extern "C" fn(c_int, *mut c_void, size_t) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len) }
}

/// `write(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, buf: *const c_void, len: size_t) -> ssize_t {
    // SAFETY: as for this function.
    if let Some(n) = unsafe { super::socket_io::write(fd, buf, len) } {
        return n;
    }
    if !io_allowed("write", fd) {
        return io_denied();
    }
    let real = real!(c"write" as unsafe extern "C" fn(c_int, *const c_void, size_t) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len) }
}

/// `pread(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pread(fd: c_int, buf: *mut c_void, len: size_t, at: off_t) -> ssize_t {
    if !io_allowed("read", fd) {
        return io_denied();
    }
    let real =
        real!(c"pread" as unsafe extern "C" fn(c_int, *mut c_void, size_t, off_t) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, at) }
}

/// `pread64(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pread64(fd: c_int, buf: *mut c_void, len: size_t, at: off64_t) -> ssize_t {
    if !io_allowed("read", fd) {
        return io_denied();
    }
    let real =
        real!(c"pread64" as unsafe extern "C" fn(c_int, *mut c_void, size_t, off64_t) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, at) }
}

/// `pwrite(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pwrite(fd: c_int, buf: *const c_void, len: size_t, at: off_t) -> ssize_t {
    if !io_allowed("write", fd) {
        return io_denied();
    }
    let real =
        real!(c"pwrite" as unsafe extern "C" fn(c_int, *const c_void, size_t, off_t) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, at) }
}

/// `pwrite64(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pwrite64(
    fd: c_int,
    buf: *const c_void,
    len: size_t,
    at: off64_t,
) -> ssize_t {
    if !io_allowed("write", fd) {
        return io_denied();
    }
    let real = real!(
        c"pwrite64" as unsafe extern "C" fn(c_int, *const c_void, size_t, off64_t) -> ssize_t
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf, len, at) }
}

/// `readv(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn readv(fd: c_int, iov: *const iovec, count: c_int) -> ssize_t {
    // SAFETY: as for this function.
    if let Some(n) = unsafe { super::socket_io::readv(fd, iov, count) } {
        return n;
    }
    if !io_allowed("read", fd) {
        return io_denied();
    }
    let real = real!(c"readv" as unsafe extern "C" fn(c_int, *const iovec, c_int) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, iov, count) }
}

/// `writev(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn writev(fd: c_int, iov: *const iovec, count: c_int) -> ssize_t {
    // SAFETY: as for this function.
    if let Some(n) = unsafe { super::socket_io::writev(fd, iov, count) } {
        return n;
    }
    if !io_allowed("write", fd) {
        return io_denied();
    }
    let real = real!(c"writev" as unsafe extern "C" fn(c_int, *const iovec, c_int) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, iov, count) }
}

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
/// socket; see [`dup`](super::dup).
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
    if super::dup::is_dup(cmd) {
        super::dup::duplicated(fd, result);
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
    if super::dup::is_dup(cmd) {
        super::dup::duplicated(fd, result);
    }
    result
}

/// Answers `posix_fadvise` on a file of the simulation: it changes nothing,
/// and the disk counts and traces it. `None` for any other fd, or outside a
/// simulation.
fn simulated_advise(fd: c_int, offset: i64, len: i64, advice: c_int) -> Option<c_int> {
    if super::is_internal() || std::thread::panicking() {
        return None;
    }
    // Never unwind into C: a call made while the thread is torn down goes
    // to libc instead.
    std::panic::catch_unwind(|| {
        let world = crate::context::current()?.try_world()?;
        let handle = compio::driver::sim::handle_of(fd).ok()?;
        Some(world.advise(handle, offset, len, advice))
    })
    .ok()
    .flatten()
}

/// `posix_fadvise(3)`. On a simulated file the advice is recorded in the
/// disk's trace ([`DiskOp::Advise`](crate::fs::DiskOp::Advise)).
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_fadvise(
    fd: c_int,
    offset: off_t,
    len: off_t,
    advice: c_int,
) -> c_int {
    // `off_t` is 32 bits wide on some targets.
    #[allow(clippy::useless_conversion)]
    let (offset64, len64) = (offset.into(), len.into());
    if let Some(result) = simulated_advise(fd, offset64, len64, advice) {
        return result;
    }
    let real = real!(c"posix_fadvise" as unsafe extern "C" fn(c_int, off_t, off_t, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, offset, len, advice) }
}

/// `posix_fadvise64(3)`. As [`posix_fadvise`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_fadvise64(
    fd: c_int,
    offset: off64_t,
    len: off64_t,
    advice: c_int,
) -> c_int {
    if let Some(result) = simulated_advise(fd, offset, len, advice) {
        return result;
    }
    let real =
        real!(c"posix_fadvise64" as unsafe extern "C" fn(c_int, off64_t, off64_t, c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, offset, len, advice) }
}

/// Runs `f` on the socket of the simulation behind `fd`, with its world.
/// `None` for any other fd, or outside a simulation.
///
/// Each simulated process has an fd table of its own, though all their fds
/// are fds of the one test process: a socket that another process (or the
/// code outside any process) opened fails with `EBADF`, so code that scans
/// fd numbers for its sockets finds only its own.
pub(super) fn simulated_socket<T>(
    fd: c_int,
    f: impl FnOnce(&crate::world::World, compio::driver::sim::SimHandle) -> std::io::Result<T>,
) -> Option<std::io::Result<T>> {
    if super::is_internal() || std::thread::panicking() {
        return None;
    }
    // Never unwind into C.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let world = crate::context::current()?.try_world()?;
        let handle = compio::driver::sim::handle_of(fd).ok()?;
        if !world.is_callers(handle) {
            return Some(Err(std::io::Error::from_raw_os_error(libc::EBADF)));
        }
        Some(f(&world, handle))
    }))
    .ok()
    .flatten()
}

/// The C result of a simulated call: 0, or -1 with `errno` set.
pub(super) fn c_result(result: std::io::Result<()>) -> c_int {
    match result {
        Ok(()) => 0,
        Err(e) => {
            set_errno(e.raw_os_error().unwrap_or(libc::EINVAL));
            -1
        }
    }
}

/// `setsockopt(2)`. On a simulated socket the option goes to the world, as
/// compio-net's own option setters do, so code that sets options through
/// `socket2` on compio's fd works in a simulation.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    value: *const c_void,
    len: socklen_t,
) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        if (level, name) == (libc::SOL_SOCKET, libc::SO_ATTACH_REUSEPORT_CBPF) {
            // SAFETY: the caller passes `len` readable bytes at `value`.
            let insns = unsafe { read_program(value, len) }?;
            return world.attach_reuseport_program(h, insns);
        }
        let value = if value.is_null() || len == 0 {
            &[][..]
        } else {
            // SAFETY: the caller passes `len` readable bytes at `value`.
            unsafe { std::slice::from_raw_parts(value.cast::<u8>(), len as usize) }
        };
        world.setsockopt(h, level, name, value)
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"setsockopt"
            as unsafe extern "C" fn(c_int, c_int, c_int, *const c_void, socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, level, name, value, len) }
}

/// The instructions of the `struct sock_fprog` at `value`, as
/// `SO_ATTACH_REUSEPORT_CBPF` takes it.
///
/// # Safety
///
/// `value` must be valid for `len` bytes of reads, and the program's filter
/// pointer for its length of instructions, as for the kernel.
unsafe fn read_program(
    value: *const c_void,
    len: socklen_t,
) -> std::io::Result<Vec<crate::world::bpf::Insn>> {
    let fault = || std::io::Error::from_raw_os_error(libc::EFAULT);
    if (len as usize) < size_of::<libc::sock_fprog>() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    if value.is_null() {
        return Err(fault());
    }
    // SAFETY: `value` holds a `sock_fprog`, which may be unaligned.
    let program = unsafe { value.cast::<libc::sock_fprog>().read_unaligned() };
    let count = usize::from(program.len);
    if count > 0 && program.filter.is_null() {
        return Err(fault());
    }
    Ok((0..count)
        .map(|i| {
            // SAFETY: the filter holds `count` instructions.
            let f = unsafe { program.filter.add(i).read_unaligned() };
            crate::world::bpf::Insn {
                code: f.code,
                jt: f.jt,
                jf: f.jf,
                k: f.k,
            }
        })
        .collect())
}

/// `getsockopt(2)`. On a simulated socket the world answers; see
/// [`setsockopt`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    value: *mut c_void,
    len: *mut socklen_t,
) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        if len.is_null() {
            return Err(std::io::Error::from_raw_os_error(libc::EFAULT));
        }
        // SAFETY: the caller passes a valid `len`.
        let room = unsafe { *len } as usize;
        let buf = if value.is_null() || room == 0 {
            &mut [][..]
        } else {
            // SAFETY: the caller passes `*len` writable bytes at `value`.
            unsafe { std::slice::from_raw_parts_mut(value.cast::<u8>(), room) }
        };
        let n = world.getsockopt(h, level, name, buf)?;
        // SAFETY: as above.
        unsafe { *len = n as socklen_t };
        Ok(())
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"getsockopt"
            as unsafe extern "C" fn(c_int, c_int, c_int, *mut c_void, *mut socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, level, name, value, len) }
}

/// Writes `addr` to a C `sockaddr` buffer of `*len` bytes, truncated to fit,
/// and sets `*len` to its full length, as the kernel does.
///
/// # Safety
///
/// `len` must be valid, and `out` valid for `*len` bytes of writes.
pub(super) unsafe fn write_sockaddr(
    addr: &socket2::SockAddr,
    out: *mut sockaddr,
    len: *mut socklen_t,
) -> std::io::Result<()> {
    if len.is_null() || out.is_null() {
        return Err(std::io::Error::from_raw_os_error(libc::EFAULT));
    }
    // SAFETY: the caller passes a valid `len`.
    let room = unsafe { *len } as usize;
    let n = room.min(addr.len() as usize);
    // SAFETY: `addr` holds `addr.len()` bytes and `out` has room for `room`.
    unsafe {
        std::ptr::copy_nonoverlapping(addr.as_ptr().cast::<u8>(), out.cast::<u8>(), n);
        *len = addr.len();
    }
    Ok(())
}

/// `getsockname(2)`. On a simulated socket the world answers with its local
/// address; see [`setsockopt`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getsockname(fd: c_int, addr: *mut sockaddr, len: *mut socklen_t) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        let local = world.local_addr(h)?;
        // SAFETY: the caller passes valid `addr` and `len`.
        unsafe { write_sockaddr(&local, addr, len) }
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"getsockname" as unsafe extern "C" fn(c_int, *mut sockaddr, *mut socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}

/// `getpeername(2)`. On a simulated socket the world answers with its peer's
/// address, or `ENOTCONN`; see [`setsockopt`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpeername(fd: c_int, addr: *mut sockaddr, len: *mut socklen_t) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        let peer = world.peer_addr(h)?;
        // SAFETY: the caller passes valid `addr` and `len`.
        unsafe { write_sockaddr(&peer, addr, len) }
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"getpeername" as unsafe extern "C" fn(c_int, *mut sockaddr, *mut socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}
