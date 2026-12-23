//! How a Unix socket's path is looked up when a socket binds, connects or
//! sends to it: by the rules of any path, and needing write permission on
//! the socket's file.

use compio::fs;
use compio_sim_conformance::{Scratch, conformance};
use socket2::{Domain, SockAddr, Socket, Type};

fn socket(ty: Type) -> Socket {
    let s = Socket::new(Domain::UNIX, ty, None).unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

fn errno<T>(r: std::io::Result<T>) -> Option<i32> {
    r.err().and_then(|e| e.raw_os_error())
}

fn bind(path: &str) -> Option<i32> {
    errno(socket(Type::STREAM).bind(&SockAddr::unix(path).unwrap()))
}

fn connect(path: &str) -> Option<i32> {
    errno(socket(Type::STREAM).connect(&SockAddr::unix(path).unwrap()))
}

fn send_to(path: &str) -> Option<i32> {
    errno(socket(Type::DGRAM).send_to(b"x", &SockAddr::unix(path).unwrap()))
}

async fn chmod(path: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .await
        .unwrap();
}

conformance! {
    /// Pins: a Unix socket's path is looked up as any path. A middle name
    /// that is a file gives ENOTDIR and a directory without search
    /// permission EACCES, for connect and send as for bind. A trailing slash
    /// asks for a directory: connect to a socket's path with one gives
    /// ENOTDIR, and bind of a new name with one ENOENT.
    async fn a_unix_socket_path_is_looked_up_as_a_path() {
        let dir = Scratch::new();
        let d = |n: &str| dir.join(n).to_string_lossy().into_owned();
        fs::write(d("file"), b"x".to_vec()).await.0.unwrap();
        fs::create_dir(d("sub")).await.unwrap();
        let listener = socket(Type::STREAM);
        listener.bind(&SockAddr::unix(d("s")).unwrap()).unwrap();
        listener.listen(8).unwrap();
        fs::create_dir(d("hidden")).await.unwrap();
        let inner = socket(Type::STREAM);
        inner.bind(&SockAddr::unix(format!("{}/s", d("hidden"))).unwrap()).unwrap();
        inner.listen(8).unwrap();

        assert_eq!(bind(&format!("{}/", d("missing"))), Some(libc::ENOENT));
        assert_eq!(bind(&format!("{}/", d("sub"))), Some(libc::EADDRINUSE));
        assert_eq!(bind(&format!("{}/s", d("file"))), Some(libc::ENOTDIR));
        assert_eq!(connect(&format!("{}/", d("s"))), Some(libc::ENOTDIR));
        assert_eq!(connect(&format!("{}/s", d("file"))), Some(libc::ENOTDIR));
        assert_eq!(send_to(&format!("{}/s", d("file"))), Some(libc::ENOTDIR));
        assert_eq!(connect(&d("missing")), Some(libc::ENOENT));
        assert_eq!(connect(&d("file")), Some(libc::ECONNREFUSED));
        assert_eq!(connect(&d("sub")), Some(libc::ECONNREFUSED));
        assert_eq!(connect(&d("s")), None);
        assert_eq!(bind(&format!("{}/", d("new"))), Some(libc::ENOENT));
        assert!(fs::symlink_metadata(d("new")).await.is_err());

        chmod(&d("hidden"), 0o666).await;
        let hidden = format!("{}/s", d("hidden"));
        let (c, s) = (connect(&hidden), send_to(&hidden));
        chmod(&d("hidden"), 0o755).await;
        assert_eq!((c, s), (Some(libc::EACCES), Some(libc::EACCES)));
        assert_eq!(connect(&hidden), None);
    }

    /// Pins: connecting or sending to a Unix socket needs write permission
    /// on its file: without it both fail with EACCES, read permission is
    /// not needed, and the check comes before the file's kind (a read-only
    /// regular file gives EACCES, not ECONNREFUSED).
    async fn a_unix_socket_file_needs_write_permission() {
        let dir = Scratch::new();
        let d = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let listener = socket(Type::STREAM);
        listener.bind(&SockAddr::unix(d("s")).unwrap()).unwrap();
        listener.listen(8).unwrap();
        let receiver = socket(Type::DGRAM);
        receiver.bind(&SockAddr::unix(d("u")).unwrap()).unwrap();
        fs::write(d("file"), b"x".to_vec()).await.0.unwrap();

        chmod(&d("s"), 0o555).await;
        chmod(&d("u"), 0o555).await;
        chmod(&d("file"), 0o444).await;
        assert_eq!(connect(&d("s")), Some(libc::EACCES));
        assert_eq!(send_to(&d("u")), Some(libc::EACCES));
        assert_eq!(connect(&d("file")), Some(libc::EACCES));
        chmod(&d("s"), 0o222).await;
        chmod(&d("u"), 0o222).await;
        chmod(&d("file"), 0o644).await;
        assert_eq!(connect(&d("s")), None);
        assert_eq!(send_to(&d("u")), None);
        assert_eq!(connect(&d("file")), Some(libc::ECONNREFUSED));
    }
}
