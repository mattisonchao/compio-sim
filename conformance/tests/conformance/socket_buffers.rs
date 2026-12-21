//! The send and receive buffer sizes a socket starts with, read with
//! `getsockopt(SO_SNDBUF/SO_RCVBUF)`, and what setting them keeps.
//!
//! The defaults pinned here are Linux's: `net.ipv4.tcp_wmem`/`tcp_rmem`
//! for TCP, `net.core.wmem_default`/`rmem_default` for every other socket.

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

conformance! {
    /// Pins: a new TCP socket reports 16384 bytes to send and 131072 to receive.
    async fn tcp_starts_with_its_own_buffer_sizes() {
        assert_eq!(defaults(Domain::IPV4, Type::STREAM), (16_384, 131_072));
        assert_eq!(defaults(Domain::IPV6, Type::STREAM), (16_384, 131_072));
    }

    /// Pins: a new UDP socket, IPv4 or IPv6, reports 212992 bytes each way.
    async fn udp_starts_with_the_core_defaults() {
        assert_eq!(defaults(Domain::IPV4, Type::DGRAM), (212_992, 212_992));
        assert_eq!(defaults(Domain::IPV6, Type::DGRAM), (212_992, 212_992));
    }

    /// Pins: a new Unix socket, stream or datagram, reports 212992 bytes each way.
    async fn unix_starts_with_the_core_defaults() {
        assert_eq!(defaults(Domain::UNIX, Type::STREAM), (212_992, 212_992));
        assert_eq!(defaults(Domain::UNIX, Type::DGRAM), (212_992, 212_992));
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
        assert_eq!(socket2::SockRef::from(&v6).send_buffer_size().unwrap(), 212_992);
    }
}
