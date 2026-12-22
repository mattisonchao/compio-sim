//! The datacenters, machines and processes of one simulation.
//!
//! The public handles live in [`machine`](crate::machine) and
//! [`process`](crate::process); this is the state behind them.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::rc::Rc;

use compio::runtime::{Runtime, TaskTag};

use crate::machine::{Datacenter, Machine};
use crate::process::Process;

/// Bits of a task tag that hold the incarnation of a process.
const INCARNATION_BITS: u32 = 24;

pub(crate) type Main = Rc<dyn Fn() -> Pin<Box<dyn Future<Output = ()>>>>;

#[derive(Default)]
pub(crate) struct Cluster {
    datacenters: Vec<DatacenterState>,
    machines: Vec<MachineState>,
    processes: Vec<ProcessState>,
    // Changes whenever the set of process runtimes does, so that the run loop
    // can keep its list of them between steps.
    runtimes_version: u64,
}

struct DatacenterState {
    machines: Vec<Machine>,
}

pub(crate) struct MachineState {
    pub(crate) name: String,
    pub(crate) datacenter: Datacenter,
    pub(crate) ip: IpAddr,
    pub(crate) ip6: Ipv6Addr,
    pub(crate) up: bool,
    pub(crate) processes: Vec<Process>,
}

pub(crate) struct ProcessState {
    pub(crate) name: String,
    pub(crate) machine: Machine,
    pub(crate) main: Main,
    /// Starts at 1 with the first boot. Together with the process number it
    /// makes a tag that is never reused.
    pub(crate) incarnation: u32,
    pub(crate) alive: bool,
    /// The number of cores, each a runtime.
    pub(crate) cores: usize,
    /// One runtime per core, running the tasks of every incarnation, made at
    /// the first boot. A kill empties them but keeps them: other runtimes may
    /// hold wakers into them.
    pub(crate) runtimes: Vec<Runtime>,
    // The cores stopped with `Process::stop_core` in this incarnation.
    pub(crate) stopped_cores: BTreeSet<usize>,
    /// What the process is for: fault workloads never kill testers.
    pub(crate) role: crate::process::Role,
    /// The call that spawned the process, which reports name as the spawn
    /// site of its main task.
    pub(crate) spawned_at: Option<&'static std::panic::Location<'static>>,
}

