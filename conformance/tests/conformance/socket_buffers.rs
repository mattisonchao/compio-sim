//! The send and receive buffer sizes a socket starts with, read with
//! `getsockopt(SO_SNDBUF/SO_RCVBUF)`, and what setting them keeps.
//!
//! The defaults pinned here are Linux's: `net.ipv4.tcp_wmem`/`tcp_rmem`
//! for TCP, `net.core.wmem_default`/`rmem_default` for every other socket.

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

}
