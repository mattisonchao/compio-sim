//! How bind and connect check the address they are given: its family and
//! length, an IPv6 socket's reach to IPv4 (dual stack), and what a socket's
//! state answers before the address is looked at.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn v4(port: u16) -> SockAddr {
    SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn v6(port: u16) -> SockAddr {
    SockAddr::from(SocketAddr::from((Ipv6Addr::LOCALHOST, port)))
}

fn mapped(port: u16) -> SockAddr {
    SockAddr::from(SocketAddr::from((
        Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
        port,
    )))
}

fn errno(r: std::io::Result<()>) -> Option<i32> {
    r.unwrap_err().raw_os_error()
}

conformance! {
    /// Pins: bind takes only an address of the socket's family: IPv4 with an IPv6 address fails with EAFNOSUPPORT, IPv6 with a (shorter) IPv4 address with EINVAL, Unix with an IP address with EINVAL.
    async fn bind_checks_the_family() {
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        assert_eq!(errno(s.bind(&v6(0))), Some(libc::EAFNOSUPPORT));
        let s = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
        assert_eq!(errno(s.bind(&v4(0))), Some(libc::EINVAL));
        let s = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        assert_eq!(errno(s.bind(&v4(0))), Some(libc::EINVAL));
    }

    /// Pins: an IPv6 TCP socket fails a connect to an IPv4 address with EINVAL; a listening TCP socket answers EISCONN before it looks at the address.
    async fn a_stream_connect_checks_its_state_then_the_address() {
        let s = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
        assert_eq!(errno(s.connect(&v4(9))), Some(libc::EINVAL));
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&v4(0)).unwrap();
        listener.listen(4).unwrap();
        assert_eq!(errno(listener.connect(&v6(9))), Some(libc::EISCONN));
    }

    /// Pins: a UDP connect binds the socket's port before it checks the address, so one that fails leaves the socket bound (bind fails with EINVAL).
    async fn a_failed_udp_connect_leaves_the_socket_bound() {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        assert_eq!(errno(s.connect(&v6(9))), Some(libc::EAFNOSUPPORT));
        assert_ne!(s.local_addr().unwrap().as_socket().unwrap().port(), 0);
        assert_eq!(errno(s.bind(&v4(0))), Some(libc::EINVAL));
    }

    /// Pins: an IPv6 UDP socket bound to ::1 has no IPv4 side: connect to an IPv4 address fails with EAFNOSUPPORT, to an IPv4-mapped one with ENETUNREACH, and so does sendto.
    async fn an_ipv6_socket_bound_to_an_ipv6_address_cannot_reach_ipv4() {
        let s = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        s.bind(&v6(0)).unwrap();
        assert_eq!(errno(s.connect(&v4(9))), Some(libc::EAFNOSUPPORT));
        assert_eq!(errno(s.connect(&mapped(9))), Some(libc::ENETUNREACH));
        assert_eq!(s.send_to(b"x", &mapped(9)).unwrap_err().raw_os_error(), Some(libc::ENETUNREACH));
    }

    /// Pins: an IPv6 UDP socket that connected to an IPv4 address (so its own address is IPv4-mapped) fails a connect to an IPv6 address with EAFNOSUPPORT.
    async fn an_ipv6_socket_on_an_ipv4_address_cannot_reach_ipv6() {
        let peer = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        peer.bind(&v4(0)).unwrap();
        let s = Socket::new(Domain::IPV6, Type::DGRAM, None).unwrap();
        s.connect(&peer.local_addr().unwrap()).unwrap();
        assert_eq!(errno(s.connect(&v6(9))), Some(libc::EAFNOSUPPORT));
    }

    /// Pins: an IPv4 socket has no IPv6 option level: setting IPV6_V6ONLY fails with ENOPROTOOPT, getting it with EOPNOTSUPP.
    async fn an_ipv4_socket_has_no_ipv6_options() {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        assert_eq!(errno(s.set_only_v6(true)), Some(libc::ENOPROTOOPT));
        assert_eq!(s.only_v6().unwrap_err().raw_os_error(), Some(libc::EOPNOTSUPP));
    }
}
