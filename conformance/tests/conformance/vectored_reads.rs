//! Vectored reads into buffers that are only reserved: the bytes land in
//! the buffers' spare room, in order, and the buffers' lengths grow to
//! hold them.

use compio::BufResult;
use compio::fs::File;
use compio::io::AsyncReadAt;
use compio_sim_conformance::{Scratch, conformance};

conformance! {
    /// Pins: read_vectored_at into two empty buffers with room for 4 bytes
    /// each fills both, in order; at an offset near the end it fills what
    /// the file still has. (compio-dst 0.19.2-dst.5.1 read nothing on
    /// io_uring: its vectored ops passed the buffers' initialized part.)
    async fn read_vectored_at_fills_reserved_buffers() {
        let dir = Scratch::new();
        let path = dir.join("f");
        compio::fs::write(&path, b"0123456789".to_vec()).await.0.unwrap();
        let f = File::open(&path).await.unwrap();
        let bufs = vec![Vec::with_capacity(4), Vec::with_capacity(4)];
        let BufResult(r, bufs) = f.read_vectored_at(bufs, 0).await;
        assert_eq!(r.unwrap(), 8);
        assert_eq!(bufs, [b"0123".to_vec(), b"4567".to_vec()]);
        let bufs = vec![Vec::with_capacity(4), Vec::with_capacity(4)];
        let BufResult(r, bufs) = f.read_vectored_at(bufs, 7).await;
        assert_eq!(r.unwrap(), 3);
        assert_eq!(bufs, [b"789".to_vec(), Vec::new()]);
    }
}

// A pipe is a real fd the simulation does not intercept, so this runs on
// the real kernel's backends only.
#[cfg(not(compio_sim))]
conformance! {
    /// Pins: AsyncFd::read_vectored from a pipe into two reserved buffers
    /// fills both, in order (polling and io_uring read nothing with
    /// compio-dst 0.19.2-dst.5.1).
    async fn read_vectored_from_a_pipe_fills_reserved_buffers() {
        use std::io::Write;

        use compio::io::AsyncRead;

        let (rd, mut wr) = std::io::pipe().unwrap();
        wr.write_all(b"pipedata").unwrap();
        let mut fd = compio::runtime::fd::AsyncFd::new(std::os::fd::OwnedFd::from(rd)).unwrap();
        let BufResult(r, bufs) = fd.read_vectored(vec![Vec::with_capacity(4), Vec::with_capacity(4)]).await;
        assert_eq!(r.unwrap(), 8);
        assert_eq!(bufs, [b"pipe".to_vec(), b"data".to_vec()]);
    }
}
