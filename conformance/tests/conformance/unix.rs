//! Unix-domain stream socket semantics.

use std::io::ErrorKind;

use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{UnixListener, UnixStream};
use compio_sim_conformance::{Scratch, conformance};

/// Returns a connected (client, server) pair bound under `dir`.
async fn pair(dir: &Scratch) -> (UnixStream, UnixStream) {
    let path = dir.join("sock");
    let listener = UnixListener::bind(&path).await.unwrap();
    let client = UnixStream::connect(&path).await.unwrap();
    let (server, _) = listener.accept().await.unwrap();
    (client, server)
}

conformance! {
    /// Pins: bind creates a filesystem entry at the path, reported by local_addr.
    async fn bind_creates_path() {
        let dir = Scratch::new();
        let path = dir.join("sock");
        let listener = UnixListener::bind(&path).await.unwrap();
        assert!(compio::fs::symlink_metadata(&path).await.is_ok());
        assert_eq!(listener.local_addr().unwrap().as_pathname(), Some(path.as_path()));
    }

    /// Pins: binding a path that already exists fails with AddrInUse, even after the old listener closed.
    async fn bind_existing_path_is_addr_in_use() {
        let dir = Scratch::new();
        let path = dir.join("sock");
        let listener = UnixListener::bind(&path).await.unwrap();
        assert_eq!(UnixListener::bind(&path).await.unwrap_err().kind(), ErrorKind::AddrInUse);
        drop(listener);
        // Closing does not unlink the socket file.
        assert!(compio::fs::symlink_metadata(&path).await.is_ok());
        assert_eq!(UnixListener::bind(&path).await.unwrap_err().kind(), ErrorKind::AddrInUse);
        compio::fs::remove_file(&path).await.unwrap();
        UnixListener::bind(&path).await.unwrap();
    }

    /// Pins: connecting to a missing path fails with NotFound.
    async fn connect_missing_path_is_not_found() {
        let dir = Scratch::new();
        let err = UnixStream::connect(dir.join("nope")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    /// Pins: connecting to a stale socket file (listener closed) fails with ConnectionRefused.
    async fn connect_stale_path_is_refused() {
        let dir = Scratch::new();
        let path = dir.join("sock");
        drop(UnixListener::bind(&path).await.unwrap());
        let err = UnixStream::connect(&path).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    }

    /// Pins: the client is unnamed; its peer_addr is the listener path; the server's peer is unnamed.
    async fn addresses() {
        let dir = Scratch::new();
        let (c, s) = pair(&dir).await;
        let path = dir.join("sock");
        assert_eq!(c.peer_addr().unwrap().as_pathname(), Some(path.as_path()));
        assert_eq!(c.local_addr().unwrap().as_pathname(), None);
        assert_eq!(s.local_addr().unwrap().as_pathname(), Some(path.as_path()));
        assert_eq!(s.peer_addr().unwrap().as_pathname(), None);
    }

    /// Pins: bytes round-trip in order and a short buffer gets a partial read, never more than it holds.
    async fn send_recv_partial() {
        let dir = Scratch::new();
        let (mut c, mut s) = pair(&dir).await;
        c.write_all(b"0123456789").await.0.unwrap();
        let compio::BufResult(n, buf) = s.read(Vec::with_capacity(4)).await;
        let n = n.unwrap();
        assert!((1..=4).contains(&n), "read {n}");
        assert_eq!(&buf[..], &b"0123"[..n]);
        let compio::BufResult(res, buf) = s.read_exact(vec![0u8; 10 - n]).await;
        res.unwrap();
        assert_eq!(&buf[..], &b"0123456789"[n..]);
    }

    /// Pins: after the peer closes, buffered data is readable and then read returns 0.
    async fn peer_close_reads_data_then_eof() {
        let dir = Scratch::new();
        let (mut c, mut s) = pair(&dir).await;
        c.write_all(b"bye").await.0.unwrap();
        drop(c);
        let compio::BufResult(res, buf) = s.read_to_end(Vec::new()).await;
        assert_eq!(res.unwrap(), 3);
        assert_eq!(buf, b"bye");
    }

    /// Pins: writing after the peer closed fails immediately with BrokenPipe.
    async fn write_after_peer_close_is_broken_pipe() {
        let dir = Scratch::new();
        let (mut c, s) = pair(&dir).await;
        drop(s);
        let err = c.write(b"x".to_vec()).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
    }

    /// Pins: shutting down the write half gives the peer EOF while the reverse direction keeps working.
    async fn shutdown_write_half() {
        let dir = Scratch::new();
        let (mut c, mut s) = pair(&dir).await;
        c.write_all(b"req").await.0.unwrap();
        c.shutdown().await.unwrap();
        let compio::BufResult(res, buf) = s.read_to_end(Vec::new()).await;
        assert_eq!(res.unwrap(), 3);
        assert_eq!(buf, b"req");
        s.write_all(b"resp").await.0.unwrap();
        drop(s);
        let compio::BufResult(res, buf) = c.read_to_end(Vec::new()).await;
        assert_eq!(res.unwrap(), 4);
        assert_eq!(buf, b"resp");
    }

    /// Pins: SO_LINGER with a zero timeout does not make a Unix stream's close abortive, as it does TCP's: its peer reads the end. The peer reads ECONNRESET, then the end, only when the closed side left data unread, as without the option.
    async fn linger_zero_does_not_reset_a_unix_peer() {
        for unread in [false, true] {
            let dir = Scratch::new();
            let (client, mut server) = pair(&dir).await;
            if unread {
                server.write_all(b"unread".to_vec()).await.0.unwrap();
            }
            socket2::SockRef::from(&client)
                .set_linger(Some(std::time::Duration::ZERO))
                .unwrap();
            drop(client);
            compio::time::sleep(std::time::Duration::from_millis(20)).await;
            let compio::BufResult(first, _) = server.read(Vec::with_capacity(8)).await;
            if unread {
                assert_eq!(first.unwrap_err().kind(), ErrorKind::ConnectionReset);
                let compio::BufResult(then, _) = server.read(Vec::with_capacity(8)).await;
                assert_eq!(then.unwrap(), 0);
            } else {
                assert_eq!(first.unwrap(), 0, "unread {unread}");
            }
        }
    }
}
