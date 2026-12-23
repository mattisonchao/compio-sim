//! A seed that races a connect against a timeout replays the same on every
//! thread, whatever ran before it in the process, with `--cfg compio_sim`:
//! `timeout` polls its future before its deadline, so when both are ready
//! in the same poll the result wins every time. With `select!` the order
//! came from a counter shared by the threads of the process, not the seed.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::time::Duration;

use compio::net::{TcpListener, TcpStream};
use compio::time::{sleep, timeout};
use compio_sim::rand::below;
use compio_sim::{Builder, machine, on_fresh_thread, process};

/// The trace digest of `seed`: a client connects 30 times, each under a
/// timeout of up to 14 ms (often 0), to a server that accepts.
fn digest(seed: u64) -> u64 {
    on_fresh_thread(move || {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        sim.block_on(async {
            let dc = machine::add_datacenter();
            let (server, client) = (machine::add("m0", dc), machine::add("m1", dc));
            process::spawn_on(server, "server", || async {
                let listener = TcpListener::bind("0.0.0.0:100").await.unwrap();
                loop {
                    let _ = listener.accept().await;
                }
            });
            process::spawn_on(client, "client", || async {
                for _ in 0..30 {
                    let wait = Duration::from_millis(below(15));
                    let _ = timeout(wait, TcpStream::connect("m0:100")).await;
                }
            });
            sleep(Duration::from_secs(2)).await;
        })
        .unwrap();
        sim.trace().digest()
    })
}

#[test]
fn a_timed_out_connect_replays_on_every_thread() {
    for seed in 0..32 {
        let first = digest(seed);
        for run in 1..4 {
            assert_eq!(digest(seed), first, "seed {seed}, run {run} of it differs");
        }
    }
}
