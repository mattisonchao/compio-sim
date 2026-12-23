//! A Unix socket bound to a path is found through its file, as Linux's
//! `unix_find_bsd` finds it: by the inode the path leads to, not by the
//! name the socket bound.

use std::io::ErrorKind;
use std::path::Path;

use compio::fs;
use compio::net::{UnixListener, UnixStream};
use compio_sim_conformance::{Scratch, conformance};
use socket2::{Domain, SockAddr, Socket, Type};

/// Connects a stream to `path`, and returns the errno it fails with.
async fn refused(path: &Path) -> Option<i32> {
    UnixStream::connect(path).await.unwrap_err().raw_os_error()
}

/// Sends a datagram to `path` from a new socket.
fn send_to(path: &Path) -> std::io::Result<usize> {
    let socket = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
    socket.send_to(b"x", &SockAddr::unix(path).unwrap())
}

conformance! {
    /// Pins: a Unix socket's file renamed, hard-linked or reached through a symlink still leads to the socket, for streams and datagrams, and the client's peer is named by the path the socket bound; the old name of a renamed file is gone (ENOENT).
    async fn a_unix_socket_is_found_through_its_file() {
        let dir = Scratch::new();
        let (bound, renamed) = (dir.join("bound"), dir.join("renamed"));
        let listener = UnixListener::bind(&bound).await.unwrap();
        fs::rename(&bound, &renamed).await.unwrap();
        assert_eq!(refused(&bound).await, Some(libc::ENOENT));
        let client = UnixStream::connect(&renamed).await.unwrap();
        assert_eq!(client.peer_addr().unwrap().as_pathname(), Some(bound.as_path()));
        listener.accept().await.unwrap();
        let (linked, symlink) = (dir.join("linked"), dir.join("symlink"));
        fs::hard_link(&renamed, &linked).await.unwrap();
        fs::symlink(&renamed, &symlink).await.unwrap();
        for path in [&linked, &symlink] {
            let _client = UnixStream::connect(path).await.unwrap();
            listener.accept().await.unwrap();
        }
        let dgram = dir.join("dgram");
        let receiver = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        receiver.bind(&SockAddr::unix(&dgram).unwrap()).unwrap();
        fs::rename(&dgram, &renamed).await.unwrap();
        assert_eq!(send_to(&renamed).unwrap(), 1);
        let mut buf = [std::mem::MaybeUninit::uninit(); 4];
        assert_eq!(receiver.recv(&mut buf).unwrap(), 1);
    }

    /// Pins: a path whose file is not a live socket's is refused (ECONNREFUSED), for streams and datagrams: a regular file, a directory, and a file put where a listening socket's was unlinked.
    async fn a_path_that_is_not_a_live_sockets_file_is_refused() {
        let dir = Scratch::new();
        let (file, sub, unlinked) = (dir.join("file"), dir.join("sub"), dir.join("unlinked"));
        fs::write(&file, b"x".to_vec()).await.0.unwrap();
        fs::create_dir(&sub).await.unwrap();
        let _listener = UnixListener::bind(&unlinked).await.unwrap();
        fs::remove_file(&unlinked).await.unwrap();
        fs::write(&unlinked, b"x".to_vec()).await.0.unwrap();
        for path in [&file, &sub, &unlinked] {
            assert_eq!(refused(path).await, Some(libc::ECONNREFUSED), "{path:?}");
            assert_eq!(send_to(path).unwrap_err().kind(), ErrorKind::ConnectionRefused, "{path:?}");
        }
    }

    /// Pins: a Unix socket's file renamed over another socket's path leads to the renamed socket, not to the one that bound the path.
    async fn a_socket_file_renamed_over_another_leads_to_its_own_socket() {
        let dir = Scratch::new();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let moved = UnixListener::bind(&a).await.unwrap();
        let _replaced = UnixListener::bind(&b).await.unwrap();
        fs::rename(&a, &b).await.unwrap();
        let client = UnixStream::connect(&b).await.unwrap();
        assert_eq!(client.peer_addr().unwrap().as_pathname(), Some(a.as_path()));
        moved.accept().await.unwrap();
    }
}

conformance! {
    /// Pins: a zero-downtime restart through a socket file renamed into place: A binds a temporary path and renames it to the service path, B binds the temporary path again while A serves; the service path reaches A, by stream and datagram, until B's file is renamed over it, then B, also after A closes. Peers are named by the path each bound.
    async fn a_restart_through_a_renamed_socket_file_switches_at_the_rename() {
        let dir = Scratch::new();
        let (tmp, path) = (dir.join("s.tmp"), dir.join("s"));
        let a = UnixListener::bind(&tmp).await.unwrap();
        fs::rename(&tmp, &path).await.unwrap();
        let b = UnixListener::bind(&tmp).await.unwrap();
        let to_a = UnixStream::connect(&path).await.unwrap();
        assert_eq!(to_a.peer_addr().unwrap().as_pathname(), Some(tmp.as_path()));
        a.accept().await.unwrap();
        fs::rename(&tmp, &path).await.unwrap();
        let _to_b = UnixStream::connect(&path).await.unwrap();
        b.accept().await.unwrap();
        drop(a);
        let _to_b = UnixStream::connect(&path).await.unwrap();
        b.accept().await.unwrap();
        assert_eq!(refused(&tmp).await, Some(libc::ENOENT));

        let (dtmp, dpath) = (dir.join("d.tmp"), dir.join("d"));
        let bind = |p: &Path| {
            let s = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
            s.bind(&SockAddr::unix(p).unwrap()).unwrap();
            s.set_nonblocking(true).unwrap();
            s
        };
        let da = bind(&dtmp);
        fs::rename(&dtmp, &dpath).await.unwrap();
        let db = bind(&dtmp);
        let mut buf = [std::mem::MaybeUninit::uninit(); 4];
        assert_eq!(send_to(&dpath).unwrap(), 1);
        assert_eq!(da.recv(&mut buf).unwrap(), 1);
        assert_eq!(db.recv(&mut buf).unwrap_err().kind(), ErrorKind::WouldBlock);
        // Connected to A through the service path: stays with A.
        let connected = Socket::new(Domain::UNIX, Type::DGRAM, None).unwrap();
        connected.connect(&SockAddr::unix(&dpath).unwrap()).unwrap();
        fs::rename(&dtmp, &dpath).await.unwrap();
        assert_eq!(send_to(&dpath).unwrap(), 1);
        assert_eq!(db.recv(&mut buf).unwrap(), 1);
        assert_eq!(connected.send(b"y").unwrap(), 1);
        assert_eq!(da.recv(&mut buf).unwrap(), 1);
        assert_eq!(db.recv(&mut buf).unwrap_err().kind(), ErrorKind::WouldBlock);
        drop(da);
        assert_eq!(send_to(&dpath).unwrap(), 1);
        assert_eq!(db.recv(&mut buf).unwrap(), 1);
    }
}
