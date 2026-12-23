//! Where Linux's Unix sockets differ from IP ones: a datagram socket finds
//! its peer, a socket, when it connects or sends; connecting and sending
//! name no one; a peer is named as it is when asked; and errors and
//! shutdowns follow af_unix's rules.

use std::io::Read;
use std::mem::MaybeUninit;
use std::net::Shutdown;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use compio::BufResult;
use compio::io::AsyncWrite;
use compio::net::{UnixListener, UnixStream};
use compio::time::sleep;
use compio_sim_conformance::{Scratch, conformance};
use socket2::{Domain, SockAddr, SockAddrStorage, SockRef, Socket, Type};

/// An abstract name no other test uses.
fn fresh_name() -> SockAddr {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    SockAddr::unix(format!("\0csim-rules-{}-{n}", std::process::id())).unwrap()
}

fn family_only() -> SockAddr {
    let mut storage = SockAddrStorage::zeroed();
    // SAFETY: a zeroed storage is a valid sockaddr_storage, and its family
    // field is the first two bytes on Linux.
    #[allow(unsafe_code)]
    unsafe {
        let family = std::ptr::from_mut(&mut storage).cast::<libc::sa_family_t>();
        *family = libc::AF_UNIX as libc::sa_family_t;
        SockAddr::new(storage, size_of::<libc::sa_family_t>() as libc::socklen_t)
    }
}

fn unix(ty: Type) -> Socket {
    Socket::new(Domain::UNIX, ty.nonblocking(), None).unwrap()
}

fn named(ty: Type) -> (Socket, SockAddr) {
    let s = unix(ty);
    let name = fresh_name();
    s.bind(&name).unwrap();
    (s, name)
}

fn errno<T: std::fmt::Debug>(r: std::io::Result<T>) -> Option<i32> {
    r.unwrap_err().raw_os_error()
}

/// The next datagram or bytes on `s`, and who sent them.
fn recv_from(s: &Socket) -> std::io::Result<(usize, SockAddr)> {
    s.recv_from(&mut [MaybeUninit::new(0); 64])
}

async fn settle() {
    sleep(Duration::from_millis(20)).await;
}

/// Whether this runs on the readiness-based (`polling`) driver.
fn waits_for_readiness() -> bool {
    compio::runtime::Runtime::with_current(|r| r.driver_type()) == compio::driver::DriverType::Poll
}

/// Writes to `stream` until a write fails, and gives that error: a full
/// buffer keeps the last write waiting.
async fn write_until_error(mut stream: impl AsyncWrite) -> std::io::Error {
    loop {
        let BufResult(r, _) = stream.write(vec![0_u8; 65_536]).await;
        if let Err(e) = r {
            return e;
        }
    }
}

