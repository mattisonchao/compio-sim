//! The simulated file system against the real one: random sequences of
//! path operations run on a real directory, outside any simulation, and on
//! the simulated disk, and every result must match, errno included. With
//! `--cfg compio_sim` on Linux.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use compio::fs::OpenOptions;
use compio::io::AsyncWriteAtExt;
use compio_sim::Builder;
use compio_sim::fs::Disk;

/// The names the operations pick from: files, directories, symlinks, and
/// paths that go through them, up with `..`, or through a file.
const PATHS: [&str; 15] = [
    "a", "b", "d", "d/x", "d/y", "e", "e/z", "l", "l/x", "d/../a", "l/../a", "a/x", "d/x/..", "m",
    "d/.",
];

/// Where a symlink may point, relative to the directory it is in.
const TARGETS: [&str; 6] = ["d", "a", "missing", "e", "d/x", "l"];

#[derive(Clone, Debug)]
enum Op {
    Write(usize, u8),
    Append(usize, u8),
    Read(usize),
    SetLen(usize, u64),
    Mkdir(usize),
    Rmdir(usize),
    Unlink(usize),
    Rename(usize, usize),
    Link(usize, usize),
    Symlink(usize, usize),
    Stat(usize),
    Lstat(usize),
    ReadDir(usize),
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
            let p = rng.below(PATHS.len());
            let q = rng.below(PATHS.len());
            match rng.below(13) {
                0 => Op::Write(p, rng.below(4) as u8),
                1 => Op::Append(p, rng.below(4) as u8),
                2 => Op::Read(p),
                3 => Op::SetLen(p, rng.below(6) as u64),
                4 => Op::Mkdir(p),
                5 => Op::Rmdir(p),
                6 => Op::Unlink(p),
                7 => Op::Rename(p, q),
                8 => Op::Link(p, q),
                9 => Op::Symlink(rng.below(TARGETS.len()), q),
                10 => Op::Stat(p),
                11 => Op::Lstat(p),
                _ => Op::ReadDir(p),
            }
        })
        .collect()
}

/// What an operation gave: its value, or its errno.
fn outcome<T: std::fmt::Debug>(r: std::io::Result<T>) -> String {
    match r {
        Ok(v) => format!("ok {v:?}"),
        Err(e) => format!("errno {:?}", e.raw_os_error().ok_or(e.kind())),
    }
}

/// What a stat shows that both file systems agree on: the kind, and a
/// file's size and link count. Directory sizes differ between file systems.
fn shape(meta: &std::fs::Metadata) -> String {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "symlink".into()
    } else if kind.is_dir() {
        "dir".into()
    } else {
        format!("file len {} links {}", meta.len(), meta.nlink())
    }
}

fn shape_sim(meta: &compio::fs::Metadata) -> String {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "symlink".into()
    } else if kind.is_dir() {
        "dir".into()
    } else {
        format!("file len {} links {}", meta.len(), meta.nlink())
    }
}

fn sorted_names(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = names.collect();
    v.sort();
    v
}

/// Runs `ops` on the real file system under `root`.
fn run_real(root: &Path, ops: &[Op]) -> Vec<String> {
    use std::io::Write;
    let at = |i: usize| root.join(PATHS[i]);
    ops.iter()
        .map(|op| match *op {
            Op::Write(p, b) => outcome(std::fs::write(at(p), vec![b; 3])),
            Op::Append(p, b) => outcome(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(at(p))
                    .and_then(|mut f| f.write_all(&[b])),
            ),
            Op::Read(p) => outcome(std::fs::read(at(p))),
            Op::SetLen(p, n) => outcome(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(at(p))
                    .and_then(|f| f.set_len(n)),
            ),
            Op::Mkdir(p) => outcome(std::fs::create_dir(at(p))),
            Op::Rmdir(p) => outcome(std::fs::remove_dir(at(p))),
            Op::Unlink(p) => outcome(std::fs::remove_file(at(p))),
            Op::Rename(p, q) => outcome(std::fs::rename(at(p), at(q))),
            Op::Link(p, q) => outcome(std::fs::hard_link(at(p), at(q))),
            Op::Symlink(t, q) => outcome(std::os::unix::fs::symlink(TARGETS[t], at(q))),
            Op::Stat(p) => outcome(std::fs::metadata(at(p)).map(|m| shape(&m))),
            Op::Lstat(p) => outcome(std::fs::symlink_metadata(at(p)).map(|m| shape(&m))),
            Op::ReadDir(p) => outcome(std::fs::read_dir(at(p)).map(|d| {
                sorted_names(d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()))
            })),
        })
        .collect()
}

