//! A directory's permission bits, for a user that isn't root: search (x)
//! to look anything up in it, write and search (wx) to add or remove an
//! entry, and read (r) to list it.

use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use compio::fs::{self, OpenOptions};
use compio_sim_conformance::{Scratch, conformance};

/// Whether the process runs as root, judged by the owner of a file it
/// creates: root passes every permission check.
async fn is_root(dir: &Scratch) -> bool {
    let p = dir.join(".owner");
    fs::write(&p, Vec::new()).await.0.unwrap();
    fs::metadata(&p).await.unwrap().uid() == 0
}

async fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .await
        .unwrap();
}

fn denied<T: std::fmt::Debug>(r: std::io::Result<T>) {
    assert_eq!(r.unwrap_err().raw_os_error(), Some(libc::EACCES));
}

conformance! {
    /// Pins: without search (x) permission on a directory, nothing in it can be looked up: stat and open of an entry fail with EACCES.
    async fn a_directory_without_search_permission_hides_its_entries() {
        let dir = Scratch::new();
        if is_root(&dir).await {
            return;
        }
        let d = dir.join("d");
        fs::create_dir(&d).await.unwrap();
        fs::write(d.join("f"), b"x".to_vec()).await.0.unwrap();
        chmod(&d, 0o600).await;
        denied(fs::metadata(d.join("f")).await.map(|_| ()));
        denied(fs::File::open(d.join("f")).await.map(|_| ()));
        denied(fs::metadata(d.join("missing")).await.map(|_| ()));
        chmod(&d, 0o755).await;
    }

    /// Pins: without write permission on a directory, entries can't be added or removed (EACCES), checked after EEXIST and ENOENT; existing files in it still open for writing.
    async fn a_directory_without_write_permission_keeps_its_entries() {
        let dir = Scratch::new();
        if is_root(&dir).await {
            return;
        }
        let d = dir.join("d");
        fs::create_dir(&d).await.unwrap();
        fs::create_dir(d.join("sub")).await.unwrap();
        fs::write(d.join("f"), b"x".to_vec()).await.0.unwrap();
        fs::write(dir.join("g"), b"y".to_vec()).await.0.unwrap();
        chmod(&d, 0o500).await;
        denied(fs::File::create(d.join("new")).await.map(|_| ()));
        denied(fs::create_dir(d.join("new")).await);
        denied(fs::symlink("f", d.join("new")).await);
        denied(fs::hard_link(dir.join("g"), d.join("new")).await);
        denied(fs::remove_file(d.join("f")).await);
        denied(fs::remove_dir(d.join("sub")).await);
        denied(fs::rename(d.join("f"), dir.join("moved")).await);
        denied(fs::rename(dir.join("g"), d.join("moved")).await);
        // A name that is there, or isn't, answers first.
        assert_eq!(fs::create_dir(d.join("sub")).await.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::remove_file(d.join("missing")).await.unwrap_err().kind(), ErrorKind::NotFound);
        OpenOptions::new().write(true).create(true).open(d.join("f")).await.unwrap();
        chmod(&d, 0o755).await;
    }

    /// Pins: without read permission on a directory, listing it fails with EACCES, while its entries can still be looked up.
    async fn a_directory_without_read_permission_cannot_be_listed() {
        let dir = Scratch::new();
        if is_root(&dir).await {
            return;
        }
        let d = dir.join("d");
        fs::create_dir(&d).await.unwrap();
        fs::write(d.join("f"), b"x".to_vec()).await.0.unwrap();
        chmod(&d, 0o300).await;
        denied(fs::read_dir(&d).await.map(|_| ()));
        assert_eq!(fs::metadata(d.join("f")).await.unwrap().len(), 1);
        chmod(&d, 0o755).await;
    }

    /// Pins: a directory moved to another parent needs write permission on itself (its `..` changes); renamed within its parent it doesn't.
    async fn moving_a_directory_needs_write_permission_on_it() {
        let dir = Scratch::new();
        if is_root(&dir).await {
            return;
        }
        let (d, e) = (dir.join("d"), dir.join("e"));
        fs::create_dir(&d).await.unwrap();
        fs::create_dir(&e).await.unwrap();
        chmod(&d, 0o500).await;
        denied(fs::rename(&d, e.join("d")).await);
        fs::rename(&d, dir.join("d2")).await.unwrap();
        chmod(&dir.join("d2"), 0o755).await;
    }

    /// Pins: what a process creates (a file, a directory, a Unix socket's
    /// file) belongs to the user and group it runs as: the owner a stat
    /// reports is getuid and geteuid, the group getgid and getegid.
    async fn what_a_process_creates_is_its_own() {
        let dir = Scratch::new();
        fs::write(dir.join("f"), b"x".to_vec()).await.0.unwrap();
        fs::create_dir(dir.join("d")).await.unwrap();
        let path = dir.join("s");
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        socket.bind(&socket2::SockAddr::unix(&path).unwrap()).unwrap();
        // SAFETY: these calls take nothing and only read the process's ids.
        #[allow(unsafe_code)]
        let ids = unsafe { (libc::getuid(), libc::geteuid(), libc::getgid(), libc::getegid()) };
        assert_eq!((ids.0, ids.2), (ids.1, ids.3));
        for name in ["f", "d", "s"] {
            let m = fs::symlink_metadata(dir.join(name)).await.unwrap();
            assert_eq!((m.uid(), m.gid()), (ids.0, ids.2), "{name}");
        }
    }
}
