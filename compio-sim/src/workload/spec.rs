//! What a test declares: its cluster, its workloads and the ranges each seed draws from.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::time::Duration;

use super::run::{BoxFuture, DynWorkload};
use super::{Faults, Workload};
use crate::Builder;
use crate::machine::Machine;
use crate::process::Role;

/// The phase a run is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Phase {
    /// The workloads prepare the cluster.
    Setup,
    /// The workloads run, and faults are injected.
    Start,
    /// The faults stopped; the cluster is being restored.
    Quiescence,
    /// The workloads check the outcome.
    Check,
}

/// A process of a [`ClusterSpec`] class, as its `main` sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub(super) class: Rc<str>,
    pub(super) index: usize,
    pub(super) peers: Rc<[String]>,
    pub(super) machine: Machine,
}

impl Member {
    /// The class of the process.
    #[must_use]
    pub fn class(&self) -> &str {
        &self.class
    }

    /// The index of the process within its class, from 0.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// The name of the process and of its machine, `<class>-<index>`. It
    /// resolves to the machine's address.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.peers[self.index]
    }

    /// The names of every process of the class, this one included, by index.
    #[must_use]
    pub fn peers(&self) -> &[String] {
        &self.peers
    }

    /// The machine of the process.
    #[must_use]
    pub fn machine(&self) -> Machine {
        self.machine
    }
}

pub(super) type MainFactory = Rc<dyn Fn(Member) -> BoxFuture<'static, ()>>;

pub(super) struct ClassSpec {
    pub(super) name: Rc<str>,
    pub(super) count: RangeInclusive<usize>,
    pub(super) main: MainFactory,
    pub(super) role: Role,
}

/// The shape of a cluster: datacenters and classes of processes. Each
/// process runs on a machine of its own, in a datacenter drawn from the
/// seed.
#[derive(Default)]
pub struct ClusterSpec {
    pub(super) datacenters: Option<RangeInclusive<u32>>,
    pub(super) classes: Vec<ClassSpec>,
}

impl fmt::Debug for ClusterSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClusterSpec")
            .field("datacenters", &self.datacenters)
            .field(
                "classes",
                &self
                    .classes
                    .iter()
                    .map(|c| (&*c.name, &c.count))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ClusterSpec {
    /// One datacenter and no processes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Draws the number of datacenters from `range` per seed. One by default.
    ///
    /// # Panics
    ///
    /// Panics if the range is empty or starts at zero.
    #[must_use]
    pub fn datacenters(mut self, range: RangeInclusive<u32>) -> Self {
        assert!(
            *range.start() >= 1 && range.start() <= range.end(),
            "compio-sim: a cluster needs at least one datacenter"
        );
        self.datacenters = Some(range);
        self
    }

    /// Adds a class of tester processes, which drive or check the cluster
    /// from inside it: like [`class`](Self::class), but with the
    /// [`Role::Tester`], so fault workloads never kill them (network faults
    /// still reach their machines).
    ///
    /// # Panics
    ///
    /// Panics as [`class`](Self::class) does.
    #[must_use]
    pub fn testers<F, Fut>(mut self, name: &str, count: RangeInclusive<usize>, main: F) -> Self
    where
        F: Fn(Member) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        self = self.class(name, count, main);
        self.classes.last_mut().expect("just added").role = Role::Tester;
        self
    }

    /// Adds a class of processes: between `count.start()` and `count.end()`
    /// of them, drawn per seed, each running `main` with its [`Member`] at
    /// every boot.
    ///
    /// # Panics
    ///
    /// Panics if the range is empty.
    #[must_use]
    pub fn class<F, Fut>(mut self, name: &str, count: RangeInclusive<usize>, main: F) -> Self
    where
        F: Fn(Member) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        assert!(
            count.start() <= count.end(),
            "compio-sim: class {name:?} has an empty count range"
        );
        self.classes.push(ClassSpec {
            name: name.into(),
            count,
            main: Rc::new(move |member| Box::pin(main(member))),
            role: Role::Server,
        });
        self
    }
}

pub(super) type Configure = Box<dyn Fn(&mut Builder)>;

/// A simulated test: a cluster, workloads, faults and knobs, drawn per seed.
///
/// See the [module documentation](super).
pub struct TestSpec {
    pub(super) cluster: ClusterSpec,
    pub(super) workloads: Vec<Box<dyn DynWorkload>>,
    pub(super) faults: Faults,
    pub(super) knobs: Vec<(String, RangeInclusive<u64>)>,
    pub(super) duration: Duration,
    pub(super) liveness: Duration,
    pub(super) buggify: f64,
    // `None` until the spec sets it, then the limit or `None` for none.
    pub(super) time_limit: Option<Option<Duration>>,
    pub(super) configure: Option<Configure>,
}

