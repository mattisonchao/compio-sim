//! File locks on any fd: `flock`, and the lock commands of `fcntl`.

use libc::{c_int, c_ulong};

use crate::interpose::escape::{Verdict, check, deny};
use crate::interpose::{real, set_errno};

/// `flock(2)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn flock(fd: c_int, op: c_int) -> c_int {
    // A lock on a simulated socket reaches nothing outside: Linux takes it,
    // and only one open socket holds it, so it always succeeds.
    if on_simulated(fd, |world, h| world.is_socket(h)) == Some(true) {
        if !matches!(
            op & !libc::LOCK_NB,
            libc::LOCK_SH | libc::LOCK_EX | libc::LOCK_UN
        ) {
            set_errno(libc::EINVAL);
            return -1;
        }
        return 0;
    }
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
/// socket; see [`dup`](crate::interpose::dup).
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fcntl(fd: c_int, cmd: c_int, arg: c_ulong) -> c_int {
    if is_lock(cmd) && check("lock", || format!("fcntl on fd {fd}")) == Verdict::Deny {
        return deny();
    }
    if let Some(result) = simulated_setfl(fd, cmd, arg) {
        return result;
    }
    let real = real!(c"fcntl" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(fd, cmd, arg) };
    if crate::interpose::dup::is_dup(cmd) {
        crate::interpose::dup::duplicated(fd, result);
    }
    simulated_status(fd, cmd, result)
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
    if let Some(result) = simulated_setfl(fd, cmd, arg) {
        return result;
    }
    let real = real!(c"fcntl64" as unsafe extern "C" fn(c_int, c_int, ...) -> c_int);
    // SAFETY: forwarded unchanged.
    let result = unsafe { real(fd, cmd, arg) };
    if crate::interpose::dup::is_dup(cmd) {
        crate::interpose::dup::duplicated(fd, result);
    }
    simulated_status(fd, cmd, result)
}

/// What `fcntl(cmd)` on `fd` returns, given `result` from libc. A
/// simulated socket's or file's fd is a placeholder pipe: its status flags
/// (`F_GETFL`) come from the world, as Linux would report them.
fn simulated_status(fd: c_int, cmd: c_int, result: c_int) -> c_int {
    if cmd == libc::F_GETFL
        && result >= 0
        && let Some(Some(flags)) = on_simulated(fd, |world, h| world.status_flags(h, result))
    {
        return flags;
    }
    result
}

/// `f` with the world and handle of `fd`, a simulated socket's or file's
/// placeholder; `None` for any other fd, or outside a simulation.
fn on_simulated<T>(
    fd: c_int,
    f: impl FnOnce(&crate::world::World, compio::driver::sim::SimHandle) -> T,
) -> Option<T> {
    if crate::interpose::is_internal() || std::thread::panicking() {
        return None;
    }
    // Never unwind into C: a call made while the thread is torn down goes
    // to libc instead.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let world = crate::context::current()?.try_world()?;
        let handle = compio::driver::sim::handle_of(fd).ok()?;
        Some(f(&world, handle))
    }))
    .ok()
    .flatten()
}

/// `fcntl(F_SETFL, arg)` on a simulated file's fd changes the open file's
/// status flags in the world, not its placeholder pipe's; `None` for any
/// other call or fd.
fn simulated_setfl(fd: c_int, cmd: c_int, arg: c_ulong) -> Option<c_int> {
    if cmd != libc::F_SETFL {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, reason = "F_SETFL takes an int")]
    let flags = arg as c_int;
    on_simulated(fd, |world, h| world.set_status_flags(h, flags)).flatten()
}
