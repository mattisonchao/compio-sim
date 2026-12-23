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

mod advise;
mod lock;
mod sockopt;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use libc::{c_int, c_void, iovec, off_t, off64_t, size_t, sockaddr, socklen_t, ssize_t};

use crate::interpose::escape::{Verdict, check, deny};
use crate::interpose::{in_forked_child, real, set_errno};

// The real fds made inside a simulation and not yet closed, with the file
// each named then (device, inode). fd numbers are process-wide, so this is
// too. An fd closed without libc (a raw system call) stays here until a
// check finds its number names another file; reused for the same file, it
// still counts as made inside.
static RECORDED: Mutex<BTreeMap<c_int, Identity>> = Mutex::new(BTreeMap::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn recorded() -> std::sync::MutexGuard<'static, BTreeMap<c_int, Identity>> {
    RECORDED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records `fd`, just made by a call with `verdict`, if it was made inside a
/// simulation.
pub(super) fn created(verdict: Verdict, fd: c_int) {
    if verdict == Verdict::Let
        && !in_forked_child()
        && fd >= 0
        && let Some(identity) = identity(fd)
    {
        let mut fds = recorded();
        fds.insert(fd, identity);
        COUNT.store(fds.len(), Ordering::Release);
    }
}

pub(super) fn forget(fd: c_int) {
    if COUNT.load(Ordering::Acquire) == 0 || in_forked_child() {
        return;
    }
    let mut fds = recorded();
    if fds.remove(&fd).is_some() {
        COUNT.store(fds.len(), Ordering::Release);
    }
}

/// Whether I/O `call` on `fd` may go to libc.
pub(super) fn io_allowed(call: &'static str, fd: c_int) -> bool {
    if COUNT.load(Ordering::Acquire) == 0 || fd <= 2 || in_forked_child() {
        return true;
    }
    {
        let mut fds = recorded();
        let Some(made) = fds.get(&fd).copied() else {
            return true;
        };
        // Closed without libc since, and the number now names another file
        // (or none): not the fd the simulation made.
        if identity(fd) != Some(made) {
            fds.remove(&fd);
            COUNT.store(fds.len(), Ordering::Release);
            return true;
        }
    }
    check(call, || format!("fd {fd}")) != Verdict::Deny
}

/// The file an fd names: its device and inode.
type Identity = (libc::dev_t, libc::ino_t);

/// The file `fd` names now, or `None` if it is not open.
fn identity(fd: c_int) -> Option<Identity> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` writes the whole `stat` when it succeeds.
    let stat = unsafe {
        if libc::fstat(fd, stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    Some((stat.st_dev, stat.st_ino))
}

/// Readies `fd` for a close that is about to happen, as every close does
/// first; returns whether `fd` may be a placeholder, whose close the driver
/// must hear of once it happened.
///
/// A simulated socket's address goes before the close returns, as Linux's
/// does, unless another fd still refers to the socket; the driver reports
/// the rest of the close when it next runs.
pub(super) fn closing(fd: c_int) -> bool {
    let placeholder = may_be_placeholder(fd);
    if placeholder {
        let _ = simulated_socket(fd, |world, h| {
            if !compio::driver::sim::has_other_fds(fd)? {
                world.release_on_close(h);
            }
            Ok(())
        });
    }
    placeholder
}

/// Forgets every fd from `first` to `last` that was made inside a
/// simulation, as [`forget`] does one.
pub(super) fn forget_range(first: c_int, last: c_int) {
    if COUNT.load(Ordering::Acquire) == 0 || first > last || in_forked_child() {
        return;
    }
    let mut fds = recorded();
    fds.retain(|fd, _| !(first..=last).contains(fd));
    COUNT.store(fds.len(), Ordering::Release);
}

/// `close(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn close(fd: c_int) -> c_int {
    let real = real!(c"close" as unsafe extern "C" fn(c_int) -> c_int);
    if in_forked_child() {
        // SAFETY: forwarded unchanged.
        return unsafe { real(fd) };
    }
    let placeholder = closing(fd);
    forget(fd);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(fd) };
    if placeholder {
        // The driver looks for closed placeholders only after a report, and
        // then only at the fd it names.
        compio::driver::sim::report_close_fd(fd);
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

/// Lets the current world release the address of socket `handle`, as a close
/// of its last fd does, without ever unwinding into C.
pub(super) fn release_on_close(handle: compio::driver::sim::SimHandle) {
    if super::is_internal() || std::thread::panicking() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(world) = crate::context::current().and_then(|cx| cx.try_world()) {
            world.release_on_close(handle);
        }
    }));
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
