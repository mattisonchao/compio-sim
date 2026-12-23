//! Calls that would reach the real machine from inside a simulation.
//!
//! See [`crate::escape`] for the list and what happens to them.

use std::backtrace::Backtrace;
use std::ffi::CStr;

use libc::{
    FILE, addrinfo, c_char, c_int, c_void, clockid_t, mode_t, pthread_attr_t, pthread_t, timespec,
};

use crate::context;
use crate::escape::Escape;
use crate::interpose::{fds, internal, is_internal, real, set_errno};

/// What happens to a call that may escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// No simulation is running on the thread, or compio-sim itself calls.
    Outside,
    /// Inside a simulation, allowed or only warned about.
    Let,
    /// Inside a simulation, and denied.
    Deny,
}

/// Whether `call` may go to libc. `detail` describes its argument.
fn allowed(call: &'static str, detail: impl FnOnce() -> String) -> bool {
    check(call, detail) != Verdict::Deny
}

/// Decides what happens to `call`, reporting it if it escapes.
pub(super) fn check(call: &'static str, detail: impl FnOnce() -> String) -> Verdict {
    if is_internal() || std::thread::panicking() {
        return Verdict::Outside;
    }
    let Some(shared) = context::current() else {
        return Verdict::Outside;
    };
    // Formatting the report and resolving the backtrace open files of their
    // own; those are compio-sim's, not the program's.
    let lets = internal(|| {
        shared.escape(call, || Escape {
            call,
            detail: detail(),
            backtrace: Backtrace::force_capture().to_string(),
        })
    });
    if lets { Verdict::Let } else { Verdict::Deny }
}

/// A C string argument for a report.
pub(super) fn text(s: *const c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: libc's callers pass a NUL-terminated string.
    let s = unsafe { CStr::from_ptr(s) };
    format!("{:?}", s.to_string_lossy())
}

pub(super) fn deny() -> c_int {
    set_errno(libc::EPERM);
    -1
}

/// `socketpair(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn socketpair(
    domain: c_int,
    ty: c_int,
    protocol: c_int,
    fds: *mut c_int,
) -> c_int {
    let verdict = check("socketpair", String::new);
    if verdict == Verdict::Deny {
        return deny();
    }
    let real =
        real!(c"socketpair" as unsafe extern "C" fn(c_int, c_int, c_int, *mut c_int) -> c_int);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(domain, ty, protocol, fds) };
    if result == 0 {
        // SAFETY: on success libc wrote two fds.
        let pair = unsafe { [*fds, *fds.add(1)] };
        for fd in pair {
            super::fds::created(verdict, fd);
        }
    }
    result
}

// `open` and `openat` are variadic in C: the mode is read only when a file
// is created. On the Linux targets compio-sim supports, a variadic integer
// argument travels in the same register as a fixed one, so a fixed `mode`
// parameter receives it, and forwarding it is harmless when it is unused.

