//! Fault workloads on the simulated network and disks (`--cfg compio_sim`).

use std::future::pending;
use std::time::Duration;

use compio::time::sleep;

use super::{FAULTS, between};
use crate::fs::{Disk, DiskFaults};
use crate::machine::Machine;
use crate::net::{self, Group};
use crate::workload::{Workload, WorkloadCx, WorkloadResult};

/// The machines of the cluster in a random order, with the code outside
/// any process (the workloads) as `None` when `outside`.
fn shuffled(cx: &WorkloadCx, outside: bool) -> Vec<Option<Machine>> {
    let mut nodes: Vec<Option<Machine>> = cx.all_machines().into_iter().map(Some).collect();
    if outside {
        nodes.push(None);
    }
    FAULTS.shuffle(&mut nodes);
    nodes
}

fn group(nodes: &[Option<Machine>]) -> Group {
    nodes.iter().fold(Group::default(), |g, n| match n {
        Some(m) => g.and(*m),
        None => g.and(Group::outside()),
    })
}

/// Splits the network.
///
/// Every interval it cuts the nodes (the machines of the cluster, and
/// the workloads outside any process) into two sides, both ways or one
/// way, or isolates a datacenter, and heals the cut after a drawn time.
#[derive(Debug, Clone)]
pub struct Partitions {
    interval: (Duration, Duration),
    duration: (Duration, Duration),
    outside: bool,
}

impl Default for Partitions {
    fn default() -> Self {
        Self::new()
    }
}

impl Partitions {
    /// A partition every 1 to 10 s, lasting 0 to 10 s; the workloads may
    /// be cut off too.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_secs(1), Duration::from_secs(10)),
            duration: (Duration::ZERO, Duration::from_secs(10)),
            outside: true,
        }
    }

    /// Sets the range the time between partitions is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }

    /// Sets the range a partition's length is drawn from.
    #[must_use]
    pub fn duration(mut self, min: Duration, max: Duration) -> Self {
        self.duration = (min, max);
        self
    }

    /// Whether the workloads outside any process may be cut off. On by
    /// default.
    #[must_use]
    pub fn outside(mut self, on: bool) -> Self {
        self.outside = on;
        self
    }
}

impl Workload for Partitions {
    fn name(&self) -> String {
        "Partitions".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        loop {
            sleep(between(self.interval)).await;
            let nodes = shuffled(cx, self.outside);
            if nodes.len() < 2 {
                continue;
            }
            let (a, b) = match FAULTS.below(3) {
                2 if cx.datacenters().len() > 1 => {
                    let dc = *FAULTS.choose(cx.datacenters()).expect("datacenters");
                    let (inside, rest): (Vec<_>, Vec<_>) = nodes
                        .into_iter()
                        .partition(|n| n.is_some_and(|m| m.datacenter() == dc));
                    (group(&inside), group(&rest))
                }
                kind => {
                    let k = FAULTS.range(1..nodes.len() as u64) as usize;
                    let (a, b) = (group(&nodes[..k]), group(&nodes[k..]));
                    if kind == 1 {
                        net::partition_oneway(a.clone(), b.clone());
                        crate::sometimes!(true, "a one-way partition");
                        sleep(between(self.duration)).await;
                        net::heal(a, b);
                        continue;
                    }
                    (a, b)
                }
            };
            net::partition(a.clone(), b.clone());
            crate::sometimes!(true, "a partition");
            sleep(between(self.duration)).await;
            net::heal(a, b);
        }
    }
}

/// Clogs links and slows them down.
///
/// Every interval it either clogs the link between two nodes, or every
/// link of one node, for up to the longest clog, or adds up to the
/// largest extra latency to a link for a while.
#[derive(Debug, Clone)]
pub struct Clogging {
    interval: (Duration, Duration),
    clog: Duration,
    latency: Duration,
}

impl Default for Clogging {
    fn default() -> Self {
        Self::new()
    }
}

impl Clogging {
    /// A fault every 0.1 to 5 s; clogs up to 2 s; latency up to 200 ms.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_millis(100), Duration::from_secs(5)),
            clog: Duration::from_secs(2),
            latency: Duration::from_millis(200),
        }
    }

    /// Sets the range the time between faults is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }

    /// Sets the longest clog.
    #[must_use]
    pub fn clog(mut self, max: Duration) -> Self {
        self.clog = max;
        self
    }

    /// Sets the largest added latency.
    #[must_use]
    pub fn latency(mut self, max: Duration) -> Self {
        self.latency = max;
        self
    }
}

impl Workload for Clogging {
    fn name(&self) -> String {
        "Clogging".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        loop {
            sleep(between(self.interval)).await;
            let nodes = shuffled(cx, true);
            if nodes.len() < 2 {
                continue;
            }
            let a = group(&nodes[..1]);
            match FAULTS.below(3) {
                0 => {
                    // Every link of one node: a slow machine.
                    net::clog(a, Group::all(), between((Duration::ZERO, self.clog)));
                }
                1 => {
                    let b = group(&nodes[1..2]);
                    net::clog(a, b, between((Duration::ZERO, self.clog)));
                }
                _ => {
                    let b = group(&nodes[1..2]);
                    let extra = between((Duration::ZERO, self.latency));
                    net::add_latency(a.clone(), b.clone(), extra);
                    sleep(between(self.interval)).await;
                    net::add_latency(a, b, Duration::ZERO);
                }
            }
        }
    }
}

/// Resets the TCP connections of a machine of the cluster every interval.
#[derive(Debug, Clone)]
pub struct Resets {
    interval: (Duration, Duration),
}

