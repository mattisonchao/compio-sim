//! Random TCP connection failures and link repair, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::{Cell, RefCell};
use std::io::ErrorKind;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use compio::net::{TcpListener, TcpSocket, TcpStream};
use compio::time::sleep;
use compio_sim::machine::{self, Machine};
use compio_sim::net::{self, Group, TcpFailure};
use compio_sim::{Builder, process};

/// How each connection the sink took ended: its bytes, or the error.
type Log = Rc<RefCell<Vec<Result<Vec<u8>, ErrorKind>>>>;

/// A machine named `sink` that reads every TCP connection on port 80 to its
/// end, records how the read ended, and closes it.
async fn sink_machine(log: Log) -> Machine {
    let dc = machine::add_datacenter();
    let m = machine::add("sink", dc);
    process::spawn_on(m, "sink", move || {
        let log = log.clone();
        async move {
            let listener = TcpListener::bind("0.0.0.0:80").await.unwrap();
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let log = log.clone();
                compio::runtime::spawn(async move {
                    let BufResult(res, buf) = conn.read_to_end(Vec::new()).await;
                    log.borrow_mut()
                        .push(res.map(|_| buf).map_err(|e| e.kind()));
                })
                .detach();
            }
        }
    });
    sleep(Duration::from_millis(1)).await;
    m
}

fn no_log() -> Log {
    Rc::default()
}

/// One byte from a read, or how it failed.
async fn read_once(conn: &mut TcpStream) -> Result<usize, ErrorKind> {
    let BufResult(res, _) = conn.read(Vec::with_capacity(16)).await;
    res.map_err(|e| e.kind())
}

/// With rate 1, a connect to the machine is refused.
#[compio_sim::test]
async fn a_failing_syn_refuses_the_connect() {
    let m = sink_machine(no_log()).await;
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new().rate(1.0));
    let err = TcpStream::connect("sink:80").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    // With the rate back to zero, connects succeed again.
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new());
    TcpStream::connect("sink:80").await.unwrap();
}

/// A data segment that breaks resets both ends: each sees
/// `ECONNRESET` once, then end of file on reads and `EPIPE` on writes.
#[compio_sim::test]
async fn a_failing_segment_resets_both_ends() {
    let log = no_log();
    sink_machine(log.clone()).await;
    let mut conn = TcpStream::connect("sink:80").await.unwrap();
    conn.write_all(b"before").await.unwrap();
    sleep(Duration::from_millis(50)).await;
    net::set_tcp_failure(TcpFailure::new().rate(1.0));
    // The write is taken; its segment breaks the connection.
    conn.write_all(b"lost").await.unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(*log.borrow(), [Err(ErrorKind::ConnectionReset)]);
    assert_eq!(read_once(&mut conn).await, Err(ErrorKind::ConnectionReset));
    assert_eq!(read_once(&mut conn).await, Ok(0));
    let BufResult(res, _) = conn.write(b"after".to_vec()).await;
    assert_eq!(res.unwrap_err().kind(), ErrorKind::BrokenPipe);
}

/// A write is the first call after the failure: it reports the reset.
#[compio_sim::test]
async fn a_write_after_a_failure_reports_the_reset_first() {
    let m = sink_machine(no_log()).await;
    let mut conn = TcpStream::connect("sink:80").await.unwrap();
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new().rate(1.0));
    conn.write_all(b"lost").await.unwrap();
    let BufResult(res, _) = conn.write(b"next".to_vec()).await;
    assert_eq!(res.unwrap_err().kind(), ErrorKind::ConnectionReset);
    let BufResult(res, _) = conn.write(b"next".to_vec()).await;
    assert_eq!(res.unwrap_err().kind(), ErrorKind::BrokenPipe);
}

