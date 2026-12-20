//! Socket behaviour that programs rely on at the edges: probing for
//! dual-stack support, and a cancelled accept racing a connect. The abortive
//! close of `SO_LINGER` 0 has cases of its own.

use std::future::{Future, poll_fn};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::task::Poll;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::{sleep, timeout};
use compio_sim_conformance::conformance;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// `addr` as an IPv4-mapped IPv6 address, if it is IPv4.
fn mapped(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(a) => SocketAddr::from((a.ip().to_ipv6_mapped(), a.port())),
        v6 => v6,
    }
}

/// The IPv4 loopback with port 0, mapped into IPv6.
fn mapped_loopback() -> SockAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 0)).into()
}

/// What a read sees: `Some(n)` bytes, or `None` at EOF or after a reset.
async fn read_once(stream: &mut TcpStream) -> Option<usize> {
    let BufResult(res, _) = stream.read(Vec::with_capacity(16)).await;
    match res {
        Ok(0) | Err(_) => None,
        Ok(n) => Some(n),
    }
}

/// Starts an accept on `listener`, so that it waits in the driver, and
/// returns it unpolled from then on.
async fn waiting_accept(
    listener: &TcpListener,
) -> impl Future<Output = std::io::Result<(TcpStream, SocketAddr)>> + '_ {
    let mut accept = Box::pin(listener.accept());
    poll_fn(|cx| {
        assert!(
            accept.as_mut().poll(cx).is_pending(),
            "nothing to accept yet"
        );
        Poll::Ready(())
    })
    .await;
    // Let the driver submit it.
    sleep(Duration::from_millis(10)).await;
    accept
}

conformance! {
    /// Pins: the usual probe for dual-stack support works: an IPv6 TCP socket
    /// with `IPV6_V6ONLY` off binds the IPv4 loopback mapped into IPv6, and
    /// names itself by that mapped address.
    async fn a_dual_stack_probe_binds_the_mapped_ipv4_loopback() {
        let probe = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
        probe.set_only_v6(false).unwrap();
        probe.bind(&mapped_loopback()).unwrap();
        let local = probe.local_addr().unwrap().as_socket().unwrap();
        assert_eq!(local.ip(), Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        assert_ne!(local.port(), 0);
    }

    /// Pins: a socket that passed the dual-stack probe listens on the mapped
    /// loopback and takes IPv4 clients of 127.0.0.1, naming both ends by
    /// mapped addresses, once adopted with from_std.
    async fn a_mapped_loopback_listener_takes_ipv4_clients() {
        let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
        socket.set_only_v6(false).unwrap();
        socket.set_reuse_address(true).unwrap();
        socket.bind(&mapped_loopback()).unwrap();
        socket.listen(16).unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();
        let listener = TcpListener::from_std(socket.into()).unwrap();

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let (mut server, from) = listener.accept().await.unwrap();
        assert_eq!(from, mapped(client.local_addr().unwrap()));
        assert_eq!(server.local_addr().unwrap(), mapped(client.peer_addr().unwrap()));
        server.write_all(b"hi".to_vec()).await.0.unwrap();
        assert_eq!(read_once(&mut client).await, Some(2));

        // IPv6 clients other than mapped ones find nobody on [::1].
        let err = TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    }

    /// Pins: dropping an accept that waits with nothing queued leaves the
    /// listener as it was: a client that connects later is taken by the next
    /// accept.
    async fn a_dropped_accept_leaves_later_clients_queued() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        drop(waiting_accept(&listener).await);
        // Let the cancel finish before anyone connects.
        sleep(Duration::from_millis(10)).await;
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, from) = timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the client waits in the queue")
            .unwrap();
        assert_eq!(from, client.local_addr().unwrap());
        server.write_all(b"x".to_vec()).await.0.unwrap();
        assert_eq!(read_once(&mut client).await, Some(1));
    }

    /// Pins: a client that connects while an accept waits, which is then
    /// dropped unpolled, is either still queued for the next accept, or was
    /// taken by the dropped accept and closed, so that it sees EOF or a
    /// reset. It never hangs, and never both.
    async fn a_connect_racing_a_dropped_accept_is_queued_or_closed() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let accept = waiting_accept(&listener).await;
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        sleep(Duration::from_millis(10)).await;
        drop(accept);
        sleep(Duration::from_millis(10)).await;
        match timeout(Duration::from_millis(200), listener.accept()).await {
            Ok(accepted) => {
                let (mut server, _) = accepted.unwrap();
                server.write_all(b"x".to_vec()).await.0.unwrap();
                assert_eq!(read_once(&mut client).await, Some(1), "queued and served");
            }
            Err(_) => {
                let seen = timeout(Duration::from_secs(5), read_once(&mut client)).await;
                assert_eq!(seen, Ok(None), "taken by the dropped accept and closed");
            }
        }
    }
}
