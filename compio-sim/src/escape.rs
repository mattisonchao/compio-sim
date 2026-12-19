//! Escape detection: code inside a simulation that reaches the real machine.
//!
//! With `--cfg compio_sim` on Linux, compio's sockets and files run on the
//! simulated world. Code that goes around compio — `std::net`, `std::fs`,
//! `std::thread::spawn`, a blocking DNS lookup or `std::thread::sleep` —
//! would still reach the kernel and make the run depend on the machine.
//! These calls are caught while a simulation runs on the thread:
//!
//! | Call | Made by, for example |
//! |---|---|
//! | `socket`, `socketpair`, `bind`, `connect` | `std::net`, `socket2` |
//! | `open64`, `openat`, `openat64` (reported as `open`) | `std::fs` |
//! | `pthread_create` | `std::thread::spawn` |
//! | `getaddrinfo` | `ToSocketAddrs` for host names |
//! | `nanosleep`, `clock_nanosleep` | `std::thread::sleep` |
//!
//! (`open` itself cannot be replaced from Rust: it is variadic. The standard
//! library opens files with `open64` on Linux.)
//!
//! By default the first escape fails the run: the call returns `EPERM` (a
//! sleep returns at once), its name and a backtrace are printed, and
//! [`Sim::block_on`](crate::Sim::block_on) returns
//! [`Error::Escape`](crate::Error::Escape). [`Escapes`] lets a test only warn,
//! or allow some calls.
//!
//! Writes to stdout and stderr, the simulation driver's own placeholder fds,
//! and anything before or after a simulation runs on the thread are not
//! escapes. Without `--cfg compio_sim`, or off Linux, nothing is caught.

use std::fmt;

/// What a simulation does when code inside it reaches the real machine.
///
/// ```
/// let mut builder = compio_sim::Builder::new();
/// // `open` is fine for this test (it reads a fixture); anything else fails.
/// builder.escapes(compio_sim::Escapes::fail().allow("open"));
/// ```
#[derive(Debug, Clone, Default)]
pub struct Escapes {
    warn: bool,
    allowed: Vec<&'static str>,
}

impl Escapes {
    /// Fail the run at the first escape (the default).
    pub fn fail() -> Self {
        Self::default()
    }

    /// Print a warning once per kind of call, and let the call reach the
    /// kernel.
    pub fn warn() -> Self {
        Self {
            warn: true,
            allowed: Vec::new(),
        }
    }

    /// Let calls of the libc function `call` (for example `"open"` or
    /// `"pthread_create"`) through without a report.
    pub fn allow(mut self, call: &'static str) -> Self {
        self.allowed.push(call);
        self
    }

    #[cfg_attr(not(all(compio_sim, target_os = "linux")), allow(dead_code))]
    pub(crate) fn allows(&self, call: &str) -> bool {
        self.allowed.contains(&call)
    }

    #[cfg_attr(not(all(compio_sim, target_os = "linux")), allow(dead_code))]
    pub(crate) fn warns(&self) -> bool {
        self.warn
    }
}

/// A call that went around the simulation, reported by
/// [`Error::Escape`](crate::Error::Escape).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Escape {
    /// The libc function, for example `"open"`.
    pub call: &'static str,
    /// Its main argument, for example the path, when it has one.
    pub detail: String,
    /// Where it was called from.
    pub backtrace: String,
}

impl fmt::Display for Escape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}`", self.call)?;
        if !self.detail.is_empty() {
            write!(f, " ({})", self.detail)?;
        }
        write!(
            f,
            " reached the real machine from inside the simulation\n{}",
            self.backtrace
        )
    }
}
