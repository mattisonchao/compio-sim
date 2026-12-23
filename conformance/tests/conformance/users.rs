//! The user database: the user a process runs as is in it, found by id and
//! by name, with its group, a home and a shell.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString};

use compio_sim_conformance::conformance;

/// A user database entry: uid, gid, name, home and shell.
type Entry = (u32, u32, CString, CString, CString);

/// `getpwuid_r` of `uid` into `len` bytes: its result, and the entry if
/// found.
fn by_uid(uid: u32, len: usize) -> (i32, Option<Entry>) {
    // SAFETY: a zeroed passwd is valid for getpwuid_r to fill.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; len];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for what getpwuid_r writes.
    let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), len, &mut found) };
    if found.is_null() {
        return (r, None);
    }
    // SAFETY: a found entry's strings are C strings in `buf`.
    let s = |p: *const libc::c_char| unsafe { CStr::from_ptr(p) }.to_owned();
    (
        r,
        Some((
            pw.pw_uid,
            pw.pw_gid,
            s(pw.pw_name),
            s(pw.pw_dir),
            s(pw.pw_shell),
        )),
    )
}

conformance! {
    /// Pins: getpwuid_r of getuid finds the running user, with getgid as
    /// its group and an absolute home and shell; getpwnam finds it again by
    /// name. A buffer too small gives ERANGE and no entry; an id or name no
    /// user has gives no entry, without an error.
    async fn the_running_user_is_in_the_user_database() {
        // SAFETY: these calls take nothing and only read the process's ids.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let (r, me) = by_uid(uid, 1024);
        let (u, g, name, home, shell) = me.expect("the running user");
        assert_eq!((r, u, g), (0, uid, gid));
        assert!(!name.as_bytes().is_empty());
        assert!(home.as_bytes().starts_with(b"/") && shell.as_bytes().starts_with(b"/"));
        // SAFETY: `name` is a C string; getpwnam returns null or an entry.
        let again = unsafe { libc::getpwnam(name.as_ptr()) };
        assert!(!again.is_null());
        // SAFETY: not null, so an entry.
        assert_eq!(unsafe { (*again).pw_uid }, uid);
        assert_eq!(by_uid(uid, 4), (libc::ERANGE, None));
        assert_eq!(by_uid(4242, 1024), (0, None));
        // SAFETY: a C string; getpwnam returns null or an entry.
        assert!(unsafe { libc::getpwnam(c"no-such-user-zz".as_ptr()) }.is_null());
    }
}
