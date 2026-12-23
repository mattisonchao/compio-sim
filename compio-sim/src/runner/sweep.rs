//! Runs the seeds of a sweep, checking that each one replays.

use std::any::Any;
use std::collections::BTreeMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;

use crate::{Builder, Error, Sim, Trace, coverage};

use super::config::Determinism;
use super::report::write_sweep;
use super::slot::{SLOT_POLL, Slot};
use super::{AsyncTest, Config, Sweep, Test, TestResult};

impl Config {
    /// Runs the async `body` under a fresh simulation for each seed, and
    /// returns what the sweep ran.
    ///
    /// # Panics
    ///
    /// See [`Config::run_test`].
    pub fn run<F, Fut>(&self, name: &str, body: F) -> Sweep
    where
        F: Fn() -> Fut + Sync,
        Fut: Future,
        Fut::Output: TestResult,
    {
        self.run_bounded(name, &AsyncTest(body))
    }

    /// Runs `test` under a fresh simulation for each seed, and returns what
    /// the sweep ran: its seeds and the coverage they added up to.
    ///
    /// # Panics
    ///
    /// Panics if a seed fails, deadlocks or (when checking) does not replay,
    /// or (when checking coverage) if a `sometimes!` was never true.
    /// A panic of the test is printed by the panic hook as usual, followed by
    /// the seed and how to replay it, and is then resumed. Also panics if
    /// the sweep cannot be written to [`Config::report_dir`],
    /// or if there are no seeds to run.
    pub fn run_test<T: Test + Sync + ?Sized>(&self, name: &str, test: &T) -> Sweep {
        self.run_with(name, test, false)
    }

    /// [`Config::run_test`], with the trace of each unchecked seed bounded
    /// to its newest events, as `Trace::bounded` keeps them. A checked
    /// seed keeps every event, as its two runs are compared event by event.
    ///
    /// Only for tests that never hold the `Sim`, so that no code can read a
    /// trace that lost its older events: the async body of [`Config::run`]
    /// and the workload spec of [`run_spec`](super::run_spec), which is what
    /// `#[compio_sim::test]` expands to. Don't use it for
    /// [`Config::run_test`]: [`Test`] is public, and its `run` gets the
    /// `Sim`, so a test of the caller's own could read
    /// [`Sim::trace`](crate::Sim::trace). The runner reads an unchecked
    /// seed's events only for the report of a stuck workload, which shows
    /// the last 20, fewer than a bounded trace holds.
    pub(crate) fn run_bounded<T: Test + Sync + ?Sized>(&self, name: &str, test: &T) -> Sweep {
        self.run_with(name, test, true)
    }

    /// Runs the seeds of `test`, its traces bounded if `bounded`.
    fn run_with<T: Test + Sync + ?Sized>(&self, name: &str, test: &T, bounded: bool) -> Sweep {
        let mut report = coverage::Report::default();
        let test = WithDefaults {
            defaults: self.configure.as_deref(),
            test,
            bounded,
        };
        assert!(
            self.seed_count() > 0,
            "compio-sim: `{name}` has no seeds to run: {:?} is empty",
            self.seeds
        );
        if self.warm_up {
            let seed = self.first_seed();
            let note = format!("(the warm-up run of seed {seed}, ignored)");
            let check = self.checks_determinism_of(seed);
            if run_seed(name, seed, &test, check, None, &note).is_err() {
                eprintln!("compio-sim: the warm-up run of `{name}` failed; running the seeds");
            }
            // The warm-up run's coverage does not count.
        }
        // Seeds end in seed order up to the first failure, which ends the
        // sweep.
        for end in self.sweep(name, &test) {
            match end {
                SeedEnd::Passed(seed_report) => report.merge(&seed_report),
                SeedEnd::Panicked(payload) => resume_unwind(payload),
                SeedEnd::Diverged(message) => panic!("{message}"),
            }
        }
        let sweep = Sweep {
            seeds: self.seeds.clone(),
            report,
        };
        if let Some(dir) = &self.report_dir {
            write_sweep(dir, name, &sweep);
        }
        if self.check_coverage && !sweep.report.is_empty() {
            eprintln!(
                "compio-sim: coverage of `{name}` over {} seeds:\n{}",
                self.seed_count(),
                sweep.report
            );
            let never = sweep.report.never_hit();
            assert!(
                never.is_empty(),
                "compio-sim: `{name}` never made these `sometimes!` true: {never:?}"
            );
        }
        sweep
    }

    /// Runs the async `body` once, under a fresh simulation with the first
    /// seed of [`Config::seeds`](Config#structfield.seeds), and returns its
    /// value. Use it for code that needs a simulation's result rather than a
    /// pass or a failure, such as a body that takes ownership of what it uses.
    ///
    /// The seed is chosen as for a sweep, so `<PREFIX>_SEED=<n>` runs it with
    /// seed `n`, and a failure prints the usual replay line. `body` runs once,
    /// so the determinism check does not apply, and the coverage check does
    /// not either. Like each seed of a sweep, it runs on a thread of its own.
    ///
    /// # Panics
    ///
    /// Panics if the simulation cannot finish, such as on a deadlock, or if a
    /// forced `buggify!` failpoint is never reached. A panic of `body` is
    /// printed by the panic hook as usual, followed by the seed and how to
    /// replay it, and is then resumed.
    pub fn run_once<F, Fut>(&self, name: &str, body: F) -> Fut::Output
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future,
        Fut::Output: Send,
    {
        let seed = self.first_seed();
        let replay = self.replay_line(seed, name, Determinism::Unchecked);
        crate::on_fresh_thread(|| self.run_once_here(name, seed, &replay, body))
    }

