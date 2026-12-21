//! [`Attrition`]: kills and reboots processes, machines and datacenters.

use std::collections::BTreeMap;
use std::time::Duration;

use compio::time::sleep;

use super::{FAULTS, between};
use crate::machine::{self, Machine};
use crate::process::{self, Process, Role};
use crate::workload::{Workload, WorkloadCx, WorkloadResult};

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
