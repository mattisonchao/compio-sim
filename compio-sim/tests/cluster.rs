//! Processes on machines, with `--cfg compio_sim`: addresses, disks, locks
//! and what a crash takes down.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use compio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::sleep;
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

/// Writes `contents` to `path` and makes it durable, directory entry too.
async fn write_durably(path: &str, contents: &[u8]) {
    compio_sim::fs::create_dir_all("/data").unwrap();
    let file = compio::fs::File::create(path).await.unwrap();
    let mut file = file;
    compio::io::AsyncWriteAtExt::write_all_at(&mut file, contents.to_vec(), 0)
        .await
        .unwrap();
    file.sync_all().await.unwrap();
    compio::fs::File::open("/data")
        .await
        .unwrap()
        .sync_all()
        .await
        .unwrap();
}

#[test]
fn each_machine_has_its_own_disk() {
    let mut sim = sim(0);
    sim.block_on(async {
        let dc = machine::add_datacenter();
        let a = machine::add("a", dc);
        let b = machine::add("b", dc);
        let seen: Log<(String, Option<Vec<u8>>)> = Rc::default();

        let writer = process::spawn_on(a, "writer", || async {
            write_durably("/data/x", b"from a").await;
        });
        process::spawn_on(b, "other", || async {
            write_durably("/data/x", b"from b").await;
        });
        sleep(Duration::from_secs(1)).await;
        let read = |disk: compio_sim::fs::Disk| disk.snapshot().read("/data/x").map(<[u8]>::to_vec);
        assert_eq!(
            read(compio_sim::fs::Disk::from_machine(a)).as_deref(),
            Some(&b"from a"[..])
        );
        assert_eq!(
            read(compio_sim::fs::Disk::from_machine(b)).as_deref(),
            Some(&b"from b"[..])
        );
        // The code outside any process has a disk of its own.
        assert_eq!(read(compio_sim::fs::Disk::current()), None);

        // A restarted process finds its machine's files.
        let s = seen.clone();
        let reader = process::spawn_on(a, "reader", move || {
            let s = s.clone();
            async move {
                let data = compio::fs::read("/data/x").await.ok();
                let disk = compio_sim::fs::Disk::current();
                s.borrow_mut().push((format!("{disk:?}"), data));
            }
        });
        process::kill(writer);
        sleep(Duration::from_secs(1)).await;
        process::restart(reader);
        sleep(Duration::from_secs(1)).await;
        let seen = seen.take();
        assert_eq!(seen.len(), 2);
        assert!(
            seen.iter()
                .all(|(_, d)| d.as_deref() == Some(&b"from a"[..]))
        );
    })
    .unwrap();
}

#[test]
fn a_killed_process_closes_its_sockets_and_releases_its_locks() {
    for seed in 0..4 {
        let mut sim = sim(seed);
        sim.block_on(async {
            let host = machine::add("host", machine::add_datacenter());
            let server = process::spawn_on(host, "server", || async {
                compio_sim::fs::create_dir_all("/data").unwrap();
                let file = compio::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .open("/data/lock")
                    .await
                    .unwrap();
                assert!(file.try_lock().await.unwrap());
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let (conn, _) = listener.accept().await.unwrap();
                // Hold everything until killed.
                let _keep = (file, conn);
                std::future::pending::<()>().await;
            });
            let locked: Log<bool> = Rc::default();
            let l = locked.clone();
            let neighbour = process::spawn_on(host, "neighbour", move || {
                let l = l.clone();
                async move {
                    sleep(Duration::from_millis(100)).await;
                    let file = compio::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/data/lock")
                        .await
                        .unwrap();
                    let locked = file.try_lock().await.unwrap();
                    l.borrow_mut().push(locked);
                }
            });
            sleep(Duration::from_millis(100)).await;
            let mut client = TcpStream::connect("host:80").await.unwrap();
            sleep(Duration::from_secs(1)).await;
            assert_eq!(*locked.borrow(), [false], "the server holds the lock");

            process::kill(server);
            // The OS closed the connection: the client reads EOF.
            let (n, _) = client.read(Vec::with_capacity(8)).await.unwrap();
            assert_eq!(n, 0);
            // And released the lock.
            process::restart(neighbour);
            sleep(Duration::from_secs(1)).await;
            assert_eq!(*locked.borrow(), [false, true]);
        })
        .unwrap();
    }
}

