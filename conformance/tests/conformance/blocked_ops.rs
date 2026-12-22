//! A read or an accept that waits, and what a change to its socket, or to
//! the peer, does to it: a shutdown of the reading side ends a read with
//! the end of the stream and an accept with EINVAL, while changes that
//! don't concern the wait leave it waiting.

use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::time::Duration;

use compio::BufResult;
use compio::io::AsyncRead;
use compio::net::{TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream};
use compio::runtime::JoinHandle;
use compio::time::{sleep, timeout};
use compio_sim_conformance::{Scratch, conformance};
use socket2::SockRef;

/// Shuts `fd` down `how`, ignoring the result: the socket is held by a
/// task that waits on it.
fn shut(fd: RawFd, how: Shutdown) {
    // SAFETY: the waiting task keeps the socket open.
    #[allow(unsafe_code)]
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let _ = SockRef::from(&fd).shutdown(how);
}

/// What `wait` gives once `event` happened: its result, or "waits" if it
/// is still waiting after a while. `unblock` then ends a wait that went
/// on, so the task finishes.
async fn after(
    wait: JoinHandle<io::Result<usize>>,
    event: impl FnOnce(),
    unblock: impl FnOnce(),
) -> String {
    sleep(Duration::from_millis(50)).await;
    event();
    match timeout(Duration::from_millis(300), wait).await {
        Ok(r) => match r.expect("the task") {
            Ok(n) => format!("ok {n}"),
            Err(e) => format!("errno {:?}", e.raw_os_error()),
        },
        Err(_) => {
            unblock();
            sleep(Duration::from_millis(50)).await;
            "waits".into()
        }
    }
}

/// Whether this runs on the readiness-based (`polling`) driver. Linux
/// wakes a waiting call on some shutdowns without always reporting the
/// socket ready, so that driver may not see the call end: a UDP socket
/// shut down for reading, and a Unix listener shut down for reading.
fn waits_for_readiness() -> bool {
    compio::runtime::Runtime::with_current(|r| r.driver_type()) == compio::driver::DriverType::Poll
}

fn read_on<S: AsyncRead + 'static>(mut s: S) -> JoinHandle<io::Result<usize>> {
    compio::runtime::spawn(async move {
        let BufResult(r, _) = s.read(Vec::with_capacity(8)).await;
        r
    })
}

async fn tcp_pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
    let (b, _) = l.accept().await.unwrap();
    (a, b)
}

async fn unix_pair(dir: &Scratch) -> (UnixStream, UnixStream) {
    let path = dir.join("sock");
    let l = UnixListener::bind(&path).await.unwrap();
    let a = UnixStream::connect(&path).await.unwrap();
    let (b, _) = l.accept().await.unwrap();
    (a, b)
}

