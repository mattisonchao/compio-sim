//! Binding an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`), and a dual-stack
//! wildcard, through each way of making the socket: compio's own API, and
//! `socket2` through libc; with `IPV6_V6ONLY` set on, set off, or left at its
//! default (off on Linux).

use std::future::{Future, poll_fn};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::Poll;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use compio_sim_conformance::conformance;
use socket2::{Domain, Protocol, SockRef, Socket, Type};

/// The IPv4 loopback with port `port`, mapped into IPv6.
fn mapped_loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), port))
}

/// `addr` as an IPv4-mapped IPv6 address, if it is IPv4.
fn mapped(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(a) => SocketAddr::from((a.ip().to_ipv6_mapped(), a.port())),
        v6 => v6,
    }
}

/// How a test sets `IPV6_V6ONLY` before it binds.
#[derive(Clone, Copy)]
enum V6Only {
    Default,
    Off,
    On,
}

/// An IPv6 TCP socket made through socket2 (libc), with `IPV6_V6ONLY` as
/// given.
fn socket2_stream(only: V6Only) -> Socket {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
    match only {
        V6Only::Default => {}
        V6Only::Off => socket.set_only_v6(false).unwrap(),
        V6Only::On => socket.set_only_v6(true).unwrap(),
    }
    socket
}

/// Connects an IPv4 client to `port` on 127.0.0.1, accepts it on
/// `listener`, and checks that both ends name each other by mapped
/// addresses and that bytes flow.
async fn takes_an_ipv4_client(listener: &TcpListener, port: u16) {
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let (mut server, from) = listener.accept().await.unwrap();
    assert_eq!(from, mapped(client.local_addr().unwrap()));
    server.write_all(b"hi".to_vec()).await.0.unwrap();
    let BufResult(res, buf) = client.read_exact(vec![0; 2]).await;
    res.unwrap();
    assert_eq!(buf, b"hi");
}

