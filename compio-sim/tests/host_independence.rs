//! A simulation does not depend on the machine it runs on, with
//! `--cfg compio_sim`: the same seed gives the same run on every host.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::env;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

use compio_sim::Builder;

/// Set in the child runs of [`inode_numbers_do_not_depend_on_the_host_tmpdir`].
const CHILD: &str = "COMPIO_SIM_TEST_HOST_CHILD";

/// The inode numbers a fixed sequence of file operations sees, as a line.
fn inode_numbers() -> String {
    let mut sim = Builder::new().seed(0).build().unwrap();
    sim.block_on(async {
        compio_sim::fs::create_dir_all("/data").unwrap();
        compio::fs::write("/data/f", b"x".to_vec()).await.0.unwrap();
        let tmp = compio::fs::metadata("/tmp").await.unwrap().ino();
        let file = compio::fs::metadata("/data/f").await.unwrap().ino();
        format!("inodes /tmp={tmp} /data/f={file}")
    })
    .unwrap()
}

/// Runs this test alone in a child process with `TMPDIR` set to `tmpdir`
/// and returns the line it prints.
fn child_line(tmpdir: &str) -> String {
    let exe = env::current_exe().expect("the test binary has a path");
    let out = Command::new(exe)
        .args([
            "inode_numbers_do_not_depend_on_the_host_tmpdir",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("TMPDIR", tmpdir)
        .output()
        .expect("the child runs");
    assert!(out.status.success(), "the child failed: {out:?}");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|l| l.starts_with("inodes "))
        .expect("the child prints its inode numbers")
        .to_owned()
}

#[test]
fn inode_numbers_do_not_depend_on_the_host_tmpdir() {
    if env::var_os(CHILD).is_some() {
        println!("{}", inode_numbers());
        return;
    }
    // A host whose temporary directory is /tmp, and one whose temporary
    // directory sits deeper, as with a per-user TMPDIR.
    let shallow = child_line("/tmp");
    let deep = child_line("/a/b/c");
    assert_eq!(shallow, deep, "the inode numbers follow the host's TMPDIR");
}
