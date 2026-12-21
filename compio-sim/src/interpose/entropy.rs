//! Seeded bytes for `getrandom`, `getentropy` and `syscall(SYS_getrandom)`
//! (the last through [`super::syscall`]).
//!
//! The standard library's `RandomState`, the `getrandom` crate (and through
//! it `rand`), aws-lc and ring all ask the OS for randomness through one of
//! these. Inside a simulation they get bytes from its entropy stream, and
//! each request is recorded in the trace.

use std::cell::{Cell, RefCell};

use libc::{c_int, c_uint, c_void, size_t, ssize_t};

use crate::context;
use crate::interpose::{real, set_errno};
use crate::rand::Rng;

thread_local! {
    // Counts calls while the start-up self-test runs.
    static PROBE: Cell<Option<usize>> = const { Cell::new(None) };
    // The entropy that makes the thread's hash keys before a simulation
    // exists; see `make_hash_keys`.
    static SEEDING: RefCell<Option<Rng>> = const { RefCell::new(None) };
    // The seed this thread's hash keys were made from, if `make_hash_keys`
    // made them.
    static KEYS_SEED: Cell<Option<u64>> = const { Cell::new(None) };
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
pub(super) fn fill(buf: *mut c_void, len: usize) -> bool {
    let _ = PROBE.try_with(|probe| probe.set(probe.get().map(|n| n + 1)));
    let Some(shared) = context::current() else {
        return fill_seeding(buf, len);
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

/// Whether this thread's `std` hash-map keys were made before now.
///
/// `RandomState` asks the OS for keys the first time a thread makes one,
/// and derives later keys from them. Making one here and watching for that
/// request tells whether they already existed. Call it inside a simulation
/// being built, so that keys made here come from the seed.
pub(crate) fn hash_keys_were_made() -> bool {
    let _probe = Probe::start();
    let _ = std::hash::RandomState::new();
    Probe::calls() == 0
}

/// Fills `len` bytes at `buf` from the entropy `make_hash_keys` set up.
/// Returns `false` when it set up none.
fn fill_seeding(buf: *mut c_void, len: usize) -> bool {
    SEEDING
        .try_with(|seeding| {
            let mut seeding = seeding.try_borrow_mut().ok()?;
            let rng = seeding.as_mut()?;
            if len == 0 {
                return Some(());
            }
            // SAFETY: the caller passes `len` writable bytes at `buf`.
            let buf = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), len) };
            for chunk in buf.chunks_mut(8) {
                let bytes = rng.next_u64().to_le_bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
            Some(())
        })
        .ok()
        .flatten()
        .is_some()
}

/// Makes this thread's `std` hash-map keys from `seed` if it has none yet,
/// before the simulation of `seed` exists.
///
/// The runner calls it on each seed's fresh thread before the test
/// configures its builder, as that code may make a hash map. The keys come
/// from the entropy the simulation hands out while it is built, so they are
/// the ones [`Builder::build`](crate::Builder::build) would have made.
pub(crate) fn make_hash_keys(seed: u64) {
    SEEDING.with(|seeding| *seeding.borrow_mut() = Some(context::setup_entropy(seed)));
    let probe = Probe::start();
    let _ = std::hash::RandomState::new();
    if Probe::calls() > 0 {
        KEYS_SEED.with(|keys| keys.set(Some(seed)));
    }
    drop(probe);
    SEEDING.with(|seeding| *seeding.borrow_mut() = None);
}

/// Whether `make_hash_keys` made this thread's hash keys from `seed`.
pub(crate) fn hash_keys_are_from(seed: u64) -> bool {
    KEYS_SEED.with(Cell::get) == Some(seed)
}
