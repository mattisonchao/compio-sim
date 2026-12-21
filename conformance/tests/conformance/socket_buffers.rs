//! The send and receive buffer sizes a socket starts with, read with
//! `getsockopt(SO_SNDBUF/SO_RCVBUF)`, and what setting them keeps.
//!
//! Linux takes the defaults from sysctls: `net.ipv4.tcp_wmem`/`tcp_rmem`
//! (their middle value) for TCP, `net.core.wmem_default`/`rmem_default` for
//! every other socket. Hosts set these differently (GitHub's runners raise
//! `rmem_default`), so on a kernel backend the tests read them; the
//! simulation models the stock values: 16384/131072 for TCP, 212992 for
//! the rest.

use std::net::{Ipv4Addr, Ipv6Addr};

use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

/// The send and receive buffer sizes a new socket of `domain` and `ty`
/// reports.
fn defaults(domain: Domain, ty: Type) -> (usize, usize) {
    let socket = Socket::new(domain, ty, None).unwrap();
    (
        socket.send_buffer_size().unwrap(),
        socket.recv_buffer_size().unwrap(),
    )
}

/// The value of the sysctl at `path` under `/proc/sys/net`, or its `field`th
/// number for a sysctl that holds several.
fn sysctl(path: &str, field: usize) -> usize {
    let text = std::fs::read_to_string(format!("/proc/sys/net/{path}")).unwrap();
    text.split_whitespace().nth(field).unwrap().parse().unwrap()
}

/// What a new TCP socket starts with: the defaults of `tcp_wmem`/`tcp_rmem`.
fn tcp_defaults() -> (usize, usize) {
    if cfg!(compio_sim) {
        (16_384, 131_072)
    } else {
        (sysctl("ipv4/tcp_wmem", 1), sysctl("ipv4/tcp_rmem", 1))
    }
}

/// What every other socket starts with: `wmem_default`/`rmem_default`.
fn core_defaults() -> (usize, usize) {
    if cfg!(compio_sim) {
        (212_992, 212_992)
    } else {
        (
            sysctl("core/wmem_default", 0),
            sysctl("core/rmem_default", 0),
        )
    }
}

conformance! {
    /// Pins: a new TCP socket reports `tcp_wmem`'s and `tcp_rmem`'s defaults (16384 and 131072 stock).
    async fn tcp_starts_with_its_own_buffer_sizes() {
        assert_eq!(defaults(Domain::IPV4, Type::STREAM), tcp_defaults());
        assert_eq!(defaults(Domain::IPV6, Type::STREAM), tcp_defaults());
    }

    /// Pins: a new UDP socket, IPv4 or IPv6, reports `wmem_default` and `rmem_default` (212992 stock).
    async fn udp_starts_with_the_core_defaults() {
        assert_eq!(defaults(Domain::IPV4, Type::DGRAM), core_defaults());
        assert_eq!(defaults(Domain::IPV6, Type::DGRAM), core_defaults());
    }

    /// Pins: a new Unix socket, stream or datagram, reports `wmem_default` and `rmem_default`.
    async fn unix_starts_with_the_core_defaults() {
        assert_eq!(defaults(Domain::UNIX, Type::STREAM), core_defaults());
        assert_eq!(defaults(Domain::UNIX, Type::DGRAM), core_defaults());
    }

    /// Pins: setting a UDP socket's buffers keeps twice the request, as for TCP.
    async fn udp_buffers_keep_twice_the_request() {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let socket = socket2::SockRef::from(&socket);
        socket.set_send_buffer_size(8192).unwrap();
        socket.set_recv_buffer_size(8192).unwrap();
        assert_eq!(socket.send_buffer_size().unwrap(), 16_384);
        assert_eq!(socket.recv_buffer_size().unwrap(), 16_384);
        let v6 = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        assert_eq!(socket2::SockRef::from(&v6).send_buffer_size().unwrap(), core_defaults().0);
    }
}
