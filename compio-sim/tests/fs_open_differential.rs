//! Open files on the simulated disk against the real file system: random
//! opens, with every combination of `O_CREAT`, `O_EXCL`, `O_TRUNC`,
//! `O_APPEND`, `O_NOFOLLOW` and `O_DIRECTORY`, and reads, writes, length
//! changes and syncs through what they opened, run on a real directory and
//! on the simulated disk. Every result must match, errno included. With
//! `--cfg compio_sim` on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::fs::Permissions;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use compio::BufResult;
use compio::fs::OpenOptions;
use compio::io::{AsyncReadAt, AsyncWriteAt};
use compio_sim::Builder;
use compio_sim::fs::Disk;

/// The names an open picks from: a file with content, a missing name, a
/// directory, symlinks to the file and to nothing, a file in the
/// directory, and a path through the file.
const PATHS: [&str; 7] = ["a", "b", "d", "la", "lm", "d/c", "a/x"];

/// The flags an open may add, each with an even chance.
const FLAGS: [i32; 6] = [
    libc::O_CREAT,
    libc::O_EXCL,
    libc::O_TRUNC,
    libc::O_APPEND,
    libc::O_NOFOLLOW,
    libc::O_DIRECTORY,
];

const OFFSETS: [u64; 3] = [0, 3, 10];
const LENS: [usize; 3] = [0, 1, 4];
const SIZES: [u64; 3] = [0, 2, 8];
const SLOTS: usize = 3;
/// The modes an open file may be given.
const MODES: [u32; 4] = [0o644, 0o400, 0o200, 0o000];

#[derive(Clone, Debug)]
enum Op {
    /// Opens a path into a slot: read (0), write (1) or both (2), and the
    /// flags whose bits are set.
    Open(usize, usize, u8, u8),
    WriteAt(usize, usize, usize),
    ReadAt(usize, usize, usize),
    SetLen(usize, usize),
    Fstat(usize),
    SyncAll(usize),
    SyncData(usize),
    Close(usize),
    Stat(usize),
    Unlink(usize),
    Rename(usize, usize),
    Link(usize, usize),
    Mkdir(usize),
    Rmdir(usize),
    Fchmod(usize, usize),
}

/// A small generator, so the sequences don't depend on the simulation.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

fn ops(rng: &mut Lcg, n: usize) -> Vec<Op> {
    (0..n)
        .map(|_| {
            let s = rng.below(SLOTS);
            let p = rng.below(PATHS.len());
            let q = rng.below(PATHS.len());
            match rng.below(17) {
                0..=2 => Op::Open(s, p, rng.below(3) as u8, rng.below(1 << FLAGS.len()) as u8),
                3 | 4 => Op::WriteAt(s, rng.below(OFFSETS.len()), rng.below(LENS.len())),
                5 => Op::ReadAt(s, rng.below(OFFSETS.len()), rng.below(LENS.len())),
                6 => Op::SetLen(s, rng.below(SIZES.len())),
                7 => Op::Fstat(s),
                8 => match rng.below(2) {
                    0 => Op::SyncAll(s),
                    _ => Op::SyncData(s),
                },
                9 => Op::Close(s),
                10 => Op::Stat(p),
                11 => Op::Unlink(p),
                12 => Op::Rename(p, q),
                13 => Op::Link(p, q),
                14 => Op::Mkdir(p),
                15 => Op::Rmdir(p),
                _ => Op::Fchmod(s, rng.below(MODES.len())),
            }
        })
        .collect()
}

fn flags(bits: u8) -> i32 {
    FLAGS
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & (1 << i) != 0)
        .fold(0, |f, (_, flag)| f | flag)
}

/// The bytes the `i`th operation writes.
fn payload(i: usize, len: usize) -> Vec<u8> {
    (0..len).map(|k| (i * 7 + k) as u8 | 0x40).collect()
}

/// What an operation gave: its value, or its errno.
fn outcome<T: std::fmt::Debug>(r: std::io::Result<T>) -> String {
    match r {
        Ok(v) => format!("ok {v:?}"),
        Err(e) => format!("errno {:?}", e.raw_os_error().ok_or(e.kind())),
    }
}

/// The kind of what is at a path, and a file's size and link count.
fn shape(dir: bool, symlink: bool, len: u64, links: u64) -> String {
    if symlink {
        "symlink".into()
    } else if dir {
        "dir".into()
    } else {
        format!("file len {len} links {links}")
    }
}

