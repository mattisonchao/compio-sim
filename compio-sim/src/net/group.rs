//! [`Group`], the sets of machines network faults apply to.

use std::collections::BTreeSet;

use crate::context;
use crate::machine::{Datacenter, Machine};
use crate::world::Host;

/// A set of machines that network faults apply to: machines, whole
/// datacenters, and the code outside any process.
///
/// Converts from a [`Machine`], a [`Datacenter`], and arrays, slices and
/// vectors of machines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Group {
    machines: BTreeSet<Machine>,
    datacenters: BTreeSet<Datacenter>,
    outside: bool,
    all: bool,
}

impl Group {
    /// The code outside any process: the test body and the workloads that
    /// run on it.
    #[must_use]
    pub fn outside() -> Self {
        Self {
            outside: true,
            ..Self::default()
        }
    }

    /// Every machine, those added later included, and the code outside any
    /// process.
    #[must_use]
    pub fn all() -> Self {
        Self {
            outside: true,
            all: true,
            ..Self::default()
        }
    }

    /// This group and `other`.
    #[must_use]
    pub fn and(mut self, other: impl Into<Group>) -> Self {
        let other = other.into();
        self.machines.extend(other.machines);
        self.datacenters.extend(other.datacenters);
        self.outside |= other.outside;
        self.all |= other.all;
        self
    }

    pub(super) fn hosts(&self) -> BTreeSet<Host> {
        context::with(|shared| {
            let mut machines = self.machines.clone();
            for dc in &self.datacenters {
                machines.extend(shared.cluster.borrow().machines_of(*dc));
            }
            let mut hosts: BTreeSet<Host> = machines.into_iter().map(Host::of).collect();
            if self.all {
                shared
                    .world()
                    .with_state(|st| hosts.extend(st.net.machine_hosts()));
            }
            if self.outside {
                hosts.insert(Host::ROOT);
            }
            hosts
        })
    }
}

impl From<Machine> for Group {
    fn from(machine: Machine) -> Self {
        Self {
            machines: [machine].into(),
            ..Self::default()
        }
    }
}

impl From<Datacenter> for Group {
    fn from(datacenter: Datacenter) -> Self {
        Self {
            datacenters: [datacenter].into(),
            ..Self::default()
        }
    }
}

impl From<&[Machine]> for Group {
    fn from(machines: &[Machine]) -> Self {
        Self {
            machines: machines.iter().copied().collect(),
            ..Self::default()
        }
    }
}

impl From<Vec<Machine>> for Group {
    fn from(machines: Vec<Machine>) -> Self {
        machines.as_slice().into()
    }
}

impl<const N: usize> From<[Machine; N]> for Group {
    fn from(machines: [Machine; N]) -> Self {
        machines.as_slice().into()
    }
}
