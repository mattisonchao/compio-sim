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
//! | `socket` for a kind of socket the world does not model (`AF_NETLINK`, `SOCK_RAW`, ...), `socketpair`, and `bind`, `connect` on a real socket made inside | `socket2`, `std::os::unix::net::UnixStream::pair` |
//! | `open64`, `openat`, `openat64` (reported as `open`) | `std::fs` |
//! | `pthread_create` | `std::thread::spawn` |
//! | `syscall(SYS_io_uring_setup)` (reported as `io_uring_setup`), and `SYS_io_uring_enter`, `SYS_io_uring_register` on a ring made inside (`io_uring_enter`, `io_uring_register`) | a copy of compio, or the `io-uring` crate, that is not the simulated compio |
//! | `getaddrinfo` | `ToSocketAddrs` for host names |
//! | `fdopen` on a simulated socket | C code that wraps a socket in a `FILE*` (stdio would read and write past the world) |
//! | `nanosleep`, `clock_nanosleep` | `std::thread::sleep` |
//! | `stat`, `lstat`, `fstatat`, `statx` and their `64` forms (reported as `stat`) | `std::fs::metadata`, `Path::exists` |
//! | `statvfs`, `statfs` and their `64` forms (`statfs`), and `fstatvfs`, `fstatfs` on a real fd made inside | `fs2::available_space`, `nix::sys::statvfs` |
//! | `mkdir`, `mkdirat` (`mkdir`) | `std::fs::create_dir` |
//! | `unlink`, `unlinkat` (`unlink`) | `std::fs::remove_file` |
//! | `rename`, `renameat` (`rename`) | `std::fs::rename` |
//! | `flock`, and `fcntl` lock commands (`lock`) | `File::lock`, `fd-lock` |
//! | `read`, `pread`, `readv` and `write`, `pwrite`, `writev` with their `64` forms (`read`, `write`), and `fstat` through `statx` (`stat`), on a real fd made inside the simulation | `std::fs::File` opened inside |
//!
//! (`open` itself cannot be replaced from Rust: it is variadic. The standard
//! library opens files with `open64` on Linux.)
//!
//! Sockets made through libc are simulated instead of caught: `socket` for an
//! IPv4, IPv6 or Unix stream or datagram socket creates a simulated socket of
//! the calling process, and `bind`, `listen`, `connect` and the socket options
//! on it go to the world. A blocking TCP `connect` stops the simulation until
//! the handshake ends, running only the world's own events meanwhile.
//!
//! I/O through libc on such a socket goes to the world too: `send`, `recv`,
//! their `to`, `from` and `msg` forms, `read`, `write`, `readv`, `writev`
//! and `shutdown`. A call blocks while the packets it waits for are on the
//! network; if it would wait for another task, which cannot run while the
//! thread blocks, it is an escape named after the call (with `MSG_DONTWAIT`,
//! `EAGAIN` instead). `accept`, `accept4`, `sendmmsg` and `recvmmsg` on a
//! simulated socket are escapes. Either report says to hand the socket to
//! compio with `from_std`.
//!
//! By default the first escape fails the run: the call returns `EPERM` (a
//! sleep returns at once), its name and a backtrace are printed, and
//! [`Sim::block_on`](crate::Sim::block_on) returns
//! [`Error::Escape`](crate::Error::Escape). [`Escapes`] lets a test only warn,
//! or allow some calls.
//!
//! A real fd counts as made inside the simulation when an `open` or `socket`
//! escape on it was allowed or only warned about. Reads and writes on any
//! other fd are not escapes: stdin, stdout and stderr, the simulation
//! driver's own placeholder and epoll fds, and fds opened outside any
//! simulation. Neither is anything before or after a simulation runs on the
//! thread. Without `--cfg compio_sim`, or off Linux, nothing is caught.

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
    #[must_use]
    pub fn fail() -> Self {
        Self::default()
    }

    /// Print a warning once per kind of call, and let the call reach the
    /// kernel.
    #[must_use]
    pub fn warn() -> Self {
        Self {
            warn: true,
            allowed: Vec::new(),
        }
    }

    /// Let calls of the libc function `call` (for example `"open"` or
    /// `"pthread_create"`) through without a report.
    #[must_use]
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
