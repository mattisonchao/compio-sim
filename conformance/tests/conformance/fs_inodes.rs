//! Inode numbers that a freed file leaves for the next one, as ext4 hands
//! them out. Each removal here is made durable (the directory is synced)
//! before the next file is created.
//!
//! On a real disk, files that other tests and processes create or remove in
//! the same block group can take a freed number first, or free a lower one
//! that the next file takes instead, so there a new file must take a freed
//! number no higher than ours (never a fresh one above it), and each case
//! gets a few tries in fresh directories. The simulated disk is the test's
//! own: one try must give exactly the freed number.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use compio::fs::File;
use compio_sim_conformance::{Scratch, conformance};

const TRIES: usize = if cfg!(compio_sim) { 1 } else { 20 };

/// Whether a new file's number `got` reuses `freed`: exactly on the simulated
/// disk; on a real one, `freed` or a lower number freed meanwhile.
fn freed_again(got: u64, freed: u64) -> bool {
    if cfg!(compio_sim) {
        got == freed
    } else {
        got <= freed
    }
}

async fn create(p: &Path) -> u64 {
    compio::fs::write(p, b"x".to_vec()).await.0.unwrap();
    compio::fs::metadata(p).await.unwrap().ino()
}

async fn sync_dir(p: &Path) {
    File::open(p).await.unwrap().sync_all().await.unwrap();
}

/// Lowest freed number first, then fresh ones.
async fn lowest_first() -> Result<(), String> {
    let dir = Scratch::new();
    let d = dir.join(".");
    sync_dir(&d).await;
    let a = create(&dir.join("a")).await;
    let _b = create(&dir.join("b")).await;
    let c = create(&dir.join("c")).await;
    sync_dir(&d).await;
    compio::fs::remove_file(dir.join("c")).await.unwrap();
    compio::fs::remove_file(dir.join("a")).await.unwrap();
    sync_dir(&d).await;
    let got = [create(&dir.join("d")).await, create(&dir.join("e")).await];
    let f = create(&dir.join("f")).await;
    let fresh = !cfg!(compio_sim) || f > c;
    if freed_again(got[0], a) && freed_again(got[1], c) && got[0] != got[1] && fresh {
        Ok(())
    } else {
        Err(format!("freed {a}, {c}: got {got:?} then {f}"))
    }
}

/// An atomic replace frees the replaced file's number for the next temp file.
async fn after_replace() -> Result<(), String> {
    let dir = Scratch::new();
    let d = dir.join(".");
    let old = create(&dir.join("cfg")).await;
    sync_dir(&d).await;
    let first = create(&dir.join("cfg.tmp")).await;
    compio::fs::rename(dir.join("cfg.tmp"), dir.join("cfg"))
        .await
        .unwrap();
    sync_dir(&d).await;
    let cfg = compio::fs::metadata(dir.join("cfg")).await.unwrap().ino();
    let next = create(&dir.join("cfg.tmp")).await;
    if cfg == first && freed_again(next, old) {
        Ok(())
    } else {
        Err(format!(
            "old {old}, renamed {first} shows {cfg}, next {next}"
        ))
    }
}

/// An open file keeps its number until it is closed.
async fn until_closed() -> Result<(), String> {
    let dir = Scratch::new();
    let d = dir.join(".");
    let j = create(&dir.join("j")).await;
    sync_dir(&d).await;
    let held = File::open(dir.join("j")).await.unwrap();
    compio::fs::remove_file(dir.join("j")).await.unwrap();
    sync_dir(&d).await;
    let k = create(&dir.join("k")).await;
    held.close().await.unwrap();
    let l = create(&dir.join("l")).await;
    if k != j && freed_again(l, j) {
        Ok(())
    } else {
        Err(format!("held {j}: while open {k}, after close {l}"))
    }
}

macro_rules! on_some_try {
    ($case:expr) => {{
        let mut last = String::new();
        let mut ok = false;
        for _ in 0..TRIES {
            match $case.await {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(e) => last = e,
            }
        }
        assert!(ok, "{last}");
    }};
}

conformance! {
    /// Pins: once a file's removal is durable, the next new file takes its inode number; with two numbers free the lower comes first, then fresh numbers follow.
    async fn a_new_file_takes_the_lowest_freed_inode_number() {
        on_some_try!(lowest_first());
    }

    /// Pins: after an atomic replace (temp file renamed over the old one, directory synced), the next temp file takes the replaced file's inode number.
    async fn an_atomic_replace_frees_the_old_files_inode_number() {
        on_some_try!(after_replace());
    }

    /// Pins: a removed file still held open keeps its inode number until it is closed; then the next new file takes it.
    async fn an_open_file_keeps_its_inode_number() {
        on_some_try!(until_closed());
    }
}