/// Runs `ops` on the simulated file system under `root`.
async fn run_sim(root: &Path, ops: &[Op]) -> Vec<String> {
    let at = |i: usize| root.join(PATHS[i]);
    let mut out = Vec::new();
    for op in ops {
        let o =
            match *op {
                Op::Write(p, b) => outcome(compio::fs::write(at(p), vec![b; 3]).await.0),
                Op::Append(p, b) => {
                    let r = match OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_APPEND)
                        .open(at(p))
                        .await
                    {
                        Ok(mut f) => f.write_all_at(vec![b], 0).await.0,
                        Err(e) => Err(e),
                    };
                    outcome(r)
                }
                Op::Read(p) => outcome(compio::fs::read(at(p)).await),
                Op::SetLen(p, n) => {
                    let r = match OpenOptions::new().write(true).open(at(p)).await {
                        Ok(f) => f.set_len(n).await,
                        Err(e) => Err(e),
                    };
                    outcome(r)
                }
                Op::Mkdir(p) => outcome(compio::fs::create_dir(at(p)).await),
                Op::Rmdir(p) => outcome(compio::fs::remove_dir(at(p)).await),
                Op::Unlink(p) => outcome(compio::fs::remove_file(at(p)).await),
                Op::Rename(p, q) => outcome(compio::fs::rename(at(p), at(q)).await),
                Op::Link(p, q) => outcome(compio::fs::hard_link(at(p), at(q)).await),
                Op::Symlink(t, q) => outcome(compio::fs::symlink(TARGETS[t], at(q)).await),
                Op::Stat(p) => outcome(compio::fs::metadata(at(p)).await.map(|m| shape_sim(&m))),
                Op::Lstat(p) => outcome(
                    compio::fs::symlink_metadata(at(p))
                        .await
                        .map(|m| shape_sim(&m)),
                ),
                Op::ReadDir(p) => outcome(compio::fs::read_dir(at(p)).await.map(|d| {
                    sorted_names(d.map(|e| e.file_name().to_string_lossy().into_owned()))
                })),
            };
        out.push(o);
    }
    out
}

/// A fresh real directory, outside any simulation.
fn real_root(case: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("compio-sim-fsdiff-{}-{case}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn random_path_operations_match_the_real_file_system() {
    for seed in [43_u64, 97] {
        let mut rng = Lcg(seed);
        for case in 0..1500 {
            let ops = ops(&mut rng, 40);
            let root = real_root(case);
            let real = run_real(&root, &ops);
            let _ = std::fs::remove_dir_all(&root);
            let sim_root = root.clone();
            let sim_ops = ops.clone();
            let sim = Builder::new()
                .seed(case as u64)
                .build()
                .unwrap()
                .block_on(async move {
                    Disk::current().create_dir_all(&sim_root).unwrap();
                    run_sim(&sim_root, &sim_ops).await
                })
                .unwrap();
            for (i, (r, s)) in real.iter().zip(&sim).enumerate() {
                assert_eq!(
                    s,
                    r,
                    "case {case}, op {i} {:?} differs: sim {s}, Linux {r}\nops so far: {:#?}",
                    ops[i],
                    &ops[..=i]
                );
            }
        }
    }
}
