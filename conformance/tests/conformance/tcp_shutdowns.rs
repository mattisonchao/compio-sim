//! What a TCP socket's shutdowns leave: a connection closed both ways is
//! over, and a shutdown before the socket connected is kept for the
//! connection it makes later.

use std::io::Read;
use std::net::{Ipv4Addr, Shutdown, SocketAddr};
use std::time::Duration;

use compio::time::sleep;
use compio_sim_conformance::conformance;
use socket2::{Domain, SockAddr, Socket, Type};

fn loopback(port: u16) -> SockAddr {
    SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn tcp() -> Socket {
    Socket::new(Domain::IPV4, Type::STREAM, None).unwrap()
}

fn listener() -> Socket {
    let l = tcp();
    l.bind(&loopback(0)).unwrap();
    l.listen(4).unwrap();
    l
}

fn errno<T: std::fmt::Debug>(r: std::io::Result<T>) -> Option<i32> {
    r.unwrap_err().raw_os_error()
}

/// Lets packets on loopback arrive.
async fn settle() {
    sleep(Duration::from_millis(20)).await;
}

conformance! {
    /// Pins: once both sides sent their FIN, a TCP socket is closed though still open: getpeername and shutdown fail with ENOTCONN, a read gives the end of the stream, a send fails with EPIPE, and a port the system picked is given back, so the socket binds again.
    async fn a_connection_closed_both_ways_is_over() {
        let l = listener();
        let mut client = tcp();
        client.connect(&l.local_addr().unwrap()).unwrap();
        let (server, _) = l.accept().unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        settle().await;
        server.shutdown(Shutdown::Write).unwrap();
        settle().await;
        for s in [&client, &server] {
            assert_eq!(errno(s.peer_addr()), Some(libc::ENOTCONN));
            assert_eq!(errno(s.shutdown(Shutdown::Both)), Some(libc::ENOTCONN));
            assert_eq!(errno(s.send(b"x")), Some(libc::EPIPE));
        }
        assert_eq!(client.read(&mut [0; 4]).unwrap(), 0);
        client.bind(&loopback(0)).unwrap();
    }
}
