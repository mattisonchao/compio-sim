//! The built-in fault workloads on the simulated network and disks, all on
//! at once with short intervals: they run without breaking the run, and
//! quiescence leaves a healed network and the clock skews, as the workload
//! docs promise.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::net::Ipv4Addr;
use std::rc::Rc;
use std::time::Duration;

use compio::BufResult;
use compio::net::UdpSocket;
use compio_sim::runner::Test;
use compio_sim::workload::faults::{
    Attrition, ClockSkew, Clogging, DatagramChaos, DiskFailures, NatRebinding, Partitions, Resets,
};
use compio_sim::workload::{
    ClusterSpec, Faults, Member, Phase, SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult,
};
use compio_sim::{Builder, machine, process};

async fn idle(_: Member) {
    std::future::pending::<()>().await;
}

/// Every fault that applies on the simulated backend, often.
fn every_fault() -> Faults {
    let ms = Duration::from_millis;
    Faults::none()
        .fault(Attrition::new())
        .fault(ClockSkew::new().interval(ms(50), ms(500)))
        .fault(
            Partitions::new()
                .interval(ms(50), ms(500))
                .duration(ms(0), ms(300)),
        )
        .fault(Clogging::new().interval(ms(50), ms(500)))
        .fault(Resets::new().interval(ms(100), ms(500)))
        .fault(NatRebinding::new().interval(ms(100), ms(500)))
        .fault(DatagramChaos::new().max(0.5, 0.5, 0.5))
        .fault(DiskFailures::new().capacity_margin(1 << 20))
}

/// After quiescence: every machine and process is back, and the network
/// carries datagrams once each, in order, with nothing lost.
struct HealedProbe(Rc<RefCell<Vec<String>>>);

impl Workload for HealedProbe {
    fn name(&self) -> String {
        "HealedProbe".into()
    }

    /// Busy for the whole start phase: a `start` that returns at once
    /// would end the phase, and the faults with it.
    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        compio::time::sleep(cx.duration()).await;
        Ok(())
    }

    async fn check(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        assert_eq!(cx.phase(), Phase::Check);
        for m in cx.all_machines() {
            assert!(machine::is_up(m), "machine {m:?} is down after quiescence");
        }
        for p in cx.all_processes() {
            assert!(
                process::is_alive(p),
                "process {p:?} is dead after quiescence"
            );
        }
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let to = b.local_addr().unwrap();
        for i in 0..50u8 {
            a.send_to(vec![i], to).await.0.unwrap();
        }
        for i in 0..50u8 {
            let BufResult(res, buf) = b.recv_from(Vec::with_capacity(4)).await;
            assert_eq!(res.unwrap().0, 1);
            assert_eq!(buf, [i], "datagram {i} lost, duplicated or reordered");
        }
        // Clock skews are the one fault quiescence keeps.
        let skewed = cx
            .all_machines()
            .into_iter()
            .any(|m| compio_sim::time::clock_skew(m) != 0);
        self.0
            .borrow_mut()
            .push(format!("checked, skewed: {skewed}"));
        Ok(())
    }
}

#[test]
fn every_fault_runs_and_quiescence_heals_the_network() {
    let mut skewed = 0;
    for seed in 0..8 {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut sim = Builder::new().seed(seed).build().unwrap();
        let spec_log = log.clone();
        SpecTest(move || {
            TestSpec::new()
                .cluster(
                    ClusterSpec::new()
                        .datacenters(2..=2)
                        .class("server", 2..=4, idle),
                )
                .faults(every_fault())
                .workload(HealedProbe(spec_log.clone()))
                .duration(Duration::from_secs(10))
        })
        .run(&mut sim)
        .unwrap_or_else(|e| panic!("seed {seed}: {e:?}"));
        let log = log.borrow();
        assert_eq!(log.len(), 1, "seed {seed}: {log:?}");
        skewed += usize::from(log[0].ends_with("true"));
    }
    assert!(skewed > 0, "no seed kept a clock skew into the check phase");
}
