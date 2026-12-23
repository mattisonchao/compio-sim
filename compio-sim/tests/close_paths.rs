//! Closes made without `close(2)`: `fclose`, `freopen`, `close_range`,
//! `closefrom`, and `syscall` with `SYS_close` or `SYS_close_range`. Each
//! closes a simulated socket's fd as `close` does, so the peer sees the
//! close at once, with no other close after it; and each still closes a
//! real file as libc does.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]
#![allow(
    clippy::disallowed_types,
    reason = "the tests that call `closefrom` take turns through a static lock"
)]

use std::cell::Cell;
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use compio::BufResult;
use compio::io::AsyncRead;
use compio::net::{TcpListener, TcpStream};
use compio::time::{sleep, timeout};
use compio_sim::{Builder, machine, on_fresh_thread, process};
use libc::{c_int, c_uint};

unsafe extern "C" {
    // Not in the `libc` crate.
    fn closefrom(low: c_int);
}

// `closefrom` closes every fd from a number up, so the tests that call it
// run one at a time.
static HIGH_FDS: Mutex<()> = Mutex::new(());

fn high_fds() -> std::sync::MutexGuard<'static, ()> {
    HIGH_FDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A number above every other fd of this process: half the fd limit.
fn high_number() -> c_int {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `getrlimit` fills `limit` when it succeeds.
    let soft = unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()), 0);
        limit.assume_init().rlim_cur
    };
    c_int::try_from(soft / 2).unwrap_or(c_int::MAX / 2)
}

/// Whether `fd` is open.
fn is_open(fd: c_int) -> bool {
    // SAFETY: `F_GETFD` only reads the fd's flags.
    unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
}

/// A copy of `fd` above every other fd, which `closefrom` closes alone.
fn copy_high(fd: c_int) -> c_int {
    // SAFETY: makes a new fd, which the caller owns.
    let high = unsafe { libc::fcntl(fd, libc::F_DUPFD, high_number()) };
    assert!(high > fd, "F_DUPFD failed");
    high
}

/// Closes `fd` by `how`; the caller owns `fd`. For `closefrom`, `fd` is the
/// highest fd of the process.
fn close_only(how: &str, fd: c_int) {
    let n = fd as c_uint;
    // SAFETY: each closes `fd`, which the caller gives up.
    unsafe {
        match how {
            "fclose" => {
                let stream = libc::fdopen(fd, c"r".as_ptr());
                assert!(!stream.is_null(), "fdopen failed");
                assert_eq!(libc::fclose(stream), 0, "fclose failed");
            }
            "freopen" => {
                let stream = libc::fdopen(fd, c"r".as_ptr());
                assert!(!stream.is_null(), "fdopen failed");
                let stream = libc::freopen(c"/dev/null".as_ptr(), c"r".as_ptr(), stream);
                assert!(!stream.is_null(), "freopen failed");
                assert_eq!(libc::fclose(stream), 0, "fclose failed");
            }
            "close_range" => assert_eq!(libc::close_range(n, n, 0), 0),
            "close_range_unshare" => {
                let flags = libc::CLOSE_RANGE_UNSHARE as c_int;
                assert_eq!(libc::close_range(n, n, flags), 0);
            }
            "closefrom" => closefrom(fd),
            "SYS_close" => assert_eq!(libc::syscall(libc::SYS_close, fd), 0),
            "SYS_close_range" => assert_eq!(libc::syscall(libc::SYS_close_range, fd, fd, 0), 0),
            "close" => assert_eq!(libc::close(fd), 0),
            _ => panic!("no close by {how}"),
        }
    }
}

/// Closes `fd` by `how` as [`close_only`] does, and checks it is closed.
fn close_by(how: &str, fd: c_int) {
    close_only(how, fd);
    assert!(!is_open(fd), "close by {how} left the fd open");
}

