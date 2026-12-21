//! Forcing named `buggify!` failpoints, and the values they read.
//!
//! A site written `buggify!(name = "wal-read-next")` belongs to the named
//! failpoint `wal-read-next`. Normally it is enabled or not per seed, like any
//! site. A test can take that choice over, for the simulation it runs in:
//!
//! - [`force`] makes every site of the name fire each time it is reached;
//!   [`force_with`] makes them fire with a probability instead.
//! - [`disable`] makes them never fire.
//! - [`force_value`] hands the failpoint a value of any type, which the code
//!   reads with [`value`] at the site.
//! - [`unforce`] removes them all again, so the sites act as written.
//!
//! A site written `buggify!(name = "wal-read-next", off)` is off unless a test
//! forces its name: it never draws from the seed, so adding such a site, or a
//! site with `p = 0`, leaves the run of every seed as it was. With
//! `buggify!(name = .., off, fired = expr)` the caller decides itself whether
//! the site fires when it is not forced, for example from a [`value`]; the
//! coverage report then counts its fires too.
//!
//! A forced name fires even where `buggify!` is otherwise off, such as
//! outside the start phase of a [`TestSpec`](crate::workload::TestSpec).
//! Every force is recorded in the trace ([`Event::BuggifyForce`]). Forces
//! last until the simulation ends; set them before it starts with
//! [`Builder::buggify_force`](crate::Builder::buggify_force) and its
//! siblings.
//!
//! A forced name that no site reached by the end of the run fails it, with
//! [`Error::ForcedUnreached`](crate::Error::ForcedUnreached): a test that
//! forces a fault the code never meets proves nothing. [`allow_unreached`]
//! turns that check off.
//!
//! ```
//! use std::io;
//!
//! use compio_sim::buggify;
//!
//! fn read_next() -> io::Result<u64> {
//!     if buggify!(name = "wal-read-next", p = 0.01) {
//!         let kind = buggify::value("wal-read-next").unwrap_or(io::ErrorKind::Other);
//!         return Err(kind.into());
//!     }
//!     Ok(1)
//! }
//!
//! let mut sim = compio_sim::Builder::new().build().unwrap();
//! sim.block_on(async {
//!     buggify::force("wal-read-next");
//!     buggify::force_value("wal-read-next", io::ErrorKind::UnexpectedEof);
//!     # #[cfg(compio_sim)]
//!     assert_eq!(read_next().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
//!     # #[cfg(not(compio_sim))]
//!     # let _ = read_next();
//! })
//! .unwrap();
//! # #[cfg(compio_sim)]
//! sim.check_forced().unwrap();
//! ```
//!
//! Without `--cfg compio_sim`, `buggify!` is always `false` and [`value`]
//! always `None`, so forces have no effect and are never checked.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

pub use compio_sim_buggify::value;

use crate::context::{self, Shared};
use crate::trace::Event;

/// How a named failpoint was forced, as the trace records it.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Force {
    /// Its sites fire with probability `p` each time they are reached.
    Fire {
        /// The probability, 1 for [`force`].
        p: f64,
    },
    /// Its sites never fire.
    Disable,
    /// It was given a value for [`value`].
    Value,
    /// Its forces were removed by [`unforce`], so its sites act as written.
    Unforced,
}

impl PartialEq for Force {
    fn eq(&self, other: &Self) -> bool {
        self.code() == other.code()
    }
}

impl Eq for Force {}

impl Hash for Force {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.code().hash(state);
    }
}

impl Force {
    /// A number that tells forces apart, for equality and the trace digest.
    pub(crate) fn code(self) -> u64 {
        match self {
            Self::Fire { p } => p.to_bits(),
            Self::Disable => 1,
            Self::Value => 2,
            Self::Unforced => 3,
        }
    }
}

impl fmt::Display for Force {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fire { p } => write!(f, "fire with probability {p}"),
            Self::Disable => f.write_str("never fire"),
            Self::Value => f.write_str("read a forced value"),
            Self::Unforced => f.write_str("act as written"),
        }
    }
}

/// Makes every site of the failpoint `name` fire each time it is reached,
/// for the rest of the simulation.
///
/// # Panics
///
/// Panics outside a simulation.
#[track_caller]
pub fn force(name: &'static str) {
    force_with(name, 1.0);
}

/// Makes every site of the failpoint `name` fire with probability `p` each
/// time it is reached, for the rest of the simulation, whether or not the
/// seed enabled it and whatever probability the site gives.
///
/// # Panics
///
/// Panics outside a simulation, or if `p` is not between 0 and 1.
#[track_caller]
pub fn force_with(name: &'static str, p: f64) {
    check_probability(p);
    let forcing = Forcing::Fire(p);
    context::with(|shared| shared.forces.apply(shared, name, forcing));
}

/// Makes every site of the failpoint `name` never fire, for the rest of the
/// simulation.
///
/// # Panics
///
/// Panics outside a simulation.
#[track_caller]
pub fn disable(name: &'static str) {
    context::with(|shared| shared.forces.apply(shared, name, Forcing::Disable));
}

/// Hands the failpoint `name` a value, which [`value`] returns at its sites
/// (as a clone) for the rest of the simulation.
///
/// It does not make the sites fire; pair it with [`force`] for that.
///
/// # Panics
///
/// Panics outside a simulation.
#[track_caller]
pub fn force_value<T: 'static>(name: &'static str, value: T) {
    let value: Rc<dyn Any> = Rc::new(value);
    context::with(|shared| shared.forces.apply(shared, name, Forcing::Value(value)));
}

