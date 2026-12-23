//! What a destination's route allows before a socket connects or sends:
//! broadcast and multicast addresses.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn to(ip: impl Into<std::net::IpAddr>) -> SockAddr {
    SockAddr::from(SocketAddr::new(ip.into(), 9))
}

fn errno<T>(r: std::io::Result<T>) -> Option<i32> {
    r.err().and_then(|e| e.raw_os_error())
}

conformance! {
    /// Pins: a UDP datagram to the IPv4 broadcast address needs SO_BROADCAST,
    /// for sendto and for connect (EACCES without it); a connected socket's
    /// sends were routed when it connected, so turning the option off later
    /// does not stop them.
    async fn a_udp_broadcast_needs_so_broadcast() {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        s.set_nonblocking(true).unwrap();
        let all = to(Ipv4Addr::BROADCAST);
        assert_eq!(errno(s.send_to(b"x", &all)), Some(libc::EACCES));
        assert_eq!(errno(s.connect(&all)), Some(libc::EACCES));
        s.set_broadcast(true).unwrap();
        assert_eq!(s.send_to(b"x", &all).unwrap(), 1);
        s.connect(&all).unwrap();
        s.set_broadcast(false).unwrap();
        assert_eq!(s.send(b"x").unwrap(), 1);
        assert_eq!(errno(s.send_to(b"x", &all)), Some(libc::EACCES));
        // A multicast group takes datagrams without the option.
        let group = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        group.set_nonblocking(true).unwrap();
        assert_eq!(group.send_to(b"x", &to(Ipv4Addr::new(224, 0, 0, 1))).unwrap(), 1);
    }

    /// Pins: TCP can't connect to a broadcast or multicast address: connect
    /// fails at once with ENETUNREACH, SO_BROADCAST or not, over IPv4 and
    /// IPv6.
    async fn tcp_does_not_connect_to_broadcast_or_multicast() {
        let cases = [
            (Domain::IPV4, to(Ipv4Addr::BROADCAST)),
            (Domain::IPV4, to(Ipv4Addr::new(224, 0, 0, 1))),
            (Domain::IPV4, to(Ipv4Addr::new(239, 1, 2, 3))),
            (Domain::IPV6, to("ff02::1".parse::<Ipv6Addr>().unwrap())),
        ];
        for (domain, addr) in cases {
            for broadcast in [false, true] {
                let s = Socket::new(domain, Type::STREAM, None).unwrap();
                s.set_nonblocking(true).unwrap();
                s.set_broadcast(broadcast).unwrap();
                let r = s.connect(&addr);
                assert_eq!(errno(r), Some(libc::ENETUNREACH), "{:?}", addr.as_socket());
            }
        }
    }
}
