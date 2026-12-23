//! `gethostname` and `uname`'s node name: inside a simulation, the name of
//! the machine the calling process runs on ([`crate::machine::add`]), or
//! `localhost` for the code outside any process, so that every simulated
//! machine has a name of its own and a run does not see the real host's.

use libc::{c_char, c_int, size_t, utsname};

use crate::context;
use crate::interpose::{real, set_errno};

/// The host name the calling thread sees, if it runs a simulation.
fn simulated() -> Option<String> {
    let shared = context::current()?;
    let Some(process) = shared.active() else {
        return Some("localhost".to_owned());
    };
    let cluster = shared.cluster.try_borrow().ok()?;
    let machine = cluster.process(process).machine;
    Some(cluster.machine(machine).name.clone())
}

/// `gethostname(2)`, as glibc gives it: the name and its NUL, or, when
/// `len` has no room for both, as much of the name as fits, without a NUL,
/// and `ENAMETOOLONG`.
///
/// # Safety
///
/// `name` must be valid for `len` bytes of writes, as for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gethostname(name: *mut c_char, len: size_t) -> c_int {
    let Some(host) = simulated() else {
        let real = real!(c"gethostname" as unsafe extern "C" fn(*mut c_char, size_t) -> c_int);
        // SAFETY: forwarded unchanged.
        return unsafe { real(name, len) };
    };
    let bytes = host.as_bytes();
    let copied = bytes.len().min(len);
    // SAFETY: the caller passes `len` writable bytes at `name`, and `copied`
    // is at most `len`.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), name.cast::<u8>(), copied) };
    if bytes.len() < len {
        // SAFETY: as above; `bytes.len()` is below `len`.
        unsafe { *name.add(bytes.len()) = 0 };
        0
    } else {
        set_errno(libc::ENAMETOOLONG);
        -1
    }
}

/// `uname(2)`, with the simulated host name as the node name (cut to fit,
/// as Linux keeps at most 64 bytes of it).
///
/// # Safety
///
/// `buf` must be valid for writes of a `struct utsname`, as for libc's
/// function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uname(buf: *mut utsname) -> c_int {
    let real = real!(c"uname" as unsafe extern "C" fn(*mut utsname) -> c_int);
    // SAFETY: forwarded unchanged.
    let r = unsafe { real(buf) };
    if r == 0
        && let Some(host) = simulated()
    {
        // SAFETY: the real call filled `*buf`, which the caller lends us.
        let node = unsafe { &mut (*buf).nodename };
        let bytes = &host.as_bytes()[..host.len().min(node.len() - 1)];
        for (slot, b) in node
            .iter_mut()
            .zip(bytes.iter().chain(std::iter::repeat(&0)))
        {
            *slot = c_char::from_ne_bytes([*b]);
        }
    }
    r
}