/// Runs `ops` on the real file system under `root`.
fn run_real(root: &Path, ops: &[Op]) -> Vec<String> {
    let at = |i: usize| root.join(PATHS[i]);
    let mut slots: Vec<Option<std::fs::File>> = (0..SLOTS).map(|_| None).collect();
    let mut out = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let o = match *op {
            Op::Open(s, p, access, bits) => {
                let r = std::fs::OpenOptions::new()
                    .read(access != 1)
                    .write(access != 0)
                    .custom_flags(flags(bits))
                    .open(at(p));
                let (o, file) = match r {
                    Ok(f) => ("ok ()".to_string(), Some(f)),
                    Err(e) => (outcome::<()>(Err(e)), None),
                };
                slots[s] = file;
                o
            }
            Op::Close(s) => match slots[s].take() {
                Some(_) => "closed".into(),
                None => "no file".into(),
            },
            Op::Stat(p) => outcome(
                std::fs::symlink_metadata(at(p))
                    .map(|m| shape(m.is_dir(), m.file_type().is_symlink(), m.len(), m.nlink())),
            ),
            Op::Unlink(p) => outcome(std::fs::remove_file(at(p))),
            Op::Rename(p, q) => outcome(std::fs::rename(at(p), at(q))),
            Op::Link(p, q) => outcome(std::fs::hard_link(at(p), at(q))),
            Op::Mkdir(p) => outcome(std::fs::create_dir(at(p))),
            Op::Rmdir(p) => outcome(std::fs::remove_dir(at(p))),
            Op::WriteAt(s, ..)
            | Op::ReadAt(s, ..)
            | Op::SetLen(s, _)
            | Op::Fstat(s)
            | Op::SyncAll(s)
            | Op::SyncData(s)
            | Op::Fchmod(s, _) => {
                let Some(f) = slots[s].as_ref() else {
                    out.push("no file".into());
                    continue;
                };
                match *op {
                    Op::WriteAt(_, o, l) => outcome(f.write_at(&payload(i, LENS[l]), OFFSETS[o])),
                    Op::ReadAt(_, o, l) => {
                        let mut buf = vec![0; LENS[l]];
                        outcome(f.read_at(&mut buf, OFFSETS[o]).map(|n| buf[..n].to_vec()))
                    }
                    Op::SetLen(_, n) => outcome(f.set_len(SIZES[n])),
                    Op::Fstat(_) => outcome(
                        f.metadata()
                            .map(|m| shape(m.is_dir(), false, m.len(), m.nlink())),
                    ),
                    Op::SyncAll(_) => outcome(f.sync_all()),
                    Op::SyncData(_) => outcome(f.sync_data()),
                    Op::Fchmod(_, m) => {
                        outcome(f.set_permissions(Permissions::from_mode(MODES[m])))
                    }
                    _ => unreachable!(),
                }
            }
        };
        out.push(o);
    }
    out
}

