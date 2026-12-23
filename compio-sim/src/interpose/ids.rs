//! `getuid`, `geteuid`, `getgid` and `getegid`: inside a simulation, the
//! user and group that own the simulated disks' files, so a program that
//! checks a file's owner against its own ids finds them equal, as on Linux,
//! whatever user runs the test. `umask` is each simulated process's own.

use libc::{gid_t, uid_t};

use crate::context;
use crate::interpose::real;
use crate::world::fs::{GID, UID};

/// `getuid(2)`.
///
/// # Safety
///
/// As for libc's function, which takes nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getuid() -> uid_t {
    if context::is_simulation() {
        return UID;
    }
    let real = real!(c"getuid" as unsafe extern "C" fn() -> uid_t);
    // SAFETY: forwarded unchanged.
    unsafe { real() }
}

/// `geteuid(2)`.
///
/// # Safety
///
/// As for libc's function, which takes nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn geteuid() -> uid_t {
    if context::is_simulation() {
        return UID;
    }
    let real = real!(c"geteuid" as unsafe extern "C" fn() -> uid_t);
    // SAFETY: forwarded unchanged.
    unsafe { real() }
}

/// `getgid(2)`.
///
/// # Safety
///
/// As for libc's function, which takes nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getgid() -> gid_t {
    if context::is_simulation() {
        return GID;
    }
    let real = real!(c"getgid" as unsafe extern "C" fn() -> gid_t);
    // SAFETY: forwarded unchanged.
    unsafe { real() }
}

/// `getegid(2)`.
///
/// # Safety
///
/// As for libc's function, which takes nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getegid() -> gid_t {
    if context::is_simulation() {
        return GID;
    }
    let real = real!(c"getegid" as unsafe extern "C" fn() -> gid_t);
    // SAFETY: forwarded unchanged.
    unsafe { real() }
}

/// `umask(2)`. Inside a simulation the mask is the calling simulated
/// process's own, 022 when it starts, and the simulated disks apply it to
/// the files, directories and socket names it creates; the real process's
/// mask is left alone.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umask(mask: libc::mode_t) -> libc::mode_t {
    if let Some(old) = simulated_umask(mask) {
        return old;
    }
    let real = real!(c"umask" as unsafe extern "C" fn(libc::mode_t) -> libc::mode_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(mask) }
}

/// The calling simulated process's previous mask, after setting `mask`;
/// `None` outside a simulation.
#[allow(
    clippy::disallowed_methods,
    reason = "libc hooks run on any thread and must not unwind into C"
)]
fn simulated_umask(mask: libc::mode_t) -> Option<libc::mode_t> {
    if crate::interpose::is_internal() || std::thread::panicking() {
        return None;
    }
    // Never unwind into C.
    std::panic::catch_unwind(|| {
        let world = context::current()?.try_world()?;
        Some(world.set_umask(mask))
    })
    .ok()
    .flatten()
}
