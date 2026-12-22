//! A small API for quick tests: hosts, clients and `run`.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::panic::Location;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use crate::process::Process;
use crate::{Builder, Error, Sim, context, process};

impl Sim {
    /// A simulation with seed 0 and the default settings.
    ///
    /// # Panics
    ///
    /// Panics if the runtime cannot be built; [`Builder::build`] returns the
    /// error instead.
    #[must_use]
    pub fn new() -> Self {
        Builder::new()
            .build()
            .expect("compio-sim: cannot build the simulation")
    }

    /// Adds a host: a machine named `name` with one process that runs
    /// `main`, as [`process::spawn`] does.
    ///
    /// Its name resolves to its address with `--cfg compio_sim`.
    #[track_caller]
    pub fn host<F, Fut>(&mut self, name: &str, main: F) -> Process
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let site = Location::caller();
        self.enter(|| process::Builder::new(name).spawn_from(main, site))
    }

    /// Adds a client: a machine named `name` with one process that runs
    /// `future` once. Its [role](process::Role) is `Tester`, so fault
    /// workloads never kill it. [`run`](Self::run) returns when every client has
    /// finished.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// let mut sim = compio_sim::Sim::new();
    /// sim.host("server", || async {
    ///     compio::time::sleep(Duration::from_secs(3600)).await;
    /// });
    /// sim.client("client", async {
    ///     compio::time::sleep(Duration::from_secs(5)).await;
    /// });
    /// sim.run().unwrap();
    /// assert_eq!(sim.elapsed(), Duration::from_secs(5));
    /// ```
    #[track_caller]
    pub fn client<Fut>(&mut self, name: &str, future: Fut) -> Process
    where
        Fut: Future<Output = ()> + 'static,
    {
        let future = Rc::new(RefCell::new(Some(future)));
        let site = Location::caller();
        self.enter(|| {
            context::with(|shared| shared.clients.borrow_mut().pending += 1);
            process::Builder::new(name)
                .role(process::Role::Tester)
                .spawn_from(
                    move || {
                        // Only the first boot runs the client.
                        let future = future.borrow_mut().take();
                        async move {
                            if let Some(future) = future {
                                future.await;
                                context::with(|shared| {
                                    let mut clients = shared.clients.borrow_mut();
                                    clients.pending -= 1;
                                    if let Some(waker) = clients.waker.take() {
                                        waker.wake();
                                    }
                                });
                            }
                        }
                    },
                    site,
                )
        })
    }

    /// Runs the simulation until every [client](Self::client) has finished.
    ///
    /// # Errors
    ///
    /// As [`block_on`](Self::block_on): a deadlock while a client is still
    /// running, or the time limit.
    pub fn run(&mut self) -> Result<(), Error> {
        self.block_on(clients_done())
    }

    /// Runs the simulation for `duration` of virtual time, or until every
    /// [client](Self::client) has finished, and returns whether they have.
    ///
    /// The step runs everything due up to `duration` from now and, while a
    /// client is still running, leaves the clock there. Between steps a
    /// test can look at the simulation, through [`enter`](Self::enter) for
    /// example. Steps alone don't change the run: a seed stepped to its end
    /// has the same [`trace`](Self::trace) as [`run`](Self::run) gives it.
    /// With no client running, it returns `true` at once.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// let mut sim = compio_sim::Sim::new();
    /// sim.client("client", async {
    ///     compio::time::sleep(Duration::from_secs(5)).await;
    /// });
    /// assert!(!sim.step(Duration::from_secs(2)).unwrap());
    /// assert_eq!(sim.elapsed(), Duration::from_secs(2));
    /// assert!(!sim.step(Duration::from_secs(2)).unwrap());
    /// assert!(sim.step(Duration::from_secs(2)).unwrap());
    /// assert_eq!(sim.elapsed(), Duration::from_secs(5));
    /// ```
    ///
    /// # Errors
    ///
    /// As [`run`](Self::run): a deadlock while a client is still running,
    /// or the time limit.
    pub fn step(&mut self, duration: Duration) -> Result<bool, Error> {
        let deadline = self.elapsed().saturating_add(duration);
        let done = self.block_on_until(clients_done(), Some(deadline))?;
        Ok(done.is_some())
    }
}

/// Finishes when no [client](Sim::client) is running.
fn clients_done() -> impl Future<Output = ()> {
    poll_fn(|cx| {
        context::with(|shared| {
            let mut clients = shared.clients.borrow_mut();
            if clients.pending == 0 {
                Poll::Ready(())
            } else {
                clients.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
    })
}

impl Default for Sim {
    fn default() -> Self {
        Self::new()
    }
}

/// The clients still running, and who waits for them.
#[derive(Debug, Default)]
pub(crate) struct Clients {
    pending: usize,
    waker: Option<std::task::Waker>,
}