/// `open64(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    let verdict = check("open", || text(path));
    if verdict == Verdict::Deny {
        return deny();
    }
    let real = real!(c"open64" as unsafe extern "C" fn(*const c_char, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let fd = unsafe { real(path, flags, mode) };
    fds::created(verdict, fd);
    fd
}

/// `openat(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat(
    dir: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    let verdict = check("open", || text(path));
    if verdict == Verdict::Deny {
        return deny();
    }
    let real = real!(c"openat" as unsafe extern "C" fn(c_int, *const c_char, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let fd = unsafe { real(dir, path, flags, mode) };
    fds::created(verdict, fd);
    fd
}

/// `openat64(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat64(
    dir: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    let verdict = check("open", || text(path));
    if verdict == Verdict::Deny {
        return deny();
    }
    let real =
        real!(c"openat64" as unsafe extern "C" fn(c_int, *const c_char, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let fd = unsafe { real(dir, path, flags, mode) };
    fds::created(verdict, fd);
    fd
}

type StartRoutine = extern "C" fn(*mut c_void) -> *mut c_void;

/// `pthread_create(3)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_create(
    thread: *mut pthread_t,
    attr: *const pthread_attr_t,
    start: StartRoutine,
    arg: *mut c_void,
) -> c_int {
    if !allowed("pthread_create", String::new) {
        return libc::EPERM;
    }
    let real = real!(
        c"pthread_create"
            as unsafe extern "C" fn(
                *mut pthread_t,
                *const pthread_attr_t,
                StartRoutine,
                *mut c_void,
            ) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(thread, attr, start, arg) }
}

/// `getaddrinfo(3)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const addrinfo,
    res: *mut *mut addrinfo,
) -> c_int {
    if !allowed("getaddrinfo", || text(node)) {
        set_errno(libc::EPERM);
        return libc::EAI_SYSTEM;
    }
    let real = real!(
        c"getaddrinfo"
            as unsafe extern "C" fn(
                *const c_char,
                *const c_char,
                *const addrinfo,
                *mut *mut addrinfo,
            ) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(node, service, hints, res) }
}

/// `nanosleep(2)`. A denied sleep returns at once.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nanosleep(req: *const timespec, rem: *mut timespec) -> c_int {
    if !allowed("nanosleep", String::new) {
        return 0;
    }
    let real = real!(c"nanosleep" as unsafe extern "C" fn(*const timespec, *mut timespec) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(req, rem) }
}

/// `clock_nanosleep(2)`. A denied sleep returns at once.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_nanosleep(
    clock: clockid_t,
    flags: c_int,
    req: *const timespec,
    rem: *mut timespec,
) -> c_int {
    if !allowed("nanosleep", String::new) {
        return 0;
    }
    let real = real!(
        c"clock_nanosleep"
            as unsafe extern "C" fn(clockid_t, c_int, *const timespec, *mut timespec) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(clock, flags, req, rem) }
}

/// Whether a path call may go to libc. With `at = Some((dir, flags))`, a
/// call on the empty path with `AT_EMPTY_PATH` acts on the fd `dir`, as
/// `File::metadata` does, and is checked like I/O on that fd.
fn path_allowed(call: &'static str, path: *const c_char, at: Option<(c_int, c_int)>) -> bool {
    if let Some((dir, flags)) = at
        && flags & libc::AT_EMPTY_PATH != 0
        // SAFETY: libc's callers pass a NUL-terminated string or null.
        && (path.is_null() || unsafe { *path } == 0)
    {
        return fds::io_allowed(call, dir);
    }
    allowed(call, || text(path))
}

