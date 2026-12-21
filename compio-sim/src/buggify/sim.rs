//! The simulator's side of `compio-sim-buggify`: which `buggify!` sites fire
//! and the values of `process_local!` and `core_local!` statics
//! (`--cfg compio_sim`).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

use compio::runtime::{Runtime, TaskTag};
use compio_sim_buggify::hook::{Hook, Paused, Site};

use crate::context::Shared;
use crate::coverage::Report;
use crate::rand::Rng;
use crate::trace::Event;

/// A salt that separates the `buggify` stream from the others.
const BUGGIFY_STREAM: u64 = 0x6275_6767_6966_7931;

/// The probability that a site is enabled for a seed.
const SITE_ENABLED: f64 = 0.25;

/// The process-local and core-local values of one incarnation.
type Locals = Vec<(Slot, Rc<dyn Any>)>;

/// Which static a value belongs to, by the static's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A `process_local!`.
    Process(usize),
    /// A `core_local!`, and the core whose value it is.
    Core(usize, usize),
}

/// What is enabled and counted together: a named failpoint, or an
/// unnamed site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Named(&'static str),
    At(&'static str, u32, u32),
}

impl Key {
    fn of(site: &Site) -> Self {
        match site.name {
            Some(name) => Self::Named(name),
            None => Self::At(site.file, site.line, site.column),
        }
    }

    fn label(self) -> String {
        match self {
            Self::Named(name) => name.to_owned(),
            Self::At(file, line, column) => format!("{file}:{line}:{column}"),
        }
    }
}

/// What a site does when its failpoint is not forced.
#[derive(Debug, Clone, Copy)]
enum Unforced {
    /// Fires with this probability if the seed enabled it.
    Draw(f64),
    /// Fires or not as its caller decided, drawing nothing.
    Given(bool),
}

#[derive(Debug, Default)]
struct Counts {
    // Whether the seed enabled it, once drawn.
    enabled: Option<bool>,
    reached: u64,
    fired: u64,
}

pub(crate) struct State {
    rng: RefCell<Rng>,
    // Whether sites may fire at all. Off, `buggify!` is false and draws
    // nothing, unless its name is forced.
    enabled: Cell<bool>,
    // Each failpoint and unnamed site reached so far.
    sites: RefCell<BTreeMap<Key, Counts>>,
    // The process-local and core-local values of each task tag (a process
    // incarnation, or
    // `TaskTag::NONE` outside any process), in the order they were made.
    locals: RefCell<BTreeMap<TaskTag, Locals>>,
}

impl State {
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            rng: RefCell::new(Rng::new(seed ^ BUGGIFY_STREAM)),
            enabled: Cell::new(true),
            sites: RefCell::default(),
            locals: RefCell::default(),
        }
    }

    fn chance(&self, p: f64) -> bool {
        let draw = self.rng.borrow_mut().next_u64();
        ((draw >> 11) as f64) * (1.0 / (1u64 << 53) as f64) < p
    }

    /// Turns every site on or off. On by default; a [`TestSpec`] keeps them
    /// on only in the start phase, and for some seeds not even there.
    ///
    /// [`TestSpec`]: crate::workload::TestSpec
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.set(enabled);
    }

    /// Adds how often each site was reached and fired to `report`.
    pub(crate) fn add_counts(&self, report: &mut Report) {
        for (key, counts) in self.sites.borrow().iter() {
            report.record_buggify(&key.label(), counts.reached, counts.fired);
        }
    }

    /// Drops the process-local and core-local values of the incarnation
    /// `tag`, newest first.
    pub(crate) fn drop_locals(&self, tag: TaskTag) {
        // Taken out first: dropping a value may run code that reads others.
        let values = self.locals.borrow_mut().remove(&tag);
        if let Some(mut values) = values {
            while let Some(value) = values.pop() {
                drop(value);
            }
        }
    }

    /// Drops the core-local values of core `core` of the incarnation `tag`,
    /// newest first.
    pub(crate) fn drop_core_locals(&self, tag: TaskTag, core: usize) {
        // Taken out first: dropping a value may run code that reads others.
        let mut values: Vec<(Slot, Rc<dyn Any>)> = match self.locals.borrow_mut().get_mut(&tag) {
            Some(locals) => locals
                .extract_if(
                    ..,
                    |(slot, _)| matches!(slot, Slot::Core(_, c) if *c == core),
                )
                .collect(),
            None => Vec::new(),
        };
        while let Some(value) = values.pop() {
            drop(value);
        }
    }
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("State")
            .field("sites", &self.sites.borrow().len())
            .field("locals", &self.locals.borrow().len())
            .finish_non_exhaustive()
    }
}

