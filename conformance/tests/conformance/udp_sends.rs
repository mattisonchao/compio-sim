//! What a UDP send does besides sending: the port it binds, the addresses
//! it takes, the errors and shutdowns it reports, and which socket takes
//! a datagram, or answers that none does.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn v4(ip: Ipv4Addr, port: u16) -> SockAddr {
    SockAddr::from(SocketAddr::from((ip, port)))
}

fn udp() -> Socket {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

fn bound() -> Socket {
    let s = udp();
    s.bind(&v4(Ipv4Addr::LOCALHOST, 0)).unwrap();
    s
}

fn name(s: &Socket) -> SocketAddr {
    s.local_addr().unwrap().as_socket().unwrap()
}

fn send_errno(r: std::io::Result<usize>) -> Option<i32> {
    r.unwrap_err().raw_os_error()
}

/// A port nothing is bound to: one a socket held and gave back.
fn closed_port() -> u16 {
    name(&bound()).port()
}

/// Lets a datagram, or the ICMP error it draws, arrive.
async fn settle() {
    sleep(Duration::from_millis(20)).await;
}

/// The source of the datagram waiting on `s`.
fn recv_from(s: &Socket) -> SocketAddr {
    let mut buf = [std::mem::MaybeUninit::new(0); 16];
    s.recv_from(&mut buf).unwrap().1.as_socket().unwrap()
}

conformance! {
    /// Pins: a UDP send binds the socket's port before it looks at the destination, so one that fails (no destination: EDESTADDRREQ) leaves the socket bound.
    async fn a_failed_udp_send_leaves_the_socket_bound() {
        let s = udp();
        assert_eq!(send_errno(s.send(b"x")), Some(libc::EDESTADDRREQ));
        assert_ne!(name(&s).port(), 0);
    }

    /// Pins: a UDP sendto to port 0 fails with EINVAL.
    async fn a_udp_sendto_port_zero_fails() {
        let s = udp();
        assert_eq!(send_errno(s.send_to(b"x", &v4(Ipv4Addr::LOCALHOST, 0))), Some(libc::EINVAL));
    }

    /// Pins: dissolving a UDP association (connect to AF_UNSPEC) gives back a port the system picked and the address a route chose (getsockname shows 0.0.0.0:0), but keeps an address the program bound, which the next send binds again.
    async fn a_udp_disconnect_gives_back_what_the_connect_chose() {
        let peer = bound();
        let unspec = {
            let storage = socket2::SockAddrStorage::zeroed();
            // SAFETY: a zeroed storage with an AF_UNSPEC family is a valid
            // address of a family's length.
            #[allow(unsafe_code)]
            unsafe {
                SockAddr::new(storage, size_of::<libc::sa_family_t>() as u32)
            }
        };
        let s = udp();
        s.connect(&peer.local_addr().unwrap()).unwrap();
        assert_eq!(name(&s).ip(), Ipv4Addr::LOCALHOST);
        s.connect(&unspec).unwrap();
        assert_eq!(name(&s), SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)));

        let s = bound();
        s.connect(&peer.local_addr().unwrap()).unwrap();
        s.connect(&unspec).unwrap();
        assert_eq!(name(&s), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        assert_eq!(send_errno(s.send(b"x")), Some(libc::EDESTADDRREQ));
        assert_eq!(name(&s).ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(name(&s).port(), 0);
    }

    /// Pins: shutting a UDP socket down for writing makes every later send fail with EPIPE, even when it has no peer and the shutdown itself fails with ENOTCONN, and after a connect.
    async fn a_udp_write_shutdown_stops_sends() {
        let peer = bound();
        let s = udp();
        assert_eq!(s.shutdown(std::net::Shutdown::Write).unwrap_err().raw_os_error(), Some(libc::ENOTCONN));
        assert_eq!(send_errno(s.send_to(b"x", &peer.local_addr().unwrap())), Some(libc::EPIPE));
        s.connect(&peer.local_addr().unwrap()).unwrap();
        assert_eq!(send_errno(s.send(b"x")), Some(libc::EPIPE));
        settle().await;
        assert!(peer.recv_from(&mut [std::mem::MaybeUninit::new(0); 4]).is_err());
    }

    /// Pins: a UDP sendto the unspecified address goes to this host over loopback, from the loopback address.
    async fn a_udp_sendto_the_unspecified_address_goes_over_loopback() {
        let peer = bound();
        let s = udp();
        s.send_to(b"x", &v4(Ipv4Addr::UNSPECIFIED, name(&peer).port())).unwrap();
        settle().await;
        assert_eq!(recv_from(&peer), SocketAddr::from((Ipv4Addr::LOCALHOST, name(&s).port())));
    }

    /// Pins: the ICMP port unreachable an earlier datagram drew comes back from the next send on the connected UDP socket, ECONNREFUSED, once.
    async fn a_udp_send_reports_an_earlier_refusal() {
        let s = udp();
        s.connect(&v4(Ipv4Addr::LOCALHOST, closed_port())).unwrap();
        s.send(b"x").unwrap();
        settle().await;
        assert_eq!(send_errno(s.send(b"x")), Some(libc::ECONNREFUSED));
        s.send(b"x").unwrap();
    }

    /// Pins: a UDP socket connected to port 0 takes datagrams from any port of the peer's address, and hears the refusal of a datagram it sent to any of them.
    async fn a_udp_socket_connected_to_port_zero_takes_any_port() {
        let s = bound();
        s.connect(&v4(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let other = bound();
        other.send_to(b"x", &s.local_addr().unwrap()).unwrap();
        settle().await;
        assert_eq!(recv_from(&s), name(&other));
        s.send_to(b"x", &v4(Ipv4Addr::LOCALHOST, closed_port())).unwrap();
        settle().await;
        assert_eq!(s.take_error().unwrap().and_then(|e| e.raw_os_error()), Some(libc::ECONNREFUSED));
    }

    /// Pins: a datagram to a port whose UDP socket is connected to another peer finds no socket: a connected sender hears ECONNREFUSED.
    async fn a_udp_socket_connected_elsewhere_refuses_other_senders() {
        let elsewhere = bound();
        let s = bound();
        s.connect(&elsewhere.local_addr().unwrap()).unwrap();
        let sender = bound();
        sender.connect(&s.local_addr().unwrap()).unwrap();
        sender.send(b"x").unwrap();
        settle().await;
        assert_eq!(sender.take_error().unwrap().and_then(|e| e.raw_os_error()), Some(libc::ECONNREFUSED));
        assert!(s.recv_from(&mut [std::mem::MaybeUninit::new(0); 4]).is_err());
    }

    /// Pins: a connected UDP socket still sends to an explicit other address with sendto; and connecting it to a new peer keeps what the old peer already queued: the next read returns it, from the old peer, so a client that reuses a socket must check where a reply came from.
    async fn udp_reconnect_keeps_what_was_queued() {
        let lo = || std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (a, b, c) = (lo(), lo(), lo());
        a.connect(b.local_addr().unwrap()).unwrap();
        assert_eq!(a.send_to(b"to-c", c.local_addr().unwrap()).unwrap(), 4);
        sleep(Duration::from_millis(10)).await;
        c.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(c.recv_from(&mut buf).unwrap().0, 4);
        b.send_to(b"from-b", a.local_addr().unwrap()).unwrap();
        sleep(Duration::from_millis(10)).await;
        a.connect(c.local_addr().unwrap()).unwrap();
        a.set_nonblocking(true).unwrap();
        let (n, from) = a.recv_from(&mut buf).unwrap();
        assert_eq!((&buf[..n], from), (&b"from-b"[..], b.local_addr().unwrap()));
    }
}