conformance! {
    /// Pins: a Unix datagram socket finds its peer when it connects or sends: a name nobody bound is refused (ECONNREFUSED), a missing path is ENOENT; with no peer a send fails with ENOTCONN, or EPIPE once shut for writing; and connecting or sending leaves the socket unnamed, free to bind (a bind naming only the family on a bound socket succeeds too).
    async fn a_unix_datagram_socket_finds_its_peer_at_once() {
        let s = unix(Type::DGRAM);
        assert_eq!(errno(s.connect(&fresh_name())), Some(libc::ECONNREFUSED));
        assert_eq!(errno(s.send_to(b"x", &fresh_name())), Some(libc::ECONNREFUSED));
        let missing = SockAddr::unix("/nonexistent-csim-dir/socket").unwrap();
        assert_eq!(errno(s.connect(&missing)), Some(libc::ENOENT));
        assert_eq!(errno(s.send(b"x")), Some(libc::ENOTCONN));
        let (_peer, to) = named(Type::DGRAM);
        s.connect(&to).unwrap();
        s.send(b"x").unwrap();
        assert!(s.local_addr().unwrap().is_unnamed());
        s.bind(&fresh_name()).unwrap();
        s.bind(&family_only()).unwrap();
        let shut = unix(Type::DGRAM);
        shut.shutdown(Shutdown::Write).unwrap();
        assert_eq!(errno(shut.send(b"x")), Some(libc::EPIPE));
    }

    /// Pins: a Unix datagram socket connected to another takes nothing from a third (EPERM), nor does one shut down for reading (EPIPE).
    async fn a_unix_datagram_socket_takes_only_from_its_peer() {
        let (a, a_name) = named(Type::DGRAM);
        let (_b, b_name) = named(Type::DGRAM);
        a.connect(&b_name).unwrap();
        let c = unix(Type::DGRAM);
        assert_eq!(errno(c.send_to(b"x", &a_name)), Some(libc::EPERM));
        assert_eq!(errno(c.connect(&a_name)), Some(libc::EPERM));
        let (d, d_name) = named(Type::DGRAM);
        d.shutdown(Shutdown::Read).unwrap();
        assert_eq!(errno(c.send_to(b"x", &d_name)), Some(libc::EPIPE));
    }

    /// Pins: a Unix datagram socket is connected to a socket, not to its name: when that socket closes, a send fails with ECONNREFUSED, even if another socket took the name, and the socket is no longer connected, its received datagrams dropped.
    async fn a_unix_datagram_connection_is_to_a_socket() {
        let (peer, name) = named(Type::DGRAM);
        let (s, s_name) = named(Type::DGRAM);
        s.connect(&name).unwrap();
        peer.send_to(b"in", &s_name).unwrap();
        settle().await;
        drop(peer);
        let new = unix(Type::DGRAM);
        new.bind(&name).unwrap();
        assert_eq!(errno(s.send(b"x")), Some(libc::ECONNREFUSED));
        assert_eq!(errno(s.peer_addr()), Some(libc::ENOTCONN));
        assert_eq!(errno(recv_from(&s)), Some(libc::EAGAIN));
    }

    /// Pins: a Unix datagram socket that connects elsewhere drops what it received, and a former peer still connected back to it gets ECONNRESET.
    async fn leaving_a_unix_datagram_peer_drops_what_was_received() {
        let (a, a_name) = named(Type::DGRAM);
        let (b, b_name) = named(Type::DGRAM);
        let (_c, c_name) = named(Type::DGRAM);
        a.connect(&b_name).unwrap();
        b.connect(&a_name).unwrap();
        b.send(b"x").unwrap();
        settle().await;
        a.connect(&c_name).unwrap();
        assert_eq!(errno(recv_from(&a)), Some(libc::EAGAIN));
        assert_eq!(b.take_error().unwrap().and_then(|e| e.raw_os_error()), Some(libc::ECONNRESET));
    }

    /// Pins: a Unix datagram's sender is named as it is when the datagram is read: unnamed gives no address at all, and a sender that bound since reads as its new name.
    async fn a_unix_sender_is_named_when_read() {
        let (r, r_name) = named(Type::DGRAM);
        let s = unix(Type::DGRAM);
        s.send_to(b"1", &r_name).unwrap();
        s.send_to(b"2", &r_name).unwrap();
        settle().await;
        let (_, from) = recv_from(&r).unwrap();
        assert_eq!(from.len(), 0, "no address");
        let s_name = fresh_name();
        s.bind(&s_name).unwrap();
        let (_, from) = recv_from(&r).unwrap();
        assert_eq!(from.as_abstract_namespace(), s_name.as_abstract_namespace());
    }

    /// Pins: Unix stream errors: a read on a socket that isn't connected (or listens) is EINVAL; a listener that connects is EINVAL, but a name no listener holds is refused first; a stream names its peer when it reads; and a client named after it connected is accepted under that name.
    async fn unix_stream_calls_answer_as_af_unix_does() {
        let idle = unix(Type::STREAM);
        assert_eq!(errno(recv_from(&idle)), Some(libc::EINVAL));
        let (l, l_name) = named(Type::STREAM);
        l.listen(8).unwrap();
        assert_eq!(errno(recv_from(&l)), Some(libc::EINVAL));
        assert_eq!(errno(l.connect(&l_name)), Some(libc::EINVAL));
        assert_eq!(errno(l.connect(&fresh_name())), Some(libc::ECONNREFUSED));
        let c = unix(Type::STREAM);
        c.connect(&l_name).unwrap();
        let c_name = fresh_name();
        c.bind(&c_name).unwrap();
        let (server, from) = l.accept().unwrap();
        assert_eq!(from.as_abstract_namespace(), c_name.as_abstract_namespace());
        server.send(b"x").unwrap();
        settle().await;
        let (_, from) = recv_from(&c).unwrap();
        assert_eq!(from.as_abstract_namespace(), l_name.as_abstract_namespace());
    }

    /// Pins: Unix stream shutdowns: a peer shut down for reading fails sends with EPIPE; a socket shut down before it connected keeps the shutdown (a read gives the end of the stream), and one shut down for reading before it listened refuses connections.
    async fn unix_stream_shutdowns_hold() {
        let (l, l_name) = named(Type::STREAM);
        l.listen(8).unwrap();
        let mut c = unix(Type::STREAM);
        c.shutdown(Shutdown::Read).unwrap();
        c.connect(&l_name).unwrap();
        let (server, _) = l.accept().unwrap();
        assert_eq!(errno(server.send(b"x")), Some(libc::EPIPE));
        c.set_nonblocking(false).unwrap();
        assert_eq!(c.read(&mut [0; 4]).unwrap(), 0);
        let (refusing, r_name) = named(Type::STREAM);
        refusing.shutdown(Shutdown::Read).unwrap();
        refusing.listen(8).unwrap();
        assert_eq!(errno(unix(Type::STREAM).connect(&r_name)), Some(libc::ECONNREFUSED));
    }

    /// Pins: a Unix stream write waiting for room on a full buffer fails with EPIPE when the peer shuts down reading. Not on the readiness-based driver: Linux reports such a socket neither writable nor hung up, so that driver never tries the write again (a blocking write and io_uring see EPIPE).
    async fn a_blocked_unix_write_fails_when_the_peer_stops_reading() {
        if waits_for_readiness() {
            return;
        }
        let dir = Scratch::new();
        let path = dir.join("sock");
        let listener = UnixListener::bind(&path).await.unwrap();
        let client = UnixStream::connect(&path).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let writer = compio::runtime::spawn(write_until_error(client));
        sleep(Duration::from_millis(50)).await;
        SockRef::from(&server).shutdown(Shutdown::Read).unwrap();
        let err = compio::time::timeout(Duration::from_secs(5), writer).await.expect("the write ends");
        assert_eq!(err.unwrap().kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// Pins: a Unix datagram carries at most the sender's send buffer less 32 bytes (`SO_SNDBUF` as read back, connected or not); one byte more fails with EMSGSIZE, checked before the destination is looked for.
    async fn a_unix_datagram_is_limited_by_the_send_buffer() {
        let dir = Scratch::new();
        let receiver = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        let to = SockAddr::unix(dir.join("r")).unwrap();
        receiver.bind(&to).unwrap();
        receiver.set_nonblocking(true).unwrap();
        receiver.set_recv_buffer_size(1 << 20).unwrap();
        let mut buf = vec![MaybeUninit::<u8>::uninit(); 1 << 20];
        for (sndbuf, connect) in [(Some(4096), false), (Some(4096), true), (None, false)] {
            for extra in [0, 1] {
                let sender = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
                sender.set_nonblocking(true).unwrap();
                if let Some(n) = sndbuf {
                    sender.set_send_buffer_size(n).unwrap();
                }
                let len = sender.send_buffer_size().unwrap() - 32 + extra;
                let sent = if connect {
                    sender.connect(&to).unwrap();
                    sender.send(&vec![0u8; len])
                } else {
                    sender.send_to(&vec![0u8; len], &to)
                };
                match extra {
                    0 => assert_eq!(sent.unwrap(), len),
                    _ => assert_eq!(sent.unwrap_err().raw_os_error(), Some(libc::EMSGSIZE)),
                }
                while receiver.recv(&mut buf).is_ok() {}
            }
        }
        let sender = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        let len = sender.send_buffer_size().unwrap() - 31;
        let missing = SockAddr::unix(dir.join("missing")).unwrap();
        let err = sender.send_to(&vec![0u8; len], &missing).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EMSGSIZE));
    }
}
