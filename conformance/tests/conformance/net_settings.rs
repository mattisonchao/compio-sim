//! The default socket buffer sizes and ephemeral port range of a host, as
//! the simulated world configures them by default.

use std::net::{Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;

use compio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use compio_sim_conformance::conformance;

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

/// The host's ephemeral port range: Linux's default on the simulated world,
/// `net.ipv4.ip_local_port_range` on the kernel.
fn ephemeral_ports() -> RangeInclusive<u16> {
    #[cfg(compio_sim)]
    {
        32768..=60999
    }
    #[cfg(not(compio_sim))]
    {
        let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap();
        let mut ends = text.split_whitespace().map(|p| p.parse::<u16>().unwrap());
        ends.next().unwrap()..=ends.next().unwrap()
    }
}

conformance! {
    /// Pins: a new TCP socket reports the default send and receive buffers, 16384 and 131072 bytes (`tcp_wmem` and `tcp_rmem`).
    async fn tcp_default_buffer_sizes() {
        let socket = TcpSocket::new_v4().await.unwrap();
        assert_eq!(socket.send_buffer_size().unwrap(), 16384);
        assert_eq!(socket.recv_buffer_size().unwrap(), 131_072);
    }

    /// Pins: a bind to port 0 and a connect without a bind take ports from the host's ephemeral range.
    async fn picked_ports_are_ephemeral() {
        let ports = ephemeral_ports();
        let udp = UdpSocket::bind(ANY_LOCAL).await.unwrap();
        assert!(ports.contains(&udp.local_addr().unwrap().port()));
        let listener = TcpListener::bind(SocketAddr::from(ANY_LOCAL)).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        assert!(ports.contains(&client.local_addr().unwrap().port()));
    }
}
