//! The driver closes fds of its own while it reaps dropped sockets, and those
//! closes reach the interposed `close(2)`. The hook must answer them without
//! a panic, even one it catches, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use compio::net::{TcpListener, TcpStream};
use compio::time::sleep;
use compio_sim::{Builder, process};
use socket2::{Domain, Socket, Type};

// Every panic of this test binary, counted by the hook below.
static PANICS: AtomicUsize = AtomicUsize::new(0);

/// Counts every panic from here on, and still prints it as before.
fn count_panics() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            PANICS.fetch_add(1, Ordering::SeqCst);
            previous(info);
        }));
    });
}

/// A server process: a listener that accepts and holds every connection,
/// and a client of its own that keeps connecting to it.
async fn serve(addr: SocketAddr) {
    let listener = TcpListener::bind(addr).await.unwrap();
    compio::runtime::spawn(async move {
        let mut clients = Vec::new();
        loop {
            clients.push(TcpStream::connect(addr).await.unwrap());
            sleep(Duration::from_millis(5)).await;
        }
    })
    .detach();
    let mut held = Vec::new();
    loop {
        let (conn, _) = listener.accept().await.unwrap();
        held.push(conn);
    }
}

#[test]
fn reaping_a_dropped_socket_never_panics() {
    count_panics();
    for seed in 0..4 {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        sim.block_on(async {
            // A listener dropped on the root runtime, reaped by its driver.
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            sleep(Duration::from_millis(10)).await;

            // A socket built through libc, dropped and made again before the
            // driver runs: the new placeholder gets the old number while the
            // old entry is not reaped yet.
            let first = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            let number = first.as_raw_fd();
            drop(first);
            let second = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            assert_eq!(second.as_raw_fd(), number, "the fd number came back");
            drop(second);
            sleep(Duration::from_millis(10)).await;

            // A server process on several cores, killed and restarted while
            // it holds a listener and connections.
            let server = process::Builder::new("server")
                .cores(2)
                .spawn(move || serve(addr));
            for _ in 0..3 {
                sleep(Duration::from_millis(20)).await;
                process::kill(server);
                sleep(Duration::from_millis(10)).await;
                process::restart(server);
            }
            sleep(Duration::from_millis(100)).await;
        })
        .unwrap();
    }
    assert_eq!(
        PANICS.load(Ordering::SeqCst),
        0,
        "closing the driver's own fds reached a panic"
    );
}
