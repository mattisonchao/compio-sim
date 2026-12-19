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

use std::{
    collections::BTreeSet,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use libc::{c_int, c_ulong, c_void, iovec, off_t, off64_t, size_t, ssize_t};

use crate::interpose::{
    escape::{Verdict, check, deny},
    real,
};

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

fn forget(fd: c_int) {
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
    forget(fd);
    let real = real!(c"close" as unsafe extern "C" fn(c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd) }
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

/// `fcntl(2)`. Only lock commands can escape.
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
    unsafe { real(fd, cmd, arg) }
}

/// `fcntl64(2)`, which glibc's headers call for `fcntl` with 64-bit offsets.
/// Only lock commands can escape.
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
    unsafe { real(fd, cmd, arg) }
}
