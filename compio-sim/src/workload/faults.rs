//! Built-in fault workloads, and [`Faults`], the set a [`TestSpec`] draws
//! from.
//!
//! Each fault workload injects faults in the start phase only, with every
//! choice drawn from the seed, and the run undoes them at quiescence. They
//! are plain [`Workload`]s, so a test can write its own the same way.
//!
//! | Workload | Faults |
//! |---|---|
//! | [`Attrition`] | process kills and restarts, machine power losses and reboots, datacenter losses, within safety limits |
//! | [`ClockSkew`] | machine wall clocks ahead or behind |
//! | `Partitions` | symmetric and one-way partitions, and isolated datacenters (`--cfg compio_sim`) |
//! | `Clogging` | clogged links and added latency (`--cfg compio_sim`) |
//! | `Resets` | TCP connections reset (`--cfg compio_sim`) |
//! | `DatagramChaos` | UDP loss, duplication and reordering (`--cfg compio_sim`) |
//! | `NatRebinding` | UDP flows moved to a new source port or address (`--cfg compio_sim`; not in [`Faults::builtin`]) |
//! | `DiskFailures` | failed fsyncs, latent read errors, slow disks, cancelled writes that land (`--cfg compio_sim`) |
//!
//! [`TestSpec`]: super::TestSpec

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use compio::time::sleep;

use super::{DynWorkload, Workload, WorkloadCx, WorkloadResult};
use crate::machine::{self, Machine};
use crate::process::{self, Process, Role};
use crate::rand;

/// The stream every fault decision is drawn from.
const FAULTS: rand::In = rand::In(crate::Stream::Faults);

/// Fault workloads, each on with a probability per seed.
#[derive(Default)]
pub struct Faults {
    entries: Vec<(Box<dyn DynWorkload>, f64)>,
}

impl fmt::Debug for Faults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.entries.iter().map(|(w, p)| (w.name(), p)))
            .finish()
    }
}

impl Faults {
    /// No faults.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Every built-in fault workload with its default settings, each on
    /// with probability `p` per seed. Without `--cfg compio_sim` only
    /// [`Attrition`] and [`ClockSkew`] apply.
    ///
    /// `DiskFailures` is left out: data a disk corrupts or forgets breaks
    /// stores that are right to trust their disk. Add it when the system
    /// under test is meant to survive it.
    #[must_use]
    pub fn builtin(p: f64) -> Self {
        let faults = Self::none()
            .maybe(Attrition::new(), p)
            .maybe(ClockSkew::new(), p);
        #[cfg(compio_sim)]
        let faults = faults
            .maybe(Partitions::new(), p)
            .maybe(Clogging::new(), p)
            .maybe(Resets::new(), p)
            .maybe(DatagramChaos::new(), p);
        faults
    }

    /// Every built-in fault workload, each on for half the seeds (swarm
    /// testing): see [`builtin`](Self::builtin).
    #[must_use]
    pub fn random() -> Self {
        Self::builtin(0.5)
    }

    /// Adds `fault`, on in every seed.
    #[must_use]
    pub fn fault(self, fault: impl Workload) -> Self {
        self.maybe(fault, 1.0)
    }

    /// Adds `fault`, on with probability `p` per seed.
    #[must_use]
    pub fn maybe(mut self, fault: impl Workload, p: f64) -> Self {
        self.entries.push((Box::new(fault), p));
        self
    }

    pub(crate) fn extend(&mut self, other: Faults) {
        self.entries.extend(other.entries);
    }

    pub(crate) fn into_entries(self) -> Vec<(Box<dyn DynWorkload>, f64)> {
        self.entries
    }
}

/// A uniformly random duration in `range`.
fn between((min, max): (Duration, Duration)) -> Duration {
    if max <= min {
        return min;
    }
    let span = (max - min).as_nanos().min(u128::from(u64::MAX)) as u64;
    min + Duration::from_nanos(FAULTS.below(span.saturating_add(1)))
}

/// Kills and reboots processes, machines and datacenters of the cluster.
///
/// Every few seconds (the interval, drawn per fault) it restarts a
/// process, power-cycles a machine (unsynced disk writes may be lost), or,
/// rarely, takes down a whole datacenter, and brings it back after a drawn
/// down time. It never takes more processes of a class down at once than
/// that class's limit: by default a minority, `(n - 1) / 2` of `n`, so a
/// majority quorum survives. It never kills [testers](Role::Tester), nor the
/// machines they run on.
#[derive(Debug, Clone)]
pub struct Attrition {
    interval: (Duration, Duration),
    down: (Duration, Duration),
    max_down: BTreeMap<String, usize>,
    machines: bool,
    datacenters: bool,
}

impl Default for Attrition {
    fn default() -> Self {
        Self::new()
    }
}

/// What Attrition took down.
#[derive(Debug, Clone)]
enum Down {
    Process(Process),
    Machines(Vec<Machine>),
}