/// Removes every force of the failpoint `name`, for the rest of the
/// simulation: its sites act as written again, firing as the seed chooses
/// (or, for an `off` site, not at all), and [`value`] returns `None` for it.
///
/// A name that was forced still has to be reached by the end of the run (see
/// [`allow_unreached`]). Unforcing a name that was never forced does nothing.
///
/// # Panics
///
/// Panics outside a simulation.
#[track_caller]
pub fn unforce(name: &'static str) {
    context::with(|shared| shared.forces.apply(shared, name, Forcing::Unforce));
}

/// Lets the simulation end with forced names that no site reached, instead
/// of failing with [`Error::ForcedUnreached`](crate::Error::ForcedUnreached).
///
/// # Panics
///
/// Panics outside a simulation.
#[track_caller]
pub fn allow_unreached() {
    context::with(|shared| shared.forces.allow_unreached.set(true));
}

/// One force, before it is applied.
#[derive(Clone)]
pub(crate) enum Forcing {
    Fire(f64),
    Disable,
    Value(Rc<dyn Any>),
    Unforce,
}

#[track_caller]
pub(crate) fn check_probability(p: f64) {
    assert!(
        (0.0..=1.0).contains(&p),
        "compio-sim: a buggify probability must be between 0 and 1, not {p}"
    );
}

/// A force that the [`Builder`](crate::Builder) applies when it builds the
/// simulation. Values are made there, so the builder stays `Send`.
#[derive(Clone)]
pub(crate) enum Planned {
    Fire(f64),
    Disable,
    Value(Arc<dyn Fn() -> Rc<dyn Any> + Send + Sync>),
}

impl Planned {
    pub(crate) fn forcing(&self) -> Forcing {
        match self {
            Self::Fire(p) => Forcing::Fire(*p),
            Self::Disable => Forcing::Disable,
            Self::Value(make) => Forcing::Value(make()),
        }
    }
}

/// The forces the [`Builder`](crate::Builder) applies, in order.
#[derive(Clone, Default)]
pub(crate) struct Plan {
    pub(crate) forces: Vec<(&'static str, Planned)>,
    pub(crate) allow_unreached: bool,
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field(
                "forces",
                &self.forces.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            )
            .field("allow_unreached", &self.allow_unreached)
            .finish()
    }
}

/// The forced failpoints of one simulation.
#[derive(Default)]
pub(crate) struct Forces {
    names: RefCell<BTreeMap<&'static str, Forced>>,
    allow_unreached: Cell<bool>,
}

#[derive(Default)]
struct Forced {
    // `None` when only a value was forced.
    fire: Option<f64>,
    value: Option<Rc<dyn Any>>,
    reached: bool,
}

impl Forces {
    pub(crate) fn apply(&self, shared: &Shared, name: &'static str, forcing: Forcing) {
        let force = {
            let mut names = self.names.borrow_mut();
            match forcing {
                Forcing::Fire(p) => {
                    names.entry(name).or_default().fire = Some(p);
                    Force::Fire { p }
                }
                Forcing::Disable => {
                    names.entry(name).or_default().fire = Some(0.0);
                    Force::Disable
                }
                Forcing::Value(value) => {
                    names.entry(name).or_default().value = Some(value);
                    Force::Value
                }
                // The name stays known, so it must still be reached.
                Forcing::Unforce => {
                    let Some(forced) = names.get_mut(name) else {
                        return;
                    };
                    forced.fire = None;
                    forced.value = None;
                    Force::Unforced
                }
            }
        };
        shared.record(Event::BuggifyForce { name, force });
    }

    pub(crate) fn set_allow_unreached(&self, allow: bool) {
        self.allow_unreached.set(allow);
    }

    /// Marks `name` reached and returns the probability it was forced to
    /// fire with, if it was forced to fire or not.
    #[cfg_attr(not(compio_sim), allow(dead_code))]
    fn reach(&self, name: &str) -> Option<f64> {
        let mut names = self.names.borrow_mut();
        let forced = names.get_mut(name)?;
        forced.reached = true;
        forced.fire
    }

    /// Marks `name` reached and returns its forced value, if any.
    #[cfg_attr(not(compio_sim), allow(dead_code))]
    fn value(&self, name: &str) -> Option<Rc<dyn Any>> {
        let mut names = self.names.borrow_mut();
        let forced = names.get_mut(name)?;
        forced.reached = true;
        forced.value.clone()
    }

    /// The forced names that no site reached, in order, unless that is
    /// allowed. Without `--cfg compio_sim` no site can reach one, so none is
    /// reported.
    pub(crate) fn unreached(&self) -> Vec<String> {
        if self.allow_unreached.get() || cfg!(not(compio_sim)) {
            return Vec::new();
        }
        self.names
            .borrow()
            .iter()
            .filter(|(_, forced)| !forced.reached)
            .map(|(name, _)| (*name).to_owned())
            .collect()
    }
}

impl fmt::Debug for Forces {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Forces")
            .field("names", &self.names.borrow().keys().collect::<Vec<_>>())
            .field("allow_unreached", &self.allow_unreached.get())
            .finish()
    }
}

#[cfg(compio_sim)]
pub(crate) use self::sim::State;

#[cfg(compio_sim)]
mod sim;