/// Runs `ops` on the simulated disk under `root`.
async fn run_sim(root: &Path, ops: &[Op]) -> Vec<String> {
    let at = |i: usize| root.join(PATHS[i]);
    let mut slots: Vec<Option<compio::fs::File>> = (0..SLOTS).map(|_| None).collect();
    let mut out = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let o = match *op {
            Op::Open(s, p, access, bits) => {
                let r = OpenOptions::new()
                    .read(access != 1)
                    .write(access != 0)
                    .custom_flags(flags(bits))
                    .open(at(p))
                    .await;
                let (o, file) = match r {
                    Ok(f) => ("ok ()".to_string(), Some(f)),
                    Err(e) => (outcome::<()>(Err(e)), None),
                };
                slots[s] = file;
                o
            }
            Op::Close(s) => match slots[s].take() {
                Some(f) => {
                    let _ = f.close().await;
                    "closed".into()
                }
                None => "no file".into(),
            },
            Op::Stat(p) => outcome(
                compio::fs::symlink_metadata(at(p))
                    .await
                    .map(|m| shape(m.is_dir(), m.file_type().is_symlink(), m.len(), m.nlink())),
            ),
            Op::Unlink(p) => outcome(compio::fs::remove_file(at(p)).await),
            Op::Rename(p, q) => outcome(compio::fs::rename(at(p), at(q)).await),
            Op::Link(p, q) => outcome(compio::fs::hard_link(at(p), at(q)).await),
            Op::Mkdir(p) => outcome(compio::fs::create_dir(at(p)).await),
            Op::Rmdir(p) => outcome(compio::fs::remove_dir(at(p)).await),
            Op::WriteAt(s, ..)
            | Op::ReadAt(s, ..)
            | Op::SetLen(s, _)
            | Op::Fstat(s)
            | Op::SyncAll(s)
            | Op::SyncData(s)
            | Op::Fchmod(s, _) => {
                let Some(f) = slots[s].as_mut() else {
                    out.push("no file".into());
                    continue;
                };
                match *op {
                    Op::WriteAt(_, o, l) => {
                        let BufResult(r, _) = f.write_at(payload(i, LENS[l]), OFFSETS[o]).await;
                        outcome(r)
                    }
                    Op::ReadAt(_, o, l) => {
                        let BufResult(r, buf) =
                            f.read_at(Vec::with_capacity(LENS[l]), OFFSETS[o]).await;
                        outcome(r.map(|n| buf[..n].to_vec()))
                    }
                    Op::SetLen(_, n) => outcome(f.set_len(SIZES[n]).await),
                    Op::Fstat(_) => outcome(
                        f.metadata()
                            .await
                            .map(|m| shape(m.is_dir(), false, m.len(), m.nlink())),
                    ),
                    Op::SyncAll(_) => outcome(f.sync_all().await),
                    Op::SyncData(_) => outcome(f.sync_data().await),
                    Op::Fchmod(_, m) => outcome(
                        f.set_permissions(compio::fs::Permissions::from_mode(MODES[m]))
                            .await,
                    ),
                    _ => unreachable!(),
                }
            }
        };
        out.push(o);
    }
    out
}

/// A fresh real directory, outside any simulation, with the starting files.
fn real_root(seed: u64, case: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "compio-sim-opendiff-{}-{seed}-{case}",
        std::process::id()
    ));
    remove(&dir);
    std::fs::create_dir_all(dir.join("d")).unwrap();
    std::fs::write(dir.join("a"), b"hello").unwrap();
    std::os::unix::fs::symlink("a", dir.join("la")).unwrap();
    std::os::unix::fs::symlink("missing", dir.join("lm")).unwrap();
    dir
}

/// Removes `dir` and everything in it, giving back the permissions a run
/// took away so nothing is left behind.
fn remove(dir: &Path) {
    fn open_up(p: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if meta.is_dir() {
            let _ = std::fs::set_permissions(p, Permissions::from_mode(0o755));
            for entry in std::fs::read_dir(p).into_iter().flatten().flatten() {
                open_up(&entry.path());
            }
        }
    }
    open_up(dir);
    let _ = std::fs::remove_dir_all(dir);
    assert!(std::fs::symlink_metadata(dir).is_err(), "{dir:?} is left");
}

#[test]
fn random_opens_match_the_real_file_system() {
    for seed in [5_u64, 6] {
        let mut rng = Lcg(seed);
        for case in 0..1500 {
            let ops = ops(&mut rng, 30);
            let root = real_root(seed, case);
            let real = run_real(&root, &ops);
            remove(&root);
            let sim_root = root.clone();
            let sim_ops = ops.clone();
            let sim = Builder::new()
                .seed(case as u64)
                .build()
                .unwrap()
                .block_on(async move {
                    Disk::current().create_dir_all(sim_root.join("d")).unwrap();
                    compio::fs::write(sim_root.join("a"), b"hello".to_vec())
                        .await
                        .0
                        .unwrap();
                    compio::fs::symlink("a", sim_root.join("la")).await.unwrap();
                    compio::fs::symlink("missing", sim_root.join("lm"))
                        .await
                        .unwrap();
                    run_sim(&sim_root, &sim_ops).await
                })
                .unwrap();
            for (i, (r, s)) in real.iter().zip(&sim).enumerate() {
                assert_eq!(
                    s,
                    r,
                    "seed {seed} case {case}, op {i} {:?} differs: sim {s}, Linux {r}\nops and results (sim | Linux):\n{}",
                    ops[i],
                    ops[..=i]
                        .iter()
                        .enumerate()
                        .map(|(k, o)| format!("{k}: {o:?} -> {} | {}\n", sim[k], real[k]))
                        .collect::<String>()
                );
            }
        }
    }
}
