//! Stopping one core of a running process while its other cores keep going.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use compio::runtime::JoinError;
use compio::time::sleep;
use compio_sim::process::{self, Process, SpawnError};
use compio_sim::{Builder, Event, Sim, Trace, runner};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// Ticks per core of a process.
type Ticks = Rc<RefCell<Vec<u32>>>;

/// A process with `cores` cores, each ticking every 10 ms.
fn ticking(cores: usize) -> (Process, Ticks) {
    let ticks: Ticks = Rc::new(RefCell::new(vec![0; cores]));
    let t = ticks.clone();
    let p = process::Builder::new("ticker").cores(cores).spawn(move || {
        let t = t.clone();
        async move {
            for core in 0..cores {
                let t = t.clone();
                process::spawn_on_core(core, async move {
                    loop {
                        sleep(Duration::from_millis(10)).await;
                        t.borrow_mut()[core] += 1;
                    }
                })
                .detach();
            }
        }
    });
    (p, ticks)
}

#[test]
fn a_stopped_core_drops_its_tasks_while_the_others_run() {
    runner::run("a_stopped_core_drops_its_tasks", || async {
        let (p, ticks) = ticking(4);
        sleep(Duration::from_millis(105)).await;
        p.stop_core(2);
        assert!(p.is_core_stopped(2));
        assert!(!p.is_core_stopped(1));
        assert!(process::is_alive(p), "the process keeps running");
        let before = ticks.borrow().clone();
        sleep(Duration::from_millis(100)).await;
        let after = ticks.borrow().clone();
        assert_eq!(after[2], before[2], "core 2 runs nothing");
        for core in [0, 1, 3] {
            assert!(after[core] > before[core], "core {core} keeps running");
        }
    });
}

#[test]
fn awaiting_a_task_of_a_stopped_core_reports_it_cancelled() {
    runner::run("awaiting_a_task_of_a_stopped_core", || async {
        let outcome = Rc::new(RefCell::new(None));
        let o = outcome.clone();
        let p = process::Builder::new("p").cores(2).spawn(move || {
            let o = o.clone();
            async move {
                let task = process::spawn_on_core(1, async {
                    sleep(Duration::from_secs(3600)).await;
                });
                *o.borrow_mut() = Some(task.await);
            }
        });
        sleep(Duration::from_millis(10)).await;
        p.stop_core(1);
        sleep(Duration::from_millis(10)).await;
        let outcome = outcome.borrow_mut().take().expect("core 0 saw the end");
        assert!(matches!(outcome, Err(JoinError::Cancelled)), "{outcome:?}");
    });
}

#[test]
fn spawning_on_a_stopped_core_fails_until_it_starts_again() {
    runner::run("spawning_on_a_stopped_core_fails", || async {
        let log = Rc::new(RefCell::new(Vec::new()));
        let l = log.clone();
        let p = process::Builder::new("p").cores(3).spawn(move || {
            let l = l.clone();
            async move {
                for _ in 0..3 {
                    sleep(Duration::from_millis(100)).await;
                    let l2 = l.clone();
                    let spawned = process::try_spawn_on_core(2, async move {
                        l2.borrow_mut().push(Ok(compio_sim::core_index()));
                    });
                    match spawned {
                        Ok(task) => task.await.unwrap(),
                        Err(e) => l.borrow_mut().push(Err(e)),
                    }
                }
                let missing = process::try_spawn_on_core(3, async {}).map(drop);
                l.borrow_mut().push(missing.map(|()| None));
            }
        });
        sleep(Duration::from_millis(150)).await;
        p.stop_core(2);
        p.stop_core(2);
        sleep(Duration::from_millis(100)).await;
        p.start_core(2);
        assert!(!p.is_core_stopped(2));
        sleep(Duration::from_millis(200)).await;
        assert_eq!(
            *log.borrow(),
            [
                Ok(Some(2)),
                Err(SpawnError::Stopped { core: 2 }),
                Ok(Some(2)),
                Err(SpawnError::NoSuchCore { core: 3, cores: 3 }),
            ]
        );
    });
}