impl Attrition {
    /// A fault every 1 to 10 s; down for 0 to 5 s; machines and datacenters
    /// included.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_secs(1), Duration::from_secs(10)),
            down: (Duration::ZERO, Duration::from_secs(5)),
            max_down: BTreeMap::new(),
            machines: true,
            datacenters: true,
        }
    }

    /// Sets the range the time between faults is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }

    /// Sets the range the time something stays down is drawn from.
    #[must_use]
    pub fn down_time(mut self, min: Duration, max: Duration) -> Self {
        self.down = (min, max);
        self
    }

    /// Lets at most `n` processes of `class` be down at once.
    #[must_use]
    pub fn max_down(mut self, class: &str, n: usize) -> Self {
        self.max_down.insert(class.to_owned(), n);
        self
    }

    /// Whether whole machines lose power, not only processes. On by default.
    #[must_use]
    pub fn machines(mut self, on: bool) -> Self {
        self.machines = on;
        self
    }

    /// Whether whole datacenters go down. On by default.
    #[must_use]
    pub fn datacenters(mut self, on: bool) -> Self {
        self.datacenters = on;
        self
    }

    /// Whether killing `victims` keeps every class within its limit.
    fn safe(&self, cx: &WorkloadCx, victims: &[Process]) -> bool {
        cx.classes().iter().all(|class| {
            let procs = cx.processes(class);
            let n = procs.len();
            let limit = self
                .max_down
                .get(class)
                .copied()
                .unwrap_or(n.saturating_sub(1) / 2);
            let down = procs
                .iter()
                .filter(|p| !process::is_alive(**p) || victims.contains(p))
                .count();
            down <= limit
        })
    }

    /// Picks something to take down that is up and safe to take down.
    /// Testers, and the machines they run on, are never picked.
    fn pick(&self, cx: &WorkloadCx) -> Option<Down> {
        let (processes, testers): (Vec<Process>, Vec<Process>) = cx
            .all_processes()
            .into_iter()
            .partition(|p| process::role(*p) == Role::Server);
        let spared: Vec<Machine> = testers.iter().map(|p| p.machine()).collect();
        let kind = FAULTS.below(10);
        if kind == 9 && self.datacenters && cx.datacenters().len() > 1 {
            let dc = *FAULTS.choose(cx.datacenters())?;
            let machines: Vec<Machine> = cx
                .all_machines()
                .into_iter()
                .filter(|m| m.datacenter() == dc && machine::is_up(*m) && !spared.contains(m))
                .collect();
            let victims: Vec<Process> = processes
                .iter()
                .copied()
                .filter(|p| machines.contains(&p.machine()))
                .collect();
            return (!machines.is_empty() && self.safe(cx, &victims))
                .then_some(Down::Machines(machines));
        }
        let alive: Vec<Process> = processes
            .into_iter()
            .filter(|p| process::is_alive(*p))
            .collect();
        let victim = *FAULTS.choose(&alive)?;
        if !self.safe(cx, &[victim]) {
            return None;
        }
        if kind >= 6 && self.machines && !spared.contains(&victim.machine()) {
            Some(Down::Machines(vec![victim.machine()]))
        } else {
            Some(Down::Process(victim))
        }
    }
}

impl Workload for Attrition {
    fn name(&self) -> String {
        "Attrition".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let mut downs: Vec<(Duration, Down)> = Vec::new();
        let mut next = crate::time::elapsed() + between(self.interval);
        loop {
            // Bring back what is due before the next fault.
            downs.sort_by_key(|(at, _)| *at);
            let wake = downs.first().map_or(next, |(at, _)| (*at).min(next));
            sleep(wake.saturating_sub(crate::time::elapsed())).await;
            let now = crate::time::elapsed();
            while downs.first().is_some_and(|(at, _)| *at <= now) {
                match downs.remove(0).1 {
                    Down::Process(p) => {
                        if !process::is_alive(p) && machine::is_up(p.machine()) {
                            process::restart(p);
                        }
                    }
                    Down::Machines(ms) => {
                        for m in ms {
                            if !machine::is_up(m) {
                                machine::reboot(m);
                            }
                        }
                    }
                }
            }
            if now < next {
                continue;
            }
            next = now + between(self.interval);
            let Some(down) = self.pick(cx) else { continue };
            match &down {
                Down::Process(p) => process::kill(*p),
                Down::Machines(ms) => {
                    for m in ms {
                        machine::kill(*m);
                    }
                }
            }
            crate::sometimes!(true, "attrition took something down");
            downs.push((now + between(self.down), down));
        }
    }
}

/// Moves the wall clocks of machines ahead or behind.
///
/// Every interval it sets the skew of a random machine of the cluster to a
/// value drawn up to the maximum either way. Monotonic time is not skewed.
/// The skews stay after the start phase.
#[derive(Debug, Clone)]
pub struct ClockSkew {
    interval: (Duration, Duration),
    max: Duration,
}

impl Default for ClockSkew {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSkew {
    /// A change every 1 to 10 s, up to 5 s either way.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_secs(1), Duration::from_secs(10)),
            max: Duration::from_secs(5),
        }
    }

    /// Sets the range the time between changes is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }

    /// Sets the largest skew either way.
    #[must_use]
    pub fn max(mut self, max: Duration) -> Self {
        self.max = max;
        self
    }
}

impl Workload for ClockSkew {
    fn name(&self) -> String {
        "ClockSkew".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let machines = cx.all_machines();
        let max = i64::try_from(self.max.as_nanos()).unwrap_or(i64::MAX);
        loop {
            sleep(between(self.interval)).await;
            let Some(m) = FAULTS.choose(&machines) else {
                continue;
            };
            let skew = between((Duration::ZERO, self.max)).as_nanos() as i64;
            let skew = if FAULTS.chance(0.5) { skew } else { -skew };
            crate::time::set_clock_skew(*m, skew.clamp(-max, max));
        }
    }
}

#[cfg(compio_sim)]
pub use self::sim::{Clogging, DatagramChaos, DiskFailures, NatRebinding, Partitions, Resets};

#[cfg(compio_sim)]
mod sim {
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
                    disk.set_capacity(Some(disk.usage() + FAULTS.below(margin + 1)));
                }
            }
            pending().await
        }
    }
}