const PATHS: [&str; 8] = [
    "fclose",
    "freopen",
    "close_range",
    "close_range_unshare",
    "closefrom",
    "SYS_close",
    "SYS_close_range",
    // Shows that the test sees a close the hooks have always seen.
    "close",
];

/// Whether the server reads the end of the stream within 30 s of virtual
/// time after the client's fd is closed by `how`, with no other close.
fn peer_sees_close(how: &'static str) -> bool {
    let _high = high_fds();
    on_fresh_thread(|| {
        let mut sim = Builder::new().seed(7).build().unwrap();
        sim.block_on(async move {
            let listener = TcpListener::bind("10.0.0.2:80").await.unwrap();
            let client = TcpStream::connect("10.0.0.2:80").await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let mut fd = client.as_raw_fd();
            // The stream must not close the fd again.
            std::mem::forget(client);
            if how == "closefrom" {
                // Moved above every other fd, and the move's close reaped by
                // the driver, before `closefrom` closes the copy.
                let high = copy_high(fd);
                close_by("close", fd);
                sleep(Duration::from_millis(10)).await;
                fd = high;
            }
            close_by(how, fd);
            let seen = matches!(
                timeout(Duration::from_secs(30), server.read(vec![0u8; 8])).await,
                Ok(BufResult(Ok(0), _))
            );
            drop((server, listener));
            seen
        })
        .unwrap()
    })
}

#[test]
fn the_peer_sees_each_close_at_once() {
    let missed: Vec<&str> = PATHS
        .into_iter()
        .filter(|how| !peer_sees_close(how))
        .collect();
    assert!(missed.is_empty(), "the peer missed closes by {missed:?}");
}

/// Whether a listener's port is free again as soon as its fd is closed by
/// `how`, before the driver runs.
fn port_free_at_once(how: &'static str) -> bool {
    let _high = high_fds();
    on_fresh_thread(|| {
        let mut sim = Builder::new().seed(5).build().unwrap();
        sim.block_on(async move {
            let listener = TcpListener::bind("10.0.0.2:80").await.unwrap();
            let mut fd = listener.as_raw_fd();
            std::mem::forget(listener);
            if how == "closefrom" {
                let high = copy_high(fd);
                close_by("close", fd);
                fd = high;
            }
            close_by(how, fd);
            let socket =
                socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
            let addr: std::net::SocketAddr = "10.0.0.2:80".parse().unwrap();
            socket.bind(&addr.into()).is_ok()
        })
        .unwrap()
    })
}

#[test]
fn a_closed_listener_frees_its_port_at_once() {
    let held: Vec<&str> = PATHS
        .into_iter()
        .filter(|how| !port_free_at_once(how))
        .collect();
    assert!(held.is_empty(), "closes by {held:?} kept the port");
}

#[test]
fn close_range_with_cloexec_closes_nothing() {
    let _high = high_fds();
    on_fresh_thread(|| {
        let mut sim = Builder::new().seed(3).build().unwrap();
        sim.block_on(async {
            let listener = TcpListener::bind("10.0.0.2:80").await.unwrap();
            let client = TcpStream::connect("10.0.0.2:80").await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let n = client.as_raw_fd() as c_uint;
            let flags = libc::CLOSE_RANGE_CLOEXEC as c_int;
            // SAFETY: only sets `FD_CLOEXEC` on the client's fd.
            assert_eq!(unsafe { libc::close_range(n, n, flags) }, 0);
            assert!(
                is_open(client.as_raw_fd()),
                "CLOSE_RANGE_CLOEXEC closed the fd"
            );
            let read = timeout(Duration::from_secs(30), server.read(vec![0u8; 8])).await;
            assert!(read.is_err(), "the peer saw a close: {read:?}");
            drop(client);
            let BufResult(read, _) = server.read(vec![0u8; 8]).await;
            assert_eq!(read.unwrap(), 0, "the peer saw no end after the real close");
        })
        .unwrap();
    });
}