impl fmt::Debug for TestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestSpec")
            .field("cluster", &self.cluster)
            .field(
                "workloads",
                &self.workloads.iter().map(|w| w.name()).collect::<Vec<_>>(),
            )
            .field("faults", &self.faults)
            .field("knobs", &self.knobs)
            .field("duration", &self.duration)
            .field("liveness", &self.liveness)
            .finish_non_exhaustive()
    }
}

impl Default for TestSpec {
    fn default() -> Self {
        Self::new()
    }
}

impl TestSpec {
    /// An empty cluster, no workloads and no faults; the start phase lasts
    /// 30 s, the liveness window 60 s, and `buggify!` is on for half the
    /// seeds.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cluster: ClusterSpec::new(),
            workloads: Vec::new(),
            faults: Faults::none(),
            knobs: Vec::new(),
            duration: Duration::from_secs(30),
            liveness: Duration::from_secs(60),
            buggify: 0.5,
            time_limit: None,
            configure: None,
        }
    }

    /// Sets the cluster.
    #[must_use]
    pub fn cluster(mut self, cluster: ClusterSpec) -> Self {
        self.cluster = cluster;
        self
    }

    /// Adds a workload.
    #[must_use]
    pub fn workload(mut self, workload: impl Workload) -> Self {
        self.workloads.push(Box::new(workload));
        self
    }

    /// Adds fault workloads, each on with its probability per seed.
    #[must_use]
    pub fn faults(mut self, faults: Faults) -> Self {
        self.faults.extend(faults);
        self
    }

    /// Declares a knob whose value is drawn from `range` per seed. Read it
    /// with [`WorkloadCx::knob`](super::WorkloadCx::knob), or [`knob`](super::knob)
    /// from the cluster's code.
    #[must_use]
    pub fn knob(mut self, name: &str, range: RangeInclusive<u64>) -> Self {
        self.knobs.push((name.to_owned(), range));
        self
    }

    /// Sets how long the start phase lasts at most. 30 s by default. The
    /// phase ends early once every workload's `start` has returned; with no
    /// workloads, it lasts the whole duration, so the faults run for it.
    #[must_use]
    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }

    /// Sets how long the checks may take once the faults stopped before the
    /// run fails as stuck. 60 s by default.
    #[must_use]
    pub fn liveness(mut self, window: Duration) -> Self {
        self.liveness = window;
        self
    }

    /// Sets the probability that `buggify!` fires at all in a seed's start
    /// phase. 0.5 by default; 0 turns it off.
    #[must_use]
    pub fn buggify(mut self, p: f64) -> Self {
        self.buggify = p;
        self
    }

    /// Fails a run whose virtual time passes `limit`; `None` lets it run
    /// without limit. By default the limit is an hour beyond the start phase
    /// and the liveness window.
    #[must_use]
    pub fn time_limit(mut self, limit: impl Into<Option<Duration>>) -> Self {
        self.time_limit = Some(limit.into());
        self
    }

    /// Adjusts the simulation before it is built, for settings the spec has
    /// no method for.
    #[must_use]
    pub fn configure(mut self, f: impl Fn(&mut Builder) + 'static) -> Self {
        self.configure = Some(Box::new(f));
        self
    }
}

/// The configuration a seed drew.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Drawn {
    /// The number of datacenters.
    pub datacenters: u32,
    /// The number of processes of each class.
    pub classes: Vec<(String, usize)>,
    /// The fault workloads that are on.
    pub faults: Vec<String>,
    /// The value of each knob.
    pub knobs: BTreeMap<String, u64>,
    /// Whether `buggify!` may fire in the start phase.
    pub buggify: bool,
}

impl fmt::Display for Drawn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "datacenters: {}; processes:", self.datacenters)?;
        for (class, n) in &self.classes {
            write!(f, " {class} x{n}")?;
        }
        write!(f, "; faults: [{}]", self.faults.join(", "))?;
        write!(f, "; knobs: {{")?;
        for (i, (k, v)) in self.knobs.iter().enumerate() {
            write!(f, "{}{k}: {v}", if i == 0 { "" } else { ", " })?;
        }
        write!(
            f,
            "}}; buggify: {}",
            if self.buggify { "on" } else { "off" }
        )
    }
}
