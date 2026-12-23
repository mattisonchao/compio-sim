//! `getuid`, `geteuid`, `getgid` and `getegid`: inside a simulation, the
//! user and group that own the simulated disks' files, so a program that
//! checks a file's owner against its own ids finds them equal, as on Linux,
//! whatever user runs the test.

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
