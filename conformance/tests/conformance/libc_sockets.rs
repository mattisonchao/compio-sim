//! Sockets made and set up through libc (`socket`, `bind`, `listen`,
//! `connect`), with `socket2` and `std::net`, then adopted by compio.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

fn any_local() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// A TCP socket bound through socket2.
fn bound_stream(addr: SocketAddr) -> std::io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

conformance! {
    /// Pins: a socket2 listener (SO_REUSEADDR, bind, listen) adopted with from_std accepts a compio client, and both ends agree on the addresses.
    async fn socket2_listener_from_std_accepts() {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.set_reuse_address(true).unwrap();
        socket.bind(&any_local().into()).unwrap();
        socket.listen(16).unwrap();
        let addr = socket.local_addr().unwrap().as_socket().unwrap();
        assert_ne!(addr.port(), 0);
        let listener = TcpListener::from_std(socket.into()).unwrap();
        assert_eq!(listener.local_addr().unwrap(), addr);
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (mut server, from) = listener.accept().await.unwrap();
        assert_eq!(from, client.local_addr().unwrap());
        client.write_all(b"hi".to_vec()).await.unwrap();
        let BufResult(res, buf) = server.read_exact(vec![0; 2]).await;
        res.unwrap();
        assert_eq!(buf, b"hi");
    }

    /// Pins: a blocking std connect to a compio listener completes from the backlog, and the stream works once adopted with from_std.
    async fn std_connect_then_from_std() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conn = std::net::TcpStream::connect(addr).unwrap();
        assert_eq!(conn.peer_addr().unwrap(), addr);
        let mut client = TcpStream::from_std(conn).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        server.write_all(b"back".to_vec()).await.unwrap();
        let BufResult(res, buf) = client.read_exact(vec![0; 4]).await;
        res.unwrap();
        assert_eq!(buf, b"back");
    }

    /// Pins: a blocking std connect to a port nobody listens on fails with ConnectionRefused.
    async fn std_connect_refused() {
        let port = {
            let socket = bound_stream(any_local()).unwrap();
            socket.local_addr().unwrap().as_socket().unwrap().port()
        };
        let err = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    }

    /// Pins: binding a port another socket holds fails with AddrInUse; binding a socket twice fails with EINVAL.
    async fn bind_in_use_and_twice() {
        let first = bound_stream(any_local()).unwrap();
        let addr = first.local_addr().unwrap().as_socket().unwrap();
        let err = bound_stream(addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        let err = first.bind(&any_local().into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    /// Pins: listen on a datagram socket fails with EOPNOTSUPP.
    async fn listen_on_udp_unsupported() {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        socket.bind(&any_local().into()).unwrap();
        let err = socket.listen(1).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
    }

    /// Pins: listen without bind picks a port; a std UDP socket connected through libc sends to its peer once adopted.
    async fn listen_autobinds_and_udp_connect() {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.listen(1).unwrap();
        assert_ne!(socket.local_addr().unwrap().as_socket().unwrap().port(), 0);

        let a = UdpSocket::from_std(std::net::UdpSocket::bind(any_local()).unwrap()).unwrap();
        let b = std::net::UdpSocket::bind(any_local()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        assert_eq!(b.peer_addr().unwrap(), a.local_addr().unwrap());
        let b = UdpSocket::from_std(b).unwrap();
        b.send(b"ping".to_vec()).await.0.unwrap();
        let BufResult(res, buf) = a.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap(), (4, b.local_addr().unwrap()));
        assert_eq!(buf, b"ping");
    }
}

conformance! {
    /// Pins: std writes (send, writev) and reads (recv) on a socket made through libc reach a compio peer, and std shutdown(Write) ends the peer's read.
    async fn std_stream_io_and_shutdown() {
        use std::io::{IoSlice, Read, Write};
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let mut conn = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        conn.write_all(b"ping").unwrap();
        let BufResult(res, buf) = server.read_exact(vec![0; 4]).await;
        res.unwrap();
        assert_eq!(buf, b"ping");
        server.write_all(b"pong".to_vec()).await.unwrap();
        // Give the reply time to arrive before the blocking read.
        compio::time::sleep(std::time::Duration::from_millis(20)).await;
        let mut reply = [0; 4];
        conn.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
        let n = conn.write_vectored(&[IoSlice::new(b"ab"), IoSlice::new(b"cd")]).unwrap();
        assert_eq!(n, 4);
        conn.shutdown(std::net::Shutdown::Write).unwrap();
        let BufResult(res, rest) = server.read_to_end(Vec::new()).await;
        res.unwrap();
        assert_eq!(rest, b"abcd");
    }

    /// Pins: std UDP send_to and recv_from on a socket made through libc exchange datagrams with a compio peer and report the source address.
    async fn std_udp_send_to_recv_from() {
        let a = UdpSocket::bind(any_local()).await.unwrap();
        let b = std::net::UdpSocket::bind(any_local()).unwrap();
        let b_addr = b.local_addr().unwrap();
        assert_eq!(b.send_to(b"hi", a.local_addr().unwrap()).unwrap(), 2);
        let BufResult(res, buf) = a.recv_from(Vec::with_capacity(8)).await;
        assert_eq!(res.unwrap(), (2, b_addr));
        assert_eq!(buf, b"hi");
        a.send_to(b"back".to_vec(), b_addr).await.0.unwrap();
        compio::time::sleep(std::time::Duration::from_millis(20)).await;
        let mut got = [0; 8];
        let (n, from) = b.recv_from(&mut got).unwrap();
        assert_eq!((&got[..n], from), (&b"back"[..], a.local_addr().unwrap()));
    }
}

/// The status flags (`F_GETFL`) and fd flags (`F_GETFD`) of `fd`.
#[allow(unsafe_code)]
fn fd_flags(fd: &impl std::os::fd::AsRawFd) -> (i32, i32) {
    // SAFETY: `F_GETFL` and `F_GETFD` take no argument and only read flags.
    unsafe {
        (
            libc::fcntl(fd.as_raw_fd(), libc::F_GETFL),
            libc::fcntl(fd.as_raw_fd(), libc::F_GETFD),
        )
    }
}

conformance! {
    /// Pins: a std listener's accept takes a std connection from the backlog, names its peer, and gives a blocking, close-on-exec stream that carries data.
    async fn std_accept_takes_a_std_connection() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(any_local()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let (mut server, from) = listener.accept().unwrap();
        assert_eq!(from, client.local_addr().unwrap());
        assert_eq!(server.local_addr().unwrap(), addr);
        let (status, flags) = fd_flags(&server);
        assert_eq!(status & libc::O_NONBLOCK, 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        client.write_all(b"ping").unwrap();
        let mut got = [0; 4];
        server.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
    }

    /// Pins: a std listener's accept takes a compio client's connection, and the accepted stream works once adopted with from_std.
    async fn std_accept_takes_a_compio_client() {
        let listener = std::net::TcpListener::bind(any_local()).unwrap();
        let addr = listener.local_addr().unwrap();
        // The connect completes from the backlog; the accept then takes it.
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (server, from) = listener.accept().unwrap();
        assert_eq!(from, client.local_addr().unwrap());
        let mut server = TcpStream::from_std(server).unwrap();
        client.write_all(b"hello".to_vec()).await.unwrap();
        let BufResult(res, buf) = server.read_exact(vec![0; 5]).await;
        res.unwrap();
        assert_eq!(buf, b"hello");
    }

    /// Pins: accept on a non-blocking std listener with nothing queued fails with WouldBlock.
    async fn std_accept_non_blocking_would_block() {
        let listener = std::net::TcpListener::bind(any_local()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let err = listener.accept().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
    }

    /// Pins: accept4 sets the new socket's O_NONBLOCK and FD_CLOEXEC from SOCK_NONBLOCK and SOCK_CLOEXEC.
    async fn accept4_sets_flags() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let listener = std::net::TcpListener::bind(any_local()).unwrap();
        let addr = listener.local_addr().unwrap();
        let _a = std::net::TcpStream::connect(addr).unwrap();
        let _b = std::net::TcpStream::connect(addr).unwrap();
        #[allow(unsafe_code)]
        let take = |flags| {
            // SAFETY: a null address is allowed; the result is a new fd or -1.
            let fd = unsafe {
                libc::accept4(listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), flags)
            };
            assert!(fd >= 0, "accept4: {}", std::io::Error::last_os_error());
            // SAFETY: accept4 returned a new fd that nothing else owns.
            unsafe { OwnedFd::from_raw_fd(fd) }
        };
        let (status, flags) = fd_flags(&take(libc::SOCK_NONBLOCK));
        assert_ne!(status & libc::O_NONBLOCK, 0);
        assert_eq!(flags & libc::FD_CLOEXEC, 0);
        let (status, flags) = fd_flags(&take(libc::SOCK_CLOEXEC));
        assert_eq!(status & libc::O_NONBLOCK, 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }
}
