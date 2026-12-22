//! The readable network message log (`COMPIO_SIM_NET_LOG`), with
//! `--cfg compio_sim`. The log is read from the environment when a
//! simulation is built, so each case runs this binary again as a child.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::env;
use std::net::{Shutdown, SocketAddr};
use std::process::{Command, Output};
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use compio::time::sleep;
use compio_sim::net::{self, Group, TcpFailure};
use compio_sim::{Builder, machine, process};

/// Set in the child runs: what [`child`] does.
const CHILD: &str = "COMPIO_SIM_TEST_NET_LOG_CHILD";

/// The seed the failing child runs.
const FAILING_SEED: u64 = 7;

/// A TCP exchange with a machine named `echo`, a datagram a partition
/// drops, one a hold keeps until it is dropped, and a connect that a TCP
/// failure breaks.
async fn exchange() {
    let dc = machine::add_datacenter();
    let m = machine::add("echo", dc);
    process::spawn_on(m, "echo", || async {
        let udp = UdpSocket::bind("0.0.0.0:53").await.unwrap();
        compio::runtime::spawn(async move {
            loop {
                let BufResult(res, _) = udp.recv_from(Vec::with_capacity(64)).await;
                res.unwrap();
            }
        })
        .detach();
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            compio::runtime::spawn(async move {
                let BufResult(Ok(_), buf) = conn.read_to_end(Vec::new()).await else {
                    return;
                };
                let _ = conn.write_all(buf).await;
            })
            .detach();
        }
    });
    sleep(Duration::from_millis(1)).await;

    let mut conn = TcpStream::connect("echo:80").await.unwrap();
    conn.write_all(b"hello").await.unwrap();
    conn.shutdown().await.unwrap();
    let (_, reply) = conn.read_to_end(Vec::new()).await.unwrap();
    assert_eq!(reply, b"hello");

    let udp = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let to = SocketAddr::new(m.ip(), 53);
    udp.send_to(b"ping".to_vec(), to).await.unwrap();
    net::partition(Group::outside(), m);
    udp.send_to(b"cut".to_vec(), to).await.unwrap();
    net::heal_all();
    net::hold(Group::outside(), m);
    udp.send_to(b"held".to_vec(), to).await.unwrap();
    let held = net::in_flight(Group::outside(), m)
        .into_iter()
        .find(|f| f.held)
        .expect("the hold keeps the datagram");
    assert!(net::drop_held(held.id));
    net::release(Group::outside(), m);
    sleep(Duration::from_millis(100)).await;
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new().rate(1.0));
    assert!(TcpStream::connect("echo:80").await.is_err());
    net::heal_all();
}

/// A datagram to a multicast group with two members on machines `a` and
/// `b`, and one to a port of the group no socket is bound to.
async fn multicast() {
    let group = std::net::Ipv4Addr::new(239, 1, 2, 3);
    let dc = machine::add_datacenter();
    for name in ["a", "b"] {
        let m = machine::add(name, dc);
        process::spawn_on(m, "member", move || async move {
            let udp = UdpSocket::bind("0.0.0.0:5000").await.unwrap();
            socket2::SockRef::from(&udp)
                .join_multicast_v4(&group, &std::net::Ipv4Addr::UNSPECIFIED)
                .unwrap();
            let BufResult(res, _) = udp.recv_from(Vec::with_capacity(8)).await;
            res.unwrap();
        });
    }
    sleep(Duration::from_millis(1)).await;
    let udp = UdpSocket::bind("0.0.0.0:5000").await.unwrap();
    socket2::SockRef::from(&udp)
        .join_multicast_v4(&group, &std::net::Ipv4Addr::UNSPECIFIED)
        .unwrap();
    // Every member machine, the sender's too, gets a copy of what goes to
    // port 5001, and finds no socket bound there.
    udp.send_to(b"all".to_vec(), (group, 5000)).await.unwrap();
    udp.send_to(b"none".to_vec(), (group, 5001)).await.unwrap();
    sleep(Duration::from_millis(100)).await;
}

/// The log shows each copy of a multicast datagram, to each member's
/// machine, and the copies nobody takes.
#[test]
fn the_log_shows_each_multicast_copy() {
    let out = run_child(&[(CHILD, "multicast"), ("COMPIO_SIM_NET_LOG", "1")]);
    assert!(out.status.success(), "the child failed: {out:?}");
    let lines = log_lines(&out);
    let count = |needles: &[&str]| {
        lines
            .iter()
            .filter(|l| needles.iter().all(|n| l.contains(n)))
            .count()
    };
    for to in ["-> a ", "-> b "] {
        assert_eq!(
            count(&[" send ", "239.1.2.3:5000", to]),
            1,
            "{}",
            lines.join("\n")
        );
        assert_eq!(count(&[" deliver ", "239.1.2.3:5000", to]), 1);
    }
    assert_eq!(
        count(&["239.1.2.3:5001", "(no receiver)"]),
        3,
        "{}",
        lines.join("\n")
    );
}

