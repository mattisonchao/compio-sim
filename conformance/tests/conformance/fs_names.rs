//! What a path may be: how long its names and itself may be, that it is
//! not empty, and what a trailing slash asks of it.

use std::path::PathBuf;

use compio::fs::{self, OpenOptions};
use compio_sim_conformance::{Scratch, conformance};

fn errno<T>(r: std::io::Result<T>) -> Option<i32> {
    r.err().and_then(|e| e.raw_os_error())
}

/// A path under `dir` that is `len` bytes long, through directories that do
/// not exist.
fn path_of_len(dir: &Scratch, len: usize) -> PathBuf {
    let mut s = dir.join("").to_string_lossy().into_owned();
    while s.len() + 201 < len {
        s.push_str(&"p".repeat(200));
        s.push('/');
    }
    s.push_str(&"q".repeat(len - s.len()));
    PathBuf::from(s)
}

async fn create(p: PathBuf) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create(true).open(p).await
}

conformance! {
    /// Pins: a name of 256 bytes fails with ENAMETOOLONG wherever a path
    /// takes it, as a last name or a missing middle one; 255 bytes is a name.
    async fn a_name_longer_than_name_max_is_too_long() {
        let dir = Scratch::new();
        let (ok, long) = ("n".repeat(255), "n".repeat(256));
        create(dir.join(&ok)).await.unwrap();
        assert_eq!(errno(create(dir.join(&long)).await), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::create_dir(dir.join(&long)).await), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::metadata(dir.join(&long)).await), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::metadata(dir.join(&long).join("f")).await), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::symlink("t", dir.join(&long)).await), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::rename(dir.join(&ok), dir.join(&long)).await), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::hard_link(dir.join(&ok), dir.join(&long)).await), Some(libc::ENAMETOOLONG));
        // A missing name before the long one is found first.
        assert_eq!(errno(fs::metadata(dir.join("missing").join(&long)).await), Some(libc::ENOENT));
        fs::metadata(dir.join(&ok)).await.unwrap();
    }

    /// Pins: a path of 4096 bytes or more (PATH_MAX with its NUL) fails with
    /// ENAMETOOLONG before it is looked up; 4095 bytes is looked up.
    async fn a_path_of_path_max_is_too_long() {
        let dir = Scratch::new();
        assert_eq!(errno(fs::metadata(path_of_len(&dir, 4095)).await), Some(libc::ENOENT));
        for len in [4096, 5000] {
            let p = path_of_len(&dir, len);
            assert_eq!(p.as_os_str().len(), len);
            assert_eq!(errno(fs::metadata(&p).await), Some(libc::ENAMETOOLONG));
            assert_eq!(errno(create(p).await), Some(libc::ENAMETOOLONG));
        }
    }

    /// Pins: a symlink's target of 4096 bytes or more fails with
    /// ENAMETOOLONG and makes no link; 4095 bytes is a target, its length the
    /// link's size.
    async fn a_symlink_target_of_path_max_is_too_long() {
        let dir = Scratch::new();
        fs::symlink("t".repeat(4095), dir.join("ok")).await.unwrap();
        assert_eq!(fs::symlink_metadata(dir.join("ok")).await.unwrap().len(), 4095);
        let r = fs::symlink("t".repeat(4096), dir.join("long")).await;
        assert_eq!(errno(r), Some(libc::ENAMETOOLONG));
        assert_eq!(errno(fs::symlink_metadata(dir.join("long")).await), Some(libc::ENOENT));
    }

    /// Pins: an empty path names nothing (ENOENT) for open, create, mkdir,
    /// unlink, rmdir, rename, link and symlink, and as a symlink target;
    /// compio stats with AT_EMPTY_PATH, so there it is the directory itself.
    async fn an_empty_path_names_nothing() {
        let dir = Scratch::new();
        let file = dir.join("f");
        fs::write(&file, b"x".to_vec()).await.0.unwrap();
        assert_eq!(errno(fs::File::open("").await), Some(libc::ENOENT));
        assert_eq!(errno(create(PathBuf::new()).await), Some(libc::ENOENT));
        assert_eq!(errno(fs::create_dir("").await), Some(libc::ENOENT));
        assert_eq!(errno(fs::remove_file("").await), Some(libc::ENOENT));
        assert_eq!(errno(fs::remove_dir("").await), Some(libc::ENOENT));
        assert_eq!(errno(fs::rename("", dir.join("g")).await), Some(libc::ENOENT));
        assert_eq!(errno(fs::rename(&file, "").await), Some(libc::ENOENT));
        assert_eq!(errno(fs::hard_link("", dir.join("g")).await), Some(libc::ENOENT));
        assert_eq!(errno(fs::hard_link(&file, "").await), Some(libc::ENOENT));
        assert_eq!(errno(fs::symlink("t", "").await), Some(libc::ENOENT));
        assert_eq!(errno(fs::symlink("", dir.join("l")).await), Some(libc::ENOENT));
        assert_eq!(errno(fs::symlink_metadata(dir.join("l")).await), Some(libc::ENOENT));
        assert!(fs::metadata("").await.unwrap().is_dir());
        assert!(fs::symlink_metadata("").await.unwrap().is_dir());
        // Nothing moved or appeared.
        assert_eq!(fs::read(&file).await.unwrap(), b"x");
        assert_eq!(errno(fs::metadata(dir.join("g")).await), Some(libc::ENOENT));
    }

    /// Pins: a path that ends in a slash names a directory. On a file it
    /// fails with ENOTDIR (open, stat, lstat, unlink, rename on either side,
    /// link's source); O_CREAT gives EISDIR; a new link or symlink name
    /// gives ENOENT; stat follows a symlink to a directory, while unlink,
    /// rmdir and rename take the link itself, which is not a directory.
    async fn a_trailing_slash_names_a_directory() {
        let dir = Scratch::new();
        let slash = |p: PathBuf| PathBuf::from(format!("{}/", p.display()));
        let (file, d, link) = (dir.join("file"), dir.join("dir"), dir.join("link"));
        fs::write(&file, b"x".to_vec()).await.0.unwrap();
        fs::create_dir(&d).await.unwrap();
        fs::symlink(&d, &link).await.unwrap();
        fs::symlink(dir.join("nowhere"), dir.join("dangling")).await.unwrap();
        let notdir = Some(libc::ENOTDIR);
        assert_eq!(errno(fs::File::open(slash(file.clone())).await), notdir);
        assert_eq!(errno(fs::metadata(slash(file.clone())).await), notdir);
        assert_eq!(errno(fs::symlink_metadata(slash(file.clone())).await), notdir);
        assert_eq!(errno(fs::remove_file(slash(file.clone())).await), notdir);
        assert_eq!(errno(fs::rename(slash(file.clone()), dir.join("x")).await), notdir);
        assert_eq!(errno(fs::rename(&file, slash(dir.join("y"))).await), notdir);
        assert_eq!(errno(fs::hard_link(slash(file.clone()), dir.join("z")).await), notdir);
        for p in [file.clone(), dir.join("missing"), dir.join("dangling")] {
            assert_eq!(errno(create(slash(p)).await), Some(libc::EISDIR));
        }
        let r = OpenOptions::new().write(true).create_new(true).open(slash(dir.join("missing"))).await;
        assert_eq!(errno(r), Some(libc::EISDIR));
        assert_eq!(errno(fs::hard_link(&file, slash(dir.join("z"))).await), Some(libc::ENOENT));
        assert_eq!(errno(fs::symlink("t", slash(dir.join("s"))).await), Some(libc::ENOENT));
        assert_eq!(errno(fs::create_dir(slash(dir.join("dangling"))).await), Some(libc::EEXIST));
        // A symlink to a directory: stat follows it, the rest take the link.
        assert!(fs::metadata(slash(d.clone())).await.unwrap().is_dir());
        assert!(fs::symlink_metadata(slash(link.clone())).await.unwrap().is_dir());
        assert_eq!(errno(fs::remove_file(slash(d.clone())).await), Some(libc::EISDIR));
        assert_eq!(errno(fs::remove_file(slash(link.clone())).await), notdir);
        assert_eq!(errno(fs::remove_dir(slash(link.clone())).await), notdir);
        assert_eq!(errno(fs::rename(slash(link.clone()), dir.join("l2")).await), notdir);
        // Nothing moved or went; a directory takes slashes as usual.
        fs::read(&file).await.unwrap();
        assert!(fs::symlink_metadata(&link).await.unwrap().is_symlink());
        fs::create_dir(slash(dir.join("nd"))).await.unwrap();
        fs::rename(slash(dir.join("nd")), slash(dir.join("nd2"))).await.unwrap();
        fs::remove_dir(slash(dir.join("nd2"))).await.unwrap();
        for name in ["x", "y", "z", "s", "missing", "l2", "nd"] {
            assert_eq!(errno(fs::symlink_metadata(dir.join(name)).await), Some(libc::ENOENT), "{name}");
        }
    }
}
