//! A freed inode number goes to the next new file, with `--cfg compio_sim`:
//! nothing of the file that had it may reach the new one. A write in flight
//! can outlive its handle and still land when it is cancelled (as the
//! kernel may already have taken it); it must land on its own file or
//! nowhere.
#![cfg(all(compio_sim, target_os = "linux"))]
// Closing a file's fd behind compio's back has no safe wrapper.
#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::Duration;

use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAtExt, AsyncWriteAtExt};
use compio::time::{sleep, timeout};
use compio_sim::fs::{Disk, DiskFaults, DiskOp, OpFilter};
use compio_sim::rand::below;
use compio_sim::{Builder, machine, process};

async fn create(path: &str) -> File {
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

async fn contents(f: &File) -> Vec<u8> {
    let (r, data) = f.read_to_end_at(Vec::new(), 0).await.into();
    r.unwrap();
    data
}

/// A byte no file of the run has used yet.
fn fresh(next: &Cell<u8>) -> u8 {
    let b = next.get().wrapping_add(1).max(1);
    next.set(b);
    b
}

/// Writes to files it has unlinked, durably, so that each is freed when it
/// closes; it is killed with such a write in flight. Each new file must be
/// empty, and hold its own bytes after its write.
async fn victim(next: Rc<Cell<u8>>, bad: Rc<RefCell<Vec<String>>>) {
    for k in 0..u32::MAX {
        let path = format!("/v{k}");
        let mut f = create(&path).await;
        compio::fs::remove_file(&path).await.unwrap();
        sync_dir("/").await;
        if !contents(&f).await.is_empty() {
            bad.borrow_mut()
                .push(format!("victim file {k}: not empty when new"));
        }
        let byte = fresh(&next);
        if f.write_all_at(vec![byte; 4096], 0).await.0.is_ok()
            && contents(&f).await.iter().any(|b| *b != byte)
        {
            bad.borrow_mut()
                .push(format!("victim file {k}: bytes not its own"));
        }
    }
}

/// Creates a file as soon as a kill is signalled, so that it takes the number
/// the victim's file freed, and checks every file it made holds only its own
/// bytes.
async fn neighbour(killed: Rc<Cell<bool>>, next: Rc<Cell<u8>>, bad: Rc<RefCell<Vec<String>>>) {
    let mut files = Vec::new();
    for k in 0..u32::MAX {
        while !killed.replace(false) {
            sleep(Duration::from_micros(1)).await;
        }
        let path = format!("/n{k}");
        let mut f = create(&path).await;
        if !contents(&f).await.is_empty() {
            bad.borrow_mut().push(format!("{path}: not empty when new"));
        }
        let byte = fresh(&next);
        f.write_all_at(vec![byte; 512], 0).await.0.unwrap();
        files.push((path, byte, f));
        for (path, byte, f) in &files {
            if contents(f).await != vec![*byte; 512] {
                bad.borrow_mut().push(format!("{path}: bytes not its own"));
            }
        }
    }
}

#[test]
fn a_killed_process_s_late_write_never_reaches_a_new_file() {
    let mut failures = Vec::new();
    for seed in 0..40 {
        let bad: Rc<RefCell<Vec<String>>> = Rc::default();
        let killed: Rc<Cell<bool>> = Rc::default();
        let next: Rc<Cell<u8>> = Rc::default();
        let (b, k, n) = (bad.clone(), killed.clone(), next.clone());
        Builder::new()
            .seed(seed)
            .build()
            .unwrap()
            .block_on(async move {
                let m = machine::add("m", machine::add_datacenter());
                Disk::from_machine(m).set_faults(
                    DiskFaults::new()
                        .slow(0.5, Duration::from_millis(3))
                        .cancelled_write_lands(1.0),
                );
                let (b2, k2, n2) = (b.clone(), k.clone(), n.clone());
                process::spawn_on(m, "neighbour", move || {
                    neighbour(k2.clone(), n2.clone(), b2.clone())
                });
                let (b3, n3) = (b.clone(), n.clone());
                let v = process::spawn_on(m, "victim", move || victim(n3.clone(), b3.clone()));
                for _ in 0..30 {
                    sleep(Duration::from_micros(200 + below(3000))).await;
                    process::kill(v);
                    k.set(true);
                    sleep(Duration::from_micros(below(500))).await;
                    process::restart(v);
                }
                // A last round of checks, once every late write has landed.
                sleep(Duration::from_millis(20)).await;
                k.set(true);
                sleep(Duration::from_millis(20)).await;
            })
            .unwrap();
        if let Some(first) = bad.borrow().first() {
            failures.push(format!("seed {seed}: {first}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The file's fd is closed with libc while a write on it waits: the driver
/// closes the file, which is freed, as its removal is durable. A new file
/// takes its number; then the write is cancelled, and lands.
#[test]
fn a_write_cancelled_after_its_fd_closed_never_reaches_a_new_file() {
    for seed in 0..5 {
        Builder::new()
            .seed(seed)
            .build()
            .unwrap()
            .block_on(async {
                let disk = Disk::current();
                disk.create_dir_all("/c").unwrap();
                let writes = || OpFilter::any().kinds([DiskOp::Write]).under("/c");
                for k in 0..5u8 {
                    let path = format!("/c/old{k}");
                    let old = create(&path).await;
                    compio::fs::remove_file(&path).await.unwrap();
                    sync_dir("/c").await;
                    disk.pause_at(1, Duration::from_millis(50), writes());
                    disk.land_cancelled_at(1, writes());
                    let fd = old.as_raw_fd();
                    let write = compio::runtime::spawn(async move {
                        let mut old = old;
                        let late = timeout(
                            Duration::from_millis(20),
                            old.write_all_at(vec![b'o'; 4096], 0),
                        )
                        .await;
                        assert!(late.is_err(), "the write was held past its timeout");
                        // Its fd was closed already.
                        std::mem::forget(old);
                    });
                    sleep(Duration::from_millis(1)).await;
                    // SAFETY: the fd is the old file's; its `File` is forgotten,
                    // never closed again.
                    assert_eq!(unsafe { libc::close(fd) }, 0);
                    sleep(Duration::from_millis(1)).await;
                    let mut new = create(&format!("/c/new{k}")).await;
                    assert!(contents(&new).await.is_empty());
                    new.write_all_at(vec![b'n'; 512], 0).await.0.unwrap();
                    write.await.unwrap();
                    let data = contents(&new).await;
                    let foreign = data.iter().filter(|b| **b != b'n').count();
                    assert!(
                        data.len() == 512 && foreign == 0,
                        "seed {seed}, file {k}: {} bytes, {foreign} not its own",
                        data.len()
                    );
                }
            })
            .unwrap();
    }
}
