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
//!    workloads running alongside. It ends when every workload's `start`
//!    has returned; with no workloads, it lasts the whole duration.
//!    `buggify!` fires only in this phase;
//! 4. **quiescence**: the faults stop. The network heals, each disk gets
//!    back the faults and capacity it had when setup ended (none, unless a
//!    workload set them in `setup`), and every machine and process that is
//!    down boots again. Clock skews stay, so the checks also run on skewed
//!    clocks;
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
//!             let ms = cx.knob("ping_ms").ok_or("the spec declares ping_ms")?;
//!             compio::time::sleep(Duration::from_millis(ms)).await;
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
mod run;
mod spec;

pub use self::faults::Faults;
pub(crate) use self::run::DynWorkload;
pub use self::run::{SpecTest, WorkloadCx, knob};
pub use self::spec::{ClusterSpec, Drawn, Member, Phase, TestSpec};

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