conformance! {
    /// Pins: a TCP read that waits ends with 0 when its socket shuts down reading or the peer shuts down writing or closes, and with ECONNRESET when the peer resets; its own write shutdown, or the peer's read shutdown, leaves it waiting.
    async fn a_waiting_tcp_read() {
        for (event, expected) in [("own read", "ok 0"), ("own write", "waits"), ("peer write", "ok 0"), ("peer read", "waits"), ("peer close", "ok 0"), ("peer reset", "errno Some(104)")] {
            let (a, b) = tcp_pair().await;
            let fd = a.as_raw_fd();
            let wait = read_on(a);
            let mut b = Some(b);
            let got = after(
                wait,
                || match event {
                    "own read" => shut(fd, Shutdown::Read),
                    "own write" => shut(fd, Shutdown::Write),
                    "peer write" => shut(b.as_ref().unwrap().as_raw_fd(), Shutdown::Write),
                    "peer read" => shut(b.as_ref().unwrap().as_raw_fd(), Shutdown::Read),
                    "peer reset" => {
                        let peer = b.take().unwrap();
                        SockRef::from(&peer).set_linger(Some(Duration::ZERO)).unwrap();
                        drop(peer);
                    }
                    _ => drop(b.take()),
                },
                || shut(fd, Shutdown::Read),
            )
            .await;
            assert_eq!(got, expected, "{event}");
        }
    }

    /// Pins: a Unix stream read that waits behaves as a TCP one: it ends with 0 when its socket shuts down reading or the peer shuts down writing or closes, and waits on otherwise.
    async fn a_waiting_unix_stream_read() {
        for (event, expected) in [("own read", "ok 0"), ("own write", "waits"), ("peer write", "ok 0"), ("peer read", "waits"), ("peer close", "ok 0")] {
            let dir = Scratch::new();
            let (a, b) = unix_pair(&dir).await;
            let fd = a.as_raw_fd();
            let wait = read_on(a);
            let mut b = Some(b);
            let got = after(
                wait,
                || match event {
                    "own read" => shut(fd, Shutdown::Read),
                    "own write" => shut(fd, Shutdown::Write),
                    "peer write" => shut(b.as_ref().unwrap().as_raw_fd(), Shutdown::Write),
                    "peer read" => shut(b.as_ref().unwrap().as_raw_fd(), Shutdown::Read),
                    _ => drop(b.take()),
                },
                || shut(fd, Shutdown::Read),
            )
            .await;
            assert_eq!(got, expected, "{event}");
        }
    }

    /// Pins: a UDP receive that waits ends with 0 when its socket shuts down reading, connected or not; a write shutdown leaves it waiting.
    async fn a_waiting_udp_receive() {
        for (connected, how, expected) in [(false, Shutdown::Read, "ok 0"), (true, Shutdown::Read, "ok 0"), (true, Shutdown::Write, "waits"), (true, Shutdown::Both, "ok 0")] {
            if waits_for_readiness() && how != Shutdown::Write {
                continue;
            }
            let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            if connected {
                a.connect(b.local_addr().unwrap()).await.unwrap();
            }
            let fd = a.as_raw_fd();
            let wait = compio::runtime::spawn(async move {
                let BufResult(r, _) = a.recv(Vec::with_capacity(8)).await;
                r
            });
            let got = after(wait, || shut(fd, how), || shut(fd, Shutdown::Read)).await;
            assert_eq!(got, expected, "connected {connected}, {how:?}");
        }
    }

    /// Pins: an accept that waits fails with EINVAL when its listener shuts down reading (alone or with writing), TCP or Unix; a write shutdown alone leaves a TCP accept waiting.
    async fn a_waiting_accept() {
        for (unix, how, expected) in [(false, Shutdown::Read, "errno Some(22)"), (false, Shutdown::Write, "waits"), (false, Shutdown::Both, "errno Some(22)"), (true, Shutdown::Read, "errno Some(22)"), (true, Shutdown::Both, "errno Some(22)")] {
            if waits_for_readiness() && unix {
                continue;
            }
            let dir = Scratch::new();
            let (fd, wait) = if unix {
                let l = UnixListener::bind(dir.join("sock")).await.unwrap();
                let fd = l.as_raw_fd();
                (fd, compio::runtime::spawn(async move { l.accept().await.map(|_| 0) }))
            } else {
                let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let fd = l.as_raw_fd();
                (fd, compio::runtime::spawn(async move { l.accept().await.map(|_| 0) }))
            };
            let got = after(wait, || shut(fd, how), || shut(fd, Shutdown::Read)).await;
            assert_eq!(got, expected, "unix {unix}, {how:?}");
        }
    }

    /// Pins: a Unix listener whose path was unlinked and bound by another listener (a graceful restart) was never shut down: its accept keeps waiting, while the new listener gets the connections.
    async fn a_unix_listener_whose_path_was_taken_keeps_waiting() {
        let dir = Scratch::new();
        let path = dir.join("sock");
        let old = UnixListener::bind(&path).await.unwrap();
        let fd = old.as_raw_fd();
        compio::fs::remove_file(&path).await.unwrap();
        let new = UnixListener::bind(&path).await.unwrap();
        let _client = UnixStream::connect(&path).await.unwrap();
        new.accept().await.unwrap();
        // The old listener, never shut down, waits for connections still.
        let wait = compio::runtime::spawn(async move { old.accept().await.map(|_| 0) });
        let got = after(wait, || {}, || shut(fd, Shutdown::Read)).await;
        assert_eq!(got, "waits");
    }
}
