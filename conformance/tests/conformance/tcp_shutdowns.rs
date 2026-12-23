//! What a TCP socket's shutdowns leave: a connection closed both ways is
//! over, and a shutdown before the socket connected is kept for the
//! connection it makes later.

use std::io::{ErrorKind, Read};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, Shutdown, SocketAddr};
use std::time::Duration;

use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn loopback(port: u16) -> SockAddr {
    SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn tcp() -> Socket {
    Socket::new(Domain::IPV4, Type::STREAM, None).unwrap()
}

fn listener() -> Socket {
    let l = tcp();
    l.bind(&loopback(0)).unwrap();
    l.listen(4).unwrap();
    l
}

fn errno<T: std::fmt::Debug>(r: std::io::Result<T>) -> Option<i32> {
    r.unwrap_err().raw_os_error()
}

/// A port nothing listens on: one a socket held and gave back.
fn closed_port() -> u16 {
    let s = tcp();
    s.bind(&loopback(0)).unwrap();
    s.local_addr().unwrap().as_socket().unwrap().port()
}

/// Lets packets on loopback arrive.
async fn settle() {
    sleep(Duration::from_millis(20)).await;
}

/// Whether this runs on the readiness-based (`polling`) driver.
fn waits_for_readiness() -> bool {
    compio::runtime::Runtime::with_current(|r| r.driver_type()) == compio::driver::DriverType::Poll
}

/// Fills `stream`'s buffers until a write waits, shuts the stream down for
/// writing, and checks that the waiting write fails with EPIPE.
async fn blocked_write_ends_with_epipe<S>(mut stream: S)
where
    S: compio::io::AsyncWrite + std::os::fd::AsRawFd + 'static,
{
    let fd = stream.as_raw_fd();
    let writer = compio::runtime::spawn(async move {
        loop {
            let compio::BufResult(r, _) = stream.write(vec![0_u8; 65_536]).await;
            if let Err(e) = r {
                return e;
            }
        }
    });
    sleep(Duration::from_millis(50)).await;
    // SAFETY: the writer task keeps the socket open until its write ends.
    #[allow(unsafe_code)]
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    socket2::SockRef::from(&fd)
        .shutdown(Shutdown::Write)
        .unwrap();
    let err = compio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("the write ends");
    assert_eq!(err.unwrap().kind(), ErrorKind::BrokenPipe);
}

/// Whether a read on `s` would wait: nothing to read, and no end of stream.
fn would_wait(s: &Socket) -> bool {
    s.set_nonblocking(true).unwrap();
    let r = s.recv(&mut [MaybeUninit::new(0); 4]);
    s.set_nonblocking(false).unwrap();
    r.is_err_and(|e| e.kind() == ErrorKind::WouldBlock)
}

conformance! {
    /// Pins: once both sides sent their FIN, a TCP socket is closed though still open: getpeername and shutdown fail with ENOTCONN, a read gives the end of the stream, a send fails with EPIPE, and a port the system picked is given back, so the socket binds again.
    async fn a_connection_closed_both_ways_is_over() {
        let l = listener();
        let mut client = tcp();
        client.connect(&l.local_addr().unwrap()).unwrap();
        let (server, _) = l.accept().unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        settle().await;
        server.shutdown(Shutdown::Write).unwrap();
        settle().await;
        for s in [&client, &server] {
            assert_eq!(errno(s.peer_addr()), Some(libc::ENOTCONN));
            assert_eq!(errno(s.shutdown(Shutdown::Both)), Some(libc::ENOTCONN));
            assert_eq!(errno(s.send(b"x")), Some(libc::EPIPE));
        }
        assert_eq!(client.read(&mut [0; 4]).unwrap(), 0);
        client.bind(&loopback(0)).unwrap();
    }

    /// Pins: a TCP socket shut down before it connected (the shutdown fails with ENOTCONN) keeps the shutdown for its connection: shut for writing, its sends fail with EPIPE and the peer reads nothing, not even the end of the stream; shut for reading, it reads the end of the stream.
    async fn a_shutdown_before_connecting_shuts_the_connection() {
        let l = listener();
        let c = tcp();
        assert_eq!(errno(c.shutdown(Shutdown::Write)), Some(libc::ENOTCONN));
        c.connect(&l.local_addr().unwrap()).unwrap();
        let (server, _) = l.accept().unwrap();
        assert_eq!(errno(c.send(b"x")), Some(libc::EPIPE));
        settle().await;
        assert!(would_wait(&server));

        let mut c = tcp();
        assert_eq!(errno(c.shutdown(Shutdown::Read)), Some(libc::ENOTCONN));
        c.connect(&l.local_addr().unwrap()).unwrap();
        let (_server, _) = l.accept().unwrap();
        assert_eq!(c.read(&mut [0; 4]).unwrap(), 0);
    }

    /// Pins: a connect that fails forgets a shutdown made before it: the connection made next sends.
    async fn a_failed_connect_forgets_a_shutdown() {
        let l = listener();
        let c = tcp();
        assert_eq!(errno(c.shutdown(Shutdown::Write)), Some(libc::ENOTCONN));
        assert_eq!(errno(c.connect(&loopback(closed_port()))), Some(libc::ECONNREFUSED));
        c.connect(&l.local_addr().unwrap()).unwrap();
        assert_eq!(c.send(b"x").unwrap(), 1);
    }

    /// Pins: a TCP socket shut down for writing can't connect to itself (ECONNABORTED); the connection it began holds its address in TIME_WAIT, so another socket can't bind it, while the socket forgets the shutdown and binds again.
    async fn a_socket_shut_for_writing_cannot_connect_to_itself() {
        let s = tcp();
        s.bind(&loopback(0)).unwrap();
        let name = s.local_addr().unwrap();
        assert_eq!(errno(s.shutdown(Shutdown::Write)), Some(libc::ENOTCONN));
        assert_eq!(errno(s.connect(&name)), Some(libc::ECONNABORTED));
        assert_eq!(errno(tcp().bind(&name)), Some(libc::EADDRINUSE));
        s.bind(&loopback(0)).unwrap();
        s.connect(&s.local_addr().unwrap()).unwrap();
    }

    /// Pins: a write waiting for room on a full buffer fails with EPIPE when its own socket shuts down writing, TCP or Unix. A Unix socket not on the readiness-based driver: Linux reports it neither writable nor hung up, so that driver never tries the write again.
    async fn a_blocked_write_fails_when_its_socket_shuts_down_writing() {
        let l = compio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = compio::net::TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (_server, _) = l.accept().await.unwrap();
        blocked_write_ends_with_epipe(client).await;
        if waits_for_readiness() {
            return;
        }
        let dir = compio_sim_conformance::Scratch::new();
        let path = dir.join("sock");
        let ul = compio::net::UnixListener::bind(&path).await.unwrap();
        let client = compio::net::UnixStream::connect(&path).await.unwrap();
        let (_server, _) = ul.accept().await.unwrap();
        blocked_write_ends_with_epipe(client).await;
    }

    /// Pins: an RST that answers our write after the peer's FIN (CLOSE_WAIT) leaves EPIPE, not ECONNRESET: SO_ERROR reads EPIPE once, a read sees the FIN (0) whether before or after SO_ERROR, and a write fails with EPIPE.
    async fn a_reset_after_the_peers_fin_leaves_epipe() {
        let l = listener();
        let name = l.local_addr().unwrap();
        for read_first in [false, true] {
            let c = tcp();
            c.connect(&name).unwrap();
            drop(l.accept().unwrap().0);
            settle().await;
            // The peer is gone: it answers with an RST.
            assert_eq!(c.send(&[7; 100]).unwrap(), 100);
            settle().await;
            let mut buf = [MaybeUninit::uninit(); 8];
            if read_first {
                assert_eq!(c.recv(&mut buf).unwrap(), 0);
            }
            let err = c.take_error().unwrap().expect("the reset is pending");
            assert_eq!(err.raw_os_error(), Some(libc::EPIPE));
            assert!(c.take_error().unwrap().is_none());
            assert_eq!(c.recv(&mut buf).unwrap(), 0);
            assert_eq!(errno(c.send(b"x")), Some(libc::EPIPE));
        }
    }

    /// Pins: an RST after our own shutdown for writing (the peer closes with our data unread) is reported by the next write, ECONNRESET, before EPIPE, as `sk_stream_error` returns a pending error; or by the next read, which then sees the end. Either way, a read after it returns 0.
    async fn a_reset_after_our_own_shutdown_is_reported_once() {
        let l = listener();
        let name = l.local_addr().unwrap();
        for read_first in [false, true] {
            let c = tcp();
            c.connect(&name).unwrap();
            let (s, _) = l.accept().unwrap();
            assert_eq!(c.send(b"unread").unwrap(), 6);
            c.shutdown(Shutdown::Write).unwrap();
            settle().await;
            drop(s);
            settle().await;
            let mut buf = [MaybeUninit::uninit(); 8];
            if read_first {
                assert_eq!(errno(c.recv(&mut buf)), Some(libc::ECONNRESET));
            } else {
                assert_eq!(errno(c.send(b"x")), Some(libc::ECONNRESET));
            }
            assert_eq!(c.recv(&mut buf).unwrap(), 0);
            assert_eq!(errno(c.send(b"x")), Some(libc::EPIPE));
            assert!(c.take_error().unwrap().is_none());
        }
    }

    /// Pins: a connection reset while it waits in the accept queue is still accepted: what the client sent before its abortive close (SO_LINGER zero) reads first, then the read fails with ECONNRESET, getpeername with ENOTCONN, and a write with EPIPE. With nothing sent, the first read fails. A graceful close instead leaves the data, then the end, and the peer.
    async fn a_connection_reset_in_the_accept_queue_is_accepted_reset() {
        let l = listener();
        let name = l.local_addr().unwrap();
        l.set_nonblocking(true).unwrap();
        for (sent, abort) in [(true, true), (false, true), (true, false)] {
            let c = tcp();
            c.connect(&name).unwrap();
            if sent {
                assert_eq!(c.send(b"abc").unwrap(), 3);
            }
            settle().await;
            if abort {
                c.set_linger(Some(Duration::ZERO)).unwrap();
            }
            drop(c);
            settle().await;
            let (s, _) = l.accept().unwrap();
            s.set_nonblocking(true).unwrap();
            let (mut got, mut buf) = (0, [MaybeUninit::uninit(); 8]);
            let end = loop {
                match s.recv(&mut buf) {
                    Ok(0) => break None,
                    Ok(n) => got += n,
                    Err(e) => break e.raw_os_error(),
                }
            };
            assert_eq!(got, if sent { 3 } else { 0 }, "sent {sent}, abort {abort}");
            if abort {
                assert_eq!(end, Some(libc::ECONNRESET));
                assert_eq!(errno(s.peer_addr()), Some(libc::ENOTCONN));
                assert_eq!(errno(s.send(b"x")), Some(libc::EPIPE));
            } else {
                assert_eq!(end, None);
                assert!(s.peer_addr().is_ok());
            }
        }
    }

    /// Pins: the peer of an abortive close (SO_LINGER zero), or of a close with its data unread, reads what was sent before it, then ECONNRESET, then the end, however late it reads: the closed side sends nothing after its RST.
    async fn a_reset_peer_reads_its_reset_after_the_data() {
        for abort in [true, false] {
            let l = listener();
            let a = tcp();
            a.connect(&l.local_addr().unwrap()).unwrap();
            let (mut b, _) = l.accept().unwrap();
            a.send(b"before").unwrap();
            if abort {
                a.set_linger(Some(Duration::ZERO)).unwrap();
            } else {
                b.send(b"unread").unwrap();
            }
            settle().await;
            drop(a);
            // Read late.
            settle().await;
            settle().await;
            let mut got = 0;
            let mut buf = [0u8; 64];
            let err = loop {
                match b.read(&mut buf) {
                    Ok(0) => panic!("the end before the reset (abort {abort})"),
                    Ok(n) => got += n,
                    Err(e) => break e.raw_os_error(),
                }
            };
            assert_eq!(got, 6, "abort {abort}");
            assert_eq!(err, Some(libc::ECONNRESET), "abort {abort}");
            assert_eq!(b.read(&mut buf).unwrap(), 0, "abort {abort}");
        }
    }

    /// Pins: a send on a TCP socket that is neither connected nor connecting fails with EPIPE (Linux's sk_stream_wait_connect), not ENOTCONN: a new socket, a listener, and a listener a shutdown for reading stopped.
    async fn a_send_without_a_connection_fails_with_epipe() {
        let fresh = tcp();
        assert_eq!(errno(fresh.send(b"x")), Some(libc::EPIPE));
        let l = listener();
        assert_eq!(errno(l.send(b"x")), Some(libc::EPIPE));
        l.shutdown(Shutdown::Read).unwrap();
        assert_eq!(errno(l.send(b"x")), Some(libc::EPIPE));
    }

    /// Pins: a TCP socket that isn't connected, once shut down for reading (the shutdown fails with ENOTCONN but is kept), reads the end of the stream, a peek included; shut down for writing only, a read still fails with ENOTCONN. Stopping a listener forgets an earlier shutdown, so it fails with ENOTCONN again until the next one.
    async fn a_read_after_shutting_down_an_idle_socket_reads_the_end() {
        let mut buf = [MaybeUninit::uninit(); 4];
        let s = tcp();
        assert_eq!(errno(s.shutdown(Shutdown::Write)), Some(libc::ENOTCONN));
        assert_eq!(errno(s.recv(&mut buf)), Some(libc::ENOTCONN));
        assert_eq!(errno(s.shutdown(Shutdown::Read)), Some(libc::ENOTCONN));
        assert_eq!(s.recv(&mut buf).unwrap(), 0);
        assert_eq!(s.peek(&mut buf).unwrap(), 0);

        let l = listener();
        l.shutdown(Shutdown::Both).unwrap();
        assert_eq!(errno(l.recv(&mut buf)), Some(libc::ENOTCONN));
        assert_eq!(errno(l.shutdown(Shutdown::Read)), Some(libc::ENOTCONN));
        assert_eq!(l.recv(&mut buf).unwrap(), 0);
    }

    /// Pins: data reaching a TCP socket shut down both ways (its FIN sent, and shut for reading) aborts the connection, as RFC 1122 asks and Linux does (TCPABORTONDATA): the socket reads ECONNRESET, and its peer, which had its FIN, gets an RST that leaves EPIPE as its error and reads the end. Shut down for writing only, the socket takes the data.
    async fn data_to_a_socket_shut_both_ways_aborts_it() {
        for read_shut in [true, false] {
            let l = listener();
            let c = tcp();
            c.connect(&l.local_addr().unwrap()).unwrap();
            let (s, _) = l.accept().unwrap();
            s.shutdown(Shutdown::Write).unwrap();
            if read_shut {
                s.shutdown(Shutdown::Read).unwrap();
            }
            settle().await;
            c.send(b"late").unwrap();
            settle().await;
            s.set_nonblocking(true).unwrap();
            c.set_nonblocking(true).unwrap();
            let mut buf = [MaybeUninit::uninit(); 8];
            if read_shut {
                assert_eq!(errno(s.recv(&mut buf)), Some(libc::ECONNRESET));
                assert_eq!(errno(s.shutdown(Shutdown::Both)), Some(libc::ENOTCONN));
                assert_eq!(c.take_error().unwrap().and_then(|e| e.raw_os_error()), Some(libc::EPIPE));
                assert_eq!(c.recv(&mut buf).unwrap(), 0);
                assert_eq!(errno(c.send(b"x")), Some(libc::EPIPE));
            } else {
                let mut got = 0;
                while let Ok(n @ 1..) = s.recv(&mut buf) {
                    got += n;
                }
                assert_eq!(got, 4);
                assert!(c.take_error().unwrap().is_none());
                assert_eq!(c.send(b"x").unwrap(), 1);
            }
        }
    }

    /// Pins: a TCP write of nothing sends nothing: after the peer closed, a zero-length send returns 0 and draws no RST, so the connection stays half-closed (no pending error, shutdown succeeds). A write of data then draws the RST, as before.
    async fn a_write_of_nothing_to_a_closed_peer_draws_no_reset() {
        let l = listener();
        let c = tcp();
        c.connect(&l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        drop(s);
        settle().await;
        assert_eq!(c.send(b"").unwrap(), 0);
        settle().await;
        assert!(c.take_error().unwrap().is_none());
        c.shutdown(Shutdown::Read).unwrap();
        assert_eq!(c.send(b"x").unwrap(), 1);
        settle().await;
        assert_eq!(c.take_error().unwrap().and_then(|e| e.raw_os_error()), Some(libc::EPIPE));
    }
}