    /// Runs `body` once on this thread for [`Config::run_once`].
    fn run_once_here<F, Fut>(&self, name: &str, seed: u64, replay: &str, body: F) -> Fut::Output
    where
        F: FnOnce() -> Fut,
        Fut: Future,
    {
        // Catch the panic to report the seed that failed, then re-raise it.
        #[allow(clippy::disallowed_methods, reason = "reports the failing seed")]
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            seed_hash_keys(seed);
            let mut builder = Builder::new();
            builder.seed(seed);
            if let Some(defaults) = &self.configure {
                defaults(&mut builder);
                builder.seed(seed);
            }
            let mut sim = builder
                .build()
                .expect("compio-sim: failed to build the runtime");
            let value = sim.block_on(body())?;
            sim.check_forced()?;
            Ok::<_, Error>(value)
        }));
        match outcome {
            Ok(Ok(value)) => value,
            Ok(Err(e)) => panic!("compio-sim: `{name}` failed with seed {seed}: {e}\n{replay}"),
            Err(payload) => {
                eprintln!("compio-sim: `{name}` failed with seed {seed}\n{replay}");
                resume_unwind(payload)
            }
        }
    }
}

/// A test with [`Config::configure`]'s defaults applied before its own.
struct WithDefaults<'a, T: ?Sized> {
    defaults: Option<&'a (dyn Fn(&mut Builder) + Send + Sync)>,
    test: &'a T,
    // Unchecked seeds keep only the newest events: see `Config::run_bounded`.
    bounded: bool,
}

impl<T: Test + ?Sized> Test for WithDefaults<'_, T> {
    fn configure(&self, builder: &mut Builder) {
        if let Some(defaults) = self.defaults {
            defaults(builder);
        }
        self.test.configure(builder);
        if self.bounded {
            builder.bounded_trace();
        }
    }

    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        self.test.run(sim)
    }
}

/// How one seed of a sweep ended.
enum SeedEnd {
    /// It passed (both runs, when checking determinism), with its coverage.
    Passed(coverage::Report),
    /// The test panicked; the panic hook already printed it.
    Panicked(Box<dyn Any + Send>),
    /// Its two runs differed, as the message says.
    Diverged(String),
}

impl SeedEnd {
    fn passed(&self) -> bool {
        matches!(self, Self::Passed(_))
    }
}

impl Config {
    /// Runs the seeds, up to [`Config::jobs`] at once, and returns how they
    /// ended in seed order, up to and including the lowest one that failed.
    ///
    /// Workers take seeds in increasing order, so when a seed fails, every
    /// lower seed has been taken and still runs to its end; higher seeds not
    /// started yet are skipped.
    fn sweep<T: Test + Sync + ?Sized>(&self, name: &str, test: &T) -> Vec<SeedEnd> {
        let first = self.first_seed();
        let count = usize::try_from(self.seed_count()).unwrap_or(usize::MAX);
        let workers = self.jobs.min(count);
        if workers <= 1 {
            let mut ends = Vec::new();
            for index in 0..self.seed_count() {
                let seed = first + index;
                let end = self.check_seed(name, seed, test);
                let passed = end.passed();
                ends.push(end);
                if !passed {
                    break;
                }
            }
            return ends;
        }

        let next = AtomicUsize::new(0);
        let lowest_failure = AtomicUsize::new(usize::MAX);
        let (sender, receiver) = mpsc::channel();
        // Workers carry the test's thread name, as the seeds' threads do.
        let thread_name = thread::current().name().map(str::to_owned);
        thread::scope(|scope| {
            for worker in 0..workers {
                let sender = sender.clone();
                let (next, lowest_failure) = (&next, &lowest_failure);
                let mut builder = thread::Builder::new();
                if let Some(thread_name) = &thread_name {
                    builder = builder.name(thread_name.clone());
                }
                let work = move || {
                    loop {
                        if next.load(Ordering::Acquire) >= count {
                            return;
                        }
                        let slot = if worker == 0 {
                            Slot::take()
                        } else if let Some(slot) = Slot::try_take(self.jobs) {
                            slot
                        } else {
                            thread::park_timeout(SLOT_POLL);
                            continue;
                        };
                        let index = next.fetch_add(1, Ordering::AcqRel);
                        if index >= count || index > lowest_failure.load(Ordering::Acquire) {
                            return;
                        }
                        let end = self.check_seed(name, first + index as u64, test);
                        drop(slot);
                        if !end.passed() {
                            lowest_failure.fetch_min(index, Ordering::AcqRel);
                        }
                        if sender.send((index, end)).is_err() {
                            return;
                        }
                    }
                };
                builder
                    .spawn_scoped(scope, work)
                    .expect("compio-sim: failed to start a thread for the sweep");
            }
        });
        drop(sender);
        let mut ends: BTreeMap<usize, SeedEnd> = receiver.into_iter().collect();
        let stop = lowest_failure.load(Ordering::Acquire);
        let mut ordered = Vec::with_capacity(ends.len());
        for index in 0..count.min(stop.saturating_add(1)) {
            match ends.remove(&index) {
                Some(end) => ordered.push(end),
                None => break,
            }
        }
        ordered
    }

