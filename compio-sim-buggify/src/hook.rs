//! The connection to the simulator, installed by compio-sim while a
//! simulation runs on the thread. Not for use outside compio-sim.

use std::any::Any;
use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;

/// A `buggify!` call site.
#[derive(Debug)]
pub struct Site {
    /// The failpoint the site belongs to, from `buggify!(name = ..)`. Sites
    /// that share a name are one failpoint.
    pub name: Option<&'static str>,
    /// The file of the call.
    pub file: &'static str,
    /// The line of the call.
    pub line: u32,
    /// The column of the call.
    pub column: u32,
}

/// What a simulator provides.
pub trait Hook {
    /// The task reached the barrier `name`: a future that finishes when the
    /// test resumes it, or `None` when no barrier of that name is
    /// registered and the task goes on at once. The default registers none,
    /// so a hook written before barriers keeps working.
    fn barrier(&self, name: &str) -> Option<Paused> {
        let _ = name;
        None
    }

    /// Whether `site` fires now, `fire` being its firing probability.
    fn buggify(&self, site: &'static Site, fire: f64) -> bool;

    /// Whether the off-by-default `site` fires now: as its failpoint is
    /// forced, or else `fired`, which its caller decided. It draws nothing
    /// from the seed unless the failpoint is forced with a probability.
    fn buggify_off(&self, site: &'static Site, fired: bool) -> bool;

    /// The value forced for the failpoint `name`, if any.
    fn value(&self, name: &str) -> Option<Rc<dyn Any>>;

    /// The value of the process-local static `key` for the current
    /// process, made with `init` if it has none yet.
    fn local(&self, key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any>;

    /// The value of the core-local static `key` for the current core of the
    /// current process, made with `init` if it has none yet.
    fn core_local(&self, key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any>;
}

/// A task paused at a barrier, until the test resumes it.
pub type Paused = Pin<Box<dyn Future<Output = io::Result<()>>>>;

thread_local! {
    static HOOK: RefCell<Option<Rc<dyn Hook>>> = const { RefCell::new(None) };
}

/// Installs `hook` for this thread and returns the one it replaces.
#[allow(
    clippy::must_use_candidate,
    reason = "restoring the previous hook drops the one it replaces"
)]
pub fn install(hook: Option<Rc<dyn Hook>>) -> Option<Rc<dyn Hook>> {
    HOOK.with(|current| current.replace(hook))
}

fn current() -> Option<Rc<dyn Hook>> {
    HOOK.try_with(|current| current.borrow().clone())
        .ok()
        .flatten()
}

#[doc(hidden)]
#[allow(
    clippy::must_use_candidate,
    reason = "`buggify!();` as a statement only marks the site as reached"
)]
pub fn buggify(site: &'static Site, fire: f64) -> bool {
    current().is_some_and(|hook| hook.buggify(site, fire))
}

#[doc(hidden)]
#[allow(
    clippy::must_use_candidate,
    reason = "`buggify!(name = .., off);` as a statement only marks the site as reached"
)]
pub fn buggify_off(site: &'static Site, fired: bool) -> bool {
    current().is_some_and(|hook| hook.buggify_off(site, fired))
}

pub(crate) fn value(name: &str) -> Option<Rc<dyn Any>> {
    current().and_then(|hook| hook.value(name))
}

pub(crate) fn local(key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Option<Rc<dyn Any>> {
    current().map(|hook| hook.local(key, init))
}

pub(crate) fn core_local(key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Option<Rc<dyn Any>> {
    current().map(|hook| hook.core_local(key, init))
}

pub(crate) fn barrier(name: &str) -> Option<Paused> {
    current().and_then(|hook| hook.barrier(name))
}
