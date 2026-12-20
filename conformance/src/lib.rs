//! Op-level conformance suite for compio.
//!
//! Every test pins one observable semantic of a compio operation (a result, a
//! byte count or an [`std::io::ErrorKind`]) and runs once per backend. The
//! same tests are meant to run against a simulated backend later, which must
//! give the same results as the real kernel.

mod backend;
mod macros;
mod scratch;

#[cfg(compio_sim)]
pub use self::backend::run_sim;
pub use self::backend::{Backend, run};
pub use self::scratch::Scratch;