impl Hook for Shared {
    fn barrier(&self, name: &str) -> Option<Paused> {
        crate::barrier::arrive(self, name)
    }

    fn buggify(&self, site: &'static Site, fire: f64) -> bool {
        // A site that can't fire draws nothing, so adding one leaves the
        // seed's other choices as they were.
        if fire <= 0.0 {
            return self.decide(site, Unforced::Given(false));
        }
        self.decide(site, Unforced::Draw(fire))
    }

    fn buggify_off(&self, site: &'static Site, fired: bool) -> bool {
        self.decide(site, Unforced::Given(fired))
    }

    fn value(&self, name: &str) -> Option<Rc<dyn Any>> {
        self.forces.value(name)
    }

    fn local(&self, key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any> {
        self.local_in(Slot::Process(key), init)
    }

    fn core_local(&self, key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any> {
        // A lifecycle callback runs outside any core and sees core 0, where
        // `main` runs; so does the code outside any process.
        let core = match self.locals_tag() {
            Some(_) => 0,
            None => self.active_core().unwrap_or(0),
        };
        self.local_in(Slot::Core(key, core), init)
    }
}

impl Shared {
    /// Whether `site` fires now, reached with its failpoint forced or
    /// else doing what `unforced` says, and counts it.
    fn decide(&self, site: &'static Site, unforced: Unforced) -> bool {
        let state = &self.buggify;
        let key = Key::of(site);
        let forced = site.name.and_then(|name| self.forces.reach(name));
        let fired = match (forced, unforced) {
            // Forced off: nothing to draw or record.
            (Some(p), _) if p <= 0.0 => false,
            (Some(p), _) => {
                let fired = p >= 1.0 || state.chance(p);
                self.record(Event::Buggify {
                    name: site.name,
                    file: site.file,
                    line: site.line,
                    column: site.column,
                    fired,
                });
                fired
            }
            // The caller's own choice is deterministic: nothing to record.
            (None, Unforced::Given(fired)) => fired,
            (None, Unforced::Draw(_)) if !state.enabled.get() => false,
            (None, Unforced::Draw(fire)) => {
                let known = state.sites.borrow().get(&key).and_then(|c| c.enabled);
                let enabled = known.unwrap_or_else(|| {
                    let enabled = state.chance(SITE_ENABLED);
                    state.sites.borrow_mut().entry(key).or_default().enabled = Some(enabled);
                    self.record(Event::BuggifySite {
                        name: site.name,
                        file: site.file,
                        line: site.line,
                        column: site.column,
                        enabled,
                    });
                    enabled
                });
                enabled && {
                    let fired = state.chance(fire);
                    self.record(Event::Buggify {
                        name: site.name,
                        file: site.file,
                        line: site.line,
                        column: site.column,
                        fired,
                    });
                    fired
                }
            }
        };
        let mut sites = state.sites.borrow_mut();
        let counts = sites.entry(key).or_default();
        counts.reached += 1;
        counts.fired += u64::from(fired);
        fired
    }

    /// The value in `slot` for the current incarnation, made with `init` if
    /// it has none yet.
    fn local_in(&self, slot: Slot, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any> {
        let tag = self.locals_tag().unwrap_or_else(|| {
            Runtime::try_with_current(|rt| rt.current_tag()).unwrap_or(TaskTag::NONE)
        });
        let locals = &self.buggify.locals;
        let found = locals
            .borrow()
            .get(&tag)
            .and_then(|values| values.iter().find(|(s, _)| *s == slot))
            .map(|(_, value)| value.clone());
        if let Some(value) = found {
            return value;
        }
        // Made without a borrow held: `init` may read other locals.
        let value = init();
        locals
            .borrow_mut()
            .entry(tag)
            .or_default()
            .push((slot, value.clone()));
        value
    }
}
