//! Escapes through real-file I/O, path calls and locks, with
//! `--cfg compio_sim` on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]
// `fcntl` locks have no safe wrapper.
#![allow(unsafe_code)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use compio_sim::{Builder, Error, Escapes, Sim};

fn sim(escapes: Escapes) -> Sim {
    Builder::new().escapes(escapes).build().unwrap()
}

/// A real directory of this test's own, made outside any simulation.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("compio-sim-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), b"contents").unwrap();
    dir
}

fn escape_of<T: std::fmt::Debug>(result: Result<T, Error>) -> &'static str {
    match result {
        Err(Error::Escape(escape)) => escape.call,
        other => panic!("expected an escape, got {other:?}"),
    }
}

#[test]
fn reading_a_file_opened_inside_is_an_escape() {
    let file = scratch("read-inside").join("file");
    let result = sim(Escapes::fail().allow("open")).block_on(async move {
        // A plain read: `read_to_string` would first ask for the size (`stat`).
        let mut buf = [0; 8];
        File::open(&file).unwrap().read(&mut buf).map(drop)
    });
    assert_eq!(escape_of(result), "read");
}

#[test]
fn writing_a_file_opened_inside_is_an_escape() {
    let file = scratch("write-inside").join("file");
    let result = sim(Escapes::fail().allow("open"))
        .block_on(async move { File::create(&file).unwrap().write_all(b"x") });
    assert_eq!(escape_of(result), "write");
}

#[test]
fn allowed_reads_and_writes_reach_the_kernel() {
    let file = scratch("allowed-io").join("file");
    let escapes = Escapes::fail()
        .allow("open")
        .allow("stat")
        .allow("read")
        .allow("write");
    let contents = sim(escapes)
        .block_on(async move {
            File::create(&file).unwrap().write_all(b"new").unwrap();
            fs::read(&file).unwrap()
        })
        .unwrap();
    assert_eq!(contents, b"new");
}

#[test]
fn files_opened_outside_can_be_used_inside() {
    let path = scratch("opened-outside").join("file");
    let mut file = File::open(&path).unwrap();
    let mut sim = sim(Escapes::fail());
    let contents = sim
        .block_on(async move {
            let mut buf = String::new();
            file.read_to_string(&mut buf).unwrap();
            buf
        })
        .unwrap();
    assert_eq!(contents, "contents");
}

#[test]
fn a_closed_fd_is_forgotten() {
    let path = scratch("closed").join("file");
    let inside = path.clone();
    sim(Escapes::fail().allow("open"))
        .block_on(async move { drop(File::open(&inside).unwrap()) })
        .unwrap();
    // Likely the same fd number, now opened outside.
    let mut file = File::open(&path).unwrap();
    sim(Escapes::fail())
        .block_on(async move {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).unwrap();
        })
        .unwrap();
}

#[test]
fn an_fd_closed_by_a_raw_system_call_is_forgotten_once_reused() {
    let dir = scratch("raw-close");
    let inside = dir.join("file");
    // Made inside one run, and left open.
    let stale = sim(Escapes::fail().allow("open"))
        .block_on(async move { std::os::fd::IntoRawFd::into_raw_fd(File::open(&inside).unwrap()) })
        .unwrap();
    // Closed without libc, its number reused for another file opened outside.
    // A raw `dup3` does both at once, so no other thread of this binary takes
    // the number in between.
    fs::write(dir.join("other"), b"other").unwrap();
    let other = File::open(dir.join("other")).unwrap();
    // SAFETY: `stale` is this test's, and `other` stays open across the call.
    let fd = unsafe { libc::syscall(libc::SYS_dup3, other.as_raw_fd(), stale, libc::O_CLOEXEC) };
    assert_eq!(fd, libc::c_long::from(stale));
    drop(other);
    // SAFETY: `stale` now names `other`'s file, and nothing else owns it.
    let mut file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(stale) };
    // A later run reads it: not an fd that run, or any run, made.
    let contents = sim(Escapes::fail())
        .block_on(async move {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).unwrap();
            buf
        })
        .unwrap();
    assert_eq!(contents, b"other");
}

#[test]
fn stdout_and_stderr_are_not_escapes() {
    sim(Escapes::fail())
        .block_on(async {
            println!("to stdout");
            eprintln!("to stderr");
        })
        .unwrap();
}

/// A test body that touches a path in the scratch directory.
type Body = Box<dyn Fn(PathBuf) + Send>;

#[test]
fn path_calls_are_escapes() {
    let dir = scratch("paths");
    let cases: [(&str, Body); 5] = [
        ("statfs", Box::new(|d| assert_eq!(statvfs(&d), -1))),
        ("stat", Box::new(|d| drop(fs::metadata(d.join("file"))))),
        ("mkdir", Box::new(|d| drop(fs::create_dir(d.join("new"))))),
        (
            "unlink",
            Box::new(|d| drop(fs::remove_file(d.join("file")))),
        ),
        (
            "rename",
            Box::new(|d| drop(fs::rename(d.join("file"), d.join("moved")))),
        ),
    ];
    for (call, body) in cases {
        let dir = dir.clone();
        let result = sim(Escapes::fail()).block_on(async move { body(dir) });
        assert_eq!(escape_of(result), call);
    }
    // Denied, so nothing changed on the real disk.
    assert!(dir.join("file").exists());
    assert!(!dir.join("new").exists());
}

