//! When Linux changes a file's or a directory's times, and a directory's
//! link count: what a change to a file, its mode or its names leaves on the
//! file and on the directories that hold it.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use compio_sim_conformance::{Scratch, conformance};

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

conformance! {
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
