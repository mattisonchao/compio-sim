//! The in-memory world behind compio's simulation driver.
//!
//! Built only with `--cfg compio_sim`, where compio forwards every socket and
//! file operation to the [`SimWorld`](compio::driver::sim::SimWorld) installed on the thread. This world
//! keeps a queue of future events ordered by virtual time; when nothing can
//! run, the driver asks it to [`poll`](compio::driver::sim::SimWorld::poll), and it jumps the
//! clock to the next event or timer.
//!
//! Latencies come from a random stream of their own, derived from the seed,
//! so the same seed delivers the same bytes at the same virtual instants.

pub(crate) mod bpf;
mod cmsg;
pub(crate) mod disk;
pub(crate) mod fs;
pub(crate) mod net;
mod ops;
mod state;
mod tcp_info;

pub(crate) use self::ops::World;
pub(crate) use self::state::{Config, Event, HandleHasher, Host, Object, State, errno};
