//! Socket errors through libc: `SO_ERROR`, address families, a
//! non-blocking connect and `shutdown` on sockets that are not streams.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, TcpListener, UdpSocket};
use std::time::Duration;

use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, SockAddrStorage, SockRef, Socket, Type};

fn any_local() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// A loopback UDP port nobody holds.
fn free_udp_port() -> u16 {
    UdpSocket::bind(any_local())
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The address `AF_UNSPEC`, which dissolves a datagram socket's association.
fn unspecified() -> SockAddr {
    let storage = SockAddrStorage::zeroed();
    // SAFETY: a zeroed storage has the family `AF_UNSPEC`, which needs only
    // the family field.
    #[allow(unsafe_code)]
    unsafe {
        SockAddr::new(storage, size_of::<libc::sockaddr>() as libc::socklen_t)
    }
}

conformance! {
    /// Pins: reading SO_ERROR returns the pending error of a connected UDP socket (ECONNREFUSED from a closed port) and clears it.
    async fn so_error_is_cleared_when_read() {
        let socket = UdpSocket::bind(any_local()).unwrap();
        socket.connect((Ipv4Addr::LOCALHOST, free_udp_port())).unwrap();
        socket.send(b"x").unwrap();
        sleep(Duration::from_millis(20)).await;
        let err = socket.take_error().unwrap().expect("the refusal is pending");
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
        assert!(socket.take_error().unwrap().is_none(), "SO_ERROR was not cleared");
    }

    /// Pins: connect with AF_UNSPEC dissolves a UDP socket's association: it succeeds, and the socket has no peer after.
    async fn udp_connect_af_unspec_dissolves() {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        socket.bind(&any_local().into()).unwrap();
        let peer = UdpSocket::bind(any_local()).unwrap();
        socket.connect(&peer.local_addr().unwrap().into()).unwrap();
        socket.connect(&unspecified()).unwrap();
        let err = socket.peer_addr().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotConnected);
    }

    /// Pins: an IPv6-only UDP socket sending to an IPv4-mapped address fails with ENETUNREACH.
    async fn v6_only_send_to_a_mapped_address_is_unreachable() {
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        socket.set_only_v6(true).unwrap();
        socket.bind(&SocketAddr::from((Ipv6Addr::LOCALHOST, 0)).into()).unwrap();
        let receiver = UdpSocket::bind(any_local()).unwrap();
        let port = receiver.local_addr().unwrap().port();
        let mapped = SocketAddrV6::new(Ipv4Addr::LOCALHOST.to_ipv6_mapped(), port, 0, 0);
        let err = socket.send_to(b"x", &SocketAddr::V6(mapped).into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENETUNREACH));
    }

    /// Pins: an IPv4 UDP socket sending to an IPv6 address fails with EAFNOSUPPORT, and so does its connect.
    async fn v4_socket_to_a_v6_address_is_unsupported() {
        let receiver = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let to = receiver.local_addr().unwrap();
        let socket = UdpSocket::bind(any_local()).unwrap();
        let err = socket.send_to(b"x", to).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EAFNOSUPPORT));
        let err = socket.connect(to).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EAFNOSUPPORT));
    }

    /// Pins: a non-blocking TCP connect through libc returns EINPROGRESS, then completes with SO_ERROR 0.
    async fn non_blocking_connect_is_in_progress() {
        let listener = TcpListener::bind(any_local()).unwrap();
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.set_nonblocking(true).unwrap();
        let err = socket.connect(&listener.local_addr().unwrap().into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINPROGRESS));
        sleep(Duration::from_millis(20)).await;
        assert!(socket.take_error().unwrap().is_none());
        assert_eq!(
            socket.peer_addr().unwrap().as_socket(),
            Some(listener.local_addr().unwrap())
        );
    }

    /// Pins: a refused non-blocking TCP connect reports ECONNREFUSED through SO_ERROR (or at once), and SO_ERROR is clear after.
    async fn refused_non_blocking_connect_reports_through_so_error() {
        let port = {
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            socket.bind(&any_local().into()).unwrap();
            socket.local_addr().unwrap().as_socket().unwrap().port()
        };
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.set_nonblocking(true).unwrap();
        let to = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        match socket.connect(&to.into()) {
            Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {
                sleep(Duration::from_millis(20)).await;
                let err = socket.take_error().unwrap().expect("the refusal is pending");
                assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionRefused),
            Ok(()) => panic!("connected to a port nobody listens on"),
        }
        assert!(socket.take_error().unwrap().is_none());
    }

    /// Pins: shutdown on a TCP listener succeeds.
    async fn shutdown_on_a_listener_succeeds() {
        let listener = TcpListener::bind(any_local()).unwrap();
        SockRef::from(&listener).shutdown(std::net::Shutdown::Both).unwrap();
    }

    /// Pins: shutdown on a connected UDP socket succeeds; on an unconnected one it fails with ENOTCONN.
    async fn shutdown_on_udp_needs_a_peer() {
        let socket = UdpSocket::bind(any_local()).unwrap();
        let err = SockRef::from(&socket).shutdown(std::net::Shutdown::Both).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotConnected);
        let peer = UdpSocket::bind(any_local()).unwrap();
        socket.connect(peer.local_addr().unwrap()).unwrap();
        SockRef::from(&socket).shutdown(std::net::Shutdown::Both).unwrap();
    }
}

