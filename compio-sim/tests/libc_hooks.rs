//! The libc hooks that C code calls rather than Rust's `std`: the wall
//! clock through `gettimeofday` and `time`, entropy through `getentropy`,
//! positioned file I/O, `fcntl64` locks, `openat`, and the multi-message
//! socket calls, with `--cfg compio_sim` on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code, reason = "calls the libc functions the hooks replace")]

use std::fs::{self, File};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use compio::time::sleep;
use compio_sim::{Builder, Error, Escapes};

unsafe extern "C" {
    // glibc's 64-bit-offset `fcntl`, which C code built with
    // `_FILE_OFFSET_BITS=64` calls; the libc crate calls `fcntl`.
    fn fcntl64(fd: libc::c_int, cmd: libc::c_int, ...) -> libc::c_int;
}

fn escape_of<T: std::fmt::Debug>(result: Result<T, Error>) -> &'static str {
    match result {
        Err(Error::Escape(escape)) => escape.call,
        other => panic!("expected an escape, got {other:?}"),
    }
}

/// A real file of this test's own, made outside any simulation.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("compio-sim-hooks-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), b"contents").unwrap();
    dir.join("file")
}

fn gettimeofday() -> (i64, i64) {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut tz = [0u8; 8];
    // SAFETY: both pointers name live, writable values.
    let rc = unsafe { libc::gettimeofday(&mut tv, tz.as_mut_ptr().cast()) };
    assert_eq!(rc, 0, "gettimeofday succeeds");
    (tv.tv_sec, tv.tv_usec)
}

#[test]
fn gettimeofday_and_time_follow_the_virtual_wall_clock() {
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut sim = Builder::new().wall_clock(start).build().unwrap();
    sim.block_on(async {
        assert_eq!(gettimeofday(), (1_000_000_000, 0));
        sleep(Duration::from_millis(1500)).await;
        assert_eq!(gettimeofday(), (1_000_000_001, 500_000));
        let mut out = 0;
        // SAFETY: `out` is a live, writable time_t.
        let now = unsafe { libc::time(&mut out) };
        assert_eq!((now, out), (1_000_000_001, 1_000_000_001));
        // SAFETY: a null pointer asks only for the return value.
        assert_eq!(unsafe { libc::time(std::ptr::null_mut()) }, 1_000_000_001);
    })
    .unwrap();
}

fn getentropy(len: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    // SAFETY: the buffer holds `len` writable bytes.
    if unsafe { libc::getentropy(buf.as_mut_ptr().cast(), len) } == 0 {
        Ok(buf)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[test]
fn getentropy_comes_from_the_seed() {
    let draw = |seed| {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        sim.block_on(async { getentropy(64).unwrap() }).unwrap()
    };
    assert_eq!(draw(7), draw(7));
    assert_ne!(draw(7), draw(8));
}

#[test]
fn getentropy_refuses_more_than_256_bytes() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        assert_eq!(getentropy(256).unwrap().len(), 256);
        let err = getentropy(257).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
    })
    .unwrap();
}

#[test]
fn positioned_io_on_a_real_file_is_an_escape() {
    let path = scratch("pread");
    // Only files opened inside are checked; see `escapes.rs`.
    let inside = || {
        Builder::new()
            .escapes(Escapes::fail().allow("open"))
            .build()
            .unwrap()
    };
    let read_path = path.clone();
    let result = inside().block_on(async move {
        let file = File::open(&read_path).unwrap();
        let mut buf = [0u8; 4];
        // SAFETY: a valid fd and a live buffer of 4 bytes.
        unsafe { libc::pread(file.as_raw_fd(), buf.as_mut_ptr().cast(), 4, 1) }
    });
    assert_eq!(escape_of(result), "read");

    let write_path = path.clone();
    let result = inside().block_on(async move {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&write_path)
            .unwrap();
        // SAFETY: a valid fd and a live buffer of 1 byte.
        unsafe { libc::pwrite(file.as_raw_fd(), b"X".as_ptr().cast(), 1, 0) }
    });
    assert_eq!(escape_of(result), "write");
    assert_eq!(
        fs::read(&path).unwrap(),
        b"contents",
        "the denied write did nothing"
    );
}

#[test]
fn allowed_positioned_io_reaches_the_kernel() {
    let path = scratch("pread-allowed");
    let escapes = Escapes::fail().allow("open").allow("read").allow("write");
    Builder::new()
        .escapes(escapes)
        .build()
        .unwrap()
        .block_on(async move {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            // SAFETY: a valid fd and a live buffer of 1 byte.
            let n = unsafe { libc::pwrite(file.as_raw_fd(), b"C".as_ptr().cast(), 1, 0) };
            assert_eq!(n, 1);
            let mut buf = [0u8; 3];
            // SAFETY: a valid fd and a live buffer of 3 bytes.
            let n = unsafe { libc::pread(file.as_raw_fd(), buf.as_mut_ptr().cast(), 3, 0) };
            assert_eq!((n, &buf), (3, b"Con"));
        })
        .unwrap();
}

#[test]
fn an_fcntl64_lock_is_an_escape_and_other_commands_are_not() {
    let file = File::open(scratch("fcntl64")).unwrap();
    let result = Builder::new().build().unwrap().block_on(async move {
        // SAFETY: `flock` is plain old data; all zeroes is a valid value.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_RDLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        // SAFETY: a valid fd and a GETFD that takes no argument.
        let flags = unsafe { fcntl64(file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD is no escape");
        // SAFETY: a valid fd and a valid `flock`.
        unsafe { fcntl64(file.as_raw_fd(), libc::F_SETLK, &lock) }
    });
    assert_eq!(escape_of(result), "lock");
}

#[test]
fn openat_of_a_real_path_is_an_escape() {
    let path = scratch("openat");
    let dir = File::open(path.parent().unwrap()).unwrap();
    let result = Builder::new().build().unwrap().block_on(async move {
        // SAFETY: a valid directory fd and a NUL-terminated path.
        unsafe { libc::openat(dir.as_raw_fd(), c"file".as_ptr(), libc::O_RDONLY) }
    });
    assert_eq!(escape_of(result), "open");
}

#[test]
fn multi_message_calls_on_a_simulated_socket_are_escapes() {
    for (call, send) in [("sendmmsg", true), ("recvmmsg", false)] {
        let result = Builder::new().build().unwrap().block_on(async move {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            // SAFETY: a zeroed mmsghdr is a valid empty message.
            let mut msg: libc::mmsghdr = unsafe { std::mem::zeroed() };
            // SAFETY: one valid message; the hooks refuse before reading it.
            unsafe {
                if send {
                    libc::sendmmsg(socket.as_raw_fd(), &mut msg, 1, 0)
                } else {
                    libc::recvmmsg(socket.as_raw_fd(), &mut msg, 1, 0, std::ptr::null_mut())
                }
            }
        });
        assert_eq!(escape_of(result), call);
    }
}

#[test]
fn allowed_multi_message_calls_fail_with_eopnotsupp() {
    let escapes = Escapes::fail().allow("sendmmsg");
    let mut sim = Builder::new().escapes(escapes).build().unwrap();
    sim.block_on(async {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // SAFETY: a zeroed mmsghdr is a valid empty message.
        let mut msg: libc::mmsghdr = unsafe { std::mem::zeroed() };
        // SAFETY: one valid message; the hook refuses before reading it.
        let rc = unsafe { libc::sendmmsg(socket.as_raw_fd(), &mut msg, 1, 0) };
        assert_eq!(rc, -1);
        let err = std::io::Error::last_os_error();
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
    })
    .unwrap();
}
