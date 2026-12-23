//! `fstatvfs` and `fstatfs` on a simulated file report its disk's size and
//! free space, with `--cfg compio_sim`, not the real disk's.
#![cfg(all(compio_sim, target_os = "linux"))]
// `fstatvfs` and `fstatfs` have no safe wrapper.
#![allow(unsafe_code)]

use std::cell::Cell;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use compio::fs::{File, OpenOptions};
use compio::io::AsyncWriteAtExt;
use compio_sim::fs::Disk;
use compio_sim::{Builder, machine, process};

/// `fstatvfs` on `file`: its block size, blocks, free and available blocks.
fn space(file: &File) -> (u64, u64, u64, u64) {
    // SAFETY: `statvfs` is plain old data; all zeroes is a valid value.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid fd and a valid `statvfs`.
    let rc = unsafe { libc::fstatvfs(file.as_raw_fd(), &mut s) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    assert_eq!(s.f_frsize, s.f_bsize);
    assert_eq!(s.f_namemax, 255);
    (s.f_bsize, s.f_blocks, s.f_bfree, s.f_bavail)
}

/// `fstatfs` on `file`: its blocks and available blocks.
fn fs_space(file: &File) -> (u64, u64) {
    // SAFETY: `statfs` is plain old data; all zeroes is a valid value.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid fd and a valid `statfs`.
    let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut s) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    assert_eq!(s.f_bsize, 4096);
    (s.f_blocks, s.f_bavail)
}

async fn create(path: &str) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)
        .await
        .unwrap()
}

#[test]
fn a_file_reports_its_disks_capacity_and_what_is_left() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let disk = Disk::current();
            disk.set_capacity(10 << 20);
            let mut file = create("/f").await;
            assert_eq!(space(&file), (4096, 2560, 2560, 2560));
            file.write_all_at(vec![1u8; 4 << 20], 0).await.0.unwrap();
            assert_eq!(space(&file), (4096, 2560, 1536, 1536));
            assert_eq!(fs_space(&file), (2560, 1536));
            disk.set_capacity(None);
            // Without a capacity: 1 TiB, on every machine.
            let (_, blocks, free, _) = space(&file);
            assert_eq!(blocks, 1 << 28);
            assert_eq!(free, (1 << 28) - 1024);
        })
        .unwrap();
}

#[test]
fn a_file_on_another_machine_reports_that_machines_disk() {
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let small = machine::add("small", dc);
            Disk::from_machine(small).set_capacity(1 << 20);
            let seen = Rc::new(Cell::new(None));
            let s = seen.clone();
            process::spawn_on(small, "p", move || {
                let s = s.clone();
                async move {
                    let mut file = create("/f").await;
                    file.write_all_at(vec![1u8; 8192], 0).await.0.unwrap();
                    s.set(Some(space(&file)));
                }
            });
            compio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert_eq!(seen.get(), Some((4096, 256, 254, 254)));
        })
        .unwrap();
}

#[test]
fn statvfs_on_a_path_still_reaches_the_host() {
    // On 0.4.x a path names the host's file system, as before; under the
    // default escape policy the call still runs.
    Builder::new()
        .seed(0)
        .build()
        .unwrap()
        .block_on(async {
            // SAFETY: `statvfs` is plain old data; all zeroes is a valid value.
            let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: a NUL-terminated path and a valid `statvfs`.
            let rc = unsafe { libc::statvfs(c"/".as_ptr(), &mut s) };
            assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        })
        .unwrap();
}
