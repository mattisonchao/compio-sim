//! File and directory semantics.

use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use compio::BufResult;
use compio::fs::{self, File, OpenOptions};
use compio::io::{AsyncReadAt, AsyncReadAtExt, AsyncWriteAt, AsyncWriteAtExt};
use compio_sim_conformance::{Scratch, conformance};

async fn write_file(path: &std::path::Path, data: &[u8]) {
    fs::write(path, data.to_vec()).await.0.unwrap();
}

async fn read_file(path: &std::path::Path) -> Vec<u8> {
    fs::read(path).await.unwrap()
}

/// Whether the process runs as root, judged by the owner of a file it creates.
async fn is_root(dir: &Scratch) -> bool {
    let p = dir.join(".owner");
    write_file(&p, b"").await;
    fs::metadata(&p).await.unwrap().uid() == 0
}

conformance! {
    /// Pins: opening a missing file fails with NotFound.
    async fn open_missing_is_not_found() {
        let dir = Scratch::new();
        assert_eq!(File::open(dir.join("nope")).await.unwrap_err().kind(), ErrorKind::NotFound);
        let err = OpenOptions::new().write(true).open(dir.join("nope")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    /// Pins: File::create creates a missing file and truncates an existing one.
    async fn create_truncates() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"old contents").await;
        let f = File::create(&p).await.unwrap();
        assert_eq!(f.metadata().await.unwrap().len(), 0);
    }

    /// Pins: create_new fails with AlreadyExists when the path exists, and creates it otherwise.
    async fn create_new_exclusive() {
        let dir = Scratch::new();
        let p = dir.join("f");
        OpenOptions::new().write(true).create_new(true).open(&p).await.unwrap();
        let err = OpenOptions::new().write(true).create_new(true).open(&p).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    }

    /// Pins: open with create but without truncate keeps existing contents.
    async fn create_without_truncate_keeps_data() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"keep").await;
        let mut f = OpenOptions::new().write(true).create(true).open(&p).await.unwrap();
        f.write_all_at(b"K".to_vec(), 0).await.0.unwrap();
        drop(f);
        assert_eq!(read_file(&p).await, b"Keep");
    }

    /// Pins: the access mode is enforced per handle with raw EBADF (kind Uncategorized), incl. File::create being write-only.
    async fn access_mode_enforced() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"data").await;
        let mut ro = File::open(&p).await.unwrap();
        let err = ro.write_at(b"x".to_vec(), 0).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        let wo = OpenOptions::new().write(true).open(&p).await.unwrap();
        let err = wo.read_at(Vec::with_capacity(4), 0).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        let created = File::create(dir.join("g")).await.unwrap();
        let err = created.read_at(Vec::with_capacity(4), 0).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
    }

    /// Pins: read_at at or past EOF returns 0; a read spanning EOF is short.
    async fn read_at_eof() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"0123456789").await;
        let f = File::open(&p).await.unwrap();
        let BufResult(n, buf) = f.read_at(Vec::with_capacity(8), 6).await;
        assert_eq!(n.unwrap(), 4);
        assert_eq!(buf, b"6789");
        assert_eq!(f.read_at(Vec::with_capacity(8), 10).await.0.unwrap(), 0);
        assert_eq!(f.read_at(Vec::with_capacity(8), 1000).await.0.unwrap(), 0);
        let err = f.read_exact_at(vec![0u8; 8], 6).await.0.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
    }

    /// Pins: write_at past EOF extends the file; the gap reads back as zeros (sparse hole).
    async fn write_at_past_eof_is_sparse() {
        let dir = Scratch::new();
        let p = dir.join("f");
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&p)
            .await
            .unwrap();
        f.write_all_at(b"ab".to_vec(), 0).await.0.unwrap();
        f.write_all_at(b"z".to_vec(), 1 << 20).await.0.unwrap();
        assert_eq!(f.metadata().await.unwrap().len(), (1 << 20) + 1);
        let BufResult(res, buf) = f.read_exact_at(vec![0xffu8; 8], 0).await;
        res.unwrap();
        assert_eq!(buf, [b'a', b'b', 0, 0, 0, 0, 0, 0]);
        let BufResult(res, buf) = f.read_exact_at(vec![0xffu8; 2], (1 << 20) - 1).await;
        res.unwrap();
        assert_eq!(buf, [0, b'z']);
    }

    /// Pins: st_blocks counts the 4096-byte blocks a file's data takes, in 512-byte units: none for an empty file or a hole, one block for 5 bytes, one more for a byte far past them; a short symlink takes none.
    async fn st_blocks_counts_whole_blocks() {
        let dir = Scratch::new();
        let p = dir.join("f");
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&p)
            .await
            .unwrap();
        let blocks = async |f: &File| f.metadata().await.unwrap().blocks();
        assert_eq!(blocks(&f).await, 0);
        f.write_all_at(b"hello".to_vec(), 0).await.0.unwrap();
        assert_eq!(blocks(&f).await, 8);
        f.write_all_at(vec![1; 5000], 0).await.0.unwrap();
        assert_eq!(blocks(&f).await, 16);
        f.write_all_at(b"x".to_vec(), 1 << 20).await.0.unwrap();
        assert_eq!(blocks(&f).await, 24);
        f.set_len(4 << 20).await.unwrap();
        assert_eq!(blocks(&f).await, 24, "a hole takes no block");
        f.set_len(10).await.unwrap();
        assert_eq!(blocks(&f).await, 8);
        fs::symlink("f", dir.join("l")).await.unwrap();
        assert_eq!(fs::symlink_metadata(dir.join("l")).await.unwrap().blocks(), 0);
    }

    /// Pins: st_blocks of a file without holes counts the 4096-byte blocks its data takes, in 512-byte units: none when empty, one block for 5 bytes, two for 5000; a short symlink takes none.
    async fn st_blocks_of_a_dense_file() {
        let dir = Scratch::new();
        let p = dir.join("f");
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&p)
            .await
            .unwrap();
        let blocks = async |f: &File| f.metadata().await.unwrap().blocks();
        assert_eq!(blocks(&f).await, 0);
        f.write_all_at(b"hello".to_vec(), 0).await.0.unwrap();
        assert_eq!(blocks(&f).await, 8);
        f.write_all_at(vec![1; 5000], 0).await.0.unwrap();
        assert_eq!(blocks(&f).await, 16);
        f.set_len(10).await.unwrap();
        assert_eq!(blocks(&f).await, 8);
        fs::symlink("f", dir.join("l")).await.unwrap();
        assert_eq!(fs::symlink_metadata(dir.join("l")).await.unwrap().blocks(), 0);
    }

    /// Pins: write_at overwrites in place without changing the length when within the file.
    async fn write_at_overwrites() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"hello world").await;
        let mut f = OpenOptions::new().write(true).open(&p).await.unwrap();
        f.write_all_at(b"W".to_vec(), 6).await.0.unwrap();
        drop(f);
        assert_eq!(read_file(&p).await, b"hello World");
    }

    /// Pins: with O_APPEND every positional write lands at the end, ignoring the offset (Linux pwrite quirk).
    async fn append_ignores_offset() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"head").await;
        let mut f = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_APPEND)
            .open(&p)
            .await
            .unwrap();
        f.write_all_at(b"-a".to_vec(), 0).await.0.unwrap();
        f.write_all_at(b"-b".to_vec(), 1).await.0.unwrap();
        drop(f);
        assert_eq!(read_file(&p).await, b"head-a-b");
    }

    /// Pins: set_len shrinks (dropping data) and grows (zero-filling) the file.
    async fn set_len_truncates_and_extends() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"0123456789").await;
        let f = OpenOptions::new().read(true).write(true).open(&p).await.unwrap();
        f.set_len(4).await.unwrap();
        assert_eq!(f.metadata().await.unwrap().len(), 4);
        f.set_len(6).await.unwrap();
        let BufResult(res, buf) = f.read_exact_at(vec![0xffu8; 6], 0).await;
        res.unwrap();
        assert_eq!(buf, b"0123\0\0");
    }

    /// Pins: set_len on a read-only handle fails.
    async fn set_len_read_only_fails() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"abc").await;
        let f = File::open(&p).await.unwrap();
        assert!(f.set_len(1).await.is_err());
    }

    /// Pins: sync_all and sync_data succeed on written files and on read-only handles.
    async fn sync_all_and_sync_data() {
        let dir = Scratch::new();
        let p = dir.join("f");
        let mut f = File::create(&p).await.unwrap();
        f.write_all_at(b"durable".to_vec(), 0).await.0.unwrap();
        f.sync_data().await.unwrap();
        f.sync_all().await.unwrap();
        let ro = File::open(&p).await.unwrap();
        ro.sync_all().await.unwrap();
        ro.sync_data().await.unwrap();
    }

    /// Pins: metadata reports type and length; metadata follows symlinks, symlink_metadata does not.
    async fn metadata_types() {
        let dir = Scratch::new();
        let file = dir.join("f");
        write_file(&file, b"12345").await;
        let m = fs::metadata(&file).await.unwrap();
        assert!(m.is_file() && !m.is_dir() && !m.is_symlink());
        assert_eq!(m.len(), 5);
        let d = fs::metadata(dir.path()).await.unwrap();
        assert!(d.is_dir() && !d.is_file());
        let link = dir.join("l");
        fs::symlink(&file, &link).await.unwrap();
        assert!(fs::metadata(&link).await.unwrap().is_file());
        assert!(fs::symlink_metadata(&link).await.unwrap().is_symlink());
        assert_eq!(fs::metadata(dir.join("nope")).await.err().unwrap().kind(), ErrorKind::NotFound);
    }

    /// Pins: metadata from a handle and from its path agree on length, inode and mtime.
    async fn metadata_handle_matches_path() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"abc").await;
        let f = File::open(&p).await.unwrap();
        let (a, b) = (f.metadata().await.unwrap(), fs::metadata(&p).await.unwrap());
        assert_eq!(a.len(), b.len());
        assert_eq!(a.ino(), b.ino());
        assert_eq!(a.modified().unwrap(), b.modified().unwrap());
    }

    /// Pins: rename atomically replaces an existing destination file.
    async fn rename_over_existing() {
        let dir = Scratch::new();
        let (a, b) = (dir.join("a"), dir.join("b"));
        write_file(&a, b"new").await;
        write_file(&b, b"old").await;
        fs::rename(&a, &b).await.unwrap();
        assert_eq!(read_file(&b).await, b"new");
        assert_eq!(fs::metadata(&a).await.err().unwrap().kind(), ErrorKind::NotFound);
    }

    /// Pins: renaming a missing source fails with NotFound; into a missing directory fails with NotFound.
    async fn rename_missing() {
        let dir = Scratch::new();
        let err = fs::rename(dir.join("nope"), dir.join("x")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        write_file(&dir.join("a"), b"").await;
        let err = fs::rename(dir.join("a"), dir.join("no/dir")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    /// Pins: renaming a directory over a non-empty directory fails with DirectoryNotEmpty; over an empty one succeeds.
    async fn rename_dir_over_dir() {
        let dir = Scratch::new();
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::create_dir(&a).await.unwrap();
        fs::create_dir(&b).await.unwrap();
        write_file(&b.join("f"), b"").await;
        assert_eq!(fs::rename(&a, &b).await.unwrap_err().kind(), ErrorKind::DirectoryNotEmpty);
        fs::remove_file(b.join("f")).await.unwrap();
        fs::rename(&a, &b).await.unwrap();
        assert!(fs::metadata(&a).await.is_err());
    }

    /// Pins: remove_file deletes; on a missing path it is NotFound; on a directory it is IsADirectory.
    async fn remove_file_cases() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"").await;
        fs::remove_file(&p).await.unwrap();
        assert_eq!(fs::remove_file(&p).await.unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(fs::remove_file(dir.path()).await.unwrap_err().kind(), ErrorKind::IsADirectory);
    }

    /// Pins: an open handle keeps reading the data after its path was removed.
    async fn removed_file_stays_readable_while_open() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"ghost").await;
        let f = File::open(&p).await.unwrap();
        fs::remove_file(&p).await.unwrap();
        let BufResult(res, buf) = f.read_exact_at(vec![0u8; 5], 0).await;
        res.unwrap();
        assert_eq!(buf, b"ghost");
    }

    /// Pins: hard_link shares content and bumps nlink; linking onto an existing path is AlreadyExists.
    async fn hard_link_shares_inode() {
        let dir = Scratch::new();
        let (a, b) = (dir.join("a"), dir.join("b"));
        write_file(&a, b"one").await;
        fs::hard_link(&a, &b).await.unwrap();
        assert_eq!(fs::metadata(&a).await.unwrap().nlink(), 2);
        assert_eq!(fs::metadata(&a).await.unwrap().ino(), fs::metadata(&b).await.unwrap().ino());
        let mut f = OpenOptions::new().write(true).open(&b).await.unwrap();
        f.write_all_at(b"ONE".to_vec(), 0).await.0.unwrap();
        drop(f);
        assert_eq!(read_file(&a).await, b"ONE");
        assert_eq!(fs::hard_link(&a, &b).await.unwrap_err().kind(), ErrorKind::AlreadyExists);
        fs::remove_file(&a).await.unwrap();
        assert_eq!(read_file(&b).await, b"ONE");
        assert_eq!(fs::metadata(&b).await.unwrap().nlink(), 1);
    }

    /// Pins: symlink reads through to its target; a dangling symlink opens as NotFound; linking onto an existing path is AlreadyExists.
    async fn symlink_cases() {
        let dir = Scratch::new();
        let (t, l) = (dir.join("t"), dir.join("l"));
        write_file(&t, b"target").await;
        fs::symlink(&t, &l).await.unwrap();
        assert_eq!(read_file(&l).await, b"target");
        assert_eq!(fs::symlink(&t, &l).await.unwrap_err().kind(), ErrorKind::AlreadyExists);
        fs::remove_file(&t).await.unwrap();
        assert_eq!(File::open(&l).await.unwrap_err().kind(), ErrorKind::NotFound);
        assert!(fs::symlink_metadata(&l).await.unwrap().is_symlink());
        // Removing the link removes the link, not a target.
        fs::remove_file(&l).await.unwrap();
        assert!(fs::symlink_metadata(&l).await.is_err());
    }

    /// Pins: create_dir creates one level; existing → AlreadyExists; missing parent → NotFound.
    async fn create_dir_cases() {
        let dir = Scratch::new();
        let d = dir.join("d");
        fs::create_dir(&d).await.unwrap();
        assert!(fs::metadata(&d).await.unwrap().is_dir());
        assert_eq!(fs::create_dir(&d).await.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::create_dir(dir.join("x/y")).await.unwrap_err().kind(), ErrorKind::NotFound);
        fs::create_dir_all(dir.join("x/y/z")).await.unwrap();
        fs::create_dir_all(dir.join("x/y/z")).await.unwrap();
        assert!(fs::metadata(dir.join("x/y/z")).await.unwrap().is_dir());
    }

    /// Pins: remove_dir removes an empty dir; non-empty → DirectoryNotEmpty; missing → NotFound; on a file → NotADirectory.
    async fn remove_dir_cases() {
        let dir = Scratch::new();
        let d = dir.join("d");
        fs::create_dir(&d).await.unwrap();
        write_file(&d.join("f"), b"").await;
        assert_eq!(fs::remove_dir(&d).await.unwrap_err().kind(), ErrorKind::DirectoryNotEmpty);
        assert_eq!(fs::remove_dir(d.join("f")).await.unwrap_err().kind(), ErrorKind::NotADirectory);
        fs::remove_file(d.join("f")).await.unwrap();
        fs::remove_dir(&d).await.unwrap();
        assert_eq!(fs::remove_dir(&d).await.unwrap_err().kind(), ErrorKind::NotFound);
    }

    /// Pins: a path through a regular file component fails with NotADirectory.
    async fn path_through_file_is_not_a_directory() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"").await;
        assert_eq!(File::open(p.join("x")).await.unwrap_err().kind(), ErrorKind::NotADirectory);
    }

    /// Pins: a directory can be opened read-only, but reading it fails with IsADirectory; opening it for write fails with IsADirectory.
    async fn open_directory() {
        let dir = Scratch::new();
        let f = File::open(dir.path()).await.unwrap();
        assert_eq!(f.read_at(Vec::with_capacity(8), 0).await.0.unwrap_err().kind(), ErrorKind::IsADirectory);
        let err = OpenOptions::new().write(true).open(dir.path()).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::IsADirectory);
    }

    /// Pins: set_permissions by path and by handle change the mode bits reported by metadata.
    async fn set_permissions_mode() {
        let dir = Scratch::new();
        let p = dir.join("f");
        write_file(&p, b"").await;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).await.unwrap();
        assert_eq!(fs::metadata(&p).await.unwrap().permissions().mode() & 0o7777, 0o640);
        let f = File::open(&p).await.unwrap();
        f.set_permissions(fs::Permissions::from_mode(0o400)).await.unwrap();
        let m = f.metadata().await.unwrap();
        assert_eq!(m.permissions().mode() & 0o7777, 0o400);
        assert!(m.permissions().readonly());
    }

    /// Pins: for a non-root user, opening a read-only file for writing fails with PermissionDenied.
    async fn readonly_file_denies_write() {
        let dir = Scratch::new();
        if is_root(&dir).await {
            return;
        }
        let p = dir.join("f");
        write_file(&p, b"").await;
        let mut perm = fs::metadata(&p).await.unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&p, perm).await.unwrap();
        let err = OpenOptions::new().write(true).open(&p).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        // Reading is still allowed.
        File::open(&p).await.unwrap();
    }

    /// Pins: set_permissions on a missing path fails with NotFound.
    async fn set_permissions_missing() {
        let dir = Scratch::new();
        let err = fs::set_permissions(dir.join("nope"), fs::Permissions::from_mode(0o600)).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}
