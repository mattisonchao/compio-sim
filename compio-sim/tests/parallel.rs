//! Simulations on several threads of one process at once, while another
//! thread starts child processes, as a test binary's other tests may.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::os::unix::process::CommandExt;
use std::panic::resume_unwind;
use std::process::{Command, Stdio};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteExt};
use compio::net::{TcpListener, TcpStream};
use compio::time::sleep;
use compio_sim::runner;

const SIMULATIONS: u64 = 8;
const SEEDS: u64 = 4;
const CONNECTIONS: usize = 16;

/// Clients connect, send a byte and hang up at random times; the server reads
/// each connection to its end. Every close reaches the world at a point the
/// trace shows.
async fn connections_come_and_go() {
    let listener = TcpListener::bind("10.0.0.2:80").await.unwrap();
    let server = compio::runtime::spawn(async move {
        let mut readers = Vec::new();
        for _ in 0..CONNECTIONS {
            let (mut stream, _) = listener.accept().await.unwrap();
            readers.push(compio::runtime::spawn(async move {
                let BufResult(res, buf) = stream.read_to_end(Vec::new()).await;
                res.unwrap();
                assert_eq!(buf, b"x");
            }));
        }
        for reader in readers {
            reader.await.unwrap();
        }
    });
    let clients: Vec<_> = (0..CONNECTIONS)
        .map(|_| {
            compio::runtime::spawn(async {
                sleep(Duration::from_micros(compio_sim::rand::below(2_000))).await;
                let mut stream = TcpStream::connect("10.0.0.2:80").await.unwrap();
                stream.write_all(b"x").await.unwrap();
                sleep(Duration::from_micros(compio_sim::rand::below(2_000))).await;
                drop(stream);
            })
        })
        .collect();
    for client in clients {
        client.await.unwrap();
    }
    server.await.unwrap();
}

/// Starts child processes until `stop`, opening `started` after the first.
/// Each child is held for a moment between fork and exec, when it has a copy
/// of every fd of this process.
#[allow(unsafe_code)]
fn start_children(started: &Barrier, stop: &AtomicBool) {
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        let mut child = Command::new("true");
        child.stdin(Stdio::null()).stdout(Stdio::null());
        // SAFETY: the forked child only sleeps before it execs.
        unsafe {
            child.pre_exec(|| {
                libc::usleep(2_000);
                Ok(())
            });
        }
        assert!(child.status().unwrap().success());
        if std::mem::take(&mut first) {
            started.wait();
        }
    }
}

#[test]
fn simulations_on_parallel_threads_replay() {
    let started = Barrier::new(SIMULATIONS as usize + 1);
    let stop = AtomicBool::new(false);
    let results: Vec<_> = thread::scope(|scope| {
        scope.spawn(|| start_children(&started, &stop));
        let simulations: Vec<_> = (0..SIMULATIONS)
            .map(|i| {
                let started = &started;
                scope.spawn(move || {
                    started.wait();
                    runner::Config::default()
                        .seeds(i * SEEDS..(i + 1) * SEEDS)
                        .check_determinism(true)
                        .run("connections_come_and_go", connections_come_and_go);
                })
            })
            .collect();
        let results = simulations.into_iter().map(|s| s.join()).collect();
        stop.store(true, Ordering::Relaxed);
        results
    });
    for result in results {
        if let Err(panic) = result {
            resume_unwind(panic);
        }
    }
}
