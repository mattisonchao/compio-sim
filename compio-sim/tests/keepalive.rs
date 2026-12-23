//! TCP keep-alive and socket options set through `socket2`, with
//! `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::io;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncWrite};
use compio::net::{TcpListener, TcpStream};
use compio::time::timeout;
use compio_sim::machine::Machine;
use compio_sim::net::{self, Group};
use compio_sim::{Builder, Sim, machine, process, time};
use socket2::{SockRef, TcpKeepalive};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

const IDLE: Duration = Duration::from_secs(10);
const INTERVAL: Duration = Duration::from_secs(2);
const RETRIES: u32 = 3;

/// A machine named `quiet` that accepts TCP connections on port 80 and
/// keeps them open without a word.
async fn quiet_machine() -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add("quiet", dc);
    process::spawn_on(m, "quiet", || async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        let mut held = Vec::new();
        loop {
            held.push(listener.accept().await.unwrap().0);
        }
    });
    compio::time::sleep(Duration::from_millis(1)).await;
    m
}

/// A connection to `quiet` with keep-alive on, and when its peer was last
/// heard from at the latest.
async fn connect_with_keepalive() -> (TcpStream, Duration) {
    let conn = TcpStream::connect("quiet:80").await.unwrap();
    let heard = time::elapsed();
    let keepalive = TcpKeepalive::new()
        .with_time(IDLE)
        .with_interval(INTERVAL)
        .with_retries(RETRIES);
    SockRef::from(&conn).set_tcp_keepalive(&keepalive).unwrap();
    (conn, heard)
}

async fn read(conn: &mut TcpStream) -> io::Result<usize> {
    let BufResult(res, _) = conn.read(Vec::with_capacity(16)).await;
    res
}

#[test]
fn socket2_options_reach_the_world() {
    sim(0)
        .block_on(async {
            quiet_machine().await;
            let (conn, _) = connect_with_keepalive().await;
            let sock = SockRef::from(&conn);
            assert!(sock.keepalive().unwrap());
            assert_eq!(sock.tcp_keepalive_time().unwrap(), IDLE);
            assert_eq!(sock.tcp_keepalive_interval().unwrap(), INTERVAL);
            assert_eq!(sock.tcp_keepalive_retries().unwrap(), RETRIES);

            assert!(!conn.nodelay().unwrap());
            sock.set_tcp_nodelay(true).unwrap();
            assert!(conn.nodelay().unwrap());
            assert!(sock.tcp_nodelay().unwrap());

            // Linux's limits.
            let err = sock
                .set_tcp_keepalive(&TcpKeepalive::new().with_retries(0))
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        })
        .unwrap();
}

#[test]
fn keepalive_defaults_are_linux_defaults() {
    sim(0)
        .block_on(async {
            quiet_machine().await;
            let conn = TcpStream::connect("quiet:80").await.unwrap();
            let sock = SockRef::from(&conn);
            assert!(!sock.keepalive().unwrap());
            assert_eq!(
                sock.tcp_keepalive_time().unwrap(),
                Duration::from_secs(7200)
            );
            assert_eq!(
                sock.tcp_keepalive_interval().unwrap(),
                Duration::from_secs(75)
            );
            assert_eq!(sock.tcp_keepalive_retries().unwrap(), 9);
        })
        .unwrap();
}

