//! TCP stream and listener semantics.

use std::cell::Cell;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream};
use compio_sim_conformance::conformance;

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

/// Returns a connected (client, server) pair. The handshake completes from
/// the listen backlog, so connecting before accepting does not deadlock.
async fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    (client, server)
}
/// A listener on a fresh loopback port, with `SO_REUSEADDR` set as given
/// (`TcpListener::bind` always sets it).
async fn listener(reuse_addr: bool) -> TcpListener {
    let socket = TcpSocket::new_v4().await.unwrap();
    socket.set_reuseaddr(reuse_addr).unwrap();
    socket.bind(ANY_LOCAL.into()).await.unwrap();
    socket.listen(16).await.unwrap()
}

/// Binds a new socket to `addr`, with `SO_REUSEADDR` set as given.
async fn bind_again(addr: SocketAddr, reuse_addr: bool) -> std::io::Result<TcpSocket> {
    let socket = TcpSocket::new_v4().await.unwrap();
    socket.set_reuseaddr(reuse_addr).unwrap();
    socket.bind(addr).await.map(|()| socket)
}

/// Connects to `listener` and accepts: (client, server).
async fn connect_to(listener: &TcpListener) -> (TcpStream, TcpStream) {
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    (client, server)
}

/// Closes the connection from `first`'s side, waits for the other side to
/// see the end of the stream and closes it too, which leaves `first` in
/// TIME_WAIT.
async fn close_first(first: TcpStream, mut second: TcpStream) {
    first.close().await.unwrap();
    let compio::BufResult(n, _) = second.read(vec![0u8; 16]).await;
    assert_eq!(n.unwrap(), 0, "the second side sees the end of the stream");
    second.close().await.unwrap();
    // Let the last FIN reach the side that closed first.
    compio::time::sleep(Duration::from_millis(20)).await;
}