    /// Runs `seed`, twice when checking determinism, and says how it ended.
    fn check_seed<T: Test + Sync + ?Sized>(&self, name: &str, seed: u64, test: &T) -> SeedEnd {
        let replay = self.replay_line(seed, name, Determinism::Unchecked);
        // One flag: a seed the sample checks runs twice, and its builder
        // checks what is known to break replay (`Builder::check_determinism`).
        let check = self.checks_determinism_of(seed);
        let (first, first_datagrams, report) =
            match run_seed(name, seed, test, check, None, &replay) {
                Ok(run) => run,
                Err(payload) => return SeedEnd::Panicked(payload),
            };
        if check {
            // The second run needs about the room the first took: its trace is
            // allocated once instead of growing and faulting in fresh pages.
            let room = Some((first.len(), first.origins_len()));
            let (second, second_datagrams, _) =
                match run_seed(name, seed, test, check, room, &replay) {
                    Ok(run) => run,
                    Err(payload) => return SeedEnd::Panicked(payload),
                };
            let replay = self.replay_line(seed, name, Determinism::Failed);
            if let Some(report) = first.divergence_report(&second) {
                return SeedEnd::Diverged(format!(
                    "compio-sim: `{name}` is not deterministic with seed {seed}, \
                     {report}\n{replay}"
                ));
            }
            if first_datagrams != second_datagrams {
                return SeedEnd::Diverged(format!(
                    "compio-sim: `{name}` is not deterministic with seed {seed}: the two \
                     runs sent different UDP payloads\n{replay}"
                ));
            }
        }
        SeedEnd::Passed(report)
    }
}

/// Runs one seed on a thread of its own.
///
/// Some state is made once per thread from the OS's random source: the
/// keys of `std`'s hash maps and `rand`'s thread generator. On a new thread
/// it is made inside the simulation, from the seed, so two runs of a seed
/// iterate their hash maps in the same order.
/// See [`on_fresh_thread`](crate::on_fresh_thread).
fn run_seed<T: Test + Sync + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
    check: bool,
    room: Option<(usize, usize)>,
    replay: &str,
) -> thread::Result<(Trace, u64, coverage::Report)> {
    crate::fresh_thread::on_fresh_thread_caught(|| {
        run_seed_here(name, seed, test, check, room, replay)
    })
}

/// Runs one seed on this thread. Returns its trace, the digest of the UDP
/// payloads it sent (zero without `--cfg compio_sim`) and its coverage.
/// A failure prints `replay`, the line that tells how to replay the seed.
fn run_seed_here<T: Test + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
    check: bool,
    room: Option<(usize, usize)>,
    replay: &str,
) -> (Trace, u64, coverage::Report) {
    // Catch the panic to report the seed that failed, then re-raise it.
    #[allow(clippy::disallowed_methods, reason = "reports the failing seed")]
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        seed_hash_keys(seed);
        let mut builder = Builder::new();
        builder.seed(seed);
        test.configure(&mut builder);
        builder.seed(seed);
        if check {
            builder.check_determinism(true);
        }
        if let Some((events, origins)) = room {
            builder.reserve_trace(events, origins);
        }
        let mut sim = builder
            .build()
            .expect("compio-sim: failed to build the runtime");
        let result = test.run(&mut sim).and_then(|()| sim.check_forced());
        #[cfg(compio_sim)]
        let datagrams = sim.datagram_digest();
        #[cfg(not(compio_sim))]
        let datagrams = 0;
        let report = if result.is_ok() {
            sim.enter(coverage::take)
        } else {
            coverage::Report::default()
        };
        (result, (sim.take_trace(), datagrams, report))
    }));
    match outcome {
        Ok((Ok(()), run)) => run,
        Ok((Err(e), _)) => panic!("compio-sim: `{name}` failed with seed {seed}: {e}\n{replay}"),
        Err(payload) => {
            eprintln!("compio-sim: `{name}` failed with seed {seed}\n{replay}");
            resume_unwind(payload)
        }
    }
}

/// Makes this fresh thread's hash-map keys from `seed` before any code of
/// the test runs, so that a hash map made while the test configures its
/// builder (in a spec function, say) does not take the keys from the OS.
fn seed_hash_keys(seed: u64) {
    #[cfg(all(compio_sim, target_os = "linux"))]
    crate::interpose::entropy::make_hash_keys(seed);
    #[cfg(not(all(compio_sim, target_os = "linux")))]
    let _ = seed;
}
