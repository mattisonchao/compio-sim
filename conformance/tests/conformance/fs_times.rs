//! When Linux changes a file's or a directory's times, and a directory's
//! link count: what a change to a file, its mode or its names leaves on the
//! file and on the directories that hold it.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use compio::BufResult;
use compio::fs::{OpenOptions, Permissions};
use compio::io::AsyncWriteAtExt;
use compio_sim_conformance::{Scratch, conformance};
use std::os::unix::fs::PermissionsExt;

/// The mtime and ctime of `p`, in nanoseconds, and its link count. Read
/// through std on the kernel: compio's statx on Linux takes the birth time
/// for the ctime.
async fn times(p: &Path) -> (i64, i64, u64) {
    #[cfg(compio_sim)]
    let m = compio::fs::symlink_metadata(p).await.unwrap();
    #[cfg(not(compio_sim))]
    let m = std::fs::symlink_metadata(p).unwrap();
    (
        m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        m.ctime() * 1_000_000_000 + m.ctime_nsec(),
        m.nlink(),
    )
}

/// `p` opened for writing.
async fn open_write(p: &Path) -> compio::fs::File {
    OpenOptions::new().write(true).open(p).await.unwrap()
}

/// Lets the kernel's coarse clock move between two changes.
async fn tick() {
    compio::time::sleep(Duration::from_millis(20)).await;
}

/// Which of `p`'s mtime and ctime `change` moved: "M", "C", both or "-".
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
            s.push('C');
        }
        if s.is_empty() { "-".to_string() } else { s }
    }};
}

conformance! {
    /// Pins: a directory's mtime and ctime move when an entry is created, linked, unlinked, renamed in or out, or a subdirectory is made or removed, and not when a file in it is written or read.
    async fn a_directory_takes_the_times_of_its_entry_changes() {
        let dir = Scratch::new();
        let d = dir.join("d");
        compio::fs::create_dir(&d).await.unwrap();
        let f = d.join("f");
        assert_eq!(moved!(&d, compio::fs::write(&f, b"x".to_vec()).await.0.unwrap()), "MC");
        assert_eq!(moved!(&d, compio::fs::write(&f, b"y".to_vec()).await.0.unwrap()), "-");
        assert_eq!(moved!(&d, compio::fs::read(&f).await.unwrap()), "-");
        assert_eq!(moved!(&d, compio::fs::hard_link(&f, d.join("g")).await.unwrap()), "MC");
        assert_eq!(moved!(&d, compio::fs::remove_file(d.join("g")).await.unwrap()), "MC");
        assert_eq!(moved!(&d, compio::fs::rename(&f, dir.join("out")).await.unwrap()), "MC");
        assert_eq!(moved!(&d, compio::fs::rename(dir.join("out"), &f).await.unwrap()), "MC");
        assert_eq!(moved!(&d, compio::fs::create_dir(d.join("a")).await.unwrap()), "MC");
        compio::fs::create_dir(d.join("b")).await.unwrap();
        assert_eq!(moved!(&d, compio::fs::remove_dir(d.join("b")).await.unwrap()), "MC");
    }

    /// Pins: a file's ctime moves with every change to it: a write, a length change, O_TRUNC, a mode change, a new or removed name, a rename; its mtime only with its content. A read or an empty write changes neither.
    async fn a_file_takes_a_new_ctime_with_every_change() {
        let dir = Scratch::new();
        let f = dir.join("f");
        compio::fs::write(&f, b"hello".to_vec()).await.0.unwrap();
        assert_eq!(moved!(&f, {
            let file = open_write(&f).await;
            let BufResult(r, _) = (&file).write_all_at(b"x".to_vec(), 1).await;
            r.unwrap();
        }), "MC");
        assert_eq!(moved!(&f, {
            let file = open_write(&f).await;
            let BufResult(r, _) = (&file).write_all_at(Vec::new(), 1).await;
            r.unwrap();
        }), "-");
        assert_eq!(moved!(&f, open_write(&f).await.set_len(9).await.unwrap()), "MC");
        assert_eq!(moved!(&f, OpenOptions::new().write(true).truncate(true).open(&f).await.unwrap()), "MC");
        assert_eq!(moved!(&f, compio::fs::read(&f).await.unwrap()), "-");
        assert_eq!(moved!(&f, compio::fs::set_permissions(&f, Permissions::from_mode(0o640)).await.unwrap()), "C");
        assert_eq!(moved!(&f, compio::fs::hard_link(&f, dir.join("g")).await.unwrap()), "C");
        assert_eq!(moved!(&f, compio::fs::remove_file(dir.join("g")).await.unwrap()), "C");
        let h = dir.join("h");
        let before = times(&f).await;
        tick().await;
        compio::fs::rename(&f, &h).await.unwrap();
        tick().await;
        let after = times(&h).await;
        assert_eq!((after.0 == before.0, after.1 != before.1), (true, true), "a rename moves only the ctime");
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
}
