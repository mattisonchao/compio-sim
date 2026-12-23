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

    /// Pins: a refused TCP connect leaves the socket bound to the port it took, on the unspecified address.
    async fn a_refused_connect_keeps_its_port_on_the_unspecified_address() {
        let bound = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        bound.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let err = client.connect(&SockAddr::from(name(&bound))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
        let after = name(&client);
        assert_eq!(after.ip(), Ipv4Addr::UNSPECIFIED);
        assert_ne!(after.port(), 0);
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

conformance! {
    /// Pins: a refused connect gives back a port the system picked: the socket can bind again, and another socket can take that port, though getsockname still reports it.
    async fn a_refused_connect_gives_back_a_picked_port() {
        let bound = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        bound.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        client.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        let picked = name(&client);
        client.connect(&SockAddr::from(name(&bound))).unwrap_err();
        assert_eq!(name(&client), picked, "an address the program bound stays");
        let other = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        other.bind(&SockAddr::from(picked)).unwrap();
        client.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
    }

    /// Pins: a reset connection is closed: getpeername and shutdown fail with ENOTCONN, and a port the system picked is given back, so the socket can bind again.
    async fn a_reset_connection_is_closed() {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        listener.listen(4).unwrap();
        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        client.connect(&SockAddr::from(name(&listener))).unwrap();
        let before = name(&client);
        // Closing the listener resets the connection it never accepted.
        drop(listener);
        compio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(client.peer_addr().unwrap_err().raw_os_error(), Some(libc::ENOTCONN));
        let err = client.shutdown(std::net::Shutdown::Both).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTCONN));
        assert_eq!(name(&client), before, "getsockname still reports it");
        client.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
    }

    /// Pins: a listener shut down for reading keeps a port the program chose: binding it again fails with EINVAL, another socket gets EADDRINUSE.
    async fn a_shut_down_listener_keeps_a_port_it_chose() {
        let probe = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        probe.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        let addr = name(&probe);
        drop(probe);
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&SockAddr::from(addr)).unwrap();
        listener.listen(4).unwrap();
        listener.shutdown(std::net::Shutdown::Read).unwrap();
        let err = listener.bind(&SockAddr::from(addr)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        let other = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        assert_eq!(other.bind(&SockAddr::from(addr)).unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
    }

    /// Pins: a bind that fails because the port is taken (EADDRINUSE) resets the address a socket still reports, after a refused connect gave its port back, to the wildcard; the port stays.
    async fn a_failed_bind_forgets_a_kept_address() {
        let any = |port| SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        let closed = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        closed.bind(&any(0)).unwrap();
        let to = closed.local_addr().unwrap();
        drop(closed);
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        s.bind(&any(0)).unwrap();
        let port = name(&s).port();
        assert_eq!(s.connect(&to).unwrap_err().raw_os_error(), Some(libc::ECONNREFUSED));
        assert_eq!(name(&s), SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        let taken = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        taken.bind(&any(0)).unwrap();
        assert_eq!(s.bind(&taken.local_addr().unwrap()).unwrap_err().raw_os_error(), Some(libc::EADDRINUSE));
        assert_eq!(name(&s), SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)));
    }

    /// Pins: a non-blocking TCP connect refused after it returned keeps the
    /// address its route chose, with its port, while SO_ERROR reports the
    /// refusal; the next connect fails (ECONNABORTED) and disconnects the
    /// socket, which then reports the unspecified address.
    async fn a_refused_non_blocking_connect_keeps_its_route_until_a_connect_reports_it() {
        let closed = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        closed.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))).unwrap();
        let to = SockAddr::from(name(&closed));
        drop(closed);
        let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        client.set_nonblocking(true).unwrap();
        let err = client.connect(&to).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINPROGRESS));
        compio::time::sleep(std::time::Duration::from_millis(20)).await;
        let routed = name(&client);
        assert_eq!(routed.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(routed.port(), 0);
        let refused = client.take_error().unwrap().unwrap();
        assert_eq!(refused.raw_os_error(), Some(libc::ECONNREFUSED));
        assert_eq!(name(&client), routed);
        let err = client.connect(&to).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ECONNABORTED));
        assert_eq!(name(&client), SocketAddr::from((Ipv4Addr::UNSPECIFIED, routed.port())));
    }
}
