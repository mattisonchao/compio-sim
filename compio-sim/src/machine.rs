//! Simulated machines and datacenters.
//!
//! A [`Machine`] has an IPv4 and an IPv6 address and runs
//! [processes](crate::process). A [`Datacenter`] groups machines. Both can
//! crash and reboot as a unit: [`kill`] crashes every process of a machine,
//! and [`reboot`] boots them all again.
//!
//! ```
//! use compio_sim::{machine, process};
//!
//! let mut sim = compio_sim::Builder::new().build().unwrap();
//! sim.block_on(async {
//!     let dc = machine::add_datacenter();
//!     let host = machine::add("db-1", dc);
//!     assert_eq!(host.ip().to_string(), "10.0.1.1");
//!     assert_eq!(host.ip6().to_string(), "fd00::1:1");
//!
//!     let server = process::spawn_on(host, "server", || std::future::pending());
//!     let sidecar = process::spawn_on(host, "sidecar", || std::future::pending());
//!     machine::kill(host);
//!     assert!(!process::is_alive(server) && !process::is_alive(sidecar));
//!     machine::reboot(host);
//!     assert!(process::is_alive(server) && process::is_alive(sidecar));
//! })
//! .unwrap();
//! ```
//!
//! The functions panic when called outside a simulation.

use std::net::{IpAddr, Ipv6Addr};

use crate::context;
use crate::lifecycle::{self, LifecycleEvent};
use crate::process::{self, Process};

/// A simulated datacenter: a group of machines.
///
/// Datacenters of one simulation are numbered from 0 in the order they were
/// added. Their machines get addresses from `10.<number>.0.0/16` and
/// `fd00::<number>:0:0/96`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Datacenter(pub(crate) u32);

impl Datacenter {
    /// The number of this datacenter within its simulation.
    #[must_use]
    pub fn id(self) -> u32 {
        self.0
    }
}

/// A simulated machine.
///
/// Machines of one simulation are numbered from 0 in the order they were
/// added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Machine(pub(crate) u32);

impl Machine {
    /// The number of this machine within its simulation.
    #[must_use]
    pub fn id(self) -> u32 {
        self.0
    }

    /// The name of the machine, given to [`add`], or `machine-<number>` when
    /// that was empty.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the machine.
    #[must_use]
    pub fn name(self) -> String {
        context::with(|shared| shared.cluster.borrow().machine(self).name.clone())
    }

    /// The IP address of the machine: `10.<datacenter>.<n>.1` for its `n`th
    /// machine in that datacenter, counting from 1.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the machine.
    #[must_use]
    pub fn ip(self) -> IpAddr {
        context::with(|shared| shared.cluster.borrow().machine(self).ip)
    }

    /// The IPv6 address of the machine: `fd00::<datacenter>:<n>:1` for its
    /// `n`th machine in that datacenter, counting from 1.
    ///
    /// With `--cfg compio_sim` the machine is dual-stack: its sockets bind
    /// and receive at either address, and an IPv6 socket bound to `[::]`
    /// takes IPv4 connections and datagrams too (unless `IPV6_V6ONLY` is
    /// set), naming their IPv4 addresses as `::ffff:a.b.c.d`. The machine's
    /// name resolves to its IPv4 address only; register the IPv6 one with
    /// `net::add_host` to resolve it too.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the machine.
    #[must_use]
    pub fn ip6(self) -> Ipv6Addr {
        context::with(|shared| shared.cluster.borrow().machine(self).ip6)
    }

    /// The datacenter of the machine.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the machine.
    #[must_use]
    pub fn datacenter(self) -> Datacenter {
        context::with(|shared| shared.cluster.borrow().machine(self).datacenter)
    }
}

/// Adds a datacenter with no machines.
///
/// # Panics
///
/// Panics past 256 datacenters.
#[must_use]
pub fn add_datacenter() -> Datacenter {
    context::with(|shared| shared.cluster.borrow_mut().add_datacenter())
}

