//! Directory syncs, renames and space accounting of the disk model, with
//! `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAtExt, AsyncWriteAtExt};
use compio_sim::Builder;
use compio_sim::fs::{Disk, RenameOrdering};

fn run<T>(seed: u64, f: impl AsyncFnOnce(Disk) -> T) -> T {
    let mut sim = Builder::new().seed(seed).build().unwrap();
    sim.block_on(async {
        let disk = Disk::current();
        disk.create_dir_all("/data").unwrap();
        f(disk).await
    })
    .unwrap()
}

async fn open_rw(path: &str) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .await
        .unwrap()
}

async fn sync_dir(path: &str) {
    File::open(path).await.unwrap().sync_all().await.unwrap();
}

/// Creates `path` holding `data`, with its data synced.
async fn synced_file(path: &str, data: &[u8]) {
    let mut file = open_rw(path).await;
    file.write_all_at(data.to_vec(), 0).await.unwrap();
    file.sync_all().await.unwrap();
}

#[test]
fn a_name_reused_after_a_cross_directory_rename_stays_put() {
    run(0, async |disk| {
        disk.create_dir_all("/data/a").unwrap();
        disk.create_dir_all("/data/b").unwrap();
        sync_dir("/data").await;
        synced_file("/data/a/f", b"old").await;
        sync_dir("/data/a").await;

        compio::fs::rename("/data/a/f", "/data/b/f").await.unwrap();
        synced_file("/data/a/f", b"new").await;
        sync_dir("/data/a").await;
        sync_dir("/data/b").await;

        // Every directory is synced, so the durable state is what reads see.
        let image = disk.snapshot();
        assert_eq!(image.read("/data/a/f"), Some(&b"new"[..]));
        assert_eq!(image.read("/data/b/f"), Some(&b"old"[..]));
    });
}

#[test]
fn an_unlinked_name_does_not_come_back_after_both_directories_sync() {
    run(0, async |disk| {
        disk.create_dir_all("/data/a").unwrap();
        disk.create_dir_all("/data/b").unwrap();
        sync_dir("/data").await;
        synced_file("/data/a/x", b"x").await;
        sync_dir("/data/a").await;

        compio::fs::rename("/data/a/x", "/data/b/x").await.unwrap();
        compio::fs::remove_file("/data/b/x").await.unwrap();
        sync_dir("/data/b").await;
        sync_dir("/data/a").await;

        let image = disk.snapshot();
        assert!(image.entry("/data/a/x").is_none());
        assert!(
            image.entry("/data/b/x").is_none(),
            "the unlinked file came back"
        );
    });
}

#[test]
fn a_new_name_under_a_renamed_directory_becomes_durable() {
    run(0, async |disk| {
        disk.create_dir_all("/data/d").unwrap();
        sync_dir("/data").await;
        synced_file("/data/d/f", b"f").await;
        compio::fs::rename("/data/d", "/data/e").await.unwrap();
        sync_dir("/data").await;
        sync_dir("/data/e").await;

        assert_eq!(disk.snapshot().read("/data/e/f"), Some(&b"f"[..]));
    });
}

#[test]
fn a_lenient_rename_made_durable_by_a_directory_sync_keeps_the_whole_file() {
    let new = vec![b'b'; 2048];
    for seed in 0..100 {
        let data = run(seed, async |disk| {
            disk.set_rename_ordering(RenameOrdering::Lenient);
            synced_file("/data/f", &[b'a'; 1024]).await;
            sync_dir("/data").await;

            let mut tmp = open_rw("/data/f.tmp").await;
            tmp.write_all_at(vec![b'b'; 2048], 0).await.unwrap();
            compio::fs::rename("/data/f.tmp", "/data/f").await.unwrap();
            sync_dir("/data").await;
            disk.power_loss();
            let file = File::open("/data/f").await.unwrap();
            file.read_to_end_at(Vec::new(), 0).await.unwrap().1
        });
        assert!(
            data == new,
            "seed {seed}: the renamed file lost or tore its data ({} bytes)",
            data.len()
        );
    }
}

#[test]
fn an_unlinked_closed_file_frees_its_space() {
    run(0, async |disk| {
        disk.set_capacity(Some(disk.usage() + 1000));
        {
            let mut file = open_rw("/data/x").await;
            file.write_all_at(vec![1; 800], 0).await.unwrap();
            file.close().await.unwrap();
        }
        compio::fs::remove_file("/data/x").await.unwrap();
        let mut file = open_rw("/data/y").await;
        let res = file.write_all_at(vec![2; 800], 0).await;
        assert!(res.0.is_ok(), "write after freeing space: {:?}", res.0);
    });
}

#[test]
fn a_restart_releases_the_file_locks() {
    run(0, async |disk| {
        let a = open_rw("/data/lock").await;
        assert!(a.try_lock().await.unwrap());
        disk.restart();
        let b = open_rw("/data/lock").await;
        assert!(
            b.try_lock().await.unwrap(),
            "the closed file still holds its lock"
        );
    });
}

#[test]
fn a_truncate_clears_latent_errors() {
    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        file.write_all_at(vec![1; 16], 0).await.unwrap();
        disk.latent_error("/data/f", 0, 16).unwrap();
        file.set_len(0).await.unwrap();
        file.set_len(16).await.unwrap();
        let res = file.read_to_end_at(Vec::new(), 0).await;
        assert_eq!(res.0.map(|_| res.1).unwrap(), vec![0; 16]);
    });
}
#[test]
fn sync_data_makes_a_shrink_durable() {
    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        sync_dir("/data").await;
        file.write_all_at(vec![7; 100], 0).await.unwrap();
        file.sync_all().await.unwrap();
        file.set_len(10).await.unwrap();
        // fdatasync(2) flushes a size change, as data needs it to read back.
        file.sync_data().await.unwrap();
        assert_eq!(disk.snapshot().read("/data/f"), Some(&[7; 10][..]));
    });
}
