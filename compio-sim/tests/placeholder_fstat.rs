//! The driver looks for closed placeholder fds only after a close was
//! reported, not with an `fstat` of every placeholder on every poll (#35),
//! with `--cfg compio_sim`.
//!
//! This binary defines `fstat` and `fstat64` itself, so the driver's calls
//! reach them: they count the calls made on the calling thread and forward
//! to libc's.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;

use compio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::sleep;
use compio_sim::Builder;
use libc::{c_int, c_void};

thread_local! {
    // The `fstat` and `fstat64` calls made on this thread.
    static FSTATS: Cell<u64> = const { Cell::new(0) };
}

/// The `fstat` calls made on this thread so far.
fn fstats() -> u64 {
    FSTATS.with(Cell::get)
}

/// libc's function `name`, the next definition after this binary's.
fn next(name: &'static std::ffi::CStr, cache: &OnceLock<usize>) -> *mut c_void {
    let address = *cache.get_or_init(|| {
        // SAFETY: `name` is a NUL-terminated symbol name; RTLD_NEXT looks
        // in the objects loaded after this binary.
        unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) as usize }
    });
    assert_ne!(address, 0, "libc exports {name:?}");
    address as *mut c_void
}

fn count() {
    let _ = FSTATS.try_with(|n| n.set(n.get() + 1));
}

/// Counts the call, then runs libc's `fstat`.
///
/// # Safety
///
/// As for libc's `fstat`: `buf` must be valid for a write of a `stat`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fstat(fd: c_int, buf: *mut libc::stat) -> c_int {
    static REAL: OnceLock<usize> = OnceLock::new();
    count();
    // SAFETY: the symbol is libc's `fstat`, with this signature.
    let real = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(c_int, *mut libc::stat) -> c_int>(
            next(c"fstat", &REAL),
        )
    };
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf) }
}

/// Counts the call, then runs libc's `fstat64`.
///
/// # Safety
///
/// As for libc's `fstat64`: `buf` must be valid for a write of a `stat64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fstat64(fd: c_int, buf: *mut libc::stat64) -> c_int {
    static REAL: OnceLock<usize> = OnceLock::new();
    count();
    // SAFETY: the symbol is libc's `fstat64`, with this signature.
    let real = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(c_int, *mut libc::stat64) -> c_int>(
            next(c"fstat64", &REAL),
        )
    };
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, buf) }
}

/// With many sockets open, a long exchange that closes none makes no
/// `fstat` call; a close makes the next poll look at the placeholders.
#[test]
fn placeholders_are_checked_only_after_a_close() {
    let mut sim = Builder::new().seed(0).build().unwrap();
    sim.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept every connection and echo what each sends.
        compio::runtime::spawn(async move {
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                compio::runtime::spawn(async move {
                    loop {
                        let compio::BufResult(res, buf) = conn.read(Vec::with_capacity(64)).await;
                        if matches!(res, Ok(0) | Err(_)) {
                            return;
                        }
                        conn.write_all(buf).await.unwrap();
                    }
                })
                .detach();
            }
        })
        .detach();
        // 64 connections stay open: 128 sockets, each with a placeholder.
        let mut conns = Vec::new();
        for _ in 0..64 {
            conns.push(TcpStream::connect(addr).await.unwrap());
        }
        sleep(Duration::from_millis(10)).await;

        let before = fstats();
        // Many driver polls with every placeholder open and none closed.
        for round in 0..200u32 {
            let conn = &mut conns[round as usize % 64];
            conn.write_all(round.to_le_bytes().to_vec()).await.unwrap();
            let (_, echo) = conn.read_exact(vec![0u8; 4]).await.unwrap();
            assert_eq!(echo, round.to_le_bytes());
        }
        sleep(Duration::from_millis(10)).await;
        let during = fstats() - before;
        assert_eq!(
            during, 0,
            "the driver checked placeholders with fstat while no fd was closed"
        );

        // A close is reported, and the next poll looks: the count moves,
        // so the hooks above do see the driver's calls.
        let before = fstats();
        drop(conns.pop());
        sleep(Duration::from_millis(10)).await;
        assert!(
            fstats() > before,
            "no fstat after a close: the counting hooks miss the driver's calls"
        );
    })
    .unwrap();
}