/// A failure breaks its link both ways for the repair time: connects are
/// refused until it is repaired, then succeed again.
#[compio_sim::test]
async fn a_broken_link_refuses_connects_until_repaired() {
    let m = sink_machine(no_log()).await;
    let repair = Duration::from_secs(5);
    let failing = TcpFailure::new().rate(1.0).repair(repair, repair);
    net::set_tcp_failure_between(Group::outside(), m, failing);
    let err = TcpStream::connect("sink:80").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    // The rate is zero again, but the link is still broken.
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new());
    sleep(Duration::from_secs(1)).await;
    let err = TcpStream::connect("sink:80").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
    sleep(repair).await;
    let mut conn = TcpStream::connect("sink:80").await.unwrap();
    conn.write_all(b"repaired").await.unwrap();
}

/// `heal_all` repairs broken links and turns failures off.
#[compio_sim::test]
async fn heal_all_repairs_links() {
    let _sink = sink_machine(no_log()).await;
    let long = Duration::from_secs(3600);
    net::set_tcp_failure(TcpFailure::new().rate(1.0).repair(long, long));
    TcpStream::connect("sink:80").await.unwrap_err();
    net::heal_all();
    TcpStream::connect("sink:80").await.unwrap();
}

/// Connections within one machine never break.
#[compio_sim::test]
async fn loopback_connections_never_break() {
    net::set_tcp_failure(TcpFailure::new().rate(1.0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (mut server, _) = listener.accept().await.unwrap();
    client.write_all(b"kept").await.unwrap();
    client.shutdown().await.unwrap();
    let (_, got) = server.read_to_end(Vec::new()).await.unwrap();
    assert_eq!(got, b"kept");
}

/// Opens `n` connections to the sink, each sending one byte, and counts
/// those that failed: refused, or reset.
async fn failed_of(n: usize) -> usize {
    let mut failed = 0;
    for _ in 0..n {
        let Ok(mut conn) = TcpStream::connect("sink:80").await else {
            failed += 1;
            continue;
        };
        conn.write_all(b"x").await.unwrap();
        conn.shutdown().await.unwrap();
        // The sink closes once it has read the byte and the FIN.
        if read_once(&mut conn).await.is_err() {
            failed += 1;
        }
    }
    failed
}

/// Counts failures among 300 connections at rate 0.1 in seed `seed`, with
/// the trace's digest.
fn failures_in(seed: u64) -> (usize, u64) {
    compio_sim::on_fresh_thread(move || {
        let mut sim = Builder::new()
            .seed(seed)
            .tcp_failure(TcpFailure::new().rate(0.1))
            .build()
            .unwrap();
        let failed = sim
            .block_on(async {
                sink_machine(no_log()).await;
                failed_of(300).await
            })
            .unwrap();
        (failed, sim.trace().digest())
    })
}

/// Connections break at the configured rate, and each seed replays its
/// failures exactly. Each connection sends a SYN and one data segment, so
/// it fails with probability 1 - 0.9², 0.19.
#[test]
fn connections_break_at_the_rate_and_replay() {
    let mut total = 0;
    for seed in 0..8 {
        let (failed, digest) = failures_in(seed);
        assert_eq!(failures_in(seed), (failed, digest), "seed {seed} replays");
        // 57 expected; more than four standard deviations (6.8) off fails.
        assert!((30..=85).contains(&failed), "seed {seed}: {failed} of 300");
        total += failed;
    }
    // 456 expected over 2400 connections, with a deviation of 19.
    assert!((380..=530).contains(&total), "{total} of 2400");
}

/// Without failures configured, a seed draws what it drew before: the
/// default and an explicit rate of zero give the same trace.
#[test]
fn a_zero_rate_draws_nothing() {
    let digest = |failure: Option<TcpFailure>| {
        compio_sim::on_fresh_thread(move || {
            let mut builder = Builder::new();
            builder.seed(3);
            if let Some(failure) = failure {
                builder.tcp_failure(failure);
            }
            let mut sim = builder.build().unwrap();
            sim.block_on(async {
                sink_machine(no_log()).await;
                failed_of(20).await
            })
            .unwrap();
            sim.trace().digest()
        })
    };
    let zero = TcpFailure::new().repair(Duration::ZERO, Duration::from_secs(1));
    assert_eq!(digest(None), digest(Some(zero)));
}

/// The fault workload breaks connections in the start phase, and the run
/// repairs everything before the check phase.
#[test]
fn the_fault_workload_breaks_connections_until_quiescence() {
    use compio_sim::runner::Test;
    use compio_sim::workload::faults::{ConnectionFailures, Faults};
    use compio_sim::workload::{SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult};

    struct Dialer(Rc<RefCell<(usize, usize)>>);

    impl Workload for Dialer {
        fn name(&self) -> String {
            "Dialer".into()
        }

        async fn setup(&mut self, _: &WorkloadCx) -> WorkloadResult {
            sink_machine(no_log()).await;
            Ok(())
        }

        async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
            let failed = failed_of(50).await;
            self.0.borrow_mut().0 += failed;
            Ok(())
        }

        async fn check(&mut self, _: &WorkloadCx) -> WorkloadResult {
            self.0.borrow_mut().1 += failed_of(20).await;
            Ok(())
        }
    }

    let counts = Rc::new(RefCell::new((0, 0)));
    for seed in 0..4 {
        let log = counts.clone();
        let mut sim = Builder::new().seed(seed).build().unwrap();
        SpecTest(move || {
            TestSpec::new()
                .workload(Dialer(log.clone()))
                .faults(Faults::none().fault(ConnectionFailures::new().max_rate(1.0)))
                .duration(Duration::from_secs(60))
        })
        .run(&mut sim)
        .unwrap();
    }
    let (start, check) = *counts.borrow();
    assert!(start > 0, "no connection broke in the start phase");
    assert_eq!(check, 0, "connections broke after quiescence");
}

/// A SYN that breaks on its way to an `SO_REUSEPORT` group is refused from
/// the group's machine before any listener of the group sees it (#269), and
/// a hold of that machine's links keeps the refusal like any segment it
/// sends: the connect fails at the release. Once the link is repaired,
/// connections reach the group again.
#[compio_sim::test]
async fn a_refusal_from_a_reuseport_group_waits_for_a_hold_and_queues_nowhere() {
    const CORES: usize = 2;
    let dc = machine::add_datacenter();
    let m = machine::add("pool", dc);
    let accepted: Rc<Cell<usize>> = Rc::default();
    let count = accepted.clone();
    process::Builder::new("pool")
        .machine(m)
        .cores(CORES)
        .spawn(move || {
            let count = count.clone();
            async move {
                for core in 0..CORES {
                    let count = count.clone();
                    process::spawn_on_core(core, async move {
                        let socket = TcpSocket::new_v4().await.unwrap();
                        socket.set_reuseport(true).unwrap();
                        socket.bind("0.0.0.0:80".parse().unwrap()).await.unwrap();
                        let listener = socket.listen(64).await.unwrap();
                        loop {
                            let _conn = listener.accept().await.unwrap();
                            count.set(count.get() + 1);
                        }
                    })
                    .detach();
                }
            }
        });
    sleep(Duration::from_millis(1)).await;
    let repair = Duration::from_millis(500);
    let failing = TcpFailure::new().rate(1.0).repair(repair, repair);
    net::set_tcp_failure_between(Group::outside(), m, failing);
    net::hold_oneway(m, Group::outside());
    let refused: Rc<Cell<Option<ErrorKind>>> = Rc::default();
    let result = refused.clone();
    compio::runtime::spawn(async move {
        let err = TcpStream::connect("pool:80").await.unwrap_err();
        result.set(Some(err.kind()));
    })
    .detach();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(refused.get(), None, "the refusal waits for the release");
    assert_eq!(net::in_flight(m, Group::outside()).len(), 1);
    net::release(m, Group::outside());
    sleep(Duration::from_millis(50)).await;
    assert_eq!(refused.get(), Some(ErrorKind::ConnectionRefused));
    assert_eq!(accepted.get(), 0, "no listener queued the refused SYN");
    net::set_tcp_failure_between(Group::outside(), m, TcpFailure::new());
    sleep(repair).await;
    let mut conns = Vec::new();
    for _ in 0..8 {
        conns.push(TcpStream::connect("pool:80").await.unwrap());
    }
    sleep(Duration::from_millis(10)).await;
    assert_eq!(accepted.get(), 8);
}
