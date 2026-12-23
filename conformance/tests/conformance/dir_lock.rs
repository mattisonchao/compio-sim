//! Directory listing and advisory file locks.

use std::io::ErrorKind;
use std::time::Duration;

use compio::fs::{self, File, OpenOptions};
use compio_sim_conformance::{Scratch, conformance};

async fn open_rw(path: &std::path::Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .await
        .unwrap()
}

conformance! {
    /// Pins: read_dir lists every entry once, without `.` and `..`, with its type and full path; order is unspecified.
    async fn read_dir_lists_entries() {
        let dir = Scratch::new();
        fs::write(dir.join("b"), b"x".to_vec()).await.0.unwrap();
        fs::write(dir.join("a"), Vec::new()).await.0.unwrap();
        fs::create_dir(dir.join("sub")).await.unwrap();
        fs::symlink(dir.join("a"), dir.join("link")).await.unwrap();
        let mut entries: Vec<_> = fs::read_dir(dir.path())
            .await
            .unwrap()
            .map(|e| {
                assert_eq!(e.path(), dir.path().join(e.file_name()));
                let t = e.file_type();
                (e.file_name().into_string().unwrap(), t.is_file(), t.is_dir(), t.is_symlink())
            })
            .collect();
        entries.sort();
        assert_eq!(entries, [
            ("a".to_string(), true, false, false),
            ("b".to_string(), true, false, false),
            ("link".to_string(), false, false, true),
            ("sub".to_string(), false, true, false),
        ]);
    }

    /// Pins: an empty directory lists nothing; entries of subdirectories are not listed.
    async fn read_dir_is_one_level() {
        let dir = Scratch::new();
        fs::create_dir(dir.join("sub")).await.unwrap();
        assert_eq!(fs::read_dir(dir.join("sub")).await.unwrap().count(), 0);
        fs::write(dir.join("sub").join("deep"), Vec::new()).await.0.unwrap();
        let names: Vec<_> = fs::read_dir(dir.path()).await.unwrap().map(|e| e.file_name()).collect();
        assert_eq!(names, ["sub"]);
    }

    /// Pins: read_dir of a missing path is NotFound; of a file, NotADirectory.
    async fn read_dir_errors() {
        let dir = Scratch::new();
        let err = fs::read_dir(dir.join("nope")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        fs::write(dir.join("f"), Vec::new()).await.0.unwrap();
        let err = fs::read_dir(dir.join("f")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotADirectory);
    }

    /// Pins: locks belong to the open file: two opens of one path conflict (exclusive vs anything, shared vs shared is fine).
    async fn locks_conflict_between_opens() {
        let dir = Scratch::new();
        let path = dir.join("lock");
        let (a, b) = (open_rw(&path).await, open_rw(&path).await);
        assert!(a.try_lock().await.unwrap());
        assert!(!b.try_lock().await.unwrap());
        assert!(!b.try_lock_shared().await.unwrap());
        a.unlock().await.unwrap();
        assert!(b.try_lock_shared().await.unwrap());
        assert!(a.try_lock_shared().await.unwrap());
        assert!(!open_rw(&path).await.try_lock().await.unwrap());
    }

    /// Pins: the holder can convert its own lock; closing the file releases it.
    async fn lock_convert_and_close() {
        let dir = Scratch::new();
        let path = dir.join("lock");
        let (a, b) = (open_rw(&path).await, open_rw(&path).await);
        assert!(a.try_lock_shared().await.unwrap());
        assert!(a.try_lock().await.unwrap());
        assert!(!b.try_lock_shared().await.unwrap());
        a.close().await.unwrap();
        assert!(b.try_lock().await.unwrap());
    }

    /// Pins: a waiting lock completes once the holder unlocks.
    async fn blocking_lock_waits() {
        let dir = Scratch::new();
        let path = dir.join("lock");
        let (a, b) = (open_rw(&path).await, open_rw(&path).await);
        a.lock().await.unwrap();
        let waiter = compio::runtime::spawn(async move {
            b.lock().await.unwrap();
            b
        });
        compio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        a.unlock().await.unwrap();
        let _b = waiter.await.unwrap();
        assert!(!a.try_lock_shared().await.unwrap());
    }

    /// Pins: a lock belongs to the file, not its name: an exclusive lock taken on a file opened read-only (or on a directory) holds; after the file is renamed or unlinked, another open of it still conflicts; a new file created at the old path is another file, free to lock, so deleting and re-creating a lock file lets two holders in.
    async fn a_lock_follows_the_file_not_its_name() {
        let dir = Scratch::new();
        let p = dir.join("lock");
        compio::fs::write(&p, b"x".to_vec()).await.0.unwrap();
        let held = File::open(&p).await.unwrap();
        assert!(held.try_lock().await.unwrap());
        assert!(File::open(dir.join(".")).await.unwrap().try_lock().await.unwrap());
        compio::fs::rename(&p, dir.join("moved")).await.unwrap();
        let other = File::open(dir.join("moved")).await.unwrap();
        assert!(!other.try_lock().await.unwrap());
        compio::fs::write(&p, b"y".to_vec()).await.0.unwrap();
        assert!(File::open(&p).await.unwrap().try_lock().await.unwrap());
        compio::fs::remove_file(dir.join("moved")).await.unwrap();
        assert!(!other.try_lock().await.unwrap());
    }
}