impl Default for Resets {
    fn default() -> Self {
        Self::new()
    }
}

impl Resets {
    /// A reset every 1 to 20 s.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_secs(1), Duration::from_secs(20)),
        }
    }

    /// Sets the range the time between resets is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }
}

impl Workload for Resets {
    fn name(&self) -> String {
        "Resets".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let machines = cx.all_machines();
        loop {
            sleep(between(self.interval)).await;
            if let Some(m) = FAULTS.choose(&machines) {
                net::reset(*m, Group::all());
            }
        }
    }
}

/// Rebinds the NAT in front of a node every interval: a machine of the
/// cluster, or the workloads outside any process. Its UDP flows move to
/// a new port, or with probability one half to a new address too; see
/// [`net::rebind_nat`]. Not in [`Faults::builtin`](super::Faults::builtin):
/// add it where the system under test should survive a client's address
/// changing, as QUIC does.
#[derive(Debug, Clone)]
pub struct NatRebinding {
    interval: (Duration, Duration),
}

impl Default for NatRebinding {
    fn default() -> Self {
        Self::new()
    }
}

impl NatRebinding {
    /// A rebinding every 1 to 20 s.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_secs(1), Duration::from_secs(20)),
        }
    }

    /// Sets the range the time between rebindings is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }
}

impl Workload for NatRebinding {
    fn name(&self) -> String {
        "NatRebinding".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let nodes = shuffled(cx, true);
        loop {
            sleep(between(self.interval)).await;
            let Some(node) = FAULTS.choose(&nodes) else {
                return pending().await;
            };
            let how = if FAULTS.below(2) == 0 {
                net::Rebinding::Port
            } else {
                net::Rebinding::Address
            };
            net::rebind_nat(group(std::slice::from_ref(node)), how);
        }
    }
}

/// Loses, duplicates and reorders UDP datagrams for the start phase, with
/// probabilities drawn up to the configured maximums.
#[derive(Debug, Clone)]
pub struct DatagramChaos {
    loss: f64,
    duplication: f64,
    reordering: f64,
}

impl Default for DatagramChaos {
    fn default() -> Self {
        Self::new()
    }
}

impl DatagramChaos {
    /// Up to 5 % loss, 5 % duplication and 30 % reordering.
    #[must_use]
    pub fn new() -> Self {
        Self {
            loss: 0.05,
            duplication: 0.05,
            reordering: 0.3,
        }
    }

    /// Sets the largest probability of each fault.
    #[must_use]
    pub fn max(mut self, loss: f64, duplication: f64, reordering: f64) -> Self {
        self.loss = loss;
        self.duplication = duplication;
        self.reordering = reordering;
        self
    }
}

impl Workload for DatagramChaos {
    fn name(&self) -> String {
        "DatagramChaos".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        net::set_udp_loss(FAULTS.f64() * self.loss);
        net::set_udp_duplication(FAULTS.f64() * self.duplication);
        net::set_udp_reordering(FAULTS.f64() * self.reordering);
        pending().await
    }
}

/// Turns on [`DiskFaults`] for some machines of the cluster for the start
/// phase, and may limit their space.
///
/// Each machine is chosen with probability one half; each fault's
/// probability is drawn up to the template's. With a capacity margin, a
/// chosen disk fills up after that many more bytes.
#[derive(Debug, Clone)]
pub struct DiskFailures {
    template: DiskFaults,
    capacity_margin: Option<u64>,
}

impl Default for DiskFailures {
    fn default() -> Self {
        Self::new()
    }
}

impl DiskFailures {
    /// Up to 1 % failed fsyncs, 0.1 % latent read errors, 10 % slow
    /// operations by up to 100 ms, and cancelled writes that land half
    /// the time; no bit flips, no space limit.
    #[must_use]
    pub fn new() -> Self {
        Self {
            template: DiskFaults::new()
                .fsync_failure(0.01)
                .read_error(0.001)
                .slow(0.1, Duration::from_millis(100))
                .cancelled_write_lands(0.5),
            capacity_margin: None,
        }
    }

    /// Uses `faults` as the most each fault happens.
    #[must_use]
    pub fn faults(mut self, faults: DiskFaults) -> Self {
        self.template = faults;
        self
    }

    /// Lets a chosen disk hold up to `bytes` more than it does when the
    /// start phase begins.
    #[must_use]
    pub fn capacity_margin(mut self, bytes: u64) -> Self {
        self.capacity_margin = Some(bytes);
        self
    }
}

impl Workload for DiskFailures {
    fn name(&self) -> String {
        "DiskFailures".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let t = &self.template;
        for m in cx.all_machines() {
            if !FAULTS.chance(0.5) {
                continue;
            }
            let faults = DiskFaults::new()
                .fsync_failure(FAULTS.f64() * t.fsync_failure)
                .read_error(FAULTS.f64() * t.read_error)
                .bit_flip(FAULTS.f64() * t.bit_flip)
                .slow(FAULTS.f64() * t.slow, t.slow_latency)
                .cancelled_write_lands(FAULTS.f64() * t.cancelled_write_lands);
            let disk = Disk::from_machine(m);
            disk.set_faults(faults);
            if let Some(margin) = self.capacity_margin {
                // Up to `margin` more bytes, `margin` included; any number
                // when that is every number.
                let extra = margin
                    .checked_add(1)
                    .map_or_else(|| FAULTS.u64(), |n| FAULTS.below(n));
                disk.set_capacity(Some(disk.usage().saturating_add(extra)));
            }
        }
        pending().await
    }
}
