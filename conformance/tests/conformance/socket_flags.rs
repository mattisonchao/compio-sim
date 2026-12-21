//! recv flags (`MSG_TRUNC`, `MSG_WAITALL`) and the address sharing that
//! `SO_REUSEPORT` allows, through libc.

use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::Duration;

use compio::io::AsyncWriteExt;
use compio::net::TcpListener;
use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockRef, Socket, Type};

fn any_local() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

conformance! {
    /// Pins: recv with MSG_TRUNC returns a datagram's full length, with or without MSG_PEEK, though only the buffer's worth is copied.
    async fn recv_trunc_returns_the_datagram_length() {
        let (a, b) = (UdpSocket::bind(any_local()).unwrap(), UdpSocket::bind(any_local()).unwrap());
        let to = b.local_addr().unwrap();
        a.send_to(b"0123456789", to).unwrap();
        sleep(Duration::from_millis(20)).await;
        let mut buf = [MaybeUninit::<u8>::uninit(); 4];
        let socket = SockRef::from(&b);
        let n = socket.recv_with_flags(&mut buf, libc::MSG_PEEK | libc::MSG_TRUNC).unwrap();
        assert_eq!(n, 10);
        let n = socket.recv_with_flags(&mut buf, libc::MSG_TRUNC).unwrap();
        assert_eq!(n, 10);
    }

    /// Pins: recv with MSG_WAITALL on a TCP stream fills the whole buffer when that much has arrived.
    async fn recv_waitall_fills_the_buffer() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        server.write_all(vec![7u8; 4096]).await.unwrap();
        sleep(Duration::from_millis(20)).await;
        let mut buf = vec![MaybeUninit::<u8>::uninit(); 4096];
        let n = SockRef::from(&client).recv_with_flags(&mut buf, libc::MSG_WAITALL).unwrap();
        assert_eq!(n, 4096);
    }

    /// Pins: with SO_REUSEPORT on both, one UDP socket binds 0.0.0.0:p and another 127.0.0.1:p.
    async fn reuseport_shares_a_port_between_wildcard_and_loopback() {
        let wildcard = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        wildcard.set_reuse_port(true).unwrap();
        wildcard.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into()).unwrap();
        let port = wildcard.local_addr().unwrap().as_socket().unwrap().port();
        let loopback = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        loopback.set_reuse_port(true).unwrap();
        loopback.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)).into()).unwrap();
    }
}
