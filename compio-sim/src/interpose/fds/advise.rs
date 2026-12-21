//! `posix_fadvise` on a simulated file.

use libc::{c_int, off_t, off64_t};

use crate::interpose::real;

/// Answers `posix_fadvise` on a file of the simulation: it changes nothing,
/// and the disk counts and traces it. `None` for any other fd, or outside a
/// simulation.
fn simulated_advise(fd: c_int, offset: i64, len: i64, advice: c_int) -> Option<c_int> {
    if crate::interpose::is_internal() || std::thread::panicking() {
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
