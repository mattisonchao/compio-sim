//! Processes on machines, with `--cfg compio_sim`: addresses, disks, locks
//! and what a crash takes down.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::{
    cell::RefCell,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    rc::Rc,
    time::Duration,
};

use compio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::sleep,
};
use compio_sim::{Builder, Sim, machine, process};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// Collects what processes report, for the test body to check.
type Log<T> = Rc<RefCell<Vec<T>>>;

#[test]
fn each_machine_has_its_own_address_and_ports() {
    for seed in 0..4 {
        let mut sim = sim(seed);
        sim.block_on(async {
            let dc = machine::add_datacenter();
            let a = machine::add("a", dc);
            let b = machine::add("b", dc);
            assert_eq!(a.ip(), IpAddr::V4(Ipv4Addr::new(10, 0, 1, 1)));
            assert_eq!(b.ip(), IpAddr::V4(Ipv4Addr::new(10, 0, 2, 1)));
            let log: Log<String> = Rc::default();

            // Both machines listen on the same port.
            for m in [a, b] {
                let log = log.clone();
                process::spawn_on(m, "server", move || {
                    let log = log.clone();
                    async move {
                        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                        let (mut conn, peer) = listener.accept().await.unwrap();
                        let me = machine::current().unwrap().ip();
                        log.borrow_mut()
                            .push(format!("{me} accepted {}", peer.ip()));
                        conn.write_all(me.to_string().into_bytes()).await.unwrap();
                    }
                });
            }
            let client = machine::add("client", dc);
            let log2 = log.clone();
            process::spawn_on(client, "client", move || {
                let log = log2.clone();
                async move {
                    // By name, through DNS, and by address.
                    for target in ["a:80", "10.0.2.1:80"] {
                        let mut conn = TcpStream::connect(target).await.unwrap();
                        let local = conn.local_addr().unwrap();
                        let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
                        log.borrow_mut().push(format!(
                            "{} got {}",
                            local.ip(),
                            String::from_utf8(reply).unwrap()
                        ));
                    }
                    // Loopback stays on the client's machine, where nothing
                    // listens.
                    let err = TcpStream::connect("127.0.0.1:80").await.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
                }
            });
            sleep(Duration::from_secs(1)).await;

            let mut log = log.take();
            log.sort();
            assert_eq!(
                log,
                [
                    "10.0.1.1 accepted 10.0.3.1",
                    "10.0.2.1 accepted 10.0.3.1",
                    "10.0.3.1 got 10.0.1.1",
                    "10.0.3.1 got 10.0.2.1",
                ]
            );
        })
        .unwrap();
    }
}

#[test]
fn processes_on_one_machine_share_its_network() {
    let mut sim = sim(0);
    sim.block_on(async {
        let host = machine::add("host", machine::add_datacenter());
        let other = machine::add("other", host.datacenter());
        let results: Log<io::ErrorKind> = Rc::default();

        process::spawn_on(host, "server", || async {
            let listener = TcpListener::bind("127.0.0.1:7000").await.unwrap();
            let (mut conn, _) = listener.accept().await.unwrap();
            conn.write_all(b"hi".to_vec()).await.unwrap();
        });
        let r = results.clone();
        process::spawn_on(host, "neighbour", move || {
            let r = r.clone();
            async move {
                sleep(Duration::from_millis(1)).await;
                // The port is taken on this machine.
                let err = TcpListener::bind("127.0.0.1:7000").await.unwrap_err();
                r.borrow_mut().push(err.kind());
                // Its loopback reaches the other process.
                let mut conn = TcpStream::connect("127.0.0.1:7000").await.unwrap();
                let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
                assert_eq!(reply, b"hi");
                // Another machine's address cannot be bound.
                let addr = SocketAddr::new(
                    machine::add("x", machine::current().unwrap().datacenter()).ip(),
                    1,
                );
                let err = TcpListener::bind(addr).await.unwrap_err();
                r.borrow_mut().push(err.kind());
            }
        });
        let r = results.clone();
        process::spawn_on(other, "elsewhere", move || {
            let r = r.clone();
            async move {
                sleep(Duration::from_millis(1)).await;
                // The same port is free on another machine.
                match TcpListener::bind("127.0.0.1:7000").await {
                    Ok(_) => {}
                    Err(e) => r.borrow_mut().push(e.kind()),
                }
            }
        });
        sleep(Duration::from_secs(1)).await;
        assert_eq!(
            *results.borrow(),
            [io::ErrorKind::AddrInUse, io::ErrorKind::AddrNotAvailable]
        );
    })
    .unwrap();
}
