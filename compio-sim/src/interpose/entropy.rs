//! Seeded bytes for `getrandom`, `getentropy` and `syscall(SYS_getrandom)`.
//!
//! The standard library's `RandomState`, the `getrandom` crate (and through
//! it `rand`), aws-lc and ring all ask the OS for randomness through one of
//! these. Inside a simulation they get bytes from its entropy stream, and
//! each request is recorded in the trace.

use std::cell::Cell;

use libc::{c_int, c_long, c_uint, c_void, size_t, ssize_t};

use crate::{
    context,
    interpose::{real, set_errno},
};

thread_local! {
    // Counts calls while the start-up self-test runs.
    static PROBE: Cell<Option<usize>> = const { Cell::new(None) };
}

pub(super) struct Probe;

impl Probe {
    pub(super) fn start() -> Self {
        PROBE.with(|probe| probe.set(Some(0)));
        Self
    }

    pub(super) fn calls() -> usize {
        PROBE.with(Cell::get).unwrap_or(0)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        PROBE.with(|probe| probe.set(None));
    }
}

/// Fills `len` bytes at `buf` from the running simulation. Returns `false`
/// when no simulation runs on this thread.
fn fill(buf: *mut c_void, len: usize) -> bool {
    let _ = PROBE.try_with(|probe| probe.set(probe.get().map(|n| n + 1)));
    let Some(shared) = context::current() else {
        return false;
    };
    if len > 0 {
        // SAFETY: the caller passes `len` writable bytes at `buf`.
        let buf = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), len) };
        shared.fill_entropy(buf);
    }
    true
}

/// `getrandom(2)`. Inside a simulation it never blocks and always fills the
/// whole buffer.
///
/// # Safety
///
/// `buf` must be valid for `len` bytes of writes, as for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getrandom(buf: *mut c_void, len: size_t, flags: c_uint) -> ssize_t {
    // `isize::MAX` caps any real buffer, so the cast cannot wrap.
    if fill(buf, len) {
        return len as ssize_t;
    }
    let real = real!(c"getrandom" as unsafe extern "C" fn(*mut c_void, size_t, c_uint) -> ssize_t);
    // SAFETY: forwarded unchanged.
    unsafe { real(buf, len, flags) }
}

/// `getentropy(3)`.
///
/// # Safety
///
/// `buf` must be valid for `len` bytes of writes, as for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getentropy(buf: *mut c_void, len: size_t) -> c_int {
    if len > 256 {
        set_errno(libc::EIO);
        return -1;
    }
    if fill(buf, len) {
        return 0;
    }
    let real = real!(c"getentropy" as unsafe extern "C" fn(*mut c_void, size_t) -> c_int);
    // SAFETY: forwarded unchanged.
    unsafe { real(buf, len) }
}

/// `syscall(2)`, for `SYS_getrandom` issued through it, as aws-lc and older
/// versions of the `getrandom` crate do. Every other call goes straight to
/// libc.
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
    if number == libc::SYS_getrandom && fill(a1 as *mut c_void, a2 as usize) {
        return a2;
    }
    let real = real!(c"syscall" as unsafe extern "C" fn(c_long, ...) -> c_long);
    // SAFETY: forwarded unchanged; the kernel reads only the arguments the
    // call has.
    unsafe { real(number, a1, a2, a3, a4, a5, a6) }
}
