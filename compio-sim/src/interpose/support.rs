//! The plumbing the hooks share: finding the real libc functions, marking
//! compio-sim's own calls, setting errno, and the self-test that checks the
//! hooks are in place.

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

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

// Marks a function libc lacks in a lookup slot: any address that is no
// function.
const MISSING: *mut c_void = std::ptr::dangling_mut::<u8>().cast();

/// Finds the real libc function `name` once and caches it in `slot`, as
/// [`lookup`] does; `None` if libc has none, as older glibc and musl lack
/// some.
pub(crate) fn lookup_optional(slot: &AtomicPtr<c_void>, name: &CStr) -> Option<*mut c_void> {
    let mut found = slot.load(Ordering::Acquire);
    if found.is_null() {
        // SAFETY: as in `lookup`.
        found = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
        if found.is_null() {
            found = MISSING;
        }
        slot.store(found, Ordering::Release);
    }
    (found != MISSING).then_some(found)
}

/// Looks up the real libc function `$name` with the C signature `$ty`, as
/// [`real!`] does; `None` if libc has none.
macro_rules! real_optional {
    ($name:literal as $ty:ty) => {{
        static SLOT: ::std::sync::atomic::AtomicPtr<::std::ffi::c_void> =
            ::std::sync::atomic::AtomicPtr::new(::std::ptr::null_mut());
        $crate::interpose::lookup_optional(&SLOT, $name).map(|found| {
            // SAFETY: `$ty` is the C signature of the libc function `$name`.
            unsafe { ::std::mem::transmute::<*mut ::std::ffi::c_void, $ty>(found) }
        })
    }};
}
pub(crate) use real_optional;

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

/// The calling thread's `errno`.
pub(crate) fn errno() -> libc::c_int {
    // SAFETY: `__errno_location` returns this thread's errno.
    unsafe { *libc::__errno_location() }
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
    // A simulation built in a forked child is the child's own: the hooks
    // work there again.
    FORKED.store(false, Ordering::Relaxed);
    let result = RESULT.get_or_init(|| {
        watch_forks();
        internal(probe)
    });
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
///
/// On x86_64, aws-lc also mixes the CPU's `RDRAND` instruction into its
/// draws. No hook can answer an instruction, so a run that uses aws-lc there
/// may not replay; that gets a warning, as the code may never draw.
fn probe_aws_lc() -> Result<(), String> {
    const JITTER: &[u8] = b"_jent_entropy_collector_alloc";
    let exe = std::path::Path::new("/proc/self/exe");
    if let Ok(Some(true)) = elf::symbols_contain(exe, JITTER) {
        return Err(
            "aws-lc in this binary seeds itself from CPU timing jitter, which no simulation \
             can replay. Build it to seed from `getrandom` instead: set \
             AWS_LC_SYS_NO_JITTER_ENTROPY=1, for example under `[env]` in \
             `.cargo/config.toml`, and rebuild."
                .to_owned(),
        );
    }
    // Otherwise aws-lc is not linked, built without jitter, or the binary is
    // stripped.
    if cpu_has_rdrand() && matches!(elf::symbols_contain(exe, b"aws_lc_"), Ok(Some(true))) {
        eprintln!(
            "compio-sim: warning: this binary links aws-lc, which on this x86_64 CPU mixes \
             the RDRAND instruction into its random draws. A simulation can't seed an \
             instruction, so code that draws through aws-lc (rustls or quinn with the \
             aws-lc-rs provider, rcgen's aws-lc backend) won't replay. Use ring, which \
             draws through `getrandom`, for crypto in simulations."
        );
    }
    Ok(())
}

/// Whether the CPU has the `RDRAND` instruction.
fn cpu_has_rdrand() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("rdrand");
    #[cfg(not(target_arch = "x86_64"))]
    false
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

// Set in a child that this process forks once a simulation was built.
static FORKED: AtomicBool = AtomicBool::new(false);

extern "C" fn mark_forked() {
    FORKED.store(true, Ordering::Relaxed);
}

/// Has every child this process forks from now on mark itself, for
/// [`in_forked_child`].
fn watch_forks() {
    // SAFETY: registers a child handler that only stores to an atomic.
    unsafe { libc::pthread_atfork(None, None, Some(mark_forked)) };
}

/// Whether this process is a child forked from one that ran a simulation.
///
/// Such a child runs only until it execs or exits, often only to close fds
/// first, and only the thread that forked lives on in it: a lock another
/// thread held at the fork stays held there for good. The hooks take no lock
/// and allocate nothing there, and only forward to libc, until the child
/// builds a simulation of its own.
pub(crate) fn in_forked_child() -> bool {
    FORKED.load(Ordering::Relaxed)
}
