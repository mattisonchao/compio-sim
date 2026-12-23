//! `getpwuid`, `getpwnam` and their reentrant forms: inside a simulation,
//! the user database of a simulated machine, `root` and `sim` (the user a
//! simulated process runs as, see [`ids`](super::ids)), so that a program
//! that looks up its own user finds it, the same on every host.

use std::cell::RefCell;
use std::ffi::CStr;

use libc::{c_char, c_int, gid_t, passwd, size_t, uid_t};

use crate::context;
use crate::interpose::real;
use crate::world::fs::{GID, UID};

/// A user of the simulated database: name, uid, gid, home, shell.
struct User {
    name: &'static CStr,
    uid: uid_t,
    gid: gid_t,
    dir: &'static CStr,
    shell: &'static CStr,
}

const USERS: [User; 2] = [
    User {
        name: c"root",
        uid: 0,
        gid: 0,
        dir: c"/root",
        shell: c"/bin/sh",
    },
    User {
        name: c"sim",
        uid: UID,
        gid: GID,
        dir: c"/home/sim",
        shell: c"/bin/sh",
    },
];

/// Fills `pwd` with `user`, its strings packed into `buf`: `ERANGE` when
/// they don't fit.
///
/// # Safety
///
/// `pwd` must be valid for writes, and `buf` for `len` bytes of writes.
unsafe fn fill(user: &User, pwd: *mut passwd, buf: *mut c_char, len: size_t) -> c_int {
    let strings: [&CStr; 4] = [user.name, c"x", user.dir, user.shell];
    let need: usize = strings
        .iter()
        .map(|s| s.to_bytes_with_nul().len())
        .sum::<usize>()
        + 1;
    if need > len {
        return libc::ERANGE;
    }
    let mut at = 0;
    let mut place = |s: &CStr| {
        let bytes = s.to_bytes_with_nul();
        // SAFETY: `need` bytes fit in `buf`, and `at` stays below it.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), buf.add(at), bytes.len())
        };
        // SAFETY: as above.
        let p = unsafe { buf.add(at) };
        at += bytes.len();
        p
    };
    let (name, password, dir, shell) = (
        place(strings[0]),
        place(strings[1]),
        place(strings[2]),
        place(strings[3]),
    );
    let gecos = place(c"");
    // SAFETY: the caller lends `*pwd` for writes.
    unsafe {
        *pwd = passwd {
            pw_name: name,
            pw_passwd: password,
            pw_uid: user.uid,
            pw_gid: user.gid,
            pw_gecos: gecos,
            pw_dir: dir,
            pw_shell: shell,
        };
    }
    0
}

/// Answers a reentrant lookup from the simulated database.
///
/// # Safety
///
/// As for `getpwuid_r`.
unsafe fn answer(
    user: Option<&User>,
    pwd: *mut passwd,
    buf: *mut c_char,
    len: size_t,
    result: *mut *mut passwd,
) -> c_int {
    // SAFETY: the caller lends `*result` for writes.
    unsafe { *result = std::ptr::null_mut() };
    let Some(user) = user else {
        // Not found: 0, and no entry.
        return 0;
    };
    // SAFETY: forwarded from the caller.
    let r = unsafe { fill(user, pwd, buf, len) };
    if r == 0 {
        // SAFETY: as above.
        unsafe { *result = pwd };
    }
    r
}

/// `getpwuid_r(3)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpwuid_r(
    uid: uid_t,
    pwd: *mut passwd,
    buf: *mut c_char,
    len: size_t,
    result: *mut *mut passwd,
) -> c_int {
    if context::is_simulation() {
        // SAFETY: forwarded from the caller.
        return unsafe { answer(USERS.iter().find(|u| u.uid == uid), pwd, buf, len, result) };
    }
    let real = real!(
        c"getpwuid_r"
            as unsafe extern "C" fn(
                uid_t,
                *mut passwd,
                *mut c_char,
                size_t,
                *mut *mut passwd,
            ) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(uid, pwd, buf, len, result) }
}

/// `getpwnam_r(3)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpwnam_r(
    name: *const c_char,
    pwd: *mut passwd,
    buf: *mut c_char,
    len: size_t,
    result: *mut *mut passwd,
) -> c_int {
    if context::is_simulation() {
        // SAFETY: the caller passes a C string.
        let name = unsafe { CStr::from_ptr(name) };
        // SAFETY: forwarded from the caller.
        return unsafe { answer(USERS.iter().find(|u| u.name == name), pwd, buf, len, result) };
    }
    let real = real!(
        c"getpwnam_r"
            as unsafe extern "C" fn(
                *const c_char,
                *mut passwd,
                *mut c_char,
                size_t,
                *mut *mut passwd,
            ) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(name, pwd, buf, len, result) }
}

thread_local! {
    // The entry `getpwuid` and `getpwnam` return, as glibc's static one.
    static ENTRY: RefCell<(passwd, [c_char; 256])> = const { RefCell::new((
        passwd {
            pw_name: std::ptr::null_mut(),
            pw_passwd: std::ptr::null_mut(),
            pw_uid: 0,
            pw_gid: 0,
            pw_gecos: std::ptr::null_mut(),
            pw_dir: std::ptr::null_mut(),
            pw_shell: std::ptr::null_mut(),
        },
        [0; 256],
    )) };
}

/// A non-reentrant lookup: the thread's static entry, or null.
fn static_entry(user: Option<&User>) -> *mut passwd {
    let Some(user) = user else {
        return std::ptr::null_mut();
    };
    ENTRY.with(|e| {
        let mut e = e.borrow_mut();
        let (pwd, buf) = &mut *e;
        // SAFETY: the entry and its buffer are this thread's, and live on.
        let r = unsafe { fill(user, pwd, buf.as_mut_ptr(), buf.len()) };
        if r == 0 {
            std::ptr::from_mut(pwd)
        } else {
            std::ptr::null_mut()
        }
    })
}

/// `getpwuid(3)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpwuid(uid: uid_t) -> *mut passwd {
    if context::is_simulation() {
        return static_entry(USERS.iter().find(|u| u.uid == uid));
    }
    let real = real!(c"getpwuid" as unsafe extern "C" fn(uid_t) -> *mut passwd);
    // SAFETY: forwarded unchanged.
    unsafe { real(uid) }
}

/// `getpwnam(3)`.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpwnam(name: *const c_char) -> *mut passwd {
    if context::is_simulation() {
        // SAFETY: the caller passes a C string.
        let name = unsafe { CStr::from_ptr(name) };
        return static_entry(USERS.iter().find(|u| u.name == name));
    }
    let real = real!(c"getpwnam" as unsafe extern "C" fn(*const c_char) -> *mut passwd);
    // SAFETY: forwarded unchanged.
    unsafe { real(name) }
}