impl fmt::Debug for Cluster {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cluster")
            .field("datacenters", &self.datacenters.len())
            .field(
                "machines",
                &self
                    .machines
                    .iter()
                    .map(|m| (&m.name, m.ip, m.up))
                    .collect::<Vec<_>>(),
            )
            .field(
                "processes",
                &self
                    .processes
                    .iter()
                    .map(|p| (&p.name, p.machine, p.incarnation, p.alive))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Cluster {
    pub(crate) fn add_datacenter(&mut self) -> Datacenter {
        let id = u8::try_from(self.datacenters.len()).expect("at most 256 datacenters");
        self.datacenters.push(DatacenterState {
            machines: Vec::new(),
        });
        Datacenter(u32::from(id))
    }

    /// The datacenter used when none is given, created on first use.
    pub(crate) fn default_datacenter(&mut self) -> Datacenter {
        if self.datacenters.is_empty() {
            self.add_datacenter()
        } else {
            Datacenter(0)
        }
    }

    pub(crate) fn add_machine(&mut self, name: String, datacenter: Datacenter) -> Machine {
        let id = Machine(u32::try_from(self.machines.len()).expect("too many machines"));
        let name = if name.is_empty() {
            format!("machine-{}", id.0)
        } else {
            name
        };
        let dc = self
            .datacenters
            .get_mut(datacenter.0 as usize)
            .expect("no such datacenter");
        // Machines are numbered from 1 within their datacenter, so that
        // 10.<dc>.0.x stays free.
        let index = u8::try_from(dc.machines.len() + 1)
            .ok()
            .filter(|&i| i < 255)
            .expect("at most 254 machines per datacenter");
        dc.machines.push(id);
        self.machines.push(MachineState {
            name,
            datacenter,
            ip: IpAddr::V4(Ipv4Addr::new(10, datacenter.0 as u8, index, 1)),
            ip6: Ipv6Addr::new(0xfd00, 0, 0, 0, 0, datacenter.0 as u16, u16::from(index), 1),
            up: true,
            processes: Vec::new(),
        });
        id
    }

    pub(crate) fn add_process(
        &mut self,
        name: String,
        machine: Machine,
        main: Main,
        cores: usize,
    ) -> Process {
        let id = Process(u32::try_from(self.processes.len()).expect("too many processes"));
        let name = if name.is_empty() {
            format!("process-{}", id.0)
        } else {
            name
        };
        self.machine_mut(machine).processes.push(id);
        self.processes.push(ProcessState {
            name,
            machine,
            main,
            incarnation: 0,
            alive: false,
            cores,
            runtimes: Vec::new(),
            stopped_cores: BTreeSet::new(),
            role: crate::process::Role::default(),
            spawned_at: None,
        });
        id
    }

    /// Changes whenever [`runtimes`](Self::runtimes) would return another
    /// list.
    pub(crate) fn runtimes_version(&self) -> u64 {
        self.runtimes_version
    }

    /// Gives `process` its runtimes, one per core, at its first boot.
    pub(crate) fn set_runtimes(&mut self, process: Process, runtimes: Vec<Runtime>) {
        self.process_mut(process).runtimes = runtimes;
        self.runtimes_version += 1;
    }

    /// The runtime of every core of every process that has booted, in process
    /// and core order.
    pub(crate) fn runtimes(&self) -> Vec<((Process, usize), Runtime)> {
        self.processes
            .iter()
            .enumerate()
            .flat_map(|(id, p)| {
                p.runtimes
                    .iter()
                    .enumerate()
                    .map(move |(core, rt)| ((Process(id as u32), core), rt.clone()))
            })
            .collect()
    }

    /// Takes every process runtime out, to drop them.
    pub(crate) fn take_runtimes(&mut self) -> Vec<Runtime> {
        self.runtimes_version += 1;
        self.processes
            .iter_mut()
            .flat_map(|p| std::mem::take(&mut p.runtimes))
            .collect()
    }

    pub(crate) fn machines_of(&self, datacenter: Datacenter) -> Vec<Machine> {
        self.datacenters[datacenter.0 as usize].machines.clone()
    }

    /// The first machine named `name`, if any.
    pub(crate) fn machine_named(&self, name: &str) -> Option<Machine> {
        let index = self.machines.iter().position(|m| m.name == name)?;
        Some(Machine(
            u32::try_from(index).expect("machine numbers fit a u32"),
        ))
    }

    /// The first process named `name`, if any.
    pub(crate) fn process_named(&self, name: &str) -> Option<Process> {
        let index = self.processes.iter().position(|p| p.name == name)?;
        Some(Process(
            u32::try_from(index).expect("process numbers fit a u32"),
        ))
    }

    pub(crate) fn machine(&self, machine: Machine) -> &MachineState {
        &self.machines[machine.0 as usize]
    }

    pub(crate) fn machine_mut(&mut self, machine: Machine) -> &mut MachineState {
        &mut self.machines[machine.0 as usize]
    }

    pub(crate) fn process(&self, process: Process) -> &ProcessState {
        &self.processes[process.0 as usize]
    }

    pub(crate) fn process_mut(&mut self, process: Process) -> &mut ProcessState {
        &mut self.processes[process.0 as usize]
    }
}

/// The task tag of one incarnation of a process.
pub(crate) fn tag(process: Process, incarnation: u32) -> TaskTag {
    TaskTag(((u64::from(process.0) + 1) << INCARNATION_BITS) | u64::from(incarnation))
}

/// The process a task tag belongs to, if any.
pub(crate) fn process_of(tag: TaskTag) -> Option<Process> {
    let id = (tag.0 >> INCARNATION_BITS).checked_sub(1)?;
    u32::try_from(id).ok().map(Process)
}

/// Whether `incarnation` still fits in a task tag.
pub(crate) fn incarnation_fits(incarnation: u32) -> bool {
    incarnation < 1 << INCARNATION_BITS
}
