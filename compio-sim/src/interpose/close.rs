//! Closes made without `close(2)`: `fclose`, `freopen`, `close_range`,
//! `closefrom`, and `syscall` with `SYS_close` or `SYS_close_range`.
//!
//! Each does what the interposed `close` does for every fd it closes: a
//! simulated socket's address goes before the call returns, the fd leaves
//! the record of fds made inside a simulation, and the simulation driver
//! hears of the close, so the peer sees it at once. errno stays as the real
//! call leaves it.
//!
//! A close made by a raw system call, without libc (rustix's Linux backend,
//! inline assembly), reaches none of this: the driver finds such a close
//! only at the next close it hears of.

use std::os::fd::RawFd;

use libc::{FILE, c_char, c_int, c_long, c_uint};

use crate::interpose::fds::{closing, forget, forget_range, may_be_placeholder};
use crate::interpose::fds::{release_on_close, simulated_socket};
use crate::interpose::{
    errno, in_forked_child, internal, is_internal, real, real_optional, set_errno,
};

/// Runs `f`, then puts errno back as it was.
fn keeping_errno<T>(f: impl FnOnce() -> T) -> T {
    let saved = errno();
    let result = f();
    set_errno(saved);
    result
}

/// Tells the driver that a placeholder may just have closed, without saying
/// which: its next reap looks at every placeholder.
fn report() {
    compio::driver::sim::report_close();
}

/// Tells the driver that placeholder `fd` may just have closed: its next
/// reap looks at that fd.
fn report_fd(fd: RawFd) {
    compio::driver::sim::report_close_fd(fd);
}

/// Closes the fd behind `stream` by `call`, which closes it whether or not
/// it succeeds, as `fclose` and `freopen` do.
fn stream_close<T>(stream: *mut FILE, release: bool, call: impl FnOnce() -> T) -> T {
    if in_forked_child() {
        return call();
    }
    let fd = keeping_errno(|| {
        if stream.is_null() {
            return -1;
        }
        // SAFETY: the caller passes a stream libc made, as the call needs.
        let fd = unsafe { libc::fileno(stream) };
        if fd < 0 {
            return -1;
        }
        forget(fd);
        fd
    });
    let placeholder = keeping_errno(|| {
        if release {
            closing(fd)
        } else {
            may_be_placeholder(fd)
        }
    });
    let result = call();
    if placeholder {
        keeping_errno(|| report_fd(fd));
    }
    result
}

/// `fclose(3)`: closes the stream's fd, even when it fails.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fclose(stream: *mut FILE) -> c_int {
    let real = real!(c"fclose" as unsafe extern "C" fn(*mut FILE) -> c_int);
    // SAFETY: forwarded unchanged.
    stream_close(stream, true, || unsafe { real(stream) })
}

/// `freopen` or `freopen64`, made by `call`. The file the stream's fd named
/// is closed whether or not the call succeeds: the fd is closed, or names
/// the new file. With no path the call opens the same file again, so a
/// socket keeps its address.
fn reopen(path: *const c_char, stream: *mut FILE, call: impl FnOnce() -> *mut FILE) -> *mut FILE {
    stream_close(stream, !path.is_null(), call)
}

/// `freopen(3)`; see [`reopen`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn freopen(
    path: *const c_char,
    mode: *const c_char,
    stream: *mut FILE,
) -> *mut FILE {
    type Freopen = unsafe extern "C" fn(*const c_char, *const c_char, *mut FILE) -> *mut FILE;
    let real = real!(c"freopen" as Freopen);
    // SAFETY: forwarded unchanged.
    reopen(path, stream, || unsafe { real(path, mode, stream) })
}

/// `freopen64(3)`; see [`reopen`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn freopen64(
    path: *const c_char,
    mode: *const c_char,
    stream: *mut FILE,
) -> *mut FILE {
    type Freopen = unsafe extern "C" fn(*const c_char, *const c_char, *mut FILE) -> *mut FILE;
    let real = real!(c"freopen64" as Freopen);
    // SAFETY: forwarded unchanged.
    reopen(path, stream, || unsafe { real(path, mode, stream) })
}

/// The open fds from `first` to `last`, listed from `/proc/self/fd`, or
/// tried one by one up to the fd limit if that can't be read.
fn open_fds(first: RawFd, last: RawFd) -> Vec<RawFd> {
    let listed = internal(|| {
        let dir = std::fs::read_dir("/proc/self/fd").ok()?;
        let mut fds: Vec<RawFd> = dir
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|fd| (first..=last).contains(fd))
            .collect();
        fds.sort_unstable();
        Some(fds)
    });
    if let Some(fds) = listed {
        return fds;
    }
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `getrlimit` fills `limit` when it succeeds.
    let max = unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
            return Vec::new();
        }
        limit.assume_init().rlim_cur
    };
    let max = RawFd::try_from(max.saturating_sub(1)).unwrap_or(RawFd::MAX);
    // SAFETY: `F_GETFD` only reads an fd's flags.
    (first..=last.min(max))
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
        .collect()
}

