//! Workloads and test specs: a cluster, the work it serves, and the faults
//! it suffers, with the shape of all three drawn from the seed.
//!
//! A [`TestSpec`] describes a run:
//!
//! - a [`ClusterSpec`]: datacenters and classes of processes, each process on
//!   a machine of its own;
//! - [`Workload`]s that drive the cluster and check it;
//! - [fault workloads](faults) that break it while the workloads run;
//! - knobs: named values drawn per seed.
//!
//! Each seed draws its own cluster shape, which faults are on, the knob
//! values and whether `buggify!` fires at all (swarm testing), so a sweep
//! of seeds covers many configurations. The run then goes through phases:
//!
//! 1. the cluster boots;
//! 2. **setup**: every workload's [`setup`](Workload::setup), concurrently;
//! 3. **start**: every workload's [`start`](Workload::start), concurrently,
//!    for at most the [duration](TestSpec::duration), with the fault
//!    workloads running alongside. `buggify!` fires only in this phase;
//! 4. **quiescence**: the faults stop. The network heals, disk faults turn
//!    off, and every machine and process that is down boots again;
//! 5. **check**: every workload's [`check`](Workload::check), which must all
//!    finish within the [liveness window](TestSpec::liveness). A cluster
//!    that does not recover in time fails the run as stuck, with a report of
//!    its state.
//!
//! The workloads run outside any process (on the "tester"), and are never
//! killed. A failure prints the seed and the drawn configuration.
//!
//! ```
//! use std::time::Duration;
//!
//! use compio_sim::workload::{ClusterSpec, Member, TestSpec, Workload, WorkloadCx, WorkloadResult};
//!
//! struct Ping;
//!
//! impl Workload for Ping {
//!     fn name(&self) -> String {
//!         "Ping".into()
//!     }
//!
//!     async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
//!         while cx.is_running() {
//!             compio::time::sleep(Duration::from_millis(cx.knob("ping_ms"))).await;
//!         }
//!         Ok(())
//!     }
//! }
//!
//! fn spec() -> TestSpec {
//!     TestSpec::new()
//!         .cluster(ClusterSpec::new().class("server", 1..=3, |_: Member| std::future::pending()))
//!         .workload(Ping)
//!         .knob("ping_ms", 10..=100)
//!         .duration(Duration::from_secs(10))
//! }
//!
//! compio_sim::runner::Config::default().run_test("ping", &compio_sim::workload::SpecTest(spec));
//! ```
//!
//! With the `macros` feature, `#[compio_sim::test]` on a `fn() -> TestSpec`
//! does the same.

pub mod faults;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, poll_fn};
use std::ops::RangeInclusive;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

pub use self::faults::Faults;
use crate::machine::{self, Datacenter, Machine};
use crate::process::{self, Process, Role};
use crate::runner::Test;
use crate::{Builder, Error, Sim, context, rand};

/// The error a workload fails with.
pub type WorkloadError = Box<dyn std::error::Error>;

/// What a workload phase returns.
pub type WorkloadResult = Result<(), WorkloadError>;

/// Work a test runs against the cluster, in phases.
///
/// Workloads run on one thread, so their futures need not be `Send`.
#[allow(async_fn_in_trait, reason = "the simulation is single-threaded")]
pub trait Workload: 'static {
    /// A name for reports.
    fn name(&self) -> String;

    /// Prepares the cluster, before any fault. Does nothing by default.
    async fn setup(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let _ = cx;
        Ok(())
    }

    /// Runs the work, while faults are injected. It is dropped where it waits
    /// once the [duration](TestSpec::duration) is over; return earlier, or
    /// loop while [`WorkloadCx::is_running`].
    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult;

    /// Checks the outcome once the faults stopped and the cluster was
    /// restored. It must finish within the [liveness
    /// window](TestSpec::liveness). Does nothing by default.
    async fn check(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let _ = cx;
        Ok(())
    }
}

/// The stream the configuration of each seed is drawn from.
const CONFIG: rand::In = rand::In(crate::Stream::Config);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// The result of a workload phase, with the workload's name.
type Named = (String, WorkloadResult);

