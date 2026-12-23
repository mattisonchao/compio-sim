//! recv flags (`MSG_TRUNC`, `MSG_WAITALL`, `MSG_ERRQUEUE`) and the address
//! sharing that `SO_REUSEPORT` allows, through libc.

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

    /// Pins: recv with MSG_WAITALL that may not wait (MSG_DONTWAIT) returns all that has arrived, though less than the buffer, from writes sent apart; with nothing there, EAGAIN.
    async fn recv_waitall_that_may_not_wait_takes_all_that_arrived() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let flags = libc::MSG_WAITALL | libc::MSG_DONTWAIT;
        let mut buf = vec![MaybeUninit::<u8>::uninit(); 4096];
        let err = SockRef::from(&client).recv_with_flags(&mut buf, flags).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        for round in 0..8u8 {
            server.write_all(vec![round; 100]).await.unwrap();
            server.write_all(vec![round; 200]).await.unwrap();
            sleep(Duration::from_millis(20)).await;
            let n = SockRef::from(&client).recv_with_flags(&mut buf, flags).unwrap();
            assert_eq!(n, 300, "round {round}");
        }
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

    /// Pins: recv with MSG_ERRQUEUE on a blocking TCP or UDP socket with no error queued returns at once with EAGAIN, data waiting or not, and leaves the data to read.
    async fn recv_errqueue_never_waits() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let udp = UdpSocket::bind(any_local()).unwrap();
        let mut buf = [MaybeUninit::<u8>::uninit(); 8];
        for socket in [SockRef::from(&client), SockRef::from(&udp)] {
            let err = socket.recv_with_flags(&mut buf, libc::MSG_ERRQUEUE).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EAGAIN));
        }
        server.write_all(b"data".to_vec()).await.0.unwrap();
        udp.send_to(b"data", udp.local_addr().unwrap()).unwrap();
        sleep(Duration::from_millis(20)).await;
        for socket in [SockRef::from(&client), SockRef::from(&udp)] {
            let err = socket.recv_with_flags(&mut buf, libc::MSG_ERRQUEUE).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EAGAIN));
            assert_eq!(socket.recv_with_flags(&mut buf[..4], libc::MSG_WAITALL).unwrap(), 4);
        }
    }

    /// Pins: recv with MSG_TRUNC on a TCP stream discards what it reads, leaving the buffer as it was; with MSG_PEEK it only counts.
    async fn tcp_recv_trunc_discards() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        server.write_all(b"hello".to_vec()).await.0.unwrap();
        sleep(Duration::from_millis(20)).await;
        let socket = SockRef::from(&client);
        let mut buf = [MaybeUninit::new(b'.'); 3];
        let flags = libc::MSG_TRUNC | libc::MSG_PEEK | libc::MSG_WAITALL;
        assert_eq!(socket.recv_with_flags(&mut buf, flags).unwrap(), 3);
        let n = socket.recv_with_flags(&mut buf, libc::MSG_TRUNC | libc::MSG_WAITALL).unwrap();
        assert_eq!(n, 3);
        // SAFETY: every byte was set when the buffer was made.
        #[allow(unsafe_code)]
        let kept: Vec<u8> = buf.iter().map(|b| unsafe { b.assume_init() }).collect();
        assert_eq!(kept, b"...");
        let mut rest = [MaybeUninit::<u8>::uninit(); 2];
        assert_eq!(socket.recv_with_flags(&mut rest, libc::MSG_WAITALL).unwrap(), 2);
        // SAFETY: recv filled both bytes.
        #[allow(unsafe_code)]
        let rest: Vec<u8> = rest.iter().map(|b| unsafe { b.assume_init() }).collect();
        assert_eq!(rest, b"lo");
    }

    /// Pins: a UDP socket cannot send urgent data: send with MSG_OOB fails with EOPNOTSUPP, before its destination is looked at.
    async fn udp_send_oob_is_not_supported() {
        let udp = UdpSocket::bind(any_local()).unwrap();
        let socket = SockRef::from(&udp);
        let to = udp.local_addr().unwrap().into();
        let err = socket.send_to_with_flags(b"x", &to, libc::MSG_OOB).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
        let err = socket.send_with_flags(b"x", libc::MSG_OOB).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));
    }

    /// Pins: recv with MSG_OOB on a TCP stream with no urgent data fails with EINVAL, data waiting or not, and leaves the data to read.
    async fn tcp_recv_oob_without_urgent_data_is_invalid() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let socket = SockRef::from(&client);
        let mut buf = [MaybeUninit::<u8>::uninit(); 4];
        let err = socket.recv_with_flags(&mut buf, libc::MSG_OOB).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        server.write_all(b"data".to_vec()).await.0.unwrap();
        sleep(Duration::from_millis(20)).await;
        let err = socket.recv_with_flags(&mut buf, libc::MSG_OOB).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(socket.recv_with_flags(&mut buf, libc::MSG_WAITALL).unwrap(), 4);
    }

    /// Pins: with no urgent data, a read with MSG_OOB fails with ENOTCONN on a TCP listener, EINVAL on a TCP socket not connected, and EOPNOTSUPP on a Unix datagram socket.
    async fn oob_reads_fail_by_socket_kind() {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        listener.bind(&any_local().into()).unwrap();
        listener.listen(4).unwrap();
        let fresh = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let dir = compio_sim_conformance::Scratch::new();
        let unix = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        unix.bind(&socket2::SockAddr::unix(dir.join("u")).unwrap()).unwrap();
        let mut buf = [MaybeUninit::<u8>::uninit(); 4];
        let flags = libc::MSG_OOB | libc::MSG_DONTWAIT;
        for (socket, errno) in [(&listener, libc::ENOTCONN), (&fresh, libc::EINVAL), (&unix, libc::EOPNOTSUPP)] {
            let err = socket.recv_with_flags(&mut buf, flags).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(errno));
        }
    }
}
