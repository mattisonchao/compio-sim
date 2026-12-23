//! Opening files: `O_CREAT` on a symlink or a directory, offsets out of
//! range, and `O_TMPFILE`.

use std::io::ErrorKind;

use compio::BufResult;
use compio::fs::{self, File, OpenOptions};
use compio::io::{AsyncReadAt, AsyncWriteAt};
use compio_sim_conformance::{Scratch, conformance};

conformance! {
    /// Pins: O_CREAT|O_EXCL on a dangling symlink fails with AlreadyExists and does not create the target.
    async fn create_new_through_a_dangling_symlink_fails() {
        let dir = Scratch::new();
        let (target, link) = (dir.join("missing"), dir.join("link"));
        fs::symlink(&target, &link).await.unwrap();
        let err = OpenOptions::new().write(true).create_new(true).open(&link).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        let err = fs::metadata(&target).await.map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    /// Pins: O_RDONLY|O_CREAT on an existing directory fails with EISDIR.
    async fn create_on_a_directory_fails() {
        let dir = Scratch::new();
        let path = dir.join("d");
        fs::create_dir(&path).await.unwrap();
        let err = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CREAT)
            .open(&path)
            .await
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
    }

    /// Pins: a positional write at an offset past i64::MAX fails with EINVAL.
    async fn a_write_past_the_largest_offset_is_invalid() {
        let dir = Scratch::new();
        let mut file = File::create(dir.join("f")).await.unwrap();
        let BufResult(res, _) = file.write_at(b"ab".to_vec(), 1 << 63).await;
        assert_eq!(res.unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    /// Pins: a read whose range ends past i64::MAX fails with InvalidInput, even at a valid offset (4 bytes at i64::MAX - 2); one that ends at i64::MAX reads nothing.
    async fn a_read_past_the_largest_offset_is_invalid() {
        let dir = Scratch::new();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(dir.join("f"))
            .await
            .unwrap();
        let max = i64::MAX as u64;
        let BufResult(res, _) = file.read_at(Vec::with_capacity(4), max - 2).await;
        assert_eq!(res.unwrap_err().kind(), ErrorKind::InvalidInput);
        let BufResult(res, _) = file.read_at(Vec::with_capacity(2), max - 2).await;
        assert_eq!(res.unwrap(), 0);
        let BufResult(res, _) = file.read_at(Vec::with_capacity(0), max).await;
        assert_eq!(res.unwrap(), 0);
    }

    /// Pins: set_len past i64::MAX fails with InvalidInput.
    async fn set_len_past_the_largest_offset_is_invalid() {
        let dir = Scratch::new();
        let file = File::create(dir.join("f")).await.unwrap();
        assert_eq!(file.set_len(1 << 63).await.unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    /// Pins: O_CREAT|O_DIRECTORY fails with EINVAL before the path is looked at (Linux 6.4 and later): on a missing name it creates nothing, and on a directory it doesn't answer EISDIR.
    async fn create_with_o_directory_is_invalid() {
        let dir = Scratch::new();
        let flags = libc::O_CREAT | libc::O_DIRECTORY;
        let missing = dir.join("new");
        let err = OpenOptions::new().read(true).custom_flags(flags).open(&missing).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(fs::metadata(&missing).await.map(|_| ()).unwrap_err().kind(), ErrorKind::NotFound);
        let err = OpenOptions::new().read(true).custom_flags(flags).open(dir.path()).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    /// Pins: O_TRUNC empties a file even when it is opened only for reading.
    async fn a_read_only_open_with_o_trunc_empties_the_file() {
        let dir = Scratch::new();
        let path = dir.join("f");
        fs::write(&path, b"hello".to_vec()).await.0.unwrap();
        let file = OpenOptions::new().read(true).custom_flags(libc::O_TRUNC).open(&path).await.unwrap();
        assert_eq!(file.metadata().await.unwrap().len(), 0);
    }

    /// Pins: O_TRUNC on a directory fails with EISDIR, even opened only for reading.
    async fn o_trunc_on_a_directory_fails() {
        let dir = Scratch::new();
        let err = OpenOptions::new().read(true).custom_flags(libc::O_TRUNC).open(dir.path()).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
    }

    /// Pins: an empty positional write past the end writes nothing and doesn't grow the file.
    async fn an_empty_write_past_the_end_leaves_the_file() {
        let dir = Scratch::new();
        let mut file = File::create(dir.join("f")).await.unwrap();
        let BufResult(res, _) = file.write_at(Vec::new(), 10).await;
        assert_eq!(res.unwrap(), 0);
        assert_eq!(file.metadata().await.unwrap().len(), 0);
    }

    /// Pins: O_TMPFILE makes an unnamed regular file in a directory: it
    /// reads and writes like any file, has no link and no entry, and
    /// F_GETFL reports O_TMPFILE. It needs write access (EINVAL), not
    /// O_CREAT (EINVAL), a directory (ENOTDIR, ENOENT) and the directory's
    /// write permission (EACCES).
    async fn o_tmpfile_makes_an_unnamed_file() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = Scratch::new();
        let tmpfile = |read: bool, write: bool, extra: i32, path: std::path::PathBuf| async move {
            OpenOptions::new()
                .read(read)
                .write(write)
                .custom_flags(libc::O_TMPFILE | extra)
                .open(path)
                .await
        };
        let mut f = tmpfile(true, true, 0, dir.path().to_path_buf()).await.unwrap();
        // SAFETY: F_GETFL takes no argument and only reads the fd's flags.
        #[allow(unsafe_code)]
        let flags = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_TMPFILE, libc::O_TMPFILE);
        let BufResult(r, _) = f.write_at(b"xyz".to_vec(), 0).await;
        assert_eq!(r.unwrap(), 3);
        let BufResult(r, buf) = f.read_at(Vec::with_capacity(8), 0).await;
        assert_eq!((r.unwrap(), &buf[..]), (3, &b"xyz"[..]));
        let m = f.metadata().await.unwrap();
        assert_eq!((m.is_file(), m.len(), m.nlink()), (true, 3, 0));
        assert_eq!(fs::read_dir(dir.path()).await.unwrap().count(), 0);

        let errno = |r: std::io::Result<File>| r.err().and_then(|e| e.raw_os_error());
        fs::write(dir.join("file"), b"x".to_vec()).await.0.unwrap();
        let path = dir.path().to_path_buf();
        assert_eq!(errno(tmpfile(true, false, 0, path.clone()).await), Some(libc::EINVAL));
        assert_eq!(errno(tmpfile(true, true, libc::O_CREAT, path.clone()).await), Some(libc::EINVAL));
        assert_eq!(errno(tmpfile(true, true, 0, dir.join("file")).await), Some(libc::ENOTDIR));
        assert_eq!(errno(tmpfile(true, true, 0, dir.join("missing")).await), Some(libc::ENOENT));
        fs::create_dir(dir.join("ro")).await.unwrap();
        fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o555)).await.unwrap();
        let r = tmpfile(true, true, 0, dir.join("ro")).await;
        fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o755)).await.unwrap();
        assert_eq!(errno(r), Some(libc::EACCES));
    }
}
