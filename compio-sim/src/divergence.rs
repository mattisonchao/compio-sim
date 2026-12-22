//! The report of where two runs of a seed first differ, and what led there.

use std::fmt::{self, Write};
use std::panic::Location;

use crate::process::Process;
use crate::trace::{Divergence, Event, RuntimeName, TaskName, Trace};

/// Events of context shown before the first difference.
const BEFORE: usize = 5;
/// Events shown after it, from each run.
const AFTER: usize = 3;

/// A runtime: a process's core, or the root runtime (`None`, core 0).
type RuntimeKey = (Option<Process>, usize);

/// Where a task was spawned, if known.
type SpawnSite = Option<&'static Location<'static>>;

/// Where two runs of a seed first differ, with the context a reader needs
/// to find the cause: what each run did there, which task did it and from
/// which call site (when the traces were recorded under the
/// [determinism check](crate::Builder::check_determinism)), the tasks
/// waiting to run when it is a wake or a poll, and the events around it.
///
/// With `--cfg compio_sim`, the report also names where each task it shows
/// was spawned: the call to `compio::runtime::spawn`,
/// [`spawn_on_core`](crate::process::spawn_on_core) or the like, or, for the
/// main task of a process, the call that spawned the process. Spawn sites are
/// kept beside the trace: they are not compared and never change the run.
///
/// Made by [`Trace::divergence_report`]; the runner prints it when a seed
/// fails the determinism check. Its first line is the [`Divergence`], with the
/// names of the processes it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct DivergenceReport {
    divergence: Divergence,
    // The names of the processes its events are about, such as
    // ` (process 0 is "server" on "db-1")`, or empty.
    names: String,
    details: String,
}

impl DivergenceReport {
    pub(crate) fn new(first: &Trace, second: &Trace) -> Option<Self> {
        let divergence = first.first_divergence(second)?;
        let mut details = String::new();
        write_details(&mut details, first, second, divergence)
            .expect("writing to a String cannot fail");
        Some(Self {
            divergence,
            names: first.names_in(&divergence),
            details,
        })
    }

    /// The first differing event.
    #[must_use]
    pub fn divergence(&self) -> Divergence {
        self.divergence
    }
}

impl fmt::Display for DivergenceReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}{}", self.divergence, self.names, self.details)
    }
}

/// The lines after the first: both runs' events at the step, the runnable
/// tasks, and the events before and after.
fn write_details(
    out: &mut String,
    first: &Trace,
    second: &Trace,
    divergence: Divergence,
) -> fmt::Result {
    let step = divergence.step;
    let runs = [("first run", first), ("second run", second)];
    for (label, trace) in runs {
        write!(out, "\n  {label}: ")?;
        match trace.events().get(step) {
            Some(_) => write_event(out, trace, step)?,
            None => out.write_str("end of trace")?,
        }
    }
    let runtime = [divergence.left, divergence.right]
        .into_iter()
        .flatten()
        .find_map(runtime_of);
    if let Some(runtime) = runtime {
        let name = RuntimeName(runtime.0, runtime.1);
        for (label, trace) in runs {
            let runnable: Vec<String> = runnable_after(trace, step, runtime)
                .into_iter()
                .map(|(task, spawned)| match spawned {
                    Some(site) => format!("{} (spawned at {site})", TaskName(task)),
                    None => TaskName(task).to_string(),
                })
                .collect();
            let runnable = runnable.join(", ");
            write!(
                out,
                "\n  runnable on {name} after it, {label}: [{runnable}]"
            )?;
        }
    }
    let start = step.saturating_sub(BEFORE);
    if start < step {
        out.write_str("\n  before it, in both runs:")?;
        for at in start..step {
            write!(out, "\n    step {at}: ")?;
            write_event(out, first, at)?;
        }
    }
    for (label, trace) in runs {
        let end = trace.len().min(step + 1 + AFTER);
        if step + 1 < end {
            write!(out, "\n  after it, {label}:")?;
            for at in step + 1..end {
                write!(out, "\n    step {at}: ")?;
                write_event(out, trace, at)?;
            }
        }
    }
    Ok(())
}

/// The event at `step` of `trace`, with the names of the process it is
/// about, and where it came from if recorded.
fn write_event(out: &mut String, trace: &Trace, step: usize) -> fmt::Result {
    write!(out, "{}", trace.describe(&trace.events()[step]))?;
    match trace.origin(step) {
        Some(origin) => write!(out, ", {origin}"),
        None => Ok(()),
    }
}

/// The runtime of a wake or a poll.
fn runtime_of(event: Event) -> Option<RuntimeKey> {
    match event {
        Event::Wake { process, core, .. } | Event::Poll { process, core, .. } => {
            Some((process, core))
        }
        _ => None,
    }
}

/// The tasks of `runtime` woken and not yet polled after the event at
/// `step`, in the order they woke, with where each was spawned if known.
fn runnable_after(trace: &Trace, step: usize, runtime: RuntimeKey) -> Vec<(u64, SpawnSite)> {
    let mut runnable = Vec::new();
    for (at, event) in trace.events().iter().enumerate().take(step + 1) {
        match *event {
            Event::Wake {
                process,
                core,
                task,
            } if (process, core) == runtime => {
                let spawned = trace.origin(at).and_then(|origin| origin.spawned);
                runnable.push((task, spawned));
            }
            Event::Poll {
                process,
                core,
                task,
            } if (process, core) == runtime => runnable.retain(|&(t, _)| t != task),
            _ => {}
        }
    }
    runnable
}