conformance! {
    /// Pins: through socket2, an IPv6 socket with `IPV6_V6ONLY` set off binds
    /// the mapped IPv4 loopback with port 0, gets a port, and once it listens
    /// takes IPv4 clients.
    async fn socket2_v6only_off_binds_the_mapped_loopback() {
        let socket = socket2_stream(V6Only::Off);
        socket.bind(&mapped_loopback(0).into()).unwrap();
        let local = socket.local_addr().unwrap().as_socket().unwrap();
        assert_eq!(local.ip(), Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        assert_ne!(local.port(), 0);
        socket.listen(16).unwrap();
        let listener = TcpListener::from_std(socket.into()).unwrap();
        takes_an_ipv4_client(&listener, local.port()).await;
    }

    /// Pins: through socket2, an IPv6 socket that never sets `IPV6_V6ONLY` is
    /// dual-stack, as Linux's default `bindv6only=0` makes it: it binds the
    /// mapped IPv4 loopback.
    async fn socket2_default_binds_the_mapped_loopback() {
        let socket = socket2_stream(V6Only::Default);
        assert!(!socket.only_v6().unwrap());
        socket.bind(&mapped_loopback(0).into()).unwrap();
        socket.listen(16).unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();
        let listener = TcpListener::from_std(socket.into()).unwrap();
        takes_an_ipv4_client(&listener, port).await;
    }

    /// Pins: through socket2, an IPv6-only socket refuses the mapped IPv4
    /// loopback with EINVAL, and still binds an IPv6 address after.
    async fn socket2_v6only_on_refuses_the_mapped_loopback() {
        let socket = socket2_stream(V6Only::On);
        let err = socket.bind(&mapped_loopback(0).into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        socket
            .bind(&SocketAddr::from((Ipv6Addr::LOCALHOST, 0)).into())
            .unwrap();
    }

    /// Pins: a dual-stack listener set up as many servers do (socket2,
    /// `IPV6_V6ONLY` off, `SO_REUSEADDR`, bind `[::]:0`, `SO_REUSEPORT` once
    /// bound, listen, and a second socket sharing the port) takes IPv4
    /// clients of 127.0.0.1.
    async fn socket2_dual_stack_wildcard_group_takes_ipv4_clients() {
        let first = socket2_stream(V6Only::Off);
        first.set_reuse_address(true).unwrap();
        first
            .bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())
            .unwrap();
        first.set_reuse_port(true).unwrap();
        first.listen(128).unwrap();
        let addr = first.local_addr().unwrap().as_socket().unwrap();
        assert_eq!(addr.ip(), Ipv6Addr::UNSPECIFIED);

        let second = socket2_stream(V6Only::Off);
        second.set_reuse_address(true).unwrap();
        second.set_reuse_port(true).unwrap();
        second.bind(&addr.into()).unwrap();
        second.listen(128).unwrap();

        // Each IPv4 client is taken by one of the two.
        let listeners = [
            TcpListener::from_std(first.into()).unwrap(),
            TcpListener::from_std(second.into()).unwrap(),
        ];
        for _ in 0..4 {
            let client = TcpStream::connect((Ipv4Addr::LOCALHOST, addr.port()))
                .await
                .unwrap();
            let want = mapped(client.local_addr().unwrap());
            let accepts = listeners.iter().map(|l| Box::pin(l.accept()));
            let (_, from) = first_of(accepts).await.unwrap();
            assert_eq!(from, want);
        }
    }

    /// Pins: compio's TcpSocket, with `IPV6_V6ONLY` set off through socket2,
    /// binds the mapped IPv4 loopback and takes IPv4 clients.
    async fn compio_socket_v6only_off_binds_the_mapped_loopback() {
        let socket = TcpSocket::new_v6().await.unwrap();
        SockRef::from(&socket).set_only_v6(false).unwrap();
        socket.bind(mapped_loopback(0)).await.unwrap();
        let listener = socket.listen(16).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        takes_an_ipv4_client(&listener, port).await;
    }

    /// Pins: compio's TcpListener::bind on a mapped address (the option left
    /// at its default) listens there and takes IPv4 clients.
    async fn compio_listener_binds_the_mapped_loopback() {
        let listener = TcpListener::bind(mapped_loopback(0)).await.unwrap();
        let local = listener.local_addr().unwrap();
        assert_eq!(local.ip(), Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        takes_an_ipv4_client(&listener, local.port()).await;
    }

    /// Pins: compio's UdpSocket::bind on a mapped address receives an IPv4
    /// sender's datagram, naming the sender by its mapped address.
    async fn compio_udp_binds_the_mapped_loopback() {
        let receiver = UdpSocket::bind(mapped_loopback(0)).await.unwrap();
        let port = receiver.local_addr().unwrap().port();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        sender
            .send_to(b"ping".to_vec(), (Ipv4Addr::LOCALHOST, port))
            .await
            .0
            .unwrap();
        let BufResult(res, buf) = receiver.recv_from(Vec::with_capacity(16)).await;
        let (n, from) = res.unwrap();
        assert_eq!(&buf[..n], b"ping");
        assert_eq!(from, mapped(sender.local_addr().unwrap()));
    }

    /// Pins: the error kind for a mapped bind on an IPv6-only socket made by
    /// compio is InvalidInput (EINVAL).
    async fn compio_socket_v6only_on_refuses_the_mapped_loopback() {
        let socket = TcpSocket::new_v6().await.unwrap();
        SockRef::from(&socket).set_only_v6(true).unwrap();
        let err = socket.bind(mapped_loopback(0)).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }
}

/// The output of whichever of `futures` finishes first.
async fn first_of<F: Future + Unpin>(futures: impl IntoIterator<Item = F>) -> F::Output {
    let mut futures: Vec<F> = futures.into_iter().collect();
    poll_fn(move |cx| {
        for future in &mut futures {
            if let Poll::Ready(out) = Pin::new(future).poll(cx) {
                return Poll::Ready(out);
            }
        }
        Poll::Pending
    })
    .await
}
