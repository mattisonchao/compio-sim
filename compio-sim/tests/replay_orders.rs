//! Each seed of a workload that mixes most of what compio-sim simulates
//! (machines, processes killed and restarted, rebooted machines, UDP loss,
//! TCP, disks with faults, blocking closures, timeouts, std clocks, hash
//! maps, the OS random source, `rand`, `fastrand`, `buggify!` and process-
//! and core-local state) replays the same whatever ran before it in the
//! process: run in order, in reverse and all at once, every seed gives the
//! same trace. A run of one seed must not depend on another's, as a seed
//! replayed alone must run as it did in a sweep. With `--cfg compio_sim`.
//!
//! The runner's determinism check runs a seed twice in a row, so it misses
//! state that the process keeps from one run to the next but that a seed's
//! two runs share: `compio::time::timeout` used to pick between its future
//! and its deadline with a generator that each thread seeds from a counter
//! the whole process shares (compio-sim#231).
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadAtExt, AsyncWriteAtExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream, UdpSocket};
use compio::time::{sleep, timeout};
use compio_sim::fs::{Disk, DiskFaults};
use compio_sim::rand::below;
use compio_sim::{Builder, buggify, core_local, machine, on_fresh_thread, process, process_local};

/// Seeds per order. With the old `timeout`, about one in six split between
/// orders; the whole test takes under a second in the `sim` profile.
const SEEDS: u64 = 64;

process_local! {
    static PER_PROCESS: AtomicU64 = AtomicU64::new(0);
}
core_local! {
    static PER_CORE: Cell<u64> = Cell::new(0);
}

/// A few milliseconds, drawn from every source that must follow the seed.
#[allow(
    clippy::disallowed_methods,
    reason = "reads the std clocks inside a simulation, where they are virtual"
)]
fn mix() -> u64 {
    let map: HashMap<u64, u64> = (0..8).map(|i| (i, i)).collect();
    let order = map
        .keys()
        .fold(0u64, |a, k| a.wrapping_mul(31).wrapping_add(*k));
    let mut entropy = [0; 8];
    getrandom::fill(&mut entropy).unwrap();
    let instant = std::time::Instant::now().elapsed().as_nanos() as u64;
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let process = PER_PROCESS.with(|c| c.fetch_add(1, Ordering::Relaxed));
    let core = PER_CORE.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    let parts = [
        order,
        u64::from_le_bytes(entropy),
        instant,
        wall,
        process,
        core,
        u64::from(buggify!()),
        rand::random::<u64>(),
        fastrand::u64(..),
    ];
    parts.into_iter().fold(0, |a, p| a ^ p) % 7
}

/// An echo server over UDP and TCP, writing and syncing a file meanwhile.
async fn server() {
    // `fastrand` seeds each thread from the clock and the thread's id, which
    // no seed decides: seed it from the simulation (see the determinism
    // skill).
    fastrand::seed(compio_sim::rand::u64());
    compio::runtime::spawn(async {
        let udp = UdpSocket::bind("0.0.0.0:53").await.unwrap();
        loop {
            let BufResult(r, buf) = udp.recv_from(Vec::with_capacity(16)).await;
            if let Ok((_, from)) = r {
                let _ = udp.send_to(buf, from).await;
            }
        }
    })
    .detach();
    compio::runtime::spawn(async {
        let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
        loop {
            if let Ok((mut conn, _)) = listener.accept().await {
                compio::runtime::spawn(async move {
                    let BufResult(r, buf) = conn.read(Vec::with_capacity(16)).await;
                    if r.is_ok() {
                        let _ = conn.write_all(buf).await;
                    }
                })
                .detach();
            }
        }
    })
    .detach();
    Disk::current().create_dir_all("/d").unwrap();
    let mut file = compio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open("/d/f")
        .await
        .unwrap();
    for i in 0..20u64 {
        compio::runtime::spawn_blocking(move || i * 3)
            .await
            .unwrap();
        let _ = file.write_all_at(vec![i as u8; 100], i * 100).await;
        let _ = file.sync_data().await;
        let _ = file.read_to_end_at(Vec::new(), 0).await;
        sleep(Duration::from_millis(mix() + below(5))).await;
    }
    std::future::pending::<()>().await;
}

/// Two servers and a client that asks both with short timeouts, while the
/// servers are killed, restarted and rebooted.
async fn workload() {
    let dc = machine::add_datacenter();
    let machines: Vec<_> = (0..2).map(|i| machine::add(format!("m{i}"), dc)).collect();
    for &m in &machines {
        Disk::from_machine(m).set_faults(
            DiskFaults::new()
                .fsync_failure(0.2)
                .slow(0.3, Duration::from_millis(5)),
        );
    }
    let servers: Vec<_> = machines
        .iter()
        .map(|&m| process::spawn_on(m, "srv", server))
        .collect();
    process::spawn_on(machine::add("c", dc), "cli", || async {
        fastrand::seed(compio_sim::rand::u64());
        let udp = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        for i in 0..30u64 {
            let to = format!("m{}", i % 2);
            let _ = udp.send_to(b"q".to_vec(), format!("{to}:53")).await;
            let wait = Duration::from_millis(below(10));
            let _ = timeout(wait, udp.recv_from(Vec::with_capacity(8))).await;
            let wait = Duration::from_millis(below(15));
            if let Ok(Ok(mut conn)) = timeout(wait, TcpStream::connect(format!("{to}:80"))).await {
                let _ = conn.write_all(b"hi".to_vec()).await;
                let wait = Duration::from_millis(below(10));
                let _ = timeout(wait, conn.read(Vec::with_capacity(8))).await;
            }
            sleep(Duration::from_millis(mix())).await;
        }
    });
    for _ in 0..6 {
        sleep(Duration::from_millis(below(60))).await;
        let i = below(2) as usize;
        match below(3) {
            0 => process::kill(servers[i]),
            1 => process::restart(servers[i]),
            _ => machine::reboot(machines[i]),
        }
    }
    sleep(Duration::from_secs(3)).await;
}

/// The digest of `seed`'s trace, run on a thread of its own as the runner
/// runs each seed.
fn digest(seed: u64) -> u64 {
    on_fresh_thread(move || {
        let mut sim = Builder::new().seed(seed).udp_loss(0.2).build().unwrap();
        sim.block_on(workload()).unwrap();
        sim.trace().digest()
    })
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "runs the seeds at once, each on a real thread of its own"
)]
fn seeds_replay_in_any_order() {
    let in_order: Vec<u64> = (0..SEEDS).map(digest).collect();
    let mut reversed: Vec<u64> = (0..SEEDS).rev().map(digest).collect();
    reversed.reverse();
    let at_once: Vec<u64> = (0..SEEDS)
        .map(|seed| std::thread::spawn(move || digest(seed)))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    let split: Vec<u64> = (0..SEEDS)
        .filter(|&s| {
            let s = s as usize;
            in_order[s] != reversed[s] || in_order[s] != at_once[s]
        })
        .collect();
    assert!(
        split.is_empty(),
        "seeds whose trace depends on the order they ran in: {split:?}"
    );
}