#[test]
fn a_machine_power_loss_leaves_peers_half_open_and_keeps_synced_data() {
    for seed in 0..4 {
        let mut sim = sim(seed);
        sim.block_on(async {
            let host = machine::add("host", machine::add_datacenter());
            let boots: Log<Option<Vec<u8>>> = Rc::default();
            let b = boots.clone();
            let server = process::spawn_on(host, "server", move || {
                let b = b.clone();
                async move {
                    let state = compio::fs::read("/data/state").await.ok();
                    b.borrow_mut().push(state);
                    write_durably("/data/state", b"synced").await;
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (conn, _) = listener.accept().await.unwrap();
                    let _keep = conn;
                    std::future::pending::<()>().await;
                }
            });
            sleep(Duration::from_millis(100)).await;
            let mut client = TcpStream::connect("host:80").await.unwrap();
            sleep(Duration::from_secs(1)).await;

            machine::kill(host);
            assert!(!machine::is_up(host) && !process::is_alive(server));
            // No FIN or RST: the read waits until the client gives up.
            let read =
                compio::time::timeout(Duration::from_secs(30), client.read(Vec::with_capacity(8)))
                    .await;
            assert!(read.is_err(), "the peer is half-open");

            machine::reboot(host);
            assert!(process::is_alive(server));
            sleep(Duration::from_secs(1)).await;
            assert_eq!(*boots.borrow(), [None, Some(b"synced".to_vec())]);
        })
        .unwrap();
    }
}

/// A server with a listener per core; returns how many of `n` connections
/// each core accepted.
fn spread(seed: u64, n: usize) -> Vec<usize> {
    let mut sim = sim(seed);
    sim.block_on(async move {
        let accepted: Log<usize> = Rc::default();
        let a = accepted.clone();
        process::Builder::new("server").cores(3).spawn(move || {
            let a = a.clone();
            async move {
                for core in 0..3 {
                    let a = a.clone();
                    process::spawn_on_core(core, async move {
                        let socket = compio::net::TcpSocket::new_v4().await.unwrap();
                        socket.set_reuseport(true).unwrap();
                        socket.bind("0.0.0.0:80".parse().unwrap()).await.unwrap();
                        let listener = socket.listen(16).await.unwrap();
                        loop {
                            let (conn, _) = listener.accept().await.unwrap();
                            a.borrow_mut().push(compio_sim::core_index().unwrap());
                            drop(conn);
                        }
                    })
                    .detach();
                }
                // Without SO_REUSEPORT the port is taken.
                sleep(Duration::from_millis(1)).await;
                let err = TcpListener::bind("0.0.0.0:80").await.unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
            }
        });
        sleep(Duration::from_millis(100)).await;
        for _ in 0..n {
            TcpStream::connect("server:80").await.unwrap();
        }
        sleep(Duration::from_secs(1)).await;
        let mut per_core = vec![0; 3];
        for core in accepted.take() {
            per_core[core] += 1;
        }
        per_core
    })
    .unwrap()
}

#[test]
fn reuseport_spreads_connections_over_the_cores() {
    for seed in 0..4 {
        let per_core = spread(seed, 30);
        assert_eq!(per_core.iter().sum::<usize>(), 30);
        assert!(per_core.iter().all(|&n| n > 0), "seed {seed}: {per_core:?}");
        assert_eq!(per_core, spread(seed, 30), "seed {seed} replays");
    }
}
