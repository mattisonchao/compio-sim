//! Path resolution: `..` after a symlink or a file, symlink loops, and the
//! errors of renames, hard links and opens that a path's kind refuses.

use std::io::ErrorKind;

use compio::fs::{self, OpenOptions};
use compio_sim_conformance::{Scratch, conformance};

async fn write(path: &std::path::Path, data: &[u8]) {
    fs::write(path, data.to_vec()).await.0.unwrap();
}

conformance! {
    /// Pins: `..` after a symlink goes up from where the link points, not from the link's own directory.
    async fn dotdot_after_a_symlink_follows_the_link() {
        let dir = Scratch::new();
        fs::create_dir(dir.join("sub")).await.unwrap();
        fs::create_dir(dir.join("sub/inner")).await.unwrap();
        write(&dir.join("f"), b"top").await;
        write(&dir.join("sub/f"), b"sub").await;
        fs::symlink(dir.join("sub/inner"), dir.join("link")).await.unwrap();
        assert_eq!(fs::read(dir.join("link/../f")).await.unwrap(), b"sub");
    }

    /// Pins: `..` after a regular file fails with ENOTDIR.
    async fn dotdot_after_a_file_is_not_a_directory() {
        let dir = Scratch::new();
        write(&dir.join("f"), b"x").await;
        let err = fs::read(dir.join("f/../f")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
    }

    /// Pins: two symlinks pointing at each other fail with ELOOP; O_NOFOLLOW on a symlink fails with ELOOP; O_DIRECTORY on a file fails with ENOTDIR.
    async fn symlink_loops_and_open_flags() {
        let dir = Scratch::new();
        fs::symlink(dir.join("b"), dir.join("a")).await.unwrap();
        fs::symlink(dir.join("a"), dir.join("b")).await.unwrap();
        let err = fs::read(dir.join("a")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        write(&dir.join("f"), b"x").await;
        fs::symlink(dir.join("f"), dir.join("to_f")).await.unwrap();
        let err = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(dir.join("to_f")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        let err = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(dir.join("f")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
    }

    /// Pins: renaming a directory into itself fails with EINVAL, a directory over a file with ENOTDIR, a file over a directory with EISDIR; a hard link to a directory fails with EPERM.
    async fn renames_and_links_a_kind_refuses() {
        let dir = Scratch::new();
        fs::create_dir(dir.join("d")).await.unwrap();
        fs::create_dir(dir.join("e")).await.unwrap();
        write(&dir.join("f"), b"x").await;
        let err = fs::rename(dir.join("d"), dir.join("d/inside")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        let err = fs::rename(dir.join("d"), dir.join("f")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
        let err = fs::rename(dir.join("f"), dir.join("e")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
        let err = fs::hard_link(dir.join("d"), dir.join("d2")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    }
}

conformance! {
    /// Pins: a hard link checks its source before its destination: a missing source fails with ENOENT even when the destination's path loops.
    async fn a_hard_link_checks_its_source_first() {
        let dir = Scratch::new();
        fs::symlink(dir.join("loop"), dir.join("loop")).await.unwrap();
        let err = fs::hard_link(dir.join("missing"), dir.join("loop/x")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    }

    /// Pins: renaming an entry over a directory that holds it fails with ENOTEMPTY, whatever the kinds.
    async fn a_rename_over_an_ancestor_is_not_empty() {
        let dir = Scratch::new();
        fs::create_dir(dir.join("a")).await.unwrap();
        write(&dir.join("a/f"), b"x").await;
        let err = fs::rename(dir.join("a/f"), dir.join("a")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTEMPTY));
    }

    /// Pins: a last `.` or `..` is not a name: rename of one fails with EBUSY, rmdir of `.` with EINVAL, and a last `.` needs a directory before it (ENOENT if missing, ENOTDIR for a file, EISDIR to create).
    async fn a_last_dot_or_dotdot_is_not_a_name() {
        let dir = Scratch::new();
        fs::create_dir(dir.join("d")).await.unwrap();
        fs::create_dir(dir.join("d/x")).await.unwrap();
        write(&dir.join("f"), b"x").await;
        let err = fs::rename(dir.join("d/x/.."), dir.join("b")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY));
        let err = fs::rename(dir.join("f"), dir.join("d/.")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY));
        let err = fs::remove_dir(dir.join("d/x/.")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert!(fs::metadata(dir.join("d/x")).await.unwrap().is_dir(), "d/x is still there");

        let err = fs::write(dir.join("m/."), b"x".to_vec()).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
        assert_eq!(fs::metadata(dir.join("m")).await.map(drop).unwrap_err().kind(), ErrorKind::NotFound);
        let err = fs::write(dir.join("d/."), b"x".to_vec()).await.0.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
        let err = fs::read(dir.join("f/.")).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
    }
}
