//! The replicated register under faults, checked for linearizability.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use compio::time::{sleep, timeout};
use compio_sim::fs::DiskFaults;
use compio_sim::linearizability::{History, KvOp, KvRet, check_kv};
use compio_sim::process;
use compio_sim::workload::faults::{Attrition, ConnectionFailures, DiskFailures};
use compio_sim::workload::{
    ClusterSpec, Faults, Member, TestSpec, Workload, WorkloadCx, WorkloadResult,
};

/// A register server. A failed disk operation crashes it, as a real server
/// should after a failed fsync; it restarts from what is durable.
async fn server(_: Member) {
    if workloads::serve("/", "/register").await.is_err() {
        compio_sim::sometimes!(true, "a server restarted after a disk error");
        process::restart(process::current().expect("a server is a process"));
    }
}

type Ops = History<KvOp<&'static str, u64>, KvRet<u64>>;

/// Clients that read and write the register, recording every operation.
struct Clients {
    servers: Vec<String>,
    history: Ops,
}

impl Clients {
    fn new() -> Self {
        Self {
            servers: Vec::new(),
            history: History::new(),
        }
    }

    async fn client(&self, cx: &WorkloadCx, id: u64) {
        let mut n = 0;
        while cx.is_running() {
            n += 1;
            if compio_sim::rand::chance(0.5) {
                let value = id * 1_000_000 + n;
                let op = self.history.invoke(id, KvOp::Write("r", value));
                match timeout(
                    Duration::from_secs(5),
                    workloads::write(&self.servers, id, value),
                )
                .await
                {
                    Ok(Ok(())) => op.complete(KvRet::Write),
                    // Unknown: it may have reached some servers.
                    _ => compio_sim::sometimes!(true, "a write's outcome is unknown"),
                }
            } else {
                let op = self.history.invoke(id, KvOp::Read("r"));
                match timeout(Duration::from_secs(5), workloads::read(&self.servers)).await {
                    Ok(Ok(value)) => op.complete(KvRet::Read(value)),
                    _ => op.fail(),
                }
            }
            sleep(Duration::from_millis(compio_sim::rand::below(200))).await;
        }
    }
}

impl Workload for Clients {
    fn name(&self) -> String {
        "Clients".into()
    }

    async fn setup(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.servers = cx
            .processes("server")
            .iter()
            .enumerate()
            .map(|(i, _)| format!("server-{i}"))
            .collect();
        Ok(())
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let clients = cx.knob("clients").expect("the spec declares clients");
        let this = &*self;
        let mut runs: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = (0..clients)
            .map(|id| Box::pin(this.client(cx, id + 1)) as Pin<Box<dyn Future<Output = ()>>>)
            .collect();
        poll_fn(|task| {
            runs.retain_mut(|run| run.as_mut().poll(task).is_pending());
            if runs.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        Ok(())
    }

    async fn check(&mut self, _: &WorkloadCx) -> WorkloadResult {
        // The cluster must serve a read again now that the faults stopped.
        loop {
            let op = self.history.invoke(0, KvOp::Read("r"));
            match workloads::read(&self.servers).await {
                Ok(value) => {
                    op.complete(KvRet::Read(value));
                    break;
                }
                Err(_) => op.fail(),
            }
            sleep(Duration::from_millis(100)).await;
        }
        compio_sim::sometimes!(self.history.len() > 10, "more than ten operations");
        check_kv(&self.history)?;
        Ok(())
    }
}

#[compio_sim::test]
fn the_register_is_linearizable_under_faults() -> TestSpec {
    TestSpec::new()
        .cluster(
            ClusterSpec::new()
                .datacenters(1..=3)
                .class("server", 3..=5, server),
        )
        .workload(Clients::new())
        .knob("clients", 2..=4)
        .faults(
            Faults::random()
                .fault(
                    Attrition::new().interval(Duration::from_millis(500), Duration::from_secs(5)),
                )
                .maybe(
                    DiskFailures::new().faults(
                        DiskFaults::new()
                            .fsync_failure(0.05)
                            .slow(0.2, Duration::from_millis(50))
                            .cancelled_write_lands(0.5),
                    ),
                    0.5,
                )
                .maybe(ConnectionFailures::new(), 0.5),
        )
        .duration(Duration::from_secs(30))
}
