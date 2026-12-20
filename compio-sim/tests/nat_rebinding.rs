//! NAT rebinding: a UDP flow's source address changes mid-connection, with
//! `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::net::UdpSocket;
use compio_sim::net::{self, Group, Rebinding};
use compio_sim::{Builder, machine, process};

/// The addresses a server saw datagrams from, in order.
type Seen = Rc<RefCell<Vec<SocketAddr>>>;

/// A server machine that records where each datagram came from and echoes
/// it back there. Returns its address and the log.
async fn echo_server() -> (SocketAddr, Seen) {
    let seen = Seen::default();
    (echo_server_logging(seen.clone()).await, seen)
}

/// [`echo_server`], logging to `log`.
async fn echo_server_logging(log: Seen) -> SocketAddr {
    let dc = machine::add_datacenter();
    let server = machine::add("server", dc);
    process::spawn_on(server, "echo", move || {
        let log = log.clone();
        async move {
            let socket = UdpSocket::bind("0.0.0.0:443").await.unwrap();
            loop {
                let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(64)).await;
                let (n, from) = res.unwrap();
                log.borrow_mut().push(from);
                socket.send_to(buf[..n].to_vec(), from).await.0.unwrap();
            }
        }
    });
    compio::time::sleep(Duration::from_millis(1)).await;
    SocketAddr::new(server.ip(), 443)
}

/// Sends `text` to `to` and waits for the echo.
async fn ping(socket: &UdpSocket, to: SocketAddr, text: &str) {
    socket
        .send_to(text.as_bytes().to_vec(), to)
        .await
        .0
        .unwrap();
    let BufResult(res, buf) = socket.recv_from(Vec::with_capacity(64)).await;
    let (n, from) = res.unwrap();
    assert_eq!((&buf[..n], from), (text.as_bytes(), to));
}

fn run(seed: u64, f: impl AsyncFnOnce()) {
    Builder::new()
        .seed(seed)
        .build()
        .unwrap()
        .block_on(async { f().await })
        .unwrap();
}

#[test]
fn a_port_rebinding_moves_the_flow_to_a_new_port() {
    run(1, async || {
        let (server, seen) = echo_server().await;
        let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        let local = client.local_addr().unwrap();
        ping(&client, server, "one").await;
        net::rebind_nat(Group::outside(), Rebinding::Port);
        ping(&client, server, "two").await;
        ping(&client, server, "three").await;

        let seen = seen.borrow().clone();
        assert_eq!(seen[0].port(), local.port());
        assert_eq!(seen[1].ip(), seen[0].ip(), "same address");
        assert_ne!(seen[1].port(), seen[0].port(), "new port");
        assert_eq!(seen[2], seen[1], "the new mapping stays");
        // The socket's own name does not change.
        assert_eq!(client.local_addr().unwrap(), local);
    });
}

#[test]
fn an_address_rebinding_moves_the_flow_to_a_new_address() {
    run(2, async || {
        let (server, seen) = echo_server().await;
        let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        ping(&client, server, "one").await;
        net::rebind_nat(Group::outside(), Rebinding::Address);
        ping(&client, server, "two").await;
        net::rebind_nat(Group::outside(), Rebinding::Address);
        ping(&client, server, "three").await;

        let seen = seen.borrow().clone();
        for from in &seen[1..] {
            let IpAddr::V4(ip) = from.ip() else {
                panic!("{from}")
            };
            // 100.64.0.0/10
            assert_eq!(ip.octets()[0], 100);
            assert_eq!(ip.octets()[1] & 0xc0, 64);
        }
        assert_ne!(seen[1].ip(), seen[2].ip());
    });
}