/// Writes until the write fails, returning the error.
async fn write_until_error(stream: &mut TcpStream) -> std::io::Error {
    for _ in 0..1000 {
        let compio::BufResult(res, _) = stream.write(vec![7u8; 64 * 1024]).await;
        if let Err(e) = res {
            return e;
        }
        compio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("write never failed");
}

conformance! {
    /// Pins: binding port 0 assigns a non-zero ephemeral port on the requested IP.
    async fn bind_port_zero_assigns_port() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(addr.port(), 0);
    }

    /// Pins: binding a second listener to an address already listening fails with AddrInUse.
    async fn bind_in_use_is_addr_in_use() {
        let first = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let addr = first.local_addr().unwrap();
        let err = TcpListener::bind(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: connecting to a port with no listener fails with ConnectionRefused.
    async fn connect_without_listener_is_refused() {
        let addr = TcpListener::bind(ANY_LOCAL).await.unwrap().local_addr().unwrap();
        // The listener is dropped (closed) here; nothing listens on `addr`.
        let err = TcpStream::connect(addr).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    }

    /// Pins: connect completes before the server calls accept (the backlog holds it).
    async fn connect_completes_before_accept() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, peer) = listener.accept().await.unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        assert_eq!(server.peer_addr().unwrap(), client.local_addr().unwrap());
    }

    /// Pins: local_addr/peer_addr of the two ends mirror each other; accept returns the client address.
    async fn addresses_mirror() {
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let laddr = listener.local_addr().unwrap();
        let client = TcpStream::connect(laddr).await.unwrap();
        let (server, from) = listener.accept().await.unwrap();
        assert_eq!(client.peer_addr().unwrap(), laddr);
        assert_eq!(server.local_addr().unwrap(), laddr);
        assert_eq!(server.peer_addr().unwrap(), client.local_addr().unwrap());
        assert_eq!(from, client.local_addr().unwrap());
        assert_ne!(client.local_addr().unwrap().port(), 0);
    }

    /// Pins: bytes arrive in order and intact across the stream.
    async fn send_recv_roundtrip() {
        let (mut c, mut s) = pair().await;
        let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        let writer = compio::runtime::spawn(async move {
            c.write_all(data).await.0.unwrap();
            c
        });
        let compio::BufResult(res, got) = s.read_exact(vec![0u8; 100_000]).await;
        res.unwrap();
        let expect: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
        assert_eq!(got, expect);
        drop(writer.await.unwrap());
    }

    /// Pins: read returns as soon as some bytes are available, never more than the buffer holds.
    async fn read_is_partial() {
        let (mut c, mut s) = pair().await;
        c.write_all(b"0123456789").await.0.unwrap();
        // A short buffer gets at most its capacity.
        let compio::BufResult(first, buf) = s.read(Vec::with_capacity(4)).await;
        let first = first.unwrap();
        assert!((1..=4).contains(&first), "read {first}");
        assert_eq!(&buf[..], &b"0123"[..first]);
        // A large buffer does not wait to be filled.
        let compio::BufResult(n, buf) = s.read(Vec::with_capacity(100)).await;
        let n = n.unwrap();
        assert!((1..=10 - first).contains(&n), "read {n}");
        assert_eq!(&buf[..], &b"0123456789"[first..first + n]);
    }

    /// Pins: after the peer closes, buffered data is still readable, then read returns 0 (EOF) repeatedly.
    async fn peer_close_reads_data_then_eof() {
        let (mut c, mut s) = pair().await;
        c.write_all(b"bye").await.0.unwrap();
        drop(c);
        let compio::BufResult(res, buf) = s.read_exact(vec![0u8; 3]).await;
        res.unwrap();
        assert_eq!(buf, b"bye");
        for _ in 0..2 {
            let compio::BufResult(n, _) = s.read(Vec::with_capacity(16)).await;
            assert_eq!(n.unwrap(), 0);
        }
    }

    /// Pins: the first write after the peer closed is accepted; once its RST arrives, writes fail with BrokenPipe.
    async fn write_after_peer_close_errors() {
        let (mut c, s) = pair().await;
        drop(s);
        let compio::BufResult(n, _) = c.write(b"x".to_vec()).await;
        assert_eq!(n.unwrap(), 1);
        let err = write_until_error(&mut c).await;
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    }

    /// Pins: a peer closing with unread data in its receive buffer resets: our read fails with ConnectionReset.
    async fn close_with_unread_data_resets() {
        let (c, mut s) = pair().await;
        s.write_all(b"never read").await.0.unwrap();
        // Let the bytes reach the client's receive buffer before it closes.
        compio::time::sleep(std::time::Duration::from_millis(10)).await;
        drop(c);
        let err = s.read(Vec::with_capacity(16)).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionReset);

    }

    /// Pins: shutting down the write half gives the peer EOF while the reverse direction keeps working.
    async fn shutdown_write_half() {
        let (mut c, mut s) = pair().await;
        c.write_all(b"req").await.0.unwrap();
        c.shutdown().await.unwrap();
        let compio::BufResult(res, buf) = s.read_to_end(Vec::new()).await;
        assert_eq!(res.unwrap(), 3);
        assert_eq!(buf, b"req");
        s.write_all(b"resp").await.0.unwrap();
        drop(s);
        let compio::BufResult(res, buf) = c.read_to_end(Vec::new()).await;
        assert_eq!(res.unwrap(), 4);
        assert_eq!(buf, b"resp");
    }

    /// Pins: writing after our own write-half shutdown fails with BrokenPipe.
    async fn write_after_own_shutdown_is_broken_pipe() {
        let (mut c, _s) = pair().await;
        c.shutdown().await.unwrap();
        let err = c.write(b"x".to_vec()).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    }

    /// Pins: nodelay is off by default and set_nodelay is reflected by nodelay().
    async fn set_nodelay_roundtrips() {
        let (c, _s) = pair().await;
        assert!(!c.nodelay().unwrap());
        c.set_nodelay(true).unwrap();
        assert!(c.nodelay().unwrap());
        c.set_nodelay(false).unwrap();
        assert!(!c.nodelay().unwrap());
    }

    /// Pins: a listener bound to the unspecified address accepts loopback connections and reports 0.0.0.0.
    async fn unspecified_bind_accepts_loopback() {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(listener.local_addr().unwrap().ip(), Ipv4Addr::UNSPECIFIED);
        let client = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        assert_eq!(server.local_addr().unwrap(), SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        drop(client);
    }

    /// Pins: the kernel doubles a requested send or receive buffer size and reports the doubled size.
    async fn buffer_sizes_are_doubled() {
        let socket = TcpSocket::new_v4().await.unwrap();
        socket.set_send_buffer_size(8192).unwrap();
        socket.set_recv_buffer_size(16384).unwrap();
        assert_eq!(socket.send_buffer_size().unwrap(), 16384);
        assert_eq!(socket.recv_buffer_size().unwrap(), 32768);
    }

    /// Pins: a writer waits while the send and receive buffers are full, and finishes once the peer reads.
    async fn write_waits_for_reader() {
        const LEN: usize = 256 << 10;
        // An accepted socket takes the listener's receive buffer size.
        let listener = TcpSocket::new_v4().await.unwrap();
        listener.set_recv_buffer_size(4096).unwrap();
        listener.bind(SocketAddr::from(ANY_LOCAL)).await.unwrap();
        let listener = listener.listen(16).await.unwrap();
        let client = TcpSocket::new_v4().await.unwrap();
        client.set_send_buffer_size(4096).unwrap();
        let mut c = client.connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut s, _) = listener.accept().await.unwrap();
        let done = Rc::new(Cell::new(false));
        let writer = compio::runtime::spawn({
            let done = done.clone();
            async move {
                let data: Vec<u8> = (0..=255u8).cycle().take(LEN).collect();
                c.write_all(data).await.0.unwrap();
                done.set(true);
                c
            }
        });
        compio::time::sleep(Duration::from_millis(50)).await;
        assert!(!done.get(), "the write finished with nobody reading");
        let compio::BufResult(res, got) = s.read_exact(vec![0u8; LEN]).await;
        res.unwrap();
        assert!(got.iter().copied().eq((0..=255u8).cycle().take(LEN)));
        drop(writer.await.unwrap());
        assert!(done.get());
    }

    /// Pins: a listener's port can be reused for a new listener right after the old one closes.
    async fn rebind_after_close() {
        let addr = TcpListener::bind(ANY_LOCAL).await.unwrap().local_addr().unwrap();
        let again = TcpListener::bind(addr).await.unwrap();
        assert_eq!(again.local_addr().unwrap(), addr);
    }

    /// Pins: an IPv6 listener on `[::]` takes IPv4 connections too, and names
    /// both ends by their IPv4-mapped IPv6 addresses.
    async fn a_dual_stack_listener_takes_ipv4_as_mapped_addresses() {
        let listener = TcpListener::bind("[::]:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let (server, from) = listener.accept().await.unwrap();
        let mapped = |a: SocketAddr| match a {
            SocketAddr::V4(a) => SocketAddr::from((a.ip().to_ipv6_mapped(), a.port())),
            v6 => v6,
        };
        assert_eq!(from, mapped(client.local_addr().unwrap()));
        assert_eq!(server.peer_addr().unwrap(), from);
        assert_eq!(server.local_addr().unwrap(), mapped(client.peer_addr().unwrap()));
    }

    /// Pins: a dual-stack `[::]` listener holds its port for IPv4 too, and an
    /// IPv6-only one leaves it free.
    async fn a_dual_stack_listener_holds_the_ipv4_port() {
        let dual = TcpListener::bind("[::]:0").await.unwrap();
        let port = dual.local_addr().unwrap().port();
        let err = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);

        let only = TcpSocket::new_v6().await.unwrap();
        socket2::SockRef::from(&only).set_only_v6(true).unwrap();
        only.bind("[::]:0".parse().unwrap()).await.unwrap();
        let only = only.listen(16).await.unwrap();
        let port = only.local_addr().unwrap().port();
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    }

    /// Pins: two listeners on one port without `SO_REUSEADDR` clash.
    async fn a_second_listener_without_reuse_is_addr_in_use() {
        let first = listener(false).await;
        let err = bind_again(first.local_addr().unwrap(), false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: `SO_REUSEADDR` does not let a socket bind over an active listener.
    async fn reuse_addr_does_not_bind_over_a_listener() {
        let first = listener(true).await;
        let err = bind_again(first.local_addr().unwrap(), true).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: an accepted connection holds its listener's port after the
    /// listener closes, so a rebind without `SO_REUSEADDR` fails.
    async fn an_established_connection_holds_the_port() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (_client, _server) = connect_to(&first).await;
        first.close().await.unwrap();
        let err = bind_again(addr, false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: with `SO_REUSEADDR` on the old listener and the new socket, a
    /// rebind over an open accepted connection succeeds and listens.
    async fn reuse_addr_binds_over_an_established_connection() {
        let first = listener(true).await;
        let addr = first.local_addr().unwrap();
        let (_client, _server) = connect_to(&first).await;
        first.close().await.unwrap();
        let again = bind_again(addr, true).await.unwrap();
        let again = again.listen(16).await.unwrap();
        assert_eq!(again.local_addr().unwrap(), addr);
    }

    /// Pins: `SO_REUSEADDR` on the new socket alone does not bind over an
    /// accepted connection whose listener did not set it.
    async fn reuse_addr_needs_both_sockets() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (_client, _server) = connect_to(&first).await;
        first.close().await.unwrap();
        let err = bind_again(addr, true).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: a server connection in TIME_WAIT (the server closed first) holds
    /// the port, so a rebind without `SO_REUSEADDR` fails.
    async fn time_wait_holds_the_port() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        close_first(server, client).await;
        let err = bind_again(addr, false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: with `SO_REUSEADDR` on both, a rebind during TIME_WAIT succeeds.
    async fn reuse_addr_binds_over_time_wait() {
        let first = listener(true).await;
        let addr = first.local_addr().unwrap();
        let (client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        close_first(server, client).await;
        let again = bind_again(addr, true).await.unwrap();
        again.listen(16).await.unwrap();
    }

    /// Pins: only the side that closes first enters TIME_WAIT: when the
    /// client closes first, the server's port is free once both are closed.
    async fn the_side_that_closes_second_leaves_the_port_free() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        close_first(client, server).await;
        bind_again(addr, false).await.unwrap();
    }

    /// Pins: a client in TIME_WAIT holds its own port too.
    async fn a_client_in_time_wait_holds_its_port() {
        let first = listener(true).await;
        let (client, server) = connect_to(&first).await;
        let port = client.local_addr().unwrap();
        close_first(client, server).await;
        let err = bind_again(port, false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: a connection closed with unread data is reset, and neither side
    /// is left in TIME_WAIT.
    async fn a_reset_leaves_no_time_wait() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (mut client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        let compio::BufResult(n, _) = client.write_all(vec![1u8; 4]).await;
        n.unwrap();
        compio::time::sleep(Duration::from_millis(20)).await;
        server.close().await.unwrap();
        compio::time::sleep(Duration::from_millis(20)).await;
        client.close().await.unwrap();
        bind_again(addr, false).await.unwrap();
    }

    /// Pins: a connection closed first holds its port in FIN_WAIT while the
    /// peer keeps its end open.
    async fn fin_wait_holds_the_port_while_the_peer_stays_open() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (mut client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        server.close().await.unwrap();
        let compio::BufResult(n, _) = client.read(vec![0u8; 16]).await;
        assert_eq!(n.unwrap(), 0, "the client sees the server's FIN");
        let err = bind_again(addr, false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        drop(client);
    }

    /// Pins: data that reaches a connection closed first, while it waits
    /// for the peer's FIN, resets it and frees its port.
    async fn data_after_close_frees_the_port() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (mut client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        server.close().await.unwrap();
        let compio::BufResult(n, _) = client.read(vec![0u8; 16]).await;
        assert_eq!(n.unwrap(), 0);
        let compio::BufResult(n, _) = client.write_all(vec![1u8; 4]).await;
        n.unwrap();
        compio::time::sleep(Duration::from_millis(20)).await;
        bind_again(addr, false).await.unwrap();
    }

    /// Pins: closing with `SO_LINGER` on and a zero timeout aborts the
    /// connection: the peer's next read fails with ConnectionReset.
    async fn linger_zero_resets_the_peer() {
        let (client, mut server) = pair().await;
        socket2::SockRef::from(&client).set_linger(Some(Duration::ZERO)).unwrap();
        client.close().await.unwrap();
        let err = server.read(Vec::with_capacity(16)).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    }

    /// Pins: an abortive close (`SO_LINGER` zero) leaves no TIME_WAIT: the
    /// port is free at once.
    async fn linger_zero_leaves_the_port_free() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (_client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        socket2::SockRef::from(&server).set_linger(Some(Duration::ZERO)).unwrap();
        server.close().await.unwrap();
        bind_again(addr, false).await.unwrap();
    }

    /// Pins: with a non-zero `SO_LINGER` timeout and nothing left to send,
    /// close is the usual one: the peer reads EOF and the port stays held.
    async fn a_nonzero_linger_closes_with_a_fin() {
        let first = listener(false).await;
        let addr = first.local_addr().unwrap();
        let (mut client, server) = connect_to(&first).await;
        first.close().await.unwrap();
        socket2::SockRef::from(&server).set_linger(Some(Duration::from_secs(5))).unwrap();
        server.close().await.unwrap();
        let compio::BufResult(n, _) = client.read(vec![0u8; 16]).await;
        assert_eq!(n.unwrap(), 0, "the peer reads EOF");
        let err = bind_again(addr, false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: `SO_LINGER` takes a whole `struct linger`; a shorter value
    /// fails with EINVAL.
    async fn a_short_linger_value_is_invalid() {
        use std::os::fd::AsRawFd;
        let (client, _server) = pair().await;
        let short: libc::c_int = 1;
        // SAFETY: `short` is a valid int that outlives the call, and its
        // size is passed as the option length.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const short).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINVAL));
    }

    /// Pins: a dual-stack IPv6 socket binds an IPv4-mapped address, names
    /// itself by it, and takes IPv4 connections there.
    async fn a_dual_stack_socket_binds_a_mapped_address() {
        let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
        let socket = TcpSocket::new_v6().await.unwrap();
        socket.bind(SocketAddr::from((mapped, 0))).await.unwrap();
        let listener = socket.listen(16).await.unwrap();
        let local = listener.local_addr().unwrap();
        assert_eq!(local.ip(), mapped);
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, local.port())).await.unwrap();
        let (_server, from) = listener.accept().await.unwrap();
        let SocketAddr::V4(client_addr) = client.local_addr().unwrap() else {
            panic!("an IPv4 client");
        };
        assert_eq!(from.ip(), client_addr.ip().to_ipv6_mapped());
    }

    /// Pins: an IPv6-only socket refuses to bind an IPv4-mapped address with
    /// EINVAL.
    async fn an_ipv6_only_socket_refuses_a_mapped_address() {
        let socket = TcpSocket::new_v6().await.unwrap();
        socket2::SockRef::from(&socket).set_only_v6(true).unwrap();
        let mapped = SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 0));
        let err = socket.bind(mapped).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        // The socket is still unbound: an IPv6 address binds.
        socket.bind("[::1]:0".parse().unwrap()).await.unwrap();
    }
}
