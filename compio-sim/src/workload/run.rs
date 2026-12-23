//! Running a test spec: drawing a seed's configuration, booting the cluster and driving the workloads through their phases.

mod cx;

pub use self::cx::WorkloadCx;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::ops::RangeInclusive;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use super::spec::{Drawn, Member, Phase, TestSpec};
use super::{Workload, WorkloadError, WorkloadResult};
use crate::machine::{self, Datacenter, Machine};
use crate::process::{self, Process};
use crate::runner::Test;
use crate::{Builder, Error, Sim, context, rand};

/// The stream the configuration of each seed is drawn from.
pub(super) const CONFIG: rand::In = rand::In(crate::Stream::Config);

pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// The result of a workload phase, with the workload's name.
pub(super) type Named = (String, WorkloadResult);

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

pub(super) struct Run {
    pub(super) drawn: Drawn,
    pub(super) members: Vec<(Rc<str>, Process, Machine)>,
    pub(super) datacenters: Vec<Datacenter>,
    pub(super) phase: Cell<Phase>,
    pub(super) start_ends: Cell<Duration>,
    pub(super) duration: Duration,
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

/// Runs a [`TestSpec`] made by `F` once per seed: the [`Test`] behind
/// `#[compio_sim::test]` on a `fn() -> TestSpec`.
#[derive(Debug, Clone, Copy)]
pub struct SpecTest<F>(pub F);

impl<F: Fn() -> TestSpec> Test for SpecTest<F> {
    fn configure(&self, builder: &mut Builder) {
        let spec = (self.0)();
        let limit = spec.time_limit.unwrap_or(Some(
            spec.duration + spec.liveness + Duration::from_secs(3600),
        ));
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
pub(super) struct OnPanic(String);

impl Drop for OnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("compio-sim: drawn configuration: {}", self.0);
        }
    }
}

/// Resets the current run when it ends.
pub(super) struct Current;

impl Drop for Current {
    fn drop(&mut self) {
        CURRENT.with(|run| run.borrow_mut().take());
    }
}

pub(super) fn draw(range: &RangeInclusive<u64>) -> u64 {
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

    // Start, with the faults. Quiescence brings the disks back to how setup
    // left them.
    #[cfg(compio_sim)]
    let disks = DiskSettings::of(&run);
    run.phase.set(Phase::Start);
    run.start_ends.set(crate::time::elapsed() + duration);
    set_buggify(buggify_on);
    {
        // With no workloads, only the duration ends the phase; otherwise it
        // would end at once and the faults would never run.
        let mut full_duration = workloads
            .is_empty()
            .then(|| Box::pin(compio::time::sleep(duration)));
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
            if let Some(sleep) = full_duration.as_mut() {
                if sleep.as_mut().poll(task).is_pending() {
                    return Poll::Pending;
                }
                full_duration = None;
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
    #[cfg(compio_sim)]
    disks.restore();
    quiesce(&run);

    // Checks, within the liveness window.
    run.phase.set(Phase::Check);
    let done: Rc<RefCell<Vec<String>>> = Rc::default();
    let names: Vec<String> = workloads
        .iter()
        .chain(fault_workloads.iter())
        .map(|w| w.name())
        .collect();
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

/// The faults and capacity of each member's disk.
#[cfg(compio_sim)]
struct DiskSettings(Vec<(crate::fs::Disk, crate::fs::DiskFaults, Option<u64>)>);

#[cfg(compio_sim)]
impl DiskSettings {
    /// The settings of the disks of `run`'s members now.
    fn of(run: &Run) -> Self {
        let disks = run.members.iter().map(|(_, _, m)| {
            let disk = crate::fs::Disk::from_machine(*m);
            (disk, disk.faults(), disk.capacity())
        });
        Self(disks.collect())
    }

    /// Puts the settings back, ending the faults set since.
    fn restore(&self) {
        for (disk, faults, capacity) in &self.0 {
            disk.set_faults(faults.clone());
            disk.set_capacity(*capacity);
        }
    }
}

/// Stops every fault and brings back what is down. The disks keep the
/// faults and capacity the caller put back.
pub(super) fn quiesce(run: &Run) {
    #[cfg(compio_sim)]
    crate::net::heal_all();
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
pub(super) fn state_report() -> String {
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

pub(super) fn set_buggify(on: bool) {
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

#[cfg(test)]
mod tests;