/// The connection fails with `TimedOut` once the peer has been silent for
/// the idle time and every probe went unanswered.
async fn detected_after_idle_and_probes(cut: impl FnOnce(Machine)) {
    let m = quiet_machine().await;
    let (mut conn, heard) = connect_with_keepalive().await;
    cut(m);
    let err = read(&mut conn).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    let deadline = heard + IDLE + INTERVAL * RETRIES;
    let at = time::elapsed();
    assert!(
        at <= deadline && deadline - at < Duration::from_millis(10),
        "detected at {at:?}, expected just before {deadline:?}"
    );
    // The connection is gone for writes too.
    let BufResult(res, _) = conn.write(b"x".to_vec()).await;
    assert_eq!(res.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(read(&mut conn).await.unwrap(), 0);
}

#[test]
fn keepalive_detects_a_partitioned_peer() {
    for seed in 0..4 {
        sim(seed)
            .block_on(detected_after_idle_and_probes(|m| {
                net::partition(Group::outside(), m);
            }))
            .unwrap();
    }
}

#[test]
fn keepalive_detects_a_powered_off_peer() {
    for seed in 0..4 {
        sim(seed)
            .block_on(detected_after_idle_and_probes(machine::kill))
            .unwrap();
    }
}

#[test]
fn keepalive_probes_reset_a_rebooted_peer() {
    sim(0)
        .block_on(async {
            let m = quiet_machine().await;
            let (mut conn, heard) = connect_with_keepalive().await;
            machine::kill(m);
            machine::reboot(m);
            // The rebooted machine knows nothing of the connection and
            // answers the first probe with a reset.
            let err = read(&mut conn).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
            assert!(time::elapsed() <= heard + IDLE + Duration::from_millis(10));
        })
        .unwrap();
}

#[test]
fn keepalive_leaves_a_healthy_idle_connection_alone() {
    sim(0)
        .block_on(async {
            quiet_machine().await;
            let (mut conn, _) = connect_with_keepalive().await;
            let waited = timeout(Duration::from_secs(600), read(&mut conn)).await;
            assert!(waited.is_err(), "the read ended: {waited:?}");
        })
        .unwrap();
}

#[test]
fn without_keepalive_a_partitioned_idle_connection_waits() {
    sim(0)
        .block_on(async {
            let m = quiet_machine().await;
            let mut conn = TcpStream::connect("quiet:80").await.unwrap();
            net::partition(Group::outside(), m);
            let waited = timeout(Duration::from_secs(600), read(&mut conn)).await;
            assert!(waited.is_err(), "the read ended: {waited:?}");
        })
        .unwrap();
}

/// A machine named `closer` whose server sends its FIN on each connection
/// (shuts down writing) and keeps it open.
async fn closer_machine() -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add("closer", dc);
    process::spawn_on(m, "closer", || async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        let mut held = Vec::new();
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            conn.shutdown().await.unwrap();
            held.push(conn);
        }
    });
    compio::time::sleep(Duration::from_millis(1)).await;
    m
}

/// Keep-alive probes in CLOSE_WAIT too, as Linux's `tcp_keepalive_timer`
/// does: a peer that sent its FIN and then went silent is given up on with
/// `ETIMEDOUT` (`tcp_write_err`), which `SO_ERROR` or the next write
/// reports once. A read sees the FIN, before or after. Pinned on Linux
/// 6.18, with the peer's packets dropped in a network namespace.
#[test]
fn keepalive_gives_up_on_a_peer_silent_after_its_fin() {
    for write_first in [false, true] {
        sim(0)
            .block_on(async move {
                let m = closer_machine().await;
                let conn = TcpStream::connect("closer:80").await.unwrap();
                let keepalive = TcpKeepalive::new()
                    .with_time(IDLE)
                    .with_interval(INTERVAL)
                    .with_retries(RETRIES);
                SockRef::from(&conn).set_tcp_keepalive(&keepalive).unwrap();
                let mut conn = conn;
                assert_eq!(read(&mut conn).await.unwrap(), 0);
                net::partition(Group::outside(), m);
                compio::time::sleep(IDLE + INTERVAL * (RETRIES + 1)).await;
                let errno = |e: io::Error| e.raw_os_error();
                if write_first {
                    let BufResult(res, _) = conn.write(b"x".to_vec()).await;
                    assert_eq!(res.map_err(errno), Err(Some(libc::ETIMEDOUT)));
                    let BufResult(res, _) = conn.write(b"x".to_vec()).await;
                    assert_eq!(res.map_err(errno), Err(Some(libc::EPIPE)));
                } else {
                    let sock = SockRef::from(&conn);
                    let err = sock.take_error().unwrap().map(errno);
                    assert_eq!(err, Some(Some(libc::ETIMEDOUT)));
                    assert!(sock.take_error().unwrap().is_none());
                }
                assert_eq!(read(&mut conn).await.unwrap(), 0);
                let BufResult(res, _) = conn.write(b"x".to_vec()).await;
                assert_eq!(res.map_err(errno), Err(Some(libc::EPIPE)));
            })
            .unwrap();
    }
}

/// A connection keep-alive gave up on, during a partition, then closed: on
/// Linux it is closed already and sends nothing, so once the partition
/// heals the peer does not read the end of the stream.
#[test]
fn a_connection_keepalive_gave_up_on_sends_no_fin_when_closed() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("peer", dc);
            let got = std::rc::Rc::new(std::cell::Cell::new(None));
            let r = got.clone();
            process::spawn_on(m, "peer", move || {
                let r = r.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    let res = timeout(Duration::from_secs(120), read(&mut conn)).await;
                    r.set(Some(res.map(|r| r.map_err(|e| e.kind()))));
                }
            });
            compio::time::sleep(Duration::from_millis(1)).await;
            let conn = TcpStream::connect("peer:80").await.unwrap();
            let keepalive = TcpKeepalive::new()
                .with_time(IDLE)
                .with_interval(INTERVAL)
                .with_retries(RETRIES);
            SockRef::from(&conn).set_tcp_keepalive(&keepalive).unwrap();
            net::partition(Group::outside(), m);
            // Past the idle time and every probe: keep-alive gives up.
            compio::time::sleep(IDLE + INTERVAL * (RETRIES + 2)).await;
            drop(conn);
            compio::time::sleep(Duration::from_millis(10)).await;
            net::heal_all();
            compio::time::sleep(Duration::from_secs(5)).await;
            assert_ne!(
                got.get(),
                Some(Ok(Ok(0))),
                "the peer read a FIN from a dead connection"
            );
        })
        .unwrap();
}

