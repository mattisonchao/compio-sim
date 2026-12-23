//! `syscall(2)`: the calls that crates make by number instead of through a
//! libc wrapper.
//!
//! - `SYS_getrandom`, as aws-lc and older versions of the `getrandom` crate
//!   issue it, gets bytes from the simulation's entropy stream (see
//!   [`entropy`]).
//! - `SYS_io_uring_setup` would make a real io_uring, as the `io-uring` crate
//!   does for a copy of compio that is not the simulated one. Inside a
//!   simulation it is an escape named `io_uring_setup`. A ring made inside
//!   when that escape is let through is recorded like any real fd made
//!   inside, and `SYS_io_uring_enter` and `SYS_io_uring_register` on it are
//!   escapes of their own (`io_uring_enter`, `io_uring_register`).
//! - `SYS_close` and `SYS_close_range` close fds as `close` and
//!   `close_range` do (see [`close`]).
//!
//! Every other call goes straight to libc.

use libc::{c_int, c_long, c_void};

use crate::interpose::escape::{Verdict, check, deny};
use crate::interpose::{close, entropy, fds, real};

/// What happens to a call by number before it reaches libc.
enum Route {
    /// Answered here, with this result.
    Done(c_long),
    /// Forwarded; a new fd it returns is recorded with this verdict.
    Forward(Option<Verdict>),
}

fn route(number: c_long, a1: c_long, a2: c_long) -> Route {
    match number {
        libc::SYS_getrandom if entropy::fill(a1 as *mut c_void, a2 as usize) => Route::Done(a2),
        libc::SYS_io_uring_setup => match check("io_uring_setup", || format!("{a1} entries")) {
            Verdict::Deny => Route::Done(c_long::from(deny())),
            verdict => Route::Forward(Some(verdict)),
        },
        libc::SYS_io_uring_enter | libc::SYS_io_uring_register => {
            let call = if number == libc::SYS_io_uring_enter {
                "io_uring_enter"
            } else {
                "io_uring_register"
            };
            // The first argument is the ring's fd.
            match c_int::try_from(a1) {
                Ok(ring) if !fds::io_allowed(call, ring) => Route::Done(c_long::from(deny())),
                _ => Route::Forward(None),
            }
        }
        _ => Route::Forward(None),
    }
}

/// `syscall(2)`; see the module docs.
///
/// libc declares `syscall` variadic. On the Linux targets compio-sim
/// supports (x86-64 and AArch64), variadic integer arguments are passed in
/// the same registers as fixed ones, so six fixed `long`s receive them, and
/// forwarding passes all six on, as libc's own implementation does.
///
/// # Safety
///
/// As for libc's function.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn syscall(
    number: c_long,
    a1: c_long,
    a2: c_long,
    a3: c_long,
    a4: c_long,
    a5: c_long,
    a6: c_long,
) -> c_long {
    let real = real!(c"syscall" as unsafe extern "C" fn(c_long, ...) -> c_long);
    // SAFETY: forwarded unchanged; the kernel reads only the arguments the
    // call has.
    let forward = || unsafe { real(number, a1, a2, a3, a4, a5, a6) };
    if close::is_close(number) {
        return close::by_number(number, [a1, a2, a3], forward);
    }
    let verdict = match route(number, a1, a2) {
        Route::Done(result) => return result,
        Route::Forward(verdict) => verdict,
    };
    let result = forward();
    if let Some(verdict) = verdict
        && let Ok(fd) = c_int::try_from(result)
    {
        fds::created(verdict, fd);
    }
    result
}