/// A datagram to a closed port, and one to a socket connected to another
/// peer, on another machine.
async fn udp_drops() {
    let m = machine::add("udp", machine::add_datacenter());
    process::spawn_on(m, "connected", || async {
        let udp = UdpSocket::bind("0.0.0.0:7").await.unwrap();
        udp.connect("10.9.9.9:9").await.unwrap();
        std::future::pending::<()>().await;
    });
    sleep(Duration::from_millis(1)).await;
    let udp = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    udp.send_to(b"closed".to_vec(), (m.ip(), 9)).await.unwrap();
    udp.send_to(b"stranger".to_vec(), (m.ip(), 7))
        .await
        .unwrap();
    sleep(Duration::from_millis(100)).await;
}

/// The log names why a datagram is dropped on arrival: no socket on its
/// port, or a socket connected to another peer.
#[test]
fn the_log_shows_why_datagrams_are_dropped() {
    let out = run_child(&[(CHILD, "udp"), ("COMPIO_SIM_NET_LOG", "1")]);
    assert!(out.status.success(), "the child failed: {out:?}");
    let lines = log_lines(&out);
    let has = |needles: &[&str]| lines.iter().any(|l| needles.iter().all(|n| l.contains(n)));
    assert!(
        has(&["udp datagram 6 bytes", ":9", "(port unreachable)"]),
        "{}",
        lines.join("\n")
    );
    assert!(
        has(&["udp datagram 8 bytes", ":7", "(port unreachable)"])
            || has(&[
                "udp datagram 8 bytes",
                ":7",
                "(not from the connected peer)"
            ]),
        "{}",
        lines.join("\n")
    );
}

/// A connect that times out while a hold keeps its SYN, the hold released
/// while the socket is still open, and a datagram receive that ends when
/// its socket shuts down reading.
async fn late_answers() {
    let m = machine::add("late", machine::add_datacenter());
    process::spawn_on(m, "server", || async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        let _conn = listener.accept().await;
        std::future::pending::<()>().await;
    });
    sleep(Duration::from_millis(1)).await;
    net::hold(Group::outside(), m);
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    let dup = std::net::TcpStream::from(socket.try_clone().unwrap());
    let to = SocketAddr::new(m.ip(), 80);
    let err = TcpSocket::from_std_stream(dup)
        .unwrap()
        .connect(to)
        .await
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ETIMEDOUT));
    net::release(Group::outside(), m);
    sleep(Duration::from_millis(100)).await;

    let shut = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
    shut.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())
        .unwrap();
    let udp = UdpSocket::from_std(std::net::UdpSocket::from(shut.try_clone().unwrap())).unwrap();
    let wait = compio::runtime::spawn(async move {
        let BufResult(r, _) = udp.recv(Vec::with_capacity(8)).await;
        r
    });
    sleep(Duration::from_millis(1)).await;
    // Not connected, the call fails with `ENOTCONN`, as on Linux, but the
    // socket is shut down for reading all the same.
    let _ = shut.shutdown(Shutdown::Read);
    assert_eq!(wait.await.unwrap().unwrap(), 0);
    drop(socket);
}

/// A SYN-ACK that comes back for a connect attempt that is over is dropped
/// for that reason, and a datagram receive ended by a read shutdown is no
/// message: the log shows no receive for it.
#[test]
fn the_log_shows_late_answers_and_no_end_of_datagrams() {
    let out = run_child(&[(CHILD, "late"), ("COMPIO_SIM_NET_LOG", "1")]);
    assert!(out.status.success(), "the child failed: {out:?}");
    let lines = log_lines(&out);
    let has = |needles: &[&str]| lines.iter().any(|l| needles.iter().all(|n| l.contains(n)));
    assert!(
        has(&["drop", "tcp syn-ack", "(connect attempt over)"]),
        "{}",
        lines.join("\n")
    );
    assert!(
        !lines.iter().any(|l| l.contains(" receive ")),
        "{}",
        lines.join("\n")
    );
}
/// What a child run does, as [`CHILD`] says: print the digest of a run, or
/// run a test that fails after the exchange.
#[test]
fn child() {
    match env::var(CHILD).as_deref() {
        Ok("digest") => {
            let mut sim = Builder::new().seed(3).build().unwrap();
            sim.block_on(exchange()).unwrap();
            println!("digest {:x} {:?}", sim.trace().digest(), sim.elapsed());
        }
        Ok("udp") => {
            let mut sim = Builder::new().seed(3).build().unwrap();
            sim.block_on(udp_drops()).unwrap();
        }
        Ok("late") => {
            let mut sim = Builder::new()
                .seed(3)
                .connect_timeout(Some(Duration::from_secs(1)))
                .build()
                .unwrap();
            sim.block_on(late_answers()).unwrap();
        }
        Ok("multicast") => {
            let mut sim = Builder::new().seed(3).build().unwrap();
            sim.block_on(multicast()).unwrap();
        }
        Ok("fail") => compio_sim::runner::run("net_log_failing", || async {
            exchange().await;
            Err::<(), _>("the check after the exchange failed")
        }),
        _ => {}
    }
}

