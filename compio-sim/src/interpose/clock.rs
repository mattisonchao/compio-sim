//! Virtual time for `clock_gettime`, `gettimeofday` and `time`.
//!
//! Inside a simulation the monotonic clocks read a fixed base plus the
//! virtual time elapsed, the same instant compio's clock hook returns, so
//! `std::time::Instant::now()` and `compio::time::Instant::now()` agree. The
//! wall clocks read the simulation's epoch plus the virtual time elapsed.
//! CPU-time clocks are left alone.

use std::cell::Cell;
use std::time::Duration;

use libc::{c_int, clockid_t, time_t, timespec, timeval};

use crate::context;
use crate::interpose::{real, set_errno};

/// What the monotonic clocks read when a simulation starts: one day, as on
/// a machine booted a day ago, so code that subtracts a few hours from
/// `Instant::now()` does not underflow.
pub(crate) const MONOTONIC_BASE: Duration = Duration::from_secs(24 * 60 * 60);

thread_local! {
    // Set while the virtual clock takes its origin: the monotonic clocks then
    // read `MONOTONIC_BASE` exactly.
    static ORIGIN: Cell<bool> = const { Cell::new(false) };
    // Counts calls while the start-up self-test runs.
    static PROBE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// An `Instant` that reads [`MONOTONIC_BASE`], for the virtual clock's origin.
#[allow(
    clippy::disallowed_methods,
    reason = "reads the interposed monotonic clock on purpose"
)]
pub(crate) fn origin() -> std::time::Instant {
    ORIGIN.with(|origin| origin.set(true));
    let now = std::time::Instant::now();
    ORIGIN.with(|origin| origin.set(false));
    now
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

enum Kind {
    Monotonic,
    Wall,
}

fn kind(clock: clockid_t) -> Option<Kind> {
    match clock {
        libc::CLOCK_MONOTONIC
        | libc::CLOCK_MONOTONIC_RAW
        | libc::CLOCK_MONOTONIC_COARSE
        | libc::CLOCK_BOOTTIME
        | libc::CLOCK_BOOTTIME_ALARM => Some(Kind::Monotonic),
        libc::CLOCK_REALTIME
        | libc::CLOCK_REALTIME_COARSE
        | libc::CLOCK_REALTIME_ALARM
        | libc::CLOCK_TAI => Some(Kind::Wall),
        _ => None,
    }
}

/// A virtual reading of a clock.
struct Reading {
    now: Duration,
    // The read went past the clock-spin limit: it fails, and so does the
    // run. `now` is still the time, for code that ignores the failure.
    failed: bool,
}

/// The virtual reading of `clock`, or `None` to ask the real clock.
fn virtual_time(clock: clockid_t) -> Option<Reading> {
    let _ = PROBE.try_with(|probe| probe.set(probe.get().map(|n| n + 1)));
    let kind = kind(clock)?;
    if matches!(kind, Kind::Monotonic) && ORIGIN.try_with(Cell::get).unwrap_or(false) {
        return Some(Reading {
            now: MONOTONIC_BASE,
            failed: false,
        });
    }
    let shared = context::current()?;
    // Counts the read: a busy-wait on the clock moves time from here.
    let failed = shared.read_clock().is_err();
    let elapsed = shared.clock.elapsed();
    let now = match kind {
        Kind::Monotonic => MONOTONIC_BASE + elapsed,
        Kind::Wall => {
            let wall = shared.wall_epoch() + elapsed;
            match crate::time::active_skew(&shared) {
                skew @ 0.. => wall + Duration::from_nanos(skew.unsigned_abs()),
                skew => wall.saturating_sub(Duration::from_nanos(skew.unsigned_abs())),
            }
        }
    };
    Some(Reading { now, failed })
}

/// The return value of a clock read: 0, or -1 with `EINVAL` for a read past
/// the clock-spin limit, which makes `Instant::now()` panic out of the loop.
fn status(failed: bool) -> c_int {
    if failed {
        set_errno(libc::EINVAL);
        -1
    } else {
        0
    }
}

/// `clock_gettime(2)`.
///
/// # Safety
///
/// `tp` must be valid for a write, as for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_gettime(clock: clockid_t, tp: *mut timespec) -> c_int {
    match virtual_time(clock) {
        Some(Reading { now, failed }) if !tp.is_null() => {
            // SAFETY: the caller passes a writable `timespec`.
            unsafe {
                (*tp).tv_sec = now.as_secs() as time_t;
                (*tp).tv_nsec = now.subsec_nanos().into();
            }
            status(failed)
        }
        _ => {
            let real =
                real!(c"clock_gettime" as unsafe extern "C" fn(clockid_t, *mut timespec) -> c_int);
            // SAFETY: forwarded unchanged.
            unsafe { real(clock, tp) }
        }
    }
}

/// `gettimeofday(2)`.
///
/// # Safety
///
/// `tv` must be null or valid for a write, as for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gettimeofday(tv: *mut timeval, tz: *mut libc::c_void) -> c_int {
    match virtual_time(libc::CLOCK_REALTIME) {
        Some(Reading { now, failed }) => {
            if !tv.is_null() {
                // SAFETY: the caller passes a writable `timeval`.
                unsafe {
                    (*tv).tv_sec = now.as_secs() as time_t;
                    (*tv).tv_usec = now.subsec_micros().into();
                }
            }
            status(failed)
        }
        None => {
            let real = real!(
                c"gettimeofday" as unsafe extern "C" fn(*mut timeval, *mut libc::c_void) -> c_int
            );
            // SAFETY: forwarded unchanged.
            unsafe { real(tv, tz) }
        }
    }
}

/// `time(2)`.
///
/// # Safety
///
/// `out` must be null or valid for a write, as for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn time(out: *mut time_t) -> time_t {
    match virtual_time(libc::CLOCK_REALTIME) {
        Some(Reading { failed: true, .. }) => {
            set_errno(libc::EINVAL);
            -1
        }
        Some(Reading { now, .. }) => {
            let secs = now.as_secs() as time_t;
            if !out.is_null() {
                // SAFETY: the caller passes a writable `time_t`.
                unsafe { *out = secs };
            }
            secs
        }
        None => {
            let real = real!(c"time" as unsafe extern "C" fn(*mut time_t) -> time_t);
            // SAFETY: forwarded unchanged.
            unsafe { real(out) }
        }
    }
}
