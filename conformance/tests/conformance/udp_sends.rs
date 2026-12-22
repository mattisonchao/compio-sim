//! What a UDP send does besides sending: the port it binds, the addresses
//! it takes, the errors and shutdowns it reports, and which socket takes
//! a datagram, or answers that none does.

use std::net::{Ipv4Addr, SocketAddr};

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

fn name(s: &Socket) -> SocketAddr {
    s.local_addr().unwrap().as_socket().unwrap()
}

fn send_errno(r: std::io::Result<usize>) -> Option<i32> {
    r.unwrap_err().raw_os_error()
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
}
