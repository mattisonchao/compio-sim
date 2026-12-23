//! The host name: `gethostname` and `uname`'s node name agree, and a buffer
//! without room for the name and its NUL fails as glibc fails it.
#![allow(unsafe_code)]

use compio_sim_conformance::conformance;

/// `gethostname` into `len` bytes of a buffer of 0x7f: its result, errno,
/// and the buffer.
fn hostname_into(len: usize) -> (i32, Option<i32>, Vec<u8>) {
    let mut buf = vec![0x7fu8; 300];
    // SAFETY: the buffer has room for `len` bytes, and more.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), len) };
    let errno = (r < 0).then(|| std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    (r, errno, buf)
}

conformance! {
    /// Pins: gethostname gives uname's node name and its NUL; with room for
    /// the name but not its NUL, or less, it copies what fits, adds no NUL,
    /// and fails with ENAMETOOLONG.
    async fn the_host_name_is_unames_node_name() {
        // SAFETY: a zeroed utsname is valid, and uname fills it.
        let mut u: libc::utsname = unsafe { std::mem::zeroed() };
        // SAFETY: `u` is a valid utsname for uname to fill.
        assert_eq!(unsafe { libc::uname(&mut u) }, 0);
        // SAFETY: uname wrote a NUL-terminated node name.
        let node = unsafe { std::ffi::CStr::from_ptr(u.nodename.as_ptr()) }.to_bytes().to_vec();
        let n = node.len();
        assert!(n > 0);
        let (r, errno, buf) = hostname_into(n + 1);
        assert_eq!((r, errno), (0, None));
        assert_eq!((&buf[..n], buf[n], buf[n + 1]), (&node[..], 0, 0x7f));
        for len in [n, 1] {
            let (r, errno, buf) = hostname_into(len);
            assert_eq!((r, errno), (-1, Some(libc::ENAMETOOLONG)), "len {len}");
            assert_eq!((&buf[..len], buf[len]), (&node[..len], 0x7f), "len {len}");
        }
    }
}
