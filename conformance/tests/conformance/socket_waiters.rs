//! Several operations waiting on one socket at once, and socket state edges
//! (listen on a connected socket, the source address of a connected UDP
//! socket, the error after a reset, non-blocking libc reads).

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

fn any_local() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// Fails the test if `f` takes longer than five seconds.
async fn within<T>(f: impl Future<Output = T>) -> T {
    compio::time::timeout(Duration::from_secs(5), f)
        .await
        .expect("finishes within five seconds")
}

conformance! {
    /// Pins: two accepts waiting on one listener both complete once two clients connect.
    async fn two_accepts_on_one_listener_both_complete() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first = compio::runtime::spawn({
            let listener = listener.clone();
            async move { listener.accept().await.map(|(_, from)| from) }
        });
        let second = compio::runtime::spawn({
            let listener = listener.clone();
            async move { listener.accept().await.map(|(_, from)| from) }
        });
        // Let both accepts start waiting.
        compio::time::sleep(Duration::from_millis(10)).await;
        let _a = TcpStream::connect(addr).await.unwrap();
        let _b = TcpStream::connect(addr).await.unwrap();
        within(async {
            first.await.unwrap().unwrap();
            second.await.unwrap().unwrap();
        })
        .await;
    }

    /// Pins: two receives waiting on one UDP socket both complete once two datagrams arrive.
    async fn two_receives_on_one_udp_socket_both_complete() {
        let socket = UdpSocket::bind(any_local()).await.unwrap();
        let addr = socket.local_addr().unwrap();
        let receive = |socket: UdpSocket| async move {
            socket.recv_from(Vec::with_capacity(8)).await.0.map(|(n, _)| n)
        };
        let first = compio::runtime::spawn(receive(socket.clone()));
        let second = compio::runtime::spawn(receive(socket.clone()));
        compio::time::sleep(Duration::from_millis(10)).await;
        let sender = UdpSocket::bind(any_local()).await.unwrap();
        sender.send_to(b"one".to_vec(), addr).await.0.unwrap();
        sender.send_to(b"two".to_vec(), addr).await.0.unwrap();
        within(async {
            assert_eq!(first.await.unwrap().unwrap(), 3);
            assert_eq!(second.await.unwrap().unwrap(), 3);
        })
        .await;
    }

    /// Pins: two tasks reading one TCP stream both see their reads complete, and between them get every byte once, in order.
    /// A read may return fewer bytes than have arrived, so each task reads until EOF.
    async fn two_reads_on_one_stream_both_complete() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let read_to_end = |mut stream: TcpStream| async move {
            let mut got = Vec::new();
            loop {
                let compio::BufResult(n, buf) = stream.read(Vec::with_capacity(4)).await;
                match n.unwrap() {
                    0 => return got,
                    n => got.extend_from_slice(&buf[..n]),
                }
            }
        };
        let first = compio::runtime::spawn(read_to_end(server.clone()));
        let second = compio::runtime::spawn(read_to_end(server.clone()));
        compio::time::sleep(Duration::from_millis(10)).await;
        client.write_all(b"abcd".to_vec()).await.0.unwrap();
        compio::time::sleep(Duration::from_millis(10)).await;
        client.write_all(b"efgh".to_vec()).await.0.unwrap();
        client.close().await.unwrap();
        within(async {
            let first = first.await.unwrap();
            let second = second.await.unwrap();
            // Each task's reads take later bytes than its earlier ones.
            for got in [&first, &second] {
                assert!(got.windows(2).all(|w| w[0] < w[1]), "out of order: {got:?}");
            }
            let mut all = [first.as_slice(), second.as_slice()].concat();
            all.sort_unstable();
            assert_eq!(all, b"abcdefgh", "every byte exactly once");
        })
        .await;
    }

    /// Pins: listen on a connected TCP socket fails with InvalidInput (EINVAL) and leaves the connection working.
    async fn listen_on_a_connected_socket_is_invalid() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.connect(&addr.into()).unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let err = socket.listen(1).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        let mut client = TcpStream::from_std(socket.into()).unwrap();
        client.write_all(b"ok".to_vec()).await.0.unwrap();
        let mut server = server;
        let n = server.read(Vec::with_capacity(2)).await.0.unwrap();
        assert_eq!(n, 2);
    }

    /// Pins: a UDP socket bound to the wildcard and connected to loopback reports the loopback source address.
    async fn connected_udp_reports_the_route_source() {
        let peer = UdpSocket::bind(any_local()).await.unwrap();
        let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        socket.connect(peer.local_addr().unwrap()).await.unwrap();
        assert_eq!(socket.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
    }

    /// Pins: after the peer resets an established connection, a write fails with ConnectionReset.
    async fn write_after_a_reset_is_connection_reset() {
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        socket2::SockRef::from(&client).set_linger(Some(Duration::ZERO)).unwrap();
        client.close().await.unwrap();
        compio::time::sleep(Duration::from_millis(20)).await;
        let err = server.write(b"late".to_vec()).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    }

    /// Pins: a libc read on a non-blocking std stream with no data fails with WouldBlock.
    async fn std_read_non_blocking_would_block() {
        use std::io::Read;
        let listener = TcpListener::bind(any_local()).await.unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().await.unwrap();
        client.set_nonblocking(true).unwrap();
        let err = client.read(&mut [0; 8]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
    }

    /// Pins: a Unix stream listener bound to an abstract name accepts a connect to that name.
    async fn abstract_unix_name_connects() {
        // Abstract names are one namespace for the whole machine, and the
        // backends' variants of this test run at once: one name each.
        let name = format!(
            "\0compio-sim-conformance-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let addr = socket2::SockAddr::unix(&name).unwrap();
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        listener.bind(&addr).unwrap();
        listener.listen(4).unwrap();
        let client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        client.connect(&addr).unwrap();
        assert!(!listener.local_addr().unwrap().is_unnamed());
    }
}