/// Adds a machine named `name` to `datacenter`. It starts up, with no
/// processes. An empty name becomes `machine-<number>`. The trace keeps the
/// name ([`Trace::machine_name`](crate::Trace::machine_name)), and with
/// `--cfg compio_sim` it resolves to the machine's address.
///
/// # Panics
///
/// Panics past 254 machines in one datacenter.
pub fn add(name: impl Into<String>, datacenter: Datacenter) -> Machine {
    let name = name.into();
    context::with(|shared| {
        let machine = shared.cluster.borrow_mut().add_machine(name, datacenter);
        let name = shared.cluster.borrow().machine(machine).name.clone();
        shared.name_machine(machine, &name);
        #[cfg(compio_sim)]
        {
            let (ip, ip6) = {
                let cluster = shared.cluster.borrow();
                let state = cluster.machine(machine);
                (state.ip, state.ip6)
            };
            let IpAddr::V4(ip4) = ip else {
                unreachable!("machines have IPv4 addresses")
            };
            shared.world().with_state(|st| {
                st.net
                    .add_machine(crate::world::Host::of(machine), ip4, ip6);
                st.net.add_host(&name, ip);
            });
        }
        machine
    })
}

/// The first machine added with the name `name`, if any. Machines keep
/// their names while they are down.
///
/// # Panics
///
/// Panics outside a simulation.
#[must_use]
pub fn by_name(name: &str) -> Option<Machine> {
    context::with(|shared| shared.cluster.borrow().machine_named(name))
}

/// Whether `machine` is up.
#[must_use]
pub fn is_up(machine: Machine) -> bool {
    context::with(|shared| shared.cluster.borrow().machine(machine).up)
}

/// The machine the calling task runs on, or `None` outside any process.
pub fn current() -> Option<Machine> {
    process::current().map(Process::machine)
}

/// Crashes `machine`, as a power loss: kills every process on it and keeps
/// it down until [`reboot`]. Does nothing if it is already down.
///
/// With `--cfg compio_sim`, its sockets vanish without a FIN or RST. While
/// it is down it still answers what reaches it, as a machine with no
/// sockets would: a connect to it is refused, data sent to it resets the
/// connection, and a datagram to it draws a refusal. A peer that sends no
/// data (a FIN included) stays half-open, until its own timeouts.
/// A machine without power would answer nothing: to test such a silent
/// outage, cut the machine off with `net::partition` and heal only after it
/// boots again. Its disk loses what was not synced, as
/// `fs::Disk::power_loss` does. Its disk ops still in flight are cut: they
/// fail with `EIO`, and a write of them never lands.
pub fn kill(machine: Machine) {
    let Some(processes) = context::with(|shared| {
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.machine_mut(machine);
        if !state.up {
            return None;
        }
        state.up = false;
        Some(state.processes.clone())
    }) else {
        return;
    };
    // Power goes first, so that the processes' sockets vanish rather than
    // close.
    #[cfg(compio_sim)]
    {
        context::with(|shared| {
            shared
                .world()
                .with_state(|st| st.power_off(crate::world::Host::of(machine)))
        });
    }
    lifecycle::emit(LifecycleEvent::PowerLoss(machine));
    for process in processes {
        process::kill(process);
    }
}

/// Crashes `machine` if it is up, then boots it and every process on it.
pub fn reboot(machine: Machine) {
    kill(machine);
    let processes = context::with(|shared| {
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.machine_mut(machine);
        state.up = true;
        state.processes.clone()
    });
    #[cfg(compio_sim)]
    context::with(|shared| {
        shared
            .world()
            .with_state(|st| st.power_on(crate::world::Host::of(machine)))
    });
    lifecycle::emit(LifecycleEvent::MachineBoot(machine));
    // A `MachineBoot` callback may have booted some already.
    for process in processes {
        if !process::is_alive(process) {
            process::boot(process);
        }
    }
}

/// Replaces the disk of `machine` with an empty one, as when a failed machine
/// is swapped for a new one. Crashes the machine first if it is up; it stays
/// down until [`reboot`].
pub fn wipe(machine: Machine) {
    kill(machine);
    #[cfg(compio_sim)]
    context::with(|shared| {
        shared
            .world()
            .with_state(|st| st.wipe(crate::world::Host::of(machine)))
    });
    lifecycle::emit(LifecycleEvent::DiskWipe(machine));
}

/// Crashes every machine of `datacenter`.
pub fn kill_datacenter(datacenter: Datacenter) {
    for machine in machines_of(datacenter) {
        kill(machine);
    }
}

/// Reboots every machine of `datacenter`.
pub fn reboot_datacenter(datacenter: Datacenter) {
    for machine in machines_of(datacenter) {
        reboot(machine);
    }
}

fn machines_of(datacenter: Datacenter) -> Vec<Machine> {
    context::with(|shared| shared.cluster.borrow().machines_of(datacenter))
}
