//! Closing a socket releases its address before `close(2)` returns: a
//! synchronous `bind` right after dropping a compio socket, with no `.await`
//! between, sees the address as Linux does at that moment.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};

use compio::BufResult;
use compio::io::AsyncRead;
use compio::net::{TcpListener, TcpStream};
use compio_sim_conformance::conformance;
use socket2::{Domain, Socket, Type};

/// Binds a new socket2 socket (through libc) to `addr` at once, with
/// `SO_REUSEADDR` as given.
fn bind_now(addr: SocketAddr, reuse_addr: bool) -> std::io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    socket.set_reuse_address(reuse_addr).unwrap();
    socket.bind(&addr.into())?;
    Ok(socket)
}

/// A listener on a fresh loopback port (`TcpListener::bind` sets
/// `SO_REUSEADDR`).
async fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

conformance! {
    /// Pins: with no connection, dropping a listener frees its address at
    /// once: a bind right after the drop succeeds, without `SO_REUSEADDR`.
    async fn dropping_a_listener_frees_its_address_at_once() {
        let (old, addr) = listener().await;
        drop(old);
        let again = bind_now(addr, false).unwrap();
        again.listen(16).unwrap();
    }

    /// Pins: dropping a listener whose accepted connection stays open lets a
    /// socket with `SO_REUSEADDR` bind its address at once, as a restarted
    /// server does, and listen there.
    async fn a_restart_rebinds_at_once_over_an_open_connection() {
        let (old, addr) = listener().await;
        let _client = TcpStream::connect(addr).await.unwrap();
        let (_accepted, _) = old.accept().await.unwrap();
        drop(old);
        let again = bind_now(addr, true).unwrap();
        again.listen(16).unwrap();
        let listener = TcpListener::from_std(again.into()).unwrap();
        let _second = TcpStream::connect(addr).await.unwrap();
        listener.accept().await.unwrap();
    }

    /// Pins: the open connection still holds the port against a socket
    /// without `SO_REUSEADDR`, right after the listener is dropped.
    async fn an_open_connection_still_holds_the_port_after_the_drop() {
        let (old, addr) = listener().await;
        let _client = TcpStream::connect(addr).await.unwrap();
        let (_accepted, _) = old.accept().await.unwrap();
        drop(old);
        let err = bind_now(addr, false).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
    }

    /// Pins: a connection the server closes first holds its port from the
    /// moment it is dropped: a bind right after fails without
    /// `SO_REUSEADDR`.
    async fn a_connection_closed_first_holds_its_port_at_once() {
        let (old, addr) = listener().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (accepted, _) = old.accept().await.unwrap();
        drop(old);
        drop(accepted);
        let err = bind_now(addr, false).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);
        // The client sees the server's FIN.
        let BufResult(n, _) = client.read(Vec::with_capacity(8)).await;
        assert_eq!(n.unwrap(), 0);
    }
}
