//! The names a socket has after it connects: to the unspecified address,
//! which means this host, and after a connect that was refused.

use std::net::{Ipv4Addr, SocketAddr};

use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn name(socket: &Socket) -> SocketAddr {
    socket.local_addr().unwrap().as_socket().unwrap()
}

conformance! {
    /// Pins: a connect to 0.0.0.0 goes to this host over loopback: a TCP client is named 127.0.0.1, and a UDP socket's peer reads as 127.0.0.1.
    async fn a_connect_to_the_unspecified_address_is_loopback() {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))).unwrap();
        listener.listen(4).unwrap();
        let port = name(&listener).port();
        let to = SockAddr::from(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)));
        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        client.connect(&to).unwrap();
        assert_eq!(name(&client).ip(), Ipv4Addr::LOCALHOST);
        let (_server, from) = listener.accept().unwrap();
        assert_eq!(from.as_socket().unwrap(), name(&client));

        let udp = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        udp.connect(&to).unwrap();
        assert_eq!(name(&udp).ip(), Ipv4Addr::LOCALHOST);
        assert_eq!(udp.peer_addr().unwrap().as_socket().unwrap(), SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }

    /// Pins: a TCP socket bound to the unspecified address takes the route's source address when it connects, keeping its port, and the server sees that address.
    async fn a_wildcard_bound_client_connects_from_the_routes_address() {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        listener.listen(4).unwrap();
        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        client.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))).unwrap();
        let port = name(&client).port();
        client.connect(&SockAddr::from(name(&listener))).unwrap();
        assert_eq!(name(&client), SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        let (_server, from) = listener.accept().unwrap();
        assert_eq!(from.as_socket().unwrap(), name(&client));
    }
}

conformance! {
    /// Pins: a UDP socket connected to port 0 has no peer for getpeername (ENOTCONN).
    async fn a_peer_on_port_zero_is_no_peer() {
        let udp = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        udp.connect(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        let err = udp.peer_addr().unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
    }
}
