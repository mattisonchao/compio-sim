//! Opening files: `O_CREAT` on a symlink or a directory, and offsets out of
//! range.

use std::io::ErrorKind;

use compio::BufResult;
use compio::fs::{self, File, OpenOptions};
use compio::io::AsyncWriteAt;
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

    /// Pins: set_len past i64::MAX fails with InvalidInput.
    async fn set_len_past_the_largest_offset_is_invalid() {
        let dir = Scratch::new();
        let file = File::create(dir.join("f")).await.unwrap();
        assert_eq!(file.set_len(1 << 63).await.unwrap_err().kind(), ErrorKind::InvalidInput);
    }
}