/// A [`Workload`] behind a pointer.
pub(crate) trait DynWorkload {
    fn name(&self) -> String;
    fn setup<'a>(&'a mut self, cx: &'a WorkloadCx) -> BoxFuture<'a, WorkloadResult>;
    fn start<'a>(&'a mut self, cx: &'a WorkloadCx) -> BoxFuture<'a, WorkloadResult>;
    fn check<'a>(&'a mut self, cx: &'a WorkloadCx) -> BoxFuture<'a, WorkloadResult>;
}

impl<W: Workload> DynWorkload for W {
    fn name(&self) -> String {
        Workload::name(self)
    }

    fn setup<'a>(&'a mut self, cx: &'a WorkloadCx) -> BoxFuture<'a, WorkloadResult> {
        Box::pin(Workload::setup(self, cx))
    }

    fn start<'a>(&'a mut self, cx: &'a WorkloadCx) -> BoxFuture<'a, WorkloadResult> {
        Box::pin(Workload::start(self, cx))
    }

    fn check<'a>(&'a mut self, cx: &'a WorkloadCx) -> BoxFuture<'a, WorkloadResult> {
        Box::pin(Workload::check(self, cx))
    }
}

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
    class: Rc<str>,
    index: usize,
    peers: Rc<[String]>,
    machine: Machine,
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

type MainFactory = Rc<dyn Fn(Member) -> BoxFuture<'static, ()>>;

struct ClassSpec {
    name: Rc<str>,
    count: RangeInclusive<usize>,
    main: MainFactory,
    role: Role,
}

/// The shape of a cluster: datacenters and classes of processes. Each
/// process runs on a machine of its own, in a datacenter drawn from the
/// seed.
#[derive(Default)]
pub struct ClusterSpec {
    datacenters: Option<RangeInclusive<u32>>,
    classes: Vec<ClassSpec>,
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

type Configure = Box<dyn Fn(&mut Builder)>;

/// A simulated test: a cluster, workloads, faults and knobs, drawn per seed.
///
/// See the [module documentation](self).
pub struct TestSpec {
    cluster: ClusterSpec,
    workloads: Vec<Box<dyn DynWorkload>>,
    faults: Faults,
    knobs: Vec<(String, RangeInclusive<u64>)>,
    duration: Duration,
    liveness: Duration,
    buggify: f64,
    time_limit: Option<Duration>,
    configure: Option<Configure>,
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
    /// with [`WorkloadCx::knob`], or [`knob`] from the cluster's code.
    #[must_use]
    pub fn knob(mut self, name: &str, range: RangeInclusive<u64>) -> Self {
        self.knobs.push((name.to_owned(), range));
        self
    }

    /// Sets how long the start phase lasts at most. 30 s by default.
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

    /// Fails a run whose virtual time passes `limit`. By default the limit
    /// is an hour beyond the start phase and the liveness window.
    #[must_use]
    pub fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = Some(limit);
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

struct Run {
    drawn: Drawn,
    members: Vec<(Rc<str>, Process, Machine)>,
    datacenters: Vec<Datacenter>,
    phase: Cell<Phase>,
    start_ends: Cell<Duration>,
    duration: Duration,
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Run>>> = const { RefCell::new(None) };
}

/// The value the running test drew for the knob `name`, or `None` outside a
/// [`TestSpec`] run or for a knob it did not declare.
#[must_use]
pub fn knob(name: &str) -> Option<u64> {
    CURRENT.with(|run| {
        run.borrow()
            .as_ref()
            .and_then(|run| run.drawn.knobs.get(name).copied())
    })
}

/// What a workload can reach of the run: the cluster, the knobs, the phase.
pub struct WorkloadCx {
    run: Rc<Run>,
}

impl fmt::Debug for WorkloadCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkloadCx")
            .field("drawn", &self.run.drawn)
            .field("phase", &self.run.phase.get())
            .finish_non_exhaustive()
    }
}