conformance! {
    /// Pins: shutdown(SHUT_RD) on a listener frees its address: another socket binds and listens on it.
    async fn a_shut_down_listener_frees_its_address() {
        let first = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        first.bind(&any_local().into()).unwrap();
        first.listen(4).unwrap();
        let addr = first.local_addr().unwrap();
        first.shutdown(std::net::Shutdown::Read).unwrap();
        let second = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        second.bind(&addr).unwrap();
        second.listen(4).unwrap();
        let client = std::net::TcpStream::connect(addr.as_socket().unwrap()).unwrap();
        let (_server, from) = second.accept().unwrap();
        assert_eq!(from.as_socket(), Some(client.local_addr().unwrap()));
    }
}

conformance! {
    /// Pins: shutdown(SHUT_RD) on a Unix listener refuses new connections, even after another listen, but the one already queued is still accepted, unreset, and the name stays bound.
    async fn a_shut_down_unix_listener_keeps_its_queue_and_name() {
        use std::io::{Read, Write};
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr as UnixAddr, UnixListener, UnixStream};
        // An abstract name of this backend's own: the backends run at once.
        let thread = std::thread::current();
        let name = format!("compio-sim-conformance-{}-{}", std::process::id(), thread.name().unwrap_or("unix-shutdown"));
        let addr = UnixAddr::from_abstract_name(name).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        let mut queued = UnixStream::connect_addr(&addr).unwrap();
        SockRef::from(&listener).shutdown(std::net::Shutdown::Read).unwrap();

        let err = UnixStream::connect_addr(&addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
        let err = UnixListener::bind_addr(&addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);

        let (mut accepted, _) = listener.accept().unwrap();
        queued.write_all(b"hi").unwrap();
        let mut buf = [0u8; 2];
        accepted.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hi");

        SockRef::from(&listener).listen(4).unwrap();
        let err = UnixStream::connect_addr(&addr).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    }
}

conformance! {
    /// Pins: accept on a datagram socket, UDP or Unix, fails with EOPNOTSUPP; on a stream socket that isn't listening, with EINVAL.
    async fn accept_needs_a_listening_stream() {
        let udp = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        udp.bind(&any_local().into()).unwrap();
        assert_eq!(udp.accept().unwrap_err().raw_os_error(), Some(libc::EOPNOTSUPP));
        let unix = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        assert_eq!(unix.accept().unwrap_err().raw_os_error(), Some(libc::EOPNOTSUPP));
        let tcp = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        tcp.bind(&any_local().into()).unwrap();
        assert_eq!(tcp.accept().unwrap_err().raw_os_error(), Some(libc::EINVAL));
    }

    /// Pins: a non-blocking TCP connect refused while in progress reports ECONNREFUSED to the first read, write or SO_ERROR, once, and leaves the socket closed: reads give the end, writes EPIPE, getpeername ENOTCONN, and listen EINVAL. The next connect fails with ECONNABORTED and frees the socket, which then connects. A blocking connect that fails frees the socket at once instead.
    async fn a_refused_non_blocking_connect_reports_once_then_the_socket_is_closed() {
        for first in ["recv", "send", "so_error"] {
            let port = {
                let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
                socket.bind(&any_local().into()).unwrap();
                socket.local_addr().unwrap().as_socket().unwrap().port()
            };
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            socket.set_nonblocking(true).unwrap();
            let to = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let err = socket.connect(&to.into()).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINPROGRESS), "{first}");
            sleep(Duration::from_millis(20)).await;
            let mut buf = [std::mem::MaybeUninit::uninit(); 4];
            let reported = match first {
                "recv" => socket.recv(&mut buf).unwrap_err().raw_os_error(),
                "send" => socket.send(b"x").unwrap_err().raw_os_error(),
                _ => socket.take_error().unwrap().and_then(|e| e.raw_os_error()),
            };
            assert_eq!(reported, Some(libc::ECONNREFUSED), "{first}");
            assert!(socket.take_error().unwrap().is_none(), "{first}");
            assert_eq!(socket.recv(&mut buf).unwrap(), 0, "{first}");
            assert_eq!(socket.peek(&mut buf).unwrap(), 0, "{first}");
            assert_eq!(socket.send(b"x").unwrap_err().raw_os_error(), Some(libc::EPIPE), "{first}");
            assert_eq!(socket.peer_addr().unwrap_err().raw_os_error(), Some(libc::ENOTCONN), "{first}");
            assert_eq!(socket.listen(1).unwrap_err().raw_os_error(), Some(libc::EINVAL), "{first}");

            let listener = TcpListener::bind(any_local()).unwrap();
            listener.set_nonblocking(true).unwrap();
            let live = SockAddr::from(listener.local_addr().unwrap());
            let err = socket.connect(&live).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ECONNABORTED), "{first}");
            let err = socket.connect(&live).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINPROGRESS), "{first}");
            sleep(Duration::from_millis(20)).await;
            assert!(socket.take_error().unwrap().is_none(), "{first}");
            listener.accept().unwrap();
            assert_eq!(socket.send(b"x").unwrap(), 1, "{first}");
        }

        // A blocking connect that fails leaves nothing behind.
        let port = {
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            socket.bind(&any_local().into()).unwrap();
            socket.local_addr().unwrap().as_socket().unwrap().port()
        };
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let to = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        assert_eq!(socket.connect(&to.into()).unwrap_err().raw_os_error(), Some(libc::ECONNREFUSED));
        let mut buf = [std::mem::MaybeUninit::uninit(); 4];
        assert_eq!(socket.recv(&mut buf).unwrap_err().raw_os_error(), Some(libc::ENOTCONN));
        socket.listen(1).unwrap();
    }
}