#[test]
fn datagrams_to_the_old_address_are_lost() {
    run(3, async || {
        let dc = machine::add_datacenter();
        let peer = machine::add("peer", dc);
        let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        let sent = Rc::new(RefCell::new(0));
        let count = sent.clone();
        // The peer learns the client's address from a first datagram, then
        // sends to it every 10 ms.
        process::spawn_on(peer, "peer", move || {
            let count = count.clone();
            async move {
                let socket = UdpSocket::bind("0.0.0.0:443").await.unwrap();
                let BufResult(res, _) = socket.recv_from(Vec::with_capacity(8)).await;
                let (_, from) = res.unwrap();
                loop {
                    socket.send_to(b"x".to_vec(), from).await.0.unwrap();
                    *count.borrow_mut() += 1;
                    compio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        });
        compio::time::sleep(Duration::from_millis(1)).await;
        client
            .send_to(b"hi".to_vec(), SocketAddr::new(peer.ip(), 443))
            .await
            .0
            .unwrap();
        let BufResult(res, _) = client.recv_from(Vec::with_capacity(8)).await;
        res.unwrap();
        net::rebind_nat(Group::outside(), Rebinding::Port);
        let before = *sent.borrow();
        let got = compio::time::timeout(
            Duration::from_millis(200),
            client.recv_from(Vec::with_capacity(8)),
        )
        .await;
        assert!(got.is_err(), "a datagram to the old mapping arrived");
        assert!(*sent.borrow() > before + 5, "the peer kept sending");
    });
}

#[test]
fn loopback_is_not_translated() {
    run(4, async || {
        let server = UdpSocket::bind("127.0.0.1:443").await.unwrap();
        let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        net::rebind_nat(Group::outside(), Rebinding::Address);
        let to = server.local_addr().unwrap();
        client.send_to(b"hi".to_vec(), to).await.0.unwrap();
        let BufResult(res, _) = server.recv_from(Vec::with_capacity(8)).await;
        let (_, from) = res.unwrap();
        assert_eq!(from.ip(), IpAddr::from([127, 0, 0, 1]));
        assert_eq!(from.port(), client.local_addr().unwrap().port());
    });
}

#[test]
fn a_rebinding_is_the_same_for_a_seed() {
    let ports = |seed| {
        let seen = Rc::new(RefCell::new(None));
        let out = seen.clone();
        run(seed, async move || {
            let (server, log) = echo_server().await;
            let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            net::rebind_nat(Group::outside(), Rebinding::Port);
            ping(&client, server, "one").await;
            *out.borrow_mut() = Some(log.borrow()[0]);
        });
        seen.borrow().unwrap()
    };
    assert_eq!(ports(5), ports(5));
}

/// Pings a server machine over UDP through the start phase, and logs the
/// address the server saw each ping come from.
struct Pinger(Seen);

impl compio_sim::workload::Workload for Pinger {
    fn name(&self) -> String {
        "Pinger".into()
    }

    async fn start(
        &mut self,
        _: &compio_sim::workload::WorkloadCx,
    ) -> compio_sim::workload::WorkloadResult {
        let server = echo_server_logging(self.0.clone()).await;
        let client = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        // Well inside the start phase, which may end it sooner.
        for i in 0..50 {
            let text = i.to_string();
            client
                .send_to(text.clone().into_bytes(), server)
                .await
                .0
                .unwrap();
            // The reply may come from the server's new address.
            let BufResult(res, buf) = client.recv_from(Vec::with_capacity(64)).await;
            let (n, _) = res.unwrap();
            assert_eq!(&buf[..n], text.as_bytes());
            compio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }
}

#[test]
fn the_fault_workload_moves_flows_that_keep_working() {
    use compio_sim::runner::Test;
    use compio_sim::workload::faults::{Faults, NatRebinding};
    use compio_sim::workload::{SpecTest, TestSpec};

    for seed in 0..8 {
        let seen = Seen::default();
        let log = seen.clone();
        let mut sim = Builder::new().seed(seed).build().unwrap();
        SpecTest(move || {
            TestSpec::new()
                .workload(Pinger(log.clone()))
                .faults(
                    Faults::none().fault(
                        NatRebinding::new()
                            .interval(Duration::from_millis(100), Duration::from_millis(300)),
                    ),
                )
                .duration(Duration::from_secs(5))
        })
        .run(&mut sim)
        .unwrap();
        let seen = seen.borrow();
        assert!(seen.len() > 10, "seed {seed}: {} pings", seen.len());
        let mut addresses = seen.clone();
        addresses.dedup();
        assert!(addresses.len() > 1, "seed {seed}: never rebound");
    }
}
