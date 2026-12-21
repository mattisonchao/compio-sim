//! What the ends of a broken TCP connection see. On the simulated world a
//! random connection failure resets both ends as a peer's abort does; the
//! cases pin, on the kernel too, the errors after an abort (`SO_LINGER`
//! zero), and that failures leave loopback connections alone.

use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio_sim_conformance::conformance;

const ANY_LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

/// Breaks every TCP segment between machines, on the simulated world only.
fn fail_everything() {
    #[cfg(compio_sim)]
    compio_sim::net::set_tcp_failure(compio_sim::net::TcpFailure::new().rate(1.0));
}

/// Turns the failures of [`fail_everything`] off again.
fn fail_nothing() {
    #[cfg(compio_sim)]
    compio_sim::net::set_tcp_failure(compio_sim::net::TcpFailure::new());
}

/// A connection whose client end aborted, and its server end.
async fn aborted() -> TcpStream {
    let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    socket2::SockRef::from(&client)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    client.close().await.unwrap();
    compio::time::sleep(Duration::from_millis(20)).await;
    server
}

async fn read_once(conn: &mut TcpStream) -> Result<usize, ErrorKind> {
    let BufResult(res, _) = conn.read(Vec::with_capacity(16)).await;
    res.map_err(|e| e.kind())
}

async fn write_once(conn: &mut TcpStream) -> Result<usize, ErrorKind> {
    let BufResult(res, _) = conn.write(b"late".to_vec()).await;
    res.map_err(|e| e.kind())
}

conformance! {
    /// Pins: after a reset, a read fails with ConnectionReset once, later reads return 0, and a write fails with BrokenPipe.
    async fn reset_reads_report_once_then_eof() {
        let mut server = aborted().await;
        assert_eq!(read_once(&mut server).await, Err(ErrorKind::ConnectionReset));
        assert_eq!(read_once(&mut server).await, Ok(0));
        assert_eq!(read_once(&mut server).await, Ok(0));
        assert_eq!(write_once(&mut server).await, Err(ErrorKind::BrokenPipe));
    }

    /// Pins: after a reset, a write reports ConnectionReset first; then writes fail with BrokenPipe and reads return 0.
    async fn reset_writes_report_once_then_broken_pipe() {
        let mut server = aborted().await;
        assert_eq!(write_once(&mut server).await, Err(ErrorKind::ConnectionReset));
        assert_eq!(write_once(&mut server).await, Err(ErrorKind::BrokenPipe));
        assert_eq!(read_once(&mut server).await, Ok(0));
    }

    /// Pins: TCP over loopback connects and carries bytes while every segment between machines breaks.
    async fn failures_leave_loopback_tcp() {
        fail_everything();
        let listener = TcpListener::bind(ANY_LOCAL).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        client.write_all(b"not broken").await.unwrap();
        client.shutdown().await.unwrap();
        let (_, got) = server.read_to_end(Vec::new()).await.unwrap();
        assert_eq!(got, b"not broken");
        fail_nothing();
    }
}