/// Closes every fd from `first` to `last` by `call`, as `close_range` does
/// with `flags`; `closed` tells from the call's result whether it closed
/// them.
///
/// The fds are looked at one by one only on a thread running a simulation,
/// which alone owns placeholders it can name. A socket all of whose fds
/// close in the one call keeps its address until the driver runs, as each
/// fd sees the others still open.
fn close_fds<T>(
    first: c_uint,
    last: c_uint,
    flags: c_int,
    call: impl FnOnce() -> T,
    closed: impl FnOnce(&T) -> bool,
) -> T {
    // Sets close-on-exec instead of closing.
    if in_forked_child() || flags & libc::CLOSE_RANGE_CLOEXEC as c_int != 0 || first > last {
        return call();
    }
    let first = RawFd::try_from(first).unwrap_or(RawFd::MAX);
    let last = RawFd::try_from(last).unwrap_or(RawFd::MAX);
    let simulated = !is_internal() && crate::context::current().is_some();
    let (placeholder, sockets) = keeping_errno(|| {
        let mut placeholder = false;
        let mut sockets = Vec::new();
        if simulated {
            for fd in open_fds(first, last) {
                if !may_be_placeholder(fd) {
                    continue;
                }
                placeholder = true;
                let last_fd =
                    simulated_socket(fd, |_, h| Ok((h, compio::driver::sim::has_other_fds(fd)?)));
                if let Some(Ok((h, false))) = last_fd {
                    sockets.push(h);
                }
            }
        }
        (placeholder, sockets)
    });
    let result = call();
    if closed(&result) {
        keeping_errno(|| {
            forget_range(first, last);
            for h in sockets {
                release_on_close(h);
            }
            if placeholder {
                report();
            }
        });
    }
    result
}

/// `close_range(2)`: closes every fd from `first` to `last`, unless `flags`
/// has `CLOSE_RANGE_CLOEXEC`. `CLOSE_RANGE_UNSHARE` closes them too, in
/// this process's own copy of the table.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn close_range(first: c_uint, last: c_uint, flags: c_int) -> c_int {
    type CloseRange = unsafe extern "C" fn(c_uint, c_uint, c_int) -> c_int;
    let call = || match real_optional!(c"close_range" as CloseRange) {
        // SAFETY: forwarded unchanged.
        Some(real) => unsafe { real(first, last, flags) },
        // A libc older than the call (glibc before 2.34, musl): the kernel's.
        None => {
            let res = raw_syscall(
                libc::SYS_close_range,
                [c_long::from(first), c_long::from(last), c_long::from(flags)],
            );
            c_int::try_from(res).unwrap_or(-1)
        }
    };
    close_fds(first, last, flags, call, |res| *res == 0)
}

/// `closefrom(3)`: closes every fd from `low` up.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn closefrom(low: c_int) {
    let first = c_uint::try_from(low.max(0)).unwrap_or(0);
    let call = || match real_optional!(c"closefrom" as unsafe extern "C" fn(c_int)) {
        // SAFETY: forwarded unchanged.
        Some(real) => unsafe { real(low) },
        // A libc older than the call: the kernel's `close_range`, or one
        // close at a time on a kernel without it, as glibc does.
        None => {
            let range = [c_long::from(first), c_long::from(c_uint::MAX), 0];
            if raw_syscall(libc::SYS_close_range, range) != 0 {
                let close = real!(c"close" as unsafe extern "C" fn(c_int) -> c_int);
                for fd in open_fds(first as RawFd, RawFd::MAX) {
                    // SAFETY: the caller gives up every fd from `low` up.
                    unsafe { close(fd) };
                }
            }
        }
    };
    // glibc's closefrom aborts the process if it can't close them all.
    close_fds(first, c_uint::MAX, 0, call, |()| true);
}

/// The real `syscall` with three arguments.
fn raw_syscall(number: c_long, [a1, a2, a3]: [c_long; 3]) -> c_long {
    let real = real!(c"syscall" as unsafe extern "C" fn(c_long, ...) -> c_long);
    // SAFETY: each caller passes the arguments the call takes.
    unsafe { real(number, a1, a2, a3) }
}

/// Whether `syscall(number, ..)` closes fds.
pub(super) fn is_close(number: c_long) -> bool {
    number == libc::SYS_close || number == libc::SYS_close_range
}

/// `syscall(SYS_close)` or `syscall(SYS_close_range)`, forwarded by `call`,
/// as `close` and [`close_range`] do; any other call is only forwarded.
pub(super) fn by_number(
    number: c_long,
    [a1, a2, a3]: [c_long; 3],
    call: impl FnOnce() -> c_long,
) -> c_long {
    if in_forked_child() {
        return call();
    }
    // The kernel takes each fd as an `unsigned int`.
    let fd = |arg: c_long| arg as c_uint;
    match number {
        libc::SYS_close => {
            let fd = fd(a1) as RawFd;
            // An fd that was open is closed even when the call fails.
            let placeholder = keeping_errno(|| {
                forget(fd);
                closing(fd)
            });
            let result = call();
            if placeholder {
                keeping_errno(|| report_fd(fd));
            }
            result
        }
        libc::SYS_close_range => close_fds(fd(a1), fd(a2), a3 as c_int, call, |res| *res == 0),
        _ => call(),
    }
}
