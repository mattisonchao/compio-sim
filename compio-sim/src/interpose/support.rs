//! The plumbing the hooks share: finding the real libc functions, marking
//! compio-sim's own calls, setting errno, and the self-test that checks the
//! hooks are in place.

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};

use super::{clock, elf, entropy};

/// Finds the real libc function `name` once and caches it in `slot`.
///
/// Aborts the process if libc has no such function: there is nothing
/// sensible to return from an interposed call then.
pub(crate) fn lookup(slot: &AtomicPtr<c_void>, name: &CStr) -> *mut c_void {
    let cached = slot.load(Ordering::Acquire);
    if !cached.is_null() {
        return cached;
    }
    // SAFETY: `name` is a C string; `RTLD_NEXT` finds the definition after
    // this binary's, which is libc's.
    let found = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    if found.is_null() {
        let message = b"compio-sim: libc has no function to forward an interposed call to\n";
        // SAFETY: writes a static buffer to stderr, then aborts.
        unsafe {
            libc::write(2, message.as_ptr().cast(), message.len());
            libc::abort();
        }
    }
    slot.store(found, Ordering::Release);
    found
}

/// Looks up the real libc function `$name` with the C signature `$ty`.
macro_rules! real {
    ($name:literal as $ty:ty) => {{
        static SLOT: ::std::sync::atomic::AtomicPtr<::std::ffi::c_void> =
            ::std::sync::atomic::AtomicPtr::new(::std::ptr::null_mut());
        let found = $crate::interpose::lookup(&SLOT, $name);
        // SAFETY: `$ty` is the C signature of the libc function `$name`.
        unsafe { ::std::mem::transmute::<*mut ::std::ffi::c_void, $ty>(found) }
    }};
}
pub(crate) use real;

thread_local! {
    // Set while compio-sim itself calls interposed functions on purpose, so
    // that they forward to libc and are never reported as escapes.
    static INTERNAL: Cell<bool> = const { Cell::new(false) };
}

/// Whether compio-sim is calling libc on purpose on this thread.
pub(crate) fn is_internal() -> bool {
    INTERNAL.try_with(Cell::get).unwrap_or(true)
}

/// Runs `f` with the interposed functions forwarding straight to libc.
pub(crate) fn internal<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            INTERNAL.with(|internal| internal.set(self.0));
        }
    }
    let _reset = Reset(INTERNAL.with(|internal| internal.replace(true)));
    f()
}

/// Sets `errno` for the calling thread.
pub(crate) fn set_errno(value: libc::c_int) {
    // SAFETY: `__errno_location` returns this thread's errno.
    unsafe { *libc::__errno_location() = value };
}

/// Checks once per process that the standard library's clock and random
/// source really reach the functions here.
///
/// The toolchain could stop calling through libc (for example by issuing
/// the system call itself); a simulation would then quietly read the real
/// clock again. This fails loudly instead.
///
/// # Panics
///
/// Panics if interposition is not active.
pub(crate) fn self_test() {
    use std::sync::OnceLock;

    static RESULT: OnceLock<Result<(), String>> = OnceLock::new();
    let result = RESULT.get_or_init(|| internal(probe));
    if let Err(message) = result {
        panic!("compio-sim: {message}");
    }
}

fn probe() -> Result<(), String> {
    probe_interposition().map_err(|e| format!("libc interposition is not active: {e}"))?;
    probe_aws_lc()
}

/// aws-lc built with CPU jitter entropy seeds its generators from timing,
/// which no simulation can replay, so any run that uses TLS would differ from
/// its replay. Such a build has the jitter collector in its symbol table.
fn probe_aws_lc() -> Result<(), String> {
    const JITTER: &[u8] = b"_jent_entropy_collector_alloc";
    match elf::symbols_contain(std::path::Path::new("/proc/self/exe"), JITTER) {
        Ok(Some(true)) => Err(
            "aws-lc in this binary seeds itself from CPU timing jitter, which no simulation \
             can replay. Build it to seed from `getrandom` instead: set \
             AWS_LC_SYS_NO_JITTER_ENTROPY=1, for example under `[env]` in \
             `.cargo/config.toml`, and rebuild."
                .to_owned(),
        ),
        // Not linked, built without jitter, or the binary is stripped.
        _ => Ok(()),
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "checks that the real clocks and the OS random source reach the hooks"
)]
fn probe_interposition() -> Result<(), String> {
    use std::hash::RandomState;
    use std::thread;
    use std::time::{Instant, SystemTime};

    // `RandomState` asks for keys once per thread, so probe on a new one.
    let entropy = thread::spawn(|| {
        let _probe = entropy::Probe::start();
        let _ = RandomState::new();
        entropy::Probe::calls()
    })
    .join()
    .map_err(|_| "the probe thread panicked".to_owned())?;
    if entropy == 0 {
        return Err("`RandomState::new` did not call `getrandom`".to_owned());
    }
    let _probe = clock::Probe::start();
    let _ = Instant::now();
    let _ = SystemTime::now();
    let calls = clock::Probe::calls();
    if calls < 2 {
        return Err(format!(
            "`Instant::now` and `SystemTime::now` made {calls} of 2 `clock_gettime` calls"
        ));
    }
    Ok(())
}