/// Runs [`child`] in a child process with the given variables set, and the
/// compio-sim variables of this run (seeds, the determinism check, the log)
/// unset.
fn run_child(vars: &[(&str, &str)]) -> Output {
    let exe = env::current_exe().expect("the test binary has a path");
    let mut cmd = Command::new(exe);
    cmd.args(["child", "--exact", "--nocapture", "--test-threads=1"]);
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().starts_with("COMPIO_SIM_") {
            cmd.env_remove(name);
        }
    }
    cmd.envs(vars.iter().copied());
    cmd.output().expect("the child runs")
}

/// The log lines of a child's stderr.
fn log_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| l.starts_with("compio-sim net "))
        .map(str::to_owned)
        .collect()
}

/// The virtual time of a log line, in nanoseconds.
fn time_of(line: &str) -> u128 {
    let stamp = line
        .split_whitespace()
        .nth(2)
        .and_then(|s| s.strip_suffix('s'))
        .expect("a log line has a time");
    let (secs, nanos) = stamp.split_once('.').expect("the time has a fraction");
    secs.parse::<u128>().unwrap() * 1_000_000_000 + nanos.parse::<u128>().unwrap()
}

/// Replaying a failing seed with the log on prints its message history, in
/// virtual-time order, before the failure.
#[test]
fn a_replayed_failing_seed_shows_its_message_history() {
    let seed = FAILING_SEED.to_string();
    let out = run_child(&[
        (CHILD, "fail"),
        ("COMPIO_SIM_SEED", &seed),
        ("COMPIO_SIM_NET_LOG", "1"),
    ]);
    assert!(!out.status.success(), "the failing child passed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("failed with seed {FAILING_SEED}")),
        "{stderr}"
    );
    let lines = log_lines(&out);
    let has = |needle: &str| lines.iter().any(|l| l.contains(needle));
    for needle in [
        " send      ",
        " deliver   ",
        " receive   ",
        "tcp syn 0 bytes, outside ",
        "tcp data 5 bytes",
        "-> echo ",
        "udp datagram 3 bytes",
        "(partition)",
        "(hold)",
        "(dropped while held)",
        "drop      #- tcp syn 0 bytes, outside ",
        "(tcp failure)",
    ] {
        assert!(
            has(needle),
            "no `{needle}` in the log:\n{}",
            lines.join("\n")
        );
    }
    let times: Vec<u128> = lines.iter().map(|l| time_of(l)).collect();
    assert!(
        times.windows(2).all(|w| w[0] <= w[1]),
        "the log is out of order:\n{}",
        lines.join("\n")
    );
    // The history comes before the failure.
    let last = stderr.rfind("compio-sim net ").unwrap();
    assert!(last < stderr.find("failed with seed").unwrap(), "{stderr}");
}

/// The log changes nothing: the same seed gives the same trace with it on
/// and off, and only the run with it on prints it.
#[test]
fn the_log_does_not_change_the_run() {
    let on = run_child(&[(CHILD, "digest"), ("COMPIO_SIM_NET_LOG", "1")]);
    let off = run_child(&[(CHILD, "digest")]);
    let digest = |out: &Output| {
        assert!(out.status.success(), "the child failed: {out:?}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            // After libtest's `test child ... `, on the same line.
            .find_map(|l| l.find("digest ").map(|at| l[at..].to_owned()))
            .expect("the child prints its digest")
    };
    assert_eq!(digest(&on), digest(&off), "the log changed the run");
    assert!(log_lines(&on).len() > 10, "{on:?}");
    assert!(log_lines(&off).is_empty(), "{off:?}");
}
