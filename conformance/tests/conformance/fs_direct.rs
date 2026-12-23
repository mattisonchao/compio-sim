//! `O_DIRECT` I/O, as database engines use it: offsets and lengths in whole
//! logical blocks (512 bytes on the disks the kernel side runs on). The
//! buffers start on a 512-byte boundary too, as such a disk's DMA alignment
//! asks; the simulated disk does not check that.
#![allow(unsafe_code)]

use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;

use compio::buf::{IoBuf, IoBufMut, SetLen};
use compio::fs::{File, OpenOptions};
use compio::io::{AsyncReadAt, AsyncWriteAtExt};
use compio_sim_conformance::{Scratch, conformance};

/// 512 bytes on a 512-byte boundary.
#[derive(Clone, Copy)]
#[repr(C, align(512))]
struct Block([u8; 512]);

/// A buffer that starts on a 512-byte boundary, of `cap` bytes, `len` of
/// them initialized.
struct Aligned {
    blocks: Vec<Block>,
    cap: usize,
    len: usize,
}

impl Aligned {
    fn new(cap: usize, len: usize, byte: u8) -> Self {
        let blocks = vec![Block([byte; 512]); cap.div_ceil(512).max(1)];
        Self { blocks, cap, len }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: a Block is 512 bytes with no padding (repr(C), one array).
        unsafe { std::slice::from_raw_parts(self.blocks.as_ptr().cast(), self.blocks.len() * 512) }
    }
}

impl IoBuf for Aligned {
    fn as_init(&self) -> &[u8] {
        &self.bytes()[..self.len]
    }
}

impl SetLen for Aligned {
    unsafe fn set_len(&mut self, len: usize) {
        self.len = len;
    }
}

impl IoBufMut for Aligned {
    fn as_uninit(&mut self) -> &mut [MaybeUninit<u8>] {
        let n = self.blocks.len() * 512;
        // SAFETY: as in `bytes`; every byte was initialized when made.
        let all = unsafe {
            std::slice::from_raw_parts_mut(self.blocks.as_mut_ptr().cast::<MaybeUninit<u8>>(), n)
        };
        &mut all[..self.cap]
    }
}

async fn direct(path: &std::path::Path, extra: i32) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(libc::O_DIRECT | extra)
        .open(path)
        .await
        .unwrap()
}

async fn write(f: &mut File, len: usize, at: u64) -> Option<i32> {
    f.write_all_at(Aligned::new(len, len, 7), at)
        .await
        .0
        .err()
        .map(|e| e.raw_os_error().unwrap())
}

async fn read(f: &File, len: usize, at: u64) -> Result<usize, i32> {
    f.read_at(Aligned::new(len, 0, 0), at)
        .await
        .0
        .map_err(|e| e.raw_os_error().unwrap())
}

conformance! {
    /// Pins: with O_DIRECT a write or read whose offset or length is not a multiple of 512 fails with EINVAL; aligned ones work, and an aligned read at or across the end of the file is short, as usual.
    async fn direct_io_takes_whole_blocks() {
        let dir = Scratch::new();
        let mut f = direct(&dir.join("f"), 0).await;
        assert_eq!(write(&mut f, 4096, 0).await, None);
        assert_eq!(write(&mut f, 512, 512).await, None);
        assert_eq!(write(&mut f, 100, 0).await, Some(libc::EINVAL));
        assert_eq!(write(&mut f, 4096, 100).await, Some(libc::EINVAL));
        assert_eq!(write(&mut f, 4097, 4096).await, Some(libc::EINVAL));
        assert_eq!(read(&f, 100, 0).await, Err(libc::EINVAL));
        assert_eq!(read(&f, 512, 100).await, Err(libc::EINVAL));
        assert_eq!(read(&f, 512, 4096).await, Ok(0));
        assert_eq!(read(&f, 1024, 3584).await, Ok(512));
    }

    /// Pins: with O_DIRECT|O_APPEND the write lands at the end of the file, which must be a whole number of blocks too (EINVAL otherwise); O_DIRECT set later with F_SETFL applies the same rule.
    async fn direct_io_checks_where_the_write_lands() {
        let dir = Scratch::new();
        let p = dir.join("f");
        let plain = OpenOptions::new().write(true).create(true).open(&p).await.unwrap();
        plain.set_len(1000).await.unwrap();
        let mut f = direct(&p, libc::O_APPEND).await;
        assert_eq!(write(&mut f, 512, 0).await, Some(libc::EINVAL));
        plain.set_len(1024).await.unwrap();
        assert_eq!(write(&mut f, 512, 0).await, None);
        let mut g = OpenOptions::new().write(true).open(&p).await.unwrap();
        assert_eq!(write(&mut g, 100, 0).await, None);
        let fd = g.as_raw_fd();
        // SAFETY: a valid fd and plain flag words.
        let set = unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_DIRECT) };
        assert_eq!(set, 0);
        assert_eq!(write(&mut g, 100, 0).await, Some(libc::EINVAL));
    }
}
