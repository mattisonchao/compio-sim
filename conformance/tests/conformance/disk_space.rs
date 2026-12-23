//! What `fstatvfs` and `fstatfs` report for a file's file system.

use std::os::fd::AsRawFd;

use compio::fs::File;
use compio_sim_conformance::{Scratch, conformance};

conformance! {
    /// Pins: fstatvfs and fstatfs on a file report 4096-byte blocks, names of up to 255 bytes, and available ≤ free ≤ total blocks.
    async fn a_files_file_system_reports_blocks_in_order() {
        let dir = Scratch::new();
        compio::fs::write(dir.join("f"), vec![1u8; 8192]).await.0.unwrap();
        let file = File::open(dir.join("f")).await.unwrap();
        // SAFETY: `statvfs` and `statfs` are plain old data; all zeroes is a valid value.
        #[allow(unsafe_code)]
        let (mut v, mut s): (libc::statvfs, libc::statfs) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        // SAFETY: a valid fd and valid buffers.
        #[allow(unsafe_code)]
        let rc = unsafe { (libc::fstatvfs(file.as_raw_fd(), &mut v), libc::fstatfs(file.as_raw_fd(), &mut s)) };
        assert_eq!(rc, (0, 0));
        assert_eq!((v.f_bsize, v.f_frsize, v.f_namemax), (4096, 4096, 255));
        assert!(v.f_bavail <= v.f_bfree && v.f_bfree <= v.f_blocks && v.f_blocks > 0);
        assert_eq!((s.f_bsize, s.f_namelen, s.f_blocks), (4096, 255, v.f_blocks));
    }
}