impl WorkloadCx {
    /// The configuration this seed drew.
    #[must_use]
    pub fn drawn(&self) -> &Drawn {
        &self.run.drawn
    }

    /// The value drawn for the knob `name`.
    ///
    /// # Panics
    ///
    /// Panics if the spec did not declare it.
    #[must_use]
    pub fn knob(&self, name: &str) -> u64 {
        match self.run.drawn.knobs.get(name) {
            Some(v) => *v,
            None => panic!("compio-sim: the test spec has no knob {name:?}"),
        }
    }

    /// The classes of the cluster, in the order the spec added them.
    #[must_use]
    pub fn classes(&self) -> Vec<String> {
        self.run
            .drawn
            .classes
            .iter()
            .map(|(c, _)| c.clone())
            .collect()
    }

    /// The processes of `class`, by index.
    #[must_use]
    pub fn processes(&self, class: &str) -> Vec<Process> {
        self.members()
            .filter(|(c, _, _)| &**c == class)
            .map(|(_, p, _)| p)
            .collect()
    }

    /// The machines of the processes of `class`, by index.
    #[must_use]
    pub fn machines(&self, class: &str) -> Vec<Machine> {
        self.members()
            .filter(|(c, _, _)| &**c == class)
            .map(|(_, _, m)| m)
            .collect()
    }

    /// Every process of the cluster.
    #[must_use]
    pub fn all_processes(&self) -> Vec<Process> {
        self.members().map(|(_, p, _)| p).collect()
    }

    /// Every machine of the cluster.
    #[must_use]
    pub fn all_machines(&self) -> Vec<Machine> {
        self.members().map(|(_, _, m)| m).collect()
    }

    /// The class of `process`, if it belongs to the cluster.
    #[must_use]
    pub fn class_of(&self, process: Process) -> Option<String> {
        self.members()
            .find(|(_, p, _)| *p == process)
            .map(|(c, _, _)| c.to_string())
    }

    /// The datacenters of the cluster.
    #[must_use]
    pub fn datacenters(&self) -> &[Datacenter] {
        &self.run.datacenters
    }

    /// The phase the run is in.
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.run.phase.get()
    }

    /// Whether fault workloads are injecting faults: the start phase.
    #[must_use]
    pub fn faults_active(&self) -> bool {
        self.phase() == Phase::Start
    }

    /// Whether the start phase is on and its duration not over yet.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.phase() == Phase::Start && crate::time::elapsed() < self.run.start_ends.get()
    }

    /// The most the start phase lasts.
    #[must_use]
    pub fn duration(&self) -> Duration {
        self.run.duration
    }

    fn members(&self) -> impl Iterator<Item = (Rc<str>, Process, Machine)> + '_ {
        self.run.members.iter().cloned()
    }
}

/// Runs a [`TestSpec`] made by `F` once per seed: the [`Test`] behind
/// `#[compio_sim::test]` on a `fn() -> TestSpec`.
#[derive(Debug, Clone, Copy)]
pub struct SpecTest<F>(pub F);

impl<F: Fn() -> TestSpec> Test for SpecTest<F> {
    fn configure(&self, builder: &mut Builder) {
        let spec = (self.0)();
        let limit = spec
            .time_limit
            .unwrap_or(spec.duration + spec.liveness + Duration::from_secs(3600));
        builder.time_limit(limit);
        if let Some(configure) = &spec.configure {
            configure(builder);
        }
    }

    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        let spec = (self.0)();
        sim.block_on(execute(spec))
    }
}

/// Prints the drawn configuration if the run panics.
struct OnPanic(String);

impl Drop for OnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("compio-sim: drawn configuration: {}", self.0);
        }
    }
}

/// Resets the current run when it ends.
struct Current;

impl Drop for Current {
    fn drop(&mut self) {
        CURRENT.with(|run| run.borrow_mut().take());
    }
}

fn draw(range: &RangeInclusive<u64>) -> u64 {
    CONFIG.range(*range.start()..range.end().saturating_add(1))
}

