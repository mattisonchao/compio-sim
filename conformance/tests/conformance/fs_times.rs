//! A file's and a directory's times and a directory's link count, read
//! through compio as a program reads them: what a change to a file, its
//! mode or its names leaves on the file and on the directories that hold it.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use compio::BufResult;
use compio::fs::{OpenOptions, Permissions};
use compio::io::AsyncWriteAtExt;
use compio_sim_conformance::{Scratch, conformance};
use std::os::unix::fs::PermissionsExt;

/// The modified and created times of `p`, and its link count, as compio
/// reads them. compio's created time is the birth time on Linux, which a
/// change to the file never moves.
async fn times(p: &Path) -> (SystemTime, SystemTime, u64) {
    let m = compio::fs::symlink_metadata(p).await.unwrap();
    (m.modified().unwrap(), m.created().unwrap(), m.nlink())
}

/// Lets the kernel's coarse clock move between two changes.
async fn tick() {
    compio::time::sleep(Duration::from_millis(20)).await;
}

/// Which of `p`'s modified ("M") and created ("B") times `change` moved,
/// or "-".
macro_rules! moved {
    ($p:expr, $change:expr) => {{
        let before = times($p).await;
        tick().await;
        $change;
        tick().await;
        let after = times($p).await;
        let mut s = String::new();
        if after.0 != before.0 {
            s.push('M');
        }
        if after.1 != before.1 {
            s.push('B');
        }
        if s.is_empty() { "-".to_string() } else { s }
    }};
}

/// `p` opened for writing.
async fn open_write(p: &Path) -> compio::fs::File {
    OpenOptions::new().write(true).open(p).await.unwrap()
}

conformance! {
    /// Pins: a directory's modified time moves when an entry is created, linked, unlinked, renamed in or out, or a subdirectory is made or removed, and not when a file in it is written or read; its created time never moves.
    async fn a_directory_takes_a_new_modified_time_with_its_entries() {
        let dir = Scratch::new();
        let d = dir.join("d");
        compio::fs::create_dir(&d).await.unwrap();
        let f = d.join("f");
        assert_eq!(moved!(&d, compio::fs::write(&f, b"x".to_vec()).await.0.unwrap()), "M");
        assert_eq!(moved!(&d, compio::fs::write(&f, b"y".to_vec()).await.0.unwrap()), "-");
        assert_eq!(moved!(&d, compio::fs::read(&f).await.unwrap()), "-");
        assert_eq!(moved!(&d, compio::fs::hard_link(&f, d.join("g")).await.unwrap()), "M");
        assert_eq!(moved!(&d, compio::fs::remove_file(d.join("g")).await.unwrap()), "M");
        assert_eq!(moved!(&d, compio::fs::rename(&f, dir.join("out")).await.unwrap()), "M");
        assert_eq!(moved!(&d, compio::fs::rename(dir.join("out"), &f).await.unwrap()), "M");
        assert_eq!(moved!(&d, compio::fs::create_dir(d.join("a")).await.unwrap()), "M");
        assert_eq!(moved!(&d, compio::fs::remove_dir(d.join("a")).await.unwrap()), "M");
    }

    /// Pins: a file's modified time moves with its content (a write, a length change, O_TRUNC), not with a read, an empty write, a mode change, a new or removed name, or a rename; its created time moves with none of them.
    async fn a_file_keeps_its_created_time() {
        let dir = Scratch::new();
        let f = dir.join("f");
        compio::fs::write(&f, b"hello".to_vec()).await.0.unwrap();
        assert_eq!(moved!(&f, {
            let file = open_write(&f).await;
            let BufResult(r, _) = (&file).write_all_at(b"x".to_vec(), 1).await;
            r.unwrap();
        }), "M");
        assert_eq!(moved!(&f, {
            let file = open_write(&f).await;
            let BufResult(r, _) = (&file).write_all_at(Vec::new(), 1).await;
            r.unwrap();
        }), "-");
        assert_eq!(moved!(&f, open_write(&f).await.set_len(9).await.unwrap()), "M");
        assert_eq!(moved!(&f, OpenOptions::new().write(true).truncate(true).open(&f).await.unwrap()), "M");
        assert_eq!(moved!(&f, compio::fs::read(&f).await.unwrap()), "-");
        assert_eq!(moved!(&f, compio::fs::set_permissions(&f, Permissions::from_mode(0o640)).await.unwrap()), "-");
        assert_eq!(moved!(&f, compio::fs::hard_link(&f, dir.join("g")).await.unwrap()), "-");
        assert_eq!(moved!(&f, compio::fs::remove_file(dir.join("g")).await.unwrap()), "-");
        let h = dir.join("h");
        let before = times(&f).await;
        tick().await;
        compio::fs::rename(&f, &h).await.unwrap();
        tick().await;
        let after = times(&h).await;
        assert_eq!((after.0, after.1), (before.0, before.1), "a rename moves neither");
    }

    /// Pins: a directory's link count is 2 (its entry in its parent and its own `.`) plus one per subdirectory (each one's `..`), whatever files it holds; a file's is its number of names.
    async fn a_directory_counts_its_subdirectories_as_links() {
        let dir = Scratch::new();
        let d = dir.join("d");
        compio::fs::create_dir(&d).await.unwrap();
        compio::fs::write(d.join("f"), b"x".to_vec()).await.0.unwrap();
        assert_eq!(times(&d).await.2, 2);
        compio::fs::create_dir(d.join("a")).await.unwrap();
        compio::fs::create_dir(d.join("b")).await.unwrap();
        assert_eq!(times(&d).await.2, 4);
        assert_eq!(times(&d.join("a")).await.2, 2);
        compio::fs::remove_dir(d.join("b")).await.unwrap();
        assert_eq!(times(&d).await.2, 3);
        compio::fs::hard_link(d.join("f"), d.join("g")).await.unwrap();
        assert_eq!(times(&d.join("f")).await.2, 2);
        assert_eq!(times(&d).await.2, 3);
    }

    /// Pins: a directory held open after it is removed reports no links and a size of 0, while a directory with a name reports a block (4096 bytes, as ext4).
    async fn a_removed_directory_held_open_is_empty() {
        let dir = Scratch::new();
        let d = dir.join("d");
        compio::fs::create_dir(&d).await.unwrap();
        let handle = compio::fs::File::open(&d).await.unwrap();
        let named = handle.metadata().await.unwrap();
        assert_eq!((named.nlink(), named.len()), (2, 4096));
        compio::fs::remove_dir(&d).await.unwrap();
        let removed = handle.metadata().await.unwrap();
        assert_eq!((removed.nlink(), removed.len()), (0, 0));
    }

    /// Pins: a new file's and directory's times are the wall clock's now:
    /// `SystemTime::now()` minus them is a small age, so a program can tell
    /// how old a file is.
    #[allow(clippy::disallowed_methods, reason = "the wall clock is what a file's age is measured against")]
    async fn a_new_files_times_are_the_wall_clocks_now() {
        let dir = Scratch::new();
        let path = dir.join("f");
        compio::fs::write(&path, b"x".to_vec()).await.0.unwrap();
        compio::fs::create_dir(dir.join("d")).await.unwrap();
        let age = |t: std::time::SystemTime| std::time::SystemTime::now().duration_since(t).unwrap_or_default();
        for p in [path.clone(), dir.join("d")] {
            let m = compio::fs::metadata(&p).await.unwrap();
            for t in [m.modified().unwrap(), m.accessed().unwrap(), m.created().unwrap()] {
                assert!(age(t) < std::time::Duration::from_secs(1), "{} is {:?} old", p.display(), age(t));
            }
        }
    }
}