/// Opens `/dev/null`, outside any simulation; for `closefrom`, above every
/// other fd.
fn dev_null(how: &str) -> c_int {
    // SAFETY: opens a file with a C string path.
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert!(fd > 2, "open failed");
    if how != "closefrom" {
        return fd;
    }
    let high = copy_high(fd);
    close_by("close", fd);
    high
}

#[test]
fn each_path_closes_a_real_file() {
    let _high = high_fds();
    for how in PATHS {
        close_by(how, dev_null(how));
    }
}

/// errno after `f`, which starts with errno set to a value no call here
/// sets.
fn errno_after(f: impl FnOnce()) -> c_int {
    // SAFETY: `__errno_location` points at this thread's errno.
    unsafe { *libc::__errno_location() = libc::ENOTRECOVERABLE };
    f();
    // SAFETY: as above.
    unsafe { *libc::__errno_location() }
}

#[test]
fn errno_is_as_the_real_call_leaves_it() {
    let _high = high_fds();
    // Successes leave errno alone.
    for how in ["close_range", "closefrom", "SYS_close", "SYS_close_range"] {
        let fd = dev_null(how);
        let errno = errno_after(|| close_only(how, fd));
        assert_eq!(errno, libc::ENOTRECOVERABLE, "close by {how} set errno");
        assert!(!is_open(fd), "close by {how} left the fd open");
    }
    // Failures set the real call's errno.
    // SAFETY: none of these calls closes anything.
    unsafe {
        let errno = errno_after(|| assert_eq!(libc::close_range(5, 3, 0), -1));
        assert_eq!(errno, libc::EINVAL);
        let errno = errno_after(|| assert_eq!(libc::syscall(libc::SYS_close, -1), -1));
        assert_eq!(errno, libc::EBADF);
        let errno = errno_after(|| assert_eq!(libc::syscall(libc::SYS_close_range, 5, 3, 0), -1));
        assert_eq!(errno, libc::EINVAL);
    }
}

/// Whether a client on another machine reads the end of the stream within
/// a second of virtual time after core 0 of the server's process closes by
/// `how` the fd of a connection core 1 accepted: fds belong to the process,
/// so the close is seen by the runtime that owns the socket, though that
/// runtime has nothing else to do and the run skips idle runtimes.
fn another_cores_close_seen(how: &'static str) -> bool {
    let _high = high_fds();
    on_fresh_thread(|| {
        let mut sim = Builder::new().seed(11).build().unwrap();
        sim.block_on(async move {
            let dc = machine::add_datacenter();
            let m = machine::add("server", dc);
            let accepted: Rc<Cell<c_int>> = Rc::new(Cell::new(-1));
            let fd = accepted.clone();
            process::Builder::new("server")
                .machine(m)
                .cores(2)
                .spawn(move || {
                    let fd = fd.clone();
                    async move {
                        let owner = fd.clone();
                        process::spawn_on_core(1, async move {
                            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                            let (conn, _) = listener.accept().await.unwrap();
                            owner.set(conn.as_raw_fd());
                            // The stream must not close the fd again.
                            std::mem::forget(conn);
                            std::future::pending::<()>().await;
                        })
                        .detach();
                        while fd.get() < 0 {
                            sleep(Duration::from_millis(1)).await;
                        }
                        close_by(how, fd.get());
                    }
                });
            sleep(Duration::from_millis(1)).await;
            let mut client = TcpStream::connect("server:80").await.unwrap();
            matches!(
                timeout(Duration::from_secs(1), client.read(vec![0u8; 8])).await,
                Ok(BufResult(Ok(0), _))
            )
        })
        .unwrap()
    })
}

#[test]
fn a_close_on_one_core_reaches_the_idle_core_that_owns_the_socket() {
    // `closefrom` would close the other runtimes' fds too.
    let missed: Vec<&str> = PATHS
        .into_iter()
        .filter(|how| *how != "closefrom" && !another_cores_close_seen(how))
        .collect();
    assert!(missed.is_empty(), "the peer missed closes by {missed:?}");
}