/// Defines a path-based libc function whose calls inside a simulation are
/// escapes named `$call`, reporting the path argument `$path`.
macro_rules! path_call {
    ($(#[$doc:meta])* $call:literal, $symbol:literal, fn $name:ident($($arg:ident: $ty:ty),*) -> c_int, path = $path:ident, at = $at:expr) => {
        $(#[$doc])*
        ///
        /// # Safety
        ///
        /// As for libc's function.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($arg: $ty),*) -> c_int {
            if !path_allowed($call, $path, $at) {
                return deny();
            }
            let real = real!($symbol as unsafe extern "C" fn($($ty),*) -> c_int);
            // SAFETY: forwarded unchanged.
            unsafe { real($($arg),*) }
        }
    };
}

path_call!(
    /// `stat(2)`.
    "stat", c"stat", fn stat(path: *const c_char, buf: *mut libc::stat) -> c_int, path = path,
    at = None
);
path_call!(
    /// `stat64(2)`.
    "stat", c"stat64", fn stat64(path: *const c_char, buf: *mut libc::stat64) -> c_int, path = path,
    at = None
);
path_call!(
    /// `lstat(2)`.
    "stat", c"lstat", fn lstat(path: *const c_char, buf: *mut libc::stat) -> c_int, path = path,
    at = None
);
path_call!(
    /// `lstat64(2)`.
    "stat", c"lstat64", fn lstat64(path: *const c_char, buf: *mut libc::stat64) -> c_int, path = path,
    at = None
);
path_call!(
    /// `fstatat(2)`.
    "stat", c"fstatat",
    fn fstatat(dir: c_int, path: *const c_char, buf: *mut libc::stat, flags: c_int) -> c_int,
    path = path,
    at = Some((dir, flags))
);
path_call!(
    /// `fstatat64(2)`.
    "stat", c"fstatat64",
    fn fstatat64(dir: c_int, path: *const c_char, buf: *mut libc::stat64, flags: c_int) -> c_int,
    path = path,
    at = Some((dir, flags))
);
path_call!(
    /// `statx(2)`, which `std::fs::metadata` uses on Linux.
    "stat", c"statx",
    fn statx(
        dir: c_int,
        path: *const c_char,
        flags: c_int,
        mask: libc::c_uint,
        buf: *mut libc::statx
    ) -> c_int,
    path = path,
    at = Some((dir, flags))
);
path_call!(
    /// `statvfs(3)`, as `fs2::available_space` and `nix` call it. A path
    /// names the real file system; `fstatvfs` on a simulated file answers
    /// from its disk.
    "statfs", c"statvfs", fn statvfs(path: *const c_char, buf: *mut libc::statvfs) -> c_int,
    path = path,
    at = None
);
path_call!(
    /// `statvfs64(3)`.
    "statfs", c"statvfs64",
    fn statvfs64(path: *const c_char, buf: *mut libc::statvfs64) -> c_int,
    path = path,
    at = None
);
path_call!(
    /// `statfs(2)`.
    "statfs", c"statfs", fn statfs(path: *const c_char, buf: *mut libc::statfs) -> c_int,
    path = path,
    at = None
);
path_call!(
    /// `statfs64(2)`.
    "statfs", c"statfs64", fn statfs64(path: *const c_char, buf: *mut libc::statfs64) -> c_int,
    path = path,
    at = None
);
path_call!(
    /// `mkdir(2)`.
    "mkdir", c"mkdir", fn mkdir(path: *const c_char, mode: mode_t) -> c_int, path = path,
    at = None
);
path_call!(
    /// `mkdirat(2)`.
    "mkdir", c"mkdirat", fn mkdirat(dir: c_int, path: *const c_char, mode: mode_t) -> c_int,
    path = path,
    at = None
);
path_call!(
    /// `unlink(2)`.
    "unlink", c"unlink", fn unlink(path: *const c_char) -> c_int, path = path,
    at = None
);
path_call!(
    /// `unlinkat(2)`.
    "unlink", c"unlinkat", fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int,
    path = path,
    at = None
);
path_call!(
    /// `rename(2)`.
    "rename", c"rename", fn rename(from: *const c_char, to: *const c_char) -> c_int, path = from,
    at = None
);
path_call!(
    /// `renameat(2)`.
    "rename", c"renameat",
    fn renameat(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char) -> c_int,
    path = from,
    at = None
);

/// `fdopen(3)`. On a simulated socket it is an escape: glibc's stdio checks
/// the fd's mode and reads and writes through calls of its own that no hook
/// sees, so a stream would act on the placeholder, not on the socket.
/// Denied, it fails with `EPERM`; let through, it is libc's.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fdopen(fd: c_int, mode: *const c_char) -> *mut FILE {
    let socket = fds::simulated_socket(fd, |_, _| Ok(())).is_some_and(|r| r.is_ok());
    if socket && !allowed("fdopen", || format!("fd {fd}, mode {}", text(mode))) {
        set_errno(libc::EPERM);
        return std::ptr::null_mut();
    }
    let real = real!(c"fdopen" as unsafe extern "C" fn(c_int, *const c_char) -> *mut FILE);
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, mode) }
}
