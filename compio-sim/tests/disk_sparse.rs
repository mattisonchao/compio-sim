//! Sparse files on the simulated disk: holes cost nothing and read as
//! zeros, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::collections::BTreeSet;

use compio::BufResult;
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAtExt, AsyncWriteAtExt};
use compio_sim::Builder;
use compio_sim::fs::Disk;

const TIB: u64 = 1 << 40;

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

async fn read_at(file: &File, offset: u64, len: usize) -> Vec<u8> {
    let BufResult(res, buf) = file.read_exact_at(vec![0xff; len], offset).await;
    res.unwrap();
    buf
}

/// A write at 1 TiB holds the bytes it wrote, not the hole before them:
/// a disk of 1 MiB takes it, and the hole reads as zeros.
#[test]
fn a_write_at_a_huge_offset_holds_only_its_bytes() {
    run(0, async |disk| {
        disk.set_capacity(1 << 20);
        let mut file = open_rw("/data/big").await;
        file.write_all_at(b"ab".to_vec(), TIB).await.unwrap();
        assert_eq!(file.metadata().await.unwrap().len(), TIB + 2);
        assert_eq!(disk.usage(), 2);
        assert_eq!(read_at(&file, TIB - 3, 5).await, [0, 0, 0, b'a', b'b']);
        assert_eq!(read_at(&file, 0, 4).await, [0; 4]);
        file.sync_all().await.unwrap();
        assert_eq!(disk.usage(), 2);
    });
}

/// `set_len` far past the end makes a hole, and cutting the file back
/// frees what was written past the cut.
#[test]
fn set_len_makes_and_cuts_holes() {
    run(0, async |disk| {
        let file = open_rw("/data/f").await;
        file.set_len(TIB).await.unwrap();
        assert_eq!(disk.usage(), 0);
        assert_eq!(read_at(&file, TIB - 4, 4).await, [0; 4]);
        let mut file = file;
        file.write_all_at(vec![7; 100], 1000).await.unwrap();
        file.write_all_at(vec![9; 100], TIB / 2).await.unwrap();
        assert_eq!(disk.usage(), 200);
        file.set_len(1050).await.unwrap();
        assert_eq!(disk.usage(), 50);
        assert_eq!(read_at(&file, 990, 60).await[..10], [0; 10]);
        assert_eq!(read_at(&file, 1000, 50).await, [7; 50]);
    });
}

/// Writes into a hole, across extents and next to them read back as a
/// dense file would, and the image holds the file whole.
#[test]
fn writes_around_holes_read_as_a_dense_file() {
    run(0, async |disk| {
        let mut file = open_rw("/data/f").await;
        let mut model = Vec::new();
        let writes: [(u64, u8, usize); 6] = [
            (4096, 1, 10),
            (0, 2, 3),
            (4100, 3, 20),
            (4090, 4, 6),
            (8000, 5, 1),
            (2, 6, 4096),
        ];
        for (offset, byte, len) in writes {
            file.write_all_at(vec![byte; len], offset).await.unwrap();
            let end = offset as usize + len;
            if model.len() < end {
                model.resize(end, 0);
            }
            model[offset as usize..end].fill(byte);
        }
        assert_eq!(read_at(&file, 0, model.len()).await, model);
        assert_eq!(disk.image().read("/data/f"), Some(&model[..]));
    });
}

/// A power loss tears sparse writes by sector as it tears dense ones: what
/// it keeps of a write far into a hole is whole sectors of it or none, the
/// hole stays zeros, and the size is one the writes made.
#[test]
fn a_power_loss_tears_a_sparse_write_by_sector() {
    let mut sizes = BTreeSet::new();
    for seed in 0..32 {
        let (data, size) = run(seed, async |disk| {
            let mut file = open_rw("/data/f").await;
            file.sync_all().await.unwrap();
            File::open("/data").await.unwrap().sync_all().await.unwrap();
            file.write_all_at(vec![b'x'; 2048], (1 << 30) + 512)
                .await
                .unwrap();
            disk.power_loss();
            let len = file.metadata().await.unwrap().len();
            let tail = if len > 1 << 30 {
                read_at(&file, 1 << 30, (len - (1 << 30)) as usize).await
            } else {
                Vec::new()
            };
            (tail, len)
        });
        sizes.insert(size);
        assert!(
            size == 0 || size == (1 << 30) + 2560,
            "seed {seed}: size {size}"
        );
        if size > 0 {
            assert_eq!(data[..512], [0; 512], "seed {seed}: the hole");
            for (i, sector) in data[512..].chunks(512).enumerate() {
                assert!(
                    sector.iter().all(|b| *b == b'x') || sector.iter().all(|b| *b == 0),
                    "seed {seed}: sector {i} is torn inside"
                );
            }
        }
    }
    assert!(sizes.len() > 1, "every seed kept the same size: {sizes:?}");
}

/// Sparse files replay: the same seed gives the same trace.
#[test]
fn sparse_files_replay() {
    let trace = || {
        compio_sim::on_fresh_thread(|| {
            let mut sim = Builder::new()
                .seed(5)
                .check_determinism(true)
                .build()
                .unwrap();
            sim.block_on(async {
                let disk = Disk::current();
                disk.create_dir_all("/data").unwrap();
                let mut file = open_rw("/data/f").await;
                for i in 0..8u64 {
                    let offset = compio_sim::rand::below(TIB);
                    file.write_all_at(vec![i as u8; 600], offset).await.unwrap();
                }
                disk.power_loss();
                file.metadata().await.unwrap().len()
            })
            .unwrap();
            sim.trace().digest()
        })
    };
    assert_eq!(trace(), trace());
}