#[test]
fn a_restart_boots_every_core() {
    runner::run("a_restart_boots_every_core", || async {
        let (p, ticks) = ticking(2);
        sleep(Duration::from_millis(15)).await;
        p.stop_core(1);
        process::restart(p);
        assert!(!p.is_core_stopped(1));
        let before = ticks.borrow()[1];
        sleep(Duration::from_millis(50)).await;
        assert!(ticks.borrow()[1] > before, "core 1 runs again");
    });
}

#[test]
fn a_down_process_ignores_stop_and_start() {
    runner::run("a_down_process_ignores_stop_and_start", || async {
        let (p, _) = ticking(2);
        process::kill(p);
        p.stop_core(1);
        assert!(!p.is_core_stopped(1));
        p.start_core(1);
    });
}

#[test]
#[should_panic(expected = "has 2 cores, so no core 2")]
fn stopping_a_core_the_process_lacks_panics() {
    sim(0)
        .block_on(async {
            let (p, _) = ticking(2);
            p.stop_core(2);
        })
        .unwrap();
}

/// Runs seed `seed` of a process that loses core 1, and returns the trace.
fn stop_run(seed: u64) -> Trace {
    let mut sim = sim(seed);
    sim.block_on(async {
        let (p, _) = ticking(3);
        sleep(Duration::from_millis(30)).await;
        p.stop_core(1);
        sleep(Duration::from_millis(30)).await;
        p.start_core(1);
        sleep(Duration::from_millis(30)).await;
    })
    .unwrap();
    sim.trace()
}

#[test]
fn the_stop_and_start_are_in_the_trace_and_replay() {
    for seed in 0..4 {
        let trace = stop_run(seed);
        let events: Vec<Event> = trace
            .events()
            .iter()
            .copied()
            .filter(|e| matches!(e, Event::CoreStop { .. } | Event::CoreStart { .. }))
            .collect();
        let p = events
            .first()
            .map(|e| match e {
                Event::CoreStop { process, .. } => *process,
                other => panic!("the stop comes first, not {other}"),
            })
            .expect("the stop is in the trace");
        assert_eq!(
            events,
            [
                Event::CoreStop {
                    process: p,
                    core: 1
                },
                Event::CoreStart {
                    process: p,
                    core: 1
                },
            ]
        );
        assert_eq!(trace.first_divergence(&stop_run(seed)), None, "seed {seed}");
    }
}

/// A server with a listener per core in one `SO_REUSEPORT` group: each
/// connection answers every byte it reads with the index of its core.
#[cfg(all(compio_sim, target_os = "linux"))]
mod reuseport {
    use std::collections::BTreeMap;
    use std::io;

    use compio::io::{AsyncRead, AsyncWriteExt};
    use compio::net::{TcpSocket, TcpStream};

    use super::*;

    const CORES: usize = 4;

    fn serve() -> Process {
        process::Builder::new("server")
            .cores(CORES)
            .spawn(|| async {
                for core in 0..CORES {
                    process::spawn_on_core(core, async move {
                        let socket = TcpSocket::new_v4().await.unwrap();
                        socket.set_reuseport(true).unwrap();
                        socket.bind("0.0.0.0:80".parse().unwrap()).await.unwrap();
                        let listener = socket.listen(64).await.unwrap();
                        loop {
                            let (mut conn, _) = listener.accept().await.unwrap();
                            compio::runtime::spawn(async move {
                                loop {
                                    let compio::BufResult(n, _) =
                                        conn.read(Vec::with_capacity(1)).await;
                                    if n.unwrap_or(0) == 0 {
                                        return;
                                    }
                                    let reply = vec![u8::try_from(core).unwrap()];
                                    if conn.write_all(reply).await.0.is_err() {
                                        return;
                                    }
                                }
                            })
                            .detach();
                        }
                    })
                    .detach();
                }
            })
    }

