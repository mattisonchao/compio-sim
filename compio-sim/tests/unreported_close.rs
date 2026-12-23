//! A simulated socket closed by a raw system call, which no libc hook sees,
//! with `--cfg compio_sim`. The driver hears of no close, so the socket's
//! peer would wait for ever; before a run reports a deadlock, every
//! placeholder is looked at once, so the peer sees the close instead.
#![cfg(all(
    compio_sim,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#![allow(unsafe_code)]

use std::os::fd::AsRawFd;

use compio::BufResult;
use compio::io::AsyncRead;
use compio::net::{TcpListener, TcpStream};
use compio_sim::Builder;

/// Closes `fd` with the `close` system call itself, as rustix's Linux
/// backend or inline assembly does, so no libc function runs.
fn raw_close(fd: i32) {
    let ret: isize;
    // SAFETY: the `close` system call on an fd the caller gives up; it
    // touches no memory.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        std::arch::asm!(
            "syscall",
            inlateout("rax") 3isize => ret,
            in("rdi") fd as isize,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
        #[cfg(target_arch = "aarch64")]
        std::arch::asm!(
            "svc 0",
            in("x8") 57isize,
            inlateout("x0") fd as isize => ret,
            options(nostack),
        );
    }
    assert_eq!(ret, 0, "the close system call failed");
}

#[test]
fn a_close_no_hook_saw_reaches_the_peer_before_a_deadlock() {
    for seed in 0..4 {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        let read = sim.block_on(async {
            let listener = TcpListener::bind("10.0.0.2:80").await.unwrap();
            let client = TcpStream::connect("10.0.0.2:80").await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            let fd = client.as_raw_fd();
            // The stream must not close the fd again.
            std::mem::forget(client);
            raw_close(fd);
            // Nothing else runs or is due: only the close can end this.
            let BufResult(read, _) = server.read(vec![0u8; 8]).await;
            read.unwrap()
        });
        assert_eq!(
            read.unwrap(),
            0,
            "seed {seed}: the peer did not see the close"
        );
    }
}