#[test]
fn file_locks_are_escapes() {
    let file = File::open(scratch("flock").join("file")).unwrap();
    let result = sim(Escapes::fail()).block_on(async move { file.lock_shared() });
    assert_eq!(escape_of(result), "lock");

    let file = File::open(scratch("fcntl").join("file")).unwrap();
    let result = sim(Escapes::fail()).block_on(async move {
        // SAFETY: `flock` is plain old data; all zeroes is a valid value.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_RDLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        // SAFETY: a valid fd and a valid `flock`.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) }
    });
    assert_eq!(escape_of(result), "lock");
}

#[test]
fn other_fcntl_commands_are_not_escapes() {
    let file = File::open(scratch("fcntl-flags").join("file")).unwrap();
    sim(Escapes::fail())
        .block_on(async move {
            // SAFETY: a valid fd.
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0);
        })
        .unwrap();
}

#[test]
fn warnings_let_path_calls_through() {
    let dir = scratch("warn");
    sim(Escapes::warn())
        .block_on(async move {
            assert!(fs::metadata(dir.join("file")).is_ok());
            fs::create_dir(dir.join("new")).unwrap();
        })
        .unwrap();
}

/// `io_uring_setup` through `syscall`, as the `io-uring` crate makes it for
/// a compio driver that is not the simulated one. Returns the ring's fd, or
/// the error.
fn io_uring_setup() -> std::io::Result<libc::c_int> {
    // `struct io_uring_params` is 120 bytes; zeros ask for the defaults.
    let mut params = [0u64; 15];
    // SAFETY: the kernel writes at most the 120 bytes of `params`.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_io_uring_setup,
            8 as libc::c_long,
            params.as_mut_ptr(),
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(libc::c_int::try_from(fd).expect("an fd"))
    }
}

/// `io_uring_enter` on `ring` with nothing to submit or wait for.
fn io_uring_enter(ring: libc::c_int) -> std::io::Result<()> {
    // SAFETY: no submissions, no wait, no signal mask.
    let result = unsafe {
        libc::syscall(
            libc::SYS_io_uring_enter,
            ring as libc::c_long,
            0 as libc::c_long,
            0 as libc::c_long,
            0 as libc::c_long,
            std::ptr::null::<libc::c_void>(),
            0 as libc::c_long,
        )
    };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn close(fd: libc::c_int) {
    // SAFETY: the test owns `fd`.
    unsafe { libc::close(fd) };
}

#[test]
fn a_real_io_uring_is_an_escape() {
    let mut error = None;
    let result = sim(Escapes::fail()).block_on(async {
        error = io_uring_setup().err();
    });
    assert_eq!(escape_of(result), "io_uring_setup");
    assert_eq!(error.unwrap().raw_os_error(), Some(libc::EPERM));
}

#[test]
fn entering_a_ring_made_inside_is_an_escape() {
    let result = sim(Escapes::fail().allow("io_uring_setup")).block_on(async {
        let ring = io_uring_setup().unwrap();
        let entered = io_uring_enter(ring);
        close(ring);
        entered
    });
    assert_eq!(escape_of(result), "io_uring_enter");
}

#[test]
fn allowed_io_uring_calls_reach_the_kernel() {
    let escapes = Escapes::fail()
        .allow("io_uring_setup")
        .allow("io_uring_enter");
    sim(escapes)
        .block_on(async {
            let ring = io_uring_setup().unwrap();
            io_uring_enter(ring).unwrap();
            close(ring);
        })
        .unwrap();
}

#[test]
fn io_uring_outside_a_simulation_is_not_an_escape() {
    let ring = io_uring_setup().unwrap();
    io_uring_enter(ring).unwrap();
    // A ring made outside can be used inside too.
    sim(Escapes::fail())
        .block_on(async move { io_uring_enter(ring).unwrap() })
        .unwrap();
    close(ring);
    let ring = io_uring_setup().unwrap();
    close(ring);
}

#[test]
fn the_io_uring_library_of_a_compio_driver_is_caught() {
    let result = sim(Escapes::fail()).block_on(async { io_uring::IoUring::new(8).map(drop) });
    assert_eq!(escape_of(result), "io_uring_setup");
    // Outside a simulation it makes a real ring.
    io_uring::IoUring::new(8).unwrap();
}

/// `statvfs(3)` on `path`, as `fs2::available_space` calls it.
fn statvfs(path: &std::path::Path) -> libc::c_int {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `statvfs` is plain old data; all zeroes is a valid value.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a valid `statvfs`.
    unsafe { libc::statvfs(path.as_ptr(), &mut s) }
}