    /// Sends a byte on `conn` and returns the core that answered, or the
    /// end of the connection: `Ok(None)` for EOF, `Err` for a reset.
    async fn ask(conn: &mut TcpStream) -> io::Result<Option<usize>> {
        conn.write_all(vec![1u8]).await.0?;
        let compio::BufResult(n, reply) = conn.read(Vec::with_capacity(1)).await;
        Ok(match n? {
            0 => None,
            _ => Some(usize::from(reply[0])),
        })
    }

    #[test]
    fn stopping_a_core_closes_its_connections_and_the_others_keep_serving() {
        runner::run("stopping_a_core_closes_its_connections", || async {
            let server = serve();
            sleep(Duration::from_millis(10)).await;

            // Connect until every core serves at least two connections.
            let mut conns: Vec<(TcpStream, usize)> = Vec::new();
            let mut per_core = BTreeMap::new();
            while per_core.len() < CORES || per_core.values().any(|&n| n < 2) {
                assert!(conns.len() < 400, "reuseport never spread: {per_core:?}");
                let mut conn = TcpStream::connect("server:80").await.unwrap();
                let core = ask(&mut conn).await.unwrap().expect("a core answers");
                *per_core.entry(core).or_insert(0) += 1;
                conns.push((conn, core));
            }

            server.stop_core(2);
            sleep(Duration::from_millis(10)).await;

            for (conn, core) in &mut conns {
                let answer = ask(conn).await;
                if *core == 2 {
                    assert!(
                        matches!(answer, Ok(None) | Err(_)),
                        "a connection of core 2 still answers: {answer:?}"
                    );
                } else {
                    assert_eq!(answer.unwrap(), Some(*core), "core {core} keeps serving");
                }
            }

            // New connections go to the cores that are left.
            for _ in 0..20 {
                let mut conn = TcpStream::connect("server:80").await.unwrap();
                let core = ask(&mut conn).await.unwrap().expect("a core answers");
                assert_ne!(core, 2, "core 2 is stopped");
            }
        });
    }

    /// A server whose core 0 accepts and hands each connection to core 1,
    /// which answers as `serve` does.
    fn hand_over() -> Process {
        use compio::driver::ToSharedFd;
        use compio::net::TcpListener;

        process::Builder::new("server").cores(2).spawn(|| async {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            loop {
                let (conn, _) = listener.accept().await.unwrap();
                let fd = conn.to_shared_fd();
                drop(conn);
                let socket = std::net::TcpStream::from(fd.take().await.expect("ours alone"));
                process::spawn_on_core(1, async move {
                    socket.set_nonblocking(true).unwrap();
                    let mut conn = TcpStream::from_std(socket).unwrap();
                    loop {
                        let compio::BufResult(n, _) = conn.read(Vec::with_capacity(1)).await;
                        if n.unwrap_or(0) == 0 {
                            return;
                        }
                        if conn.write_all(vec![1u8]).await.0.is_err() {
                            return;
                        }
                    }
                })
                .detach();
            }
        })
    }

    #[test]
    fn a_connection_handed_over_belongs_to_the_core_that_took_it() {
        runner::run(
            "a_connection_handed_over_belongs_to_its_new_core",
            || async {
                let server = hand_over();
                sleep(Duration::from_millis(10)).await;
                let mut conn = TcpStream::connect("server:80").await.unwrap();
                assert_eq!(ask(&mut conn).await.unwrap(), Some(1));

                // Core 0 opened and accepted it, but core 1 holds it now.
                server.stop_core(0);
                sleep(Duration::from_millis(10)).await;
                assert_eq!(ask(&mut conn).await.unwrap(), Some(1), "core 1 keeps it");

                server.stop_core(1);
                sleep(Duration::from_millis(10)).await;
                let answer = ask(&mut conn).await;
                assert!(matches!(answer, Ok(None) | Err(_)), "{answer:?}");
            },
        );
    }
}