async fn execute(spec: TestSpec) {
    let TestSpec {
        cluster,
        mut workloads,
        faults,
        knobs,
        duration,
        liveness,
        buggify,
        ..
    } = spec;

    // Draw the configuration first, in a fixed order.
    let dcs = cluster.datacenters.clone().map_or(1, |r| {
        draw(&(u64::from(*r.start())..=u64::from(*r.end()))) as u32
    });
    let counts: Vec<usize> = cluster
        .classes
        .iter()
        .map(|c| draw(&(c.count.start().to_owned() as u64..=*c.count.end() as u64)) as usize)
        .collect();
    let mut fault_workloads = Vec::new();
    let mut fault_names = Vec::new();
    for (fault, p) in faults.into_entries() {
        if CONFIG.chance(p) {
            fault_names.push(fault.name());
            fault_workloads.push(fault);
        }
    }
    let knobs: BTreeMap<String, u64> = knobs.iter().map(|(k, r)| (k.clone(), draw(r))).collect();
    let buggify_on = CONFIG.chance(buggify);
    let drawn = Drawn {
        datacenters: dcs,
        classes: cluster
            .classes
            .iter()
            .zip(&counts)
            .map(|(c, n)| (c.name.to_string(), *n))
            .collect(),
        faults: fault_names,
        knobs,
        buggify: buggify_on,
    };
    let _on_panic = OnPanic(drawn.to_string());
    set_buggify(false);

    // Boot the cluster.
    let datacenters: Vec<Datacenter> = (0..dcs).map(|_| machine::add_datacenter()).collect();
    let mut members = Vec::new();
    for (class, &n) in cluster.classes.iter().zip(&counts) {
        let peers: Rc<[String]> = (0..n).map(|i| format!("{}-{i}", class.name)).collect();
        for index in 0..n {
            let dc = *CONFIG
                .choose(&datacenters)
                .expect("at least one datacenter");
            let m = machine::add(peers[index].clone(), dc);
            let member = Member {
                class: class.name.clone(),
                index,
                peers: peers.clone(),
                machine: m,
            };
            let main = class.main.clone();
            let p = process::Builder::new(peers[index].clone())
                .machine(m)
                .role(class.role)
                .spawn(move || main(member.clone()));
            members.push((class.name.clone(), p, m));
        }
    }

    let run = Rc::new(Run {
        drawn,
        members,
        datacenters,
        phase: Cell::new(Phase::Setup),
        start_ends: Cell::new(Duration::MAX),
        duration,
    });
    CURRENT.with(|current| *current.borrow_mut() = Some(run.clone()));
    let _current = Current;
    let cx = WorkloadCx { run: run.clone() };
    let fail = |name: &str, phase: Phase, e: WorkloadError| -> ! {
        panic!("compio-sim: workload `{name}` failed in the {phase:?} phase: {e}")
    };

    // Setup.
    let setups = workloads
        .iter_mut()
        .chain(fault_workloads.iter_mut())
        .map(|w| {
            let name = w.name();
            let cx = &cx;
            Box::pin(async move { (name, w.setup(cx).await) }) as BoxFuture<'_, Named>
        })
        .collect();
    for (name, res) in join_all(setups).await {
        if let Err(e) = res {
            fail(&name, Phase::Setup, e);
        }
    }

    // Start, with the faults.
    run.phase.set(Phase::Start);
    run.start_ends.set(crate::time::elapsed() + duration);
    set_buggify(buggify_on);
    {
        let mut work = pin!(join_all(starts(&mut workloads, &cx, duration)));
        let mut chaos = Some(Box::pin(join_all(starts(
            &mut fault_workloads,
            &cx,
            duration,
        ))));
        let results = poll_fn(|task| {
            if let Some(f) = chaos.as_mut()
                && let Poll::Ready(results) = f.as_mut().poll(task)
            {
                chaos = None;
                for (name, res) in results {
                    if let Err(e) = res {
                        fail(&name, Phase::Start, e);
                    }
                }
            }
            work.as_mut().poll(task)
        })
        .await;
        // Faults end with the work.
        drop(chaos);
        for (name, res) in results {
            if let Err(e) = res {
                fail(&name, Phase::Start, e);
            }
        }
    }

    // Quiescence.
    run.phase.set(Phase::Quiescence);
    set_buggify(false);
    quiesce(&run);

    // Checks, within the liveness window.
    run.phase.set(Phase::Check);
    let done: Rc<RefCell<Vec<String>>> = Rc::default();
    let names: Vec<String> = workloads.iter().map(|w| w.name()).collect();
    let checks = workloads
        .iter_mut()
        .chain(fault_workloads.iter_mut())
        .map(|w| {
            let name = w.name();
            let (cx, done) = (&cx, done.clone());
            Box::pin(async move {
                let res = w.check(cx).await;
                done.borrow_mut().push(name.clone());
                (name, res)
            }) as BoxFuture<'_, Named>
        })
        .collect();
    match compio::time::timeout(liveness, join_all(checks)).await {
        Ok(results) => {
            for (name, res) in results {
                if let Err(e) = res {
                    fail(&name, Phase::Check, e);
                }
            }
        }
        Err(_) => {
            let done = done.borrow();
            let stuck: Vec<_> = names.iter().filter(|n| !done.contains(n)).collect();
            panic!(
                "compio-sim: stuck: the checks of {stuck:?} did not finish within the liveness \
                 window of {liveness:?} after the faults stopped\n{}",
                state_report(),
            );
        }
    }
}

