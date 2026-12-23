//! What a new socket accepts and reports before anyone sets anything: the
//! protocols each socket type takes, and the values of options never set.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use compio_sim_conformance::conformance;
use socket2::{Domain, Protocol, SockRef, Socket, Type};

/// `getsockopt` of an int option of `socket`.
fn int_option(socket: &Socket, level: i32, name: i32) -> std::io::Result<i32> {
    let mut value = 0i32;
    let mut len = size_of::<i32>() as libc::socklen_t;
    // SAFETY: the value is a live int, and `len` its size.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::getsockopt(
            std::os::fd::AsRawFd::as_raw_fd(socket),
            level,
            name,
            (&raw mut value).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        Ok(value)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

conformance! {
    /// Pins: a socket takes only the protocols of its type: a stream socket with UDP, a datagram socket with TCP, an unknown protocol, and a Unix socket with any protocol fail with EPROTONOSUPPORT.
    async fn a_socket_takes_only_its_types_protocols() {
        for (domain, ty, protocol) in [
            (Domain::IPV4, Type::STREAM, Protocol::UDP),
            (Domain::IPV4, Type::DGRAM, Protocol::TCP),
            (Domain::IPV6, Type::STREAM, Protocol::UDP),
            (Domain::IPV4, Type::STREAM, Protocol::from(99)),
            (Domain::UNIX, Type::STREAM, Protocol::from(5)),
        ] {
            let err = Socket::new(domain, ty, Some(protocol)).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EPROTONOSUPPORT), "{domain:?} {ty:?} {protocol:?}");
        }
        Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    }

    /// Pins: SO_ACCEPTCONN reads 0 until the socket listens, then 1; the read and write timeouts read as none.
    async fn a_new_tcp_socket_reports_its_state_and_timeouts() {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
        assert!(!socket.is_listener().unwrap());
        assert_eq!(socket.read_timeout().unwrap(), None);
        assert_eq!(socket.write_timeout().unwrap(), None);
        socket.listen(4).unwrap();
        assert!(socket.is_listener().unwrap());
        let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(!SockRef::from(&udp).is_listener().unwrap());
        assert_eq!(udp.read_timeout().unwrap(), None);
    }

    /// Pins: options never set read Linux's defaults: SO_RCVLOWAT and SO_SNDLOWAT 1; SO_OOBINLINE, SO_PRIORITY, TCP_USER_TIMEOUT, TCP_CORK, IP_RECVERR and IP_MULTICAST_IF 0; IPV6_UNICAST_HOPS 64 and IPV6_MULTICAST_HOPS 1.
    async fn options_never_set_read_their_defaults() {
        let tcp = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        for (level, name, value) in [
            (libc::SOL_SOCKET, libc::SO_RCVLOWAT, 1),
            (libc::SOL_SOCKET, libc::SO_SNDLOWAT, 1),
            (libc::SOL_SOCKET, libc::SO_OOBINLINE, 0),
            (libc::SOL_SOCKET, libc::SO_PRIORITY, 0),
            (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 0),
            (libc::IPPROTO_TCP, libc::TCP_CORK, 0),
        ] {
            assert_eq!(int_option(&tcp, level, name).unwrap(), value, "tcp {level}/{name}");
        }
        let udp = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        for (level, name, value) in [
            (libc::IPPROTO_IP, libc::IP_RECVERR, 0),
            (libc::IPPROTO_IP, libc::IP_MULTICAST_IF, 0),
        ] {
            assert_eq!(int_option(&udp, level, name).unwrap(), value, "udp {level}/{name}");
        }
        let udp6 = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        udp6.bind(&SocketAddr::from((Ipv6Addr::LOCALHOST, 0)).into()).unwrap();
        assert_eq!(int_option(&udp6, libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS).unwrap(), 64);
        assert_eq!(int_option(&udp6, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS).unwrap(), 1);
    }

    /// Pins: the values Linux keeps for options it adjusts. TCP_QUICKACK reads 1 on a new, listening, connected or accepted TCP socket, and is a switch: 4096 reads back 1, 0 reads 0. SO_OOBINLINE is a switch too. SO_RCVLOWAT 0 reads back 1, and a negative one the largest: INT_MAX on UDP and Unix sockets, a positive cap on TCP (half its largest receive buffer, which the host sets).
    async fn options_linux_adjusts() {
        let set = |s: &Socket, level: i32, name: i32, v: i32| {
            // SAFETY: a plain setsockopt from a local int.
            #[allow(unsafe_code)]
            let rc = unsafe {
                libc::setsockopt(std::os::fd::AsRawFd::as_raw_fd(s), level, name, (&raw const v).cast(), 4)
            };
            assert_eq!(rc, 0, "set {level} {name} {v}");
        };
        let tcp = || Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let listener = tcp();
        listener.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
        listener.listen(1).unwrap();
        let client = tcp();
        client.connect(&listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        for s in [&tcp(), &listener, &client, &accepted] {
            assert_eq!(int_option(s, libc::IPPROTO_TCP, libc::TCP_QUICKACK).unwrap(), 1);
        }
        let s = tcp();
        set(&s, libc::IPPROTO_TCP, libc::TCP_QUICKACK, 0);
        assert_eq!(int_option(&s, libc::IPPROTO_TCP, libc::TCP_QUICKACK).unwrap(), 0);
        set(&s, libc::IPPROTO_TCP, libc::TCP_QUICKACK, 4096);
        assert_eq!(int_option(&s, libc::IPPROTO_TCP, libc::TCP_QUICKACK).unwrap(), 1);
        set(&s, libc::SOL_SOCKET, libc::SO_OOBINLINE, 4096);
        assert_eq!(int_option(&s, libc::SOL_SOCKET, libc::SO_OOBINLINE).unwrap(), 1);

        for (domain, ty) in [(Domain::IPV4, Type::STREAM), (Domain::IPV4, Type::DGRAM), (Domain::UNIX, Type::STREAM)] {
            let s = Socket::new(domain, ty, None).unwrap();
            set(&s, libc::SOL_SOCKET, libc::SO_RCVLOWAT, 0);
            assert_eq!(int_option(&s, libc::SOL_SOCKET, libc::SO_RCVLOWAT).unwrap(), 1, "{domain:?} {ty:?}");
            set(&s, libc::SOL_SOCKET, libc::SO_RCVLOWAT, 7);
            assert_eq!(int_option(&s, libc::SOL_SOCKET, libc::SO_RCVLOWAT).unwrap(), 7, "{domain:?} {ty:?}");
            set(&s, libc::SOL_SOCKET, libc::SO_RCVLOWAT, -1);
            let largest = int_option(&s, libc::SOL_SOCKET, libc::SO_RCVLOWAT).unwrap();
            if ty == Type::STREAM && domain == Domain::IPV4 {
                assert!(largest > 7, "{largest}");
            } else {
                assert_eq!(largest, i32::MAX, "{domain:?} {ty:?}");
            }
        }
    }
}
