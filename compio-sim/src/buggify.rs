//! The simulator's side of `compio-sim-buggify`: which `buggify!` sites fire
//! and the values of `process_local!` statics (`--cfg compio_sim`).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

use compio::runtime::{Runtime, TaskTag};
use compio_sim_buggify::hook::{Hook, Site};

use crate::context::Shared;
use crate::rand::Rng;
use crate::trace::Event;

/// A salt that separates the `buggify` stream from the others.
const BUGGIFY_STREAM: u64 = 0x6275_6767_6966_7931;

/// The probability that a site is enabled for a seed.
const SITE_ENABLED: f64 = 0.25;

/// The process-local values of one incarnation: (static's address, value).
type Locals = Vec<(usize, Rc<dyn Any>)>;

pub(crate) struct State {
    rng: RefCell<Rng>,
    // Whether sites may fire at all. Off, `buggify!` is false and draws
    // nothing.
    enabled: Cell<bool>,
    // Whether each site reached so far is enabled.
    sites: RefCell<BTreeMap<(&'static str, u32, u32), bool>>,
    // The process-local values of each task tag (a process incarnation, or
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

    /// Drops the process-local values of the incarnation `tag`, newest first.
    pub(crate) fn drop_locals(&self, tag: TaskTag) {
        // Taken out first: dropping a value may run code that reads others.
        let values = self.locals.borrow_mut().remove(&tag);
        if let Some(mut values) = values {
            while let Some(value) = values.pop() {
                drop(value);
            }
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
    fn buggify(&self, site: &'static Site, fire: f64) -> bool {
        let state = &self.buggify;
        if !state.enabled.get() {
            return false;
        }
        let key = (site.file, site.line, site.column);
        let known = state.sites.borrow().get(&key).copied();
        let enabled = match known {
            Some(enabled) => enabled,
            None => {
                let enabled = state.chance(SITE_ENABLED);
                state.sites.borrow_mut().insert(key, enabled);
                self.record(Event::BuggifySite {
                    file: site.file,
                    line: site.line,
                    column: site.column,
                    enabled,
                });
                enabled
            }
        };
        if !enabled {
            return false;
        }
        let fired = state.chance(fire);
        self.record(Event::Buggify {
            file: site.file,
            line: site.line,
            column: site.column,
            fired,
        });
        fired
    }

    fn local(&self, key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any> {
        let tag = self.locals_tag().unwrap_or_else(|| {
            Runtime::try_with_current(|rt| rt.current_tag()).unwrap_or(TaskTag::NONE)
        });
        let locals = &self.buggify.locals;
        let found = locals
            .borrow()
            .get(&tag)
            .and_then(|values| values.iter().find(|(k, _)| *k == key))
            .map(|(_, value)| value.clone());
        if let Some(value) = found {
            return value;
        }
        // Made without a borrow held: `init` may read other process-locals.
        let value = init();
        locals
            .borrow_mut()
            .entry(tag)
            .or_default()
            .push((key, value.clone()));
        value
    }
}
