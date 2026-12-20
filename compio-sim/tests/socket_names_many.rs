//! `getsockname` and `getpeername` over many simulations in sequence on one
//! thread, with `--cfg compio_sim`: nothing from an earlier simulation may
//! change what a later one sees, and none leaves a placeholder fd open.
//!
//! This is its own test binary: it counts the fds of the process.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(unsafe_code)]

use std::cell::Cell;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use compio::net::{TcpListener, TcpStream};
use compio_sim::{process, runner};
use socket2::SockRef;

const SIMULATIONS: u64 = 1500;

/// The open fds of this process.
fn open_fds() -> Vec<RawFd> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect()
}

/// The fd whose local and peer addresses are `local` and `peer`, found by
/// scanning every open fd as code that looks for its socket does.
fn find(fds: &[RawFd], local: SocketAddr, peer: SocketAddr) -> Vec<RawFd> {
    fds.iter()
        .copied()
        .filter(|&fd| {
            // SAFETY: borrowed only for the two calls; a closed fd fails them.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let sock = SockRef::from(&fd);
            sock.local_addr().ok().and_then(|a| a.as_socket()) == Some(local)
                && sock.peer_addr().ok().and_then(|a| a.as_socket()) == Some(peer)
        })
        .collect()
}
/// Connects to a new listener, finds both ends by scanning the fds, and
/// leaves tasks waiting on them, as a server leaves its tasks when a
/// simulation ends: one accepting, one reading a connection that never
/// speaks.
async fn connect_and_find(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let server = listener.local_addr().unwrap();
    let connect = compio::runtime::spawn(TcpStream::connect(server));
    let (accepted, _) = listener.accept().await.unwrap();
    let client = connect.await.unwrap().unwrap();
    let local = client.local_addr().unwrap();

    let fds = open_fds();
    assert_eq!(find(&fds, local, server), vec![client.as_raw_fd()]);
    assert_eq!(find(&fds, server, local), vec![accepted.as_raw_fd()]);

    compio::runtime::spawn(async move {
        let _ = listener.accept().await;
    })
    .detach();
    compio::runtime::spawn(async move {
        let mut accepted = accepted;
        let _ = compio::io::AsyncRead::read(&mut accepted, Vec::with_capacity(8)).await;
    })
    .detach();
}

#[test]
fn every_simulation_finds_its_own_sockets_and_leaves_none_open() {
    // Taken outside any simulation, after the runtime of the test harness.
    let before = open_fds().len();
    runner::Config::default()
        .seeds(0..SIMULATIONS)
        .run("finds_its_own_sockets", || async {
            connect_and_find(1000).await;

            // The same in a process, still up when the simulation ends. It is a
            // host of its own, whose loopback could reuse the addresses above, so
            // it listens on another port.
            let done = Rc::new(Cell::new(false));
            let flag = done.clone();
            process::Builder::new("server").cores(1).spawn(move || {
                let flag = flag.clone();
                async move {
                    connect_and_find(2000).await;
                    flag.set(true);
                }
            });
            while !done.get() {
                compio::time::sleep(Duration::from_millis(1)).await;
            }
        });
    let after = open_fds().len();
    assert!(
        after <= before,
        "{} fds were left open by {SIMULATIONS} simulations",
        after - before
    );
}