/// Keep-alive gives up during a partition that holds the peer's FIN: when
/// the partition heals the FIN reaches a socket Linux closed already, and
/// the read reports ETIMEDOUT, not the end of the stream.
#[test]
fn a_fin_held_past_a_keepalive_timeout_is_dropped() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("peer", dc);
            process::spawn_on(m, "peer", || async {
                let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                let (conn, _) = listener.accept().await.unwrap();
                // Closes during the partition: its FIN is held.
                compio::time::sleep(Duration::from_secs(1)).await;
                drop(conn);
                std::future::pending::<()>().await;
            });
            compio::time::sleep(Duration::from_millis(1)).await;
            let mut conn = TcpStream::connect("peer:80").await.unwrap();
            let keepalive = TcpKeepalive::new()
                .with_time(IDLE)
                .with_interval(INTERVAL)
                .with_retries(RETRIES);
            SockRef::from(&conn).set_tcp_keepalive(&keepalive).unwrap();
            net::partition(Group::outside(), m);
            compio::time::sleep(IDLE + INTERVAL * (RETRIES + 2)).await;
            net::heal_all();
            compio::time::sleep(Duration::from_secs(1)).await;
            let r = read(&mut conn).await;
            assert_eq!(
                r.map_err(|e| e.raw_os_error()),
                Err(Some(libc::ETIMEDOUT)),
                "keep-alive's error, not the end"
            );
        })
        .unwrap();
}

/// Keep-alive gives up on the client during a partition; the server never
/// heard of it. Once the partition heals, the server's data reaches a
/// socket Linux has closed, which answers it with an RST: the server's
/// connection fails instead of waiting forever.
#[test]
fn data_to_a_connection_keepalive_gave_up_on_is_answered_with_a_reset() {
    sim(0)
        .block_on(async {
            let dc = machine::add_datacenter();
            let m = machine::add("peer", dc);
            let got = std::rc::Rc::new(std::cell::Cell::new(None));
            let r = got.clone();
            process::spawn_on(m, "peer", move || {
                let r = r.clone();
                async move {
                    let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
                    let (mut conn, _) = listener.accept().await.unwrap();
                    // Past the client's keep-alive and the heal.
                    compio::time::sleep(IDLE + INTERVAL * (RETRIES + 4)).await;
                    let _ = conn.write(b"late".to_vec()).await;
                    let res = timeout(Duration::from_secs(5), read(&mut conn)).await;
                    r.set(Some(res.map(|r| r.map_err(|e| e.kind()))));
                }
            });
            compio::time::sleep(Duration::from_millis(1)).await;
            let conn = TcpStream::connect("peer:80").await.unwrap();
            let keepalive = TcpKeepalive::new()
                .with_time(IDLE)
                .with_interval(INTERVAL)
                .with_retries(RETRIES);
            SockRef::from(&conn).set_tcp_keepalive(&keepalive).unwrap();
            net::partition(Group::outside(), m);
            compio::time::sleep(IDLE + INTERVAL * (RETRIES + 2)).await;
            net::heal_all();
            compio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(
                got.get(),
                Some(Ok(Err(io::ErrorKind::ConnectionReset))),
                "the server's read fails with the reset"
            );
            drop(conn);
        })
        .unwrap();
}

/// As Linux's `tcp_keepalive_timer`, keep-alive does not probe while data
/// sent waits for its ACK: a partition longer than idle + interval × count
/// holds the data, and the connection lives on once it heals. With nothing
/// unacked, keep-alive gives up on the next partition as before.
#[test]
fn keepalive_waits_while_sent_data_waits_for_its_ack() {
    for seed in 0..4 {
        sim(seed)
            .block_on(async {
                let m = quiet_machine().await;
                let (mut conn, _) = connect_with_keepalive().await;
                net::partition(Group::outside(), m);
                let BufResult(res, _) = conn.write(b"held".to_vec()).await;
                assert_eq!(res.unwrap(), 4);
                let waited = timeout(IDLE * 6, read(&mut conn)).await;
                assert!(waited.is_err(), "the read ended: {waited:?}");
                net::heal(Group::outside(), m);
                let BufResult(res, _) = conn.write(b"after".to_vec()).await;
                assert_eq!(res.unwrap(), 5);
                // Everything is acked now: keep-alive watches the link again.
                compio::time::sleep(Duration::from_secs(1)).await;
                net::partition(Group::outside(), m);
                let err = read(&mut conn).await.unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            })
            .unwrap();
    }
}