/// Stops every fault and brings back what is down.
fn quiesce(run: &Run) {
    #[cfg(compio_sim)]
    {
        crate::net::heal_all();
        for (_, _, m) in &run.members {
            let disk = crate::fs::Disk::of(*m);
            disk.set_faults(crate::fs::DiskFaults::new());
            disk.set_capacity(None);
        }
    }
    for (_, _, m) in &run.members {
        if !machine::is_up(*m) {
            machine::reboot(*m);
        }
    }
    for (_, p, _) in &run.members {
        if !process::is_alive(*p) {
            process::restart(*p);
        }
    }
}

/// The state of the cluster and the last events, for a stuck run.
fn state_report() -> String {
    context::with(|shared| {
        let trace = shared.trace();
        let events = trace.events();
        let tail = &events[events.len().saturating_sub(20)..];
        let mut report = format!(
            "virtual time: {:?}\ncluster: {:?}\nlast events:\n",
            shared.clock.elapsed(),
            shared.cluster.borrow()
        );
        for event in tail {
            report.push_str(&format!("  {event}\n"));
        }
        report
    })
}

fn set_buggify(on: bool) {
    #[cfg(compio_sim)]
    context::with(|shared| shared.buggify.set_enabled(on));
    #[cfg(not(compio_sim))]
    let _ = on;
}

/// Polls every future until all are done, and returns their outputs in
/// order.
async fn join_all<'a, T>(futures: Vec<BoxFuture<'a, T>>) -> Vec<T> {
    let mut slots: Vec<(BoxFuture<'a, T>, Option<T>)> =
        futures.into_iter().map(|f| (f, None)).collect();
    poll_fn(|task| {
        let mut pending = false;
        for (future, out) in &mut slots {
            if out.is_none() {
                match future.as_mut().poll(task) {
                    Poll::Ready(v) => *out = Some(v),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    slots
        .into_iter()
        .map(|(_, out)| out.expect("every future finished"))
        .collect()
}

/// The start phase of each of `workloads`, cut off after `duration`.
fn starts<'a>(
    workloads: &'a mut [Box<dyn DynWorkload>],
    cx: &'a WorkloadCx,
    duration: Duration,
) -> Vec<BoxFuture<'a, Named>> {
    workloads
        .iter_mut()
        .map(|w| {
            let name = w.name();
            Box::pin(async move {
                match compio::time::timeout(duration, w.start(cx)).await {
                    Ok(res) => (name, res),
                    Err(_) => (name, Ok(())),
                }
            }) as BoxFuture<'a, Named>
        })
        .collect()
}
