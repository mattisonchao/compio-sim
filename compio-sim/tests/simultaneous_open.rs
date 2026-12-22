//! TCP simultaneous open, with `--cfg compio_sim`: two sockets that
//! connect to each other's address at once, with no listener, are
//! connected to each other, as on Linux. On loopback the first SYN arrives
//! before the other side connects, so only the simulation's latency shows
//! this; a socket that connects to itself is pinned by the conformance
//! suite.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::TcpSocket;
use compio::time::sleep;
use compio_sim::machine::Machine;
use compio_sim::net::{self, Group};
use compio_sim::{Builder, machine, process};

const PORT: u16 = 7000;

/// Connects from `me`'s port 7000 to `other`'s, writes `me`'s name, and
/// reads the other's: the peer it saw and what it read, or the error.
fn dial(me: Machine, other: Machine, name: &'static str, log: Rc<RefCell<Vec<String>>>) {
    process::spawn_on(me, name, move || {
        let log = log.clone();
        async move {
            let socket = TcpSocket::new_v4().await.unwrap();
            socket.bind(SocketAddr::new(me.ip(), PORT)).await.unwrap();
            let entry = match socket.connect(SocketAddr::new(other.ip(), PORT)).await {
                Ok(mut stream) => {
                    stream.write_all(name.as_bytes().to_vec()).await.0.unwrap();
                    let BufResult(r, buf) = stream.read_exact(vec![0; 1]).await;
                    r.unwrap();
                    let peer = stream.peer_addr().unwrap();
                    format!(
                        "{name}: peer {} read {}",
                        peer == SocketAddr::new(other.ip(), PORT),
                        buf[0] as char
                    )
                }
                Err(e) => format!("{name}: {:?}", e.raw_os_error()),
            };
            log.borrow_mut().push(entry);
        }
    });
}

#[test]
fn sockets_that_connect_to_each_other_at_once_are_connected() {
    Builder::new()
        .seed(1)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let (a, b) = (machine::add("a", dc), machine::add("b", dc));
            // Each SYN is still on its way when the other side connects.
            net::add_latency(a, Group::from(b), Duration::from_millis(50));
            let log = Rc::new(RefCell::new(Vec::new()));
            dial(a, b, "a", log.clone());
            dial(b, a, "b", log.clone());
            sleep(Duration::from_secs(1)).await;
            let mut log = log.borrow().clone();
            log.sort();
            assert_eq!(log, ["a: peer true read b", "b: peer true read a"]);
        })
        .unwrap();
}

#[test]
fn a_connect_to_a_socket_that_isnt_connecting_back_is_refused() {
    Builder::new()
        .seed(1)
        .build()
        .unwrap()
        .block_on(async {
            let dc = machine::add_datacenter();
            let (a, b) = (machine::add("a", dc), machine::add("b", dc));
            let log = Rc::new(RefCell::new(Vec::new()));
            // b holds the port but never connects.
            process::spawn_on(b, "b", move || async move {
                let socket = TcpSocket::new_v4().await.unwrap();
                socket.bind(SocketAddr::new(b.ip(), PORT)).await.unwrap();
                sleep(Duration::from_secs(1)).await;
                drop(socket);
            });
            sleep(Duration::from_millis(1)).await;
            dial(a, b, "a", log.clone());
            sleep(Duration::from_millis(500)).await;
            assert_eq!(
                *log.borrow(),
                [format!("a: {:?}", Some(libc::ECONNREFUSED))]
            );
        })
        .unwrap();
}
