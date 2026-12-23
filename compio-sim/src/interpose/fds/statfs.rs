//! `fstatvfs` and `fstatfs` on a simulated file: the size of its disk and
//! the room left on it, not the real disk's.

use libc::c_int;

use crate::interpose::{real, set_errno};

/// The block size a simulated disk reports, as ext4 does.
const BLOCK: u64 = 4096;
/// The inodes a simulated disk reports, total and free; it has no limit.
const INODES: u64 = 1 << 20;
/// ext4's `f_type`.
const EXT4_SUPER_MAGIC: i64 = 0xEF53;

/// The size and free blocks of the disk holding simulated file `fd`, or
/// `None` for any other fd, or outside a simulation. A file of another
/// simulated process is `EBADF`.
fn simulated_space(fd: c_int) -> Option<std::io::Result<(u64, u64)>> {
    if crate::interpose::is_internal() || std::thread::panicking() {
        return None;
    }
    // Never unwind into C.
    std::panic::catch_unwind(|| {
        let world = crate::context::current()?.try_world()?;
        let handle = compio::driver::sim::handle_of(fd).ok()?;
        if world.is_socket(handle) {
            return None;
        }
        if !world.is_callers(handle) {
            return Some(Err(std::io::Error::from_raw_os_error(libc::EBADF)));
        }
        Some(
            world
                .disk_space(handle)
                .map(|(size, free)| (size / BLOCK, free / BLOCK)),
        )
    })
    .ok()
    .flatten()
}

/// Answers a call on `fd` from its simulated disk with `fill`, checks a real
/// fd made inside the simulation as an escape, and otherwise forwards with
/// `forward`.
fn answer<T>(
    fd: c_int,
    buf: *mut T,
    fill: impl FnOnce(&mut T, u64, u64),
    forward: impl FnOnce() -> c_int,
) -> c_int {
    match simulated_space(fd) {
        Some(Ok((blocks, free))) => {
            // SAFETY: the statvfs and statfs structs are plain old data, for
            // which all zeroes is a valid value.
            let mut out: T = unsafe { std::mem::zeroed() };
            fill(&mut out, blocks, free);
            // SAFETY: the caller passes a buffer for one `T`.
            unsafe { buf.write(out) };
            0
        }
        Some(Err(e)) => {
            set_errno(e.raw_os_error().unwrap_or(libc::EBADF));
            -1
        }
        None if !super::io_allowed("statfs", fd) => super::deny(),
        None => forward(),
    }
}

macro_rules! fill_statvfs {
    ($s:ident, $blocks:ident, $free:ident) => {{
        $s.f_bsize = BLOCK as _;
        $s.f_frsize = BLOCK as _;
        $s.f_blocks = $blocks as _;
        $s.f_bfree = $free as _;
        $s.f_bavail = $free as _;
        $s.f_files = INODES as _;
        $s.f_ffree = INODES as _;
        $s.f_favail = INODES as _;
        $s.f_namemax = 255;
    }};
}

macro_rules! fill_statfs {
    ($s:ident, $blocks:ident, $free:ident) => {{
        $s.f_type = EXT4_SUPER_MAGIC as _;
        $s.f_bsize = BLOCK as _;
        $s.f_frsize = BLOCK as _;
        $s.f_blocks = $blocks as _;
        $s.f_bfree = $free as _;
        $s.f_bavail = $free as _;
        $s.f_files = INODES as _;
        $s.f_ffree = INODES as _;
        $s.f_namelen = 255;
    }};
}

/// Defines an fd-based statvfs or statfs function answered by [`answer`].
macro_rules! fd_call {
    ($(#[$doc:meta])* $symbol:literal, fn $name:ident(buf: $ty:ty), $fill:ident) => {
        $(#[$doc])*
        ///
        /// # Safety
        ///
        /// As for libc's function.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(fd: c_int, buf: *mut $ty) -> c_int {
            answer(fd, buf, |s, blocks, free| $fill!(s, blocks, free), || {
                let real = real!($symbol as unsafe extern "C" fn(c_int, *mut $ty) -> c_int);
                // SAFETY: forwarded unchanged.
                unsafe { real(fd, buf) }
            })
        }
    };
}

fd_call!(
    /// `fstatvfs(3)`. On a simulated file: 4096-byte blocks, as many as the
    /// disk's [capacity](crate::fs::Disk::set_capacity) holds (1 TiB without
    /// one), and free and available alike what its files leave.
    c"fstatvfs", fn fstatvfs(buf: libc::statvfs), fill_statvfs
);
fd_call!(
    /// `fstatvfs64(3)`. As [`fstatvfs`].
    c"fstatvfs64", fn fstatvfs64(buf: libc::statvfs64), fill_statvfs
);
fd_call!(
    /// `fstatfs(2)`. As [`fstatvfs`], on an ext4 disk.
    c"fstatfs", fn fstatfs(buf: libc::statfs), fill_statfs
);
fd_call!(
    /// `fstatfs64(2)`. As [`fstatfs`].
    c"fstatfs64", fn fstatfs64(buf: libc::statfs64), fill_statfs
);
