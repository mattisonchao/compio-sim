//! Replacements for libc functions that would let a simulation see the real
//! machine (Linux, `--cfg compio_sim`).
//!
//! The test binary links compio-sim, so the functions defined here take the
//! place of libc's: calls from Rust code, from statically linked C code
//! (aws-lc, ring) and lookups through `dlsym` all reach them. On a thread
//! running a simulation they answer from it; on any other thread, or before a
//! simulation starts, they forward to the real libc function found with
//! `dlsym(RTLD_NEXT, ..)`.
//!
//! - [`clock`]: `clock_gettime`, `gettimeofday` and `time` read virtual time.
//! - [`entropy`]: `getrandom`, `getentropy` and `syscall(SYS_getrandom, ..)`
//!   hand out bytes from the simulation's entropy stream.
//! - [`ids`]: `getuid`, `geteuid`, `getgid` and `getegid` name the user and
//!   group that own the simulated files, and `umask` is each simulated
//!   process's own.
//! - [`host`]: `gethostname` and `uname`'s node name are the calling process's
//!   machine's name.
//! - [`passwd`]: `getpwuid`, `getpwnam` and their `_r` forms answer from a
//!   simulated user database, `root` and `sim`.
//! - [`syscall`]: calls by number; `SYS_getrandom` goes to [`entropy`], and
//!   real io_uring (`SYS_io_uring_setup`, and enter and register on a ring
//!   made inside) is reported as an escape.
//! - [`socket`]: `socket`, `bind`, `listen` and `connect` make and set up
//!   simulated sockets, so sockets built with `socket2` or `std::net` run on
//!   the simulated network.
//! - [`socket_io`]: `send`, `recv`, `read`, `write` and their relatives,
//!   `shutdown` and `accept` on a simulated socket go to the world or are
//!   escapes, never to the placeholder fd.
//! - [`escape`]: calls that create real files or threads, resolve
//!   names or sleep are reported as escapes.
//! - [`dup`]: `dup`, `dup2`, `dup3` and `fcntl(F_DUPFD)` of a simulated
//!   socket's fd make another fd of the same socket.
//! - `posix_fadvise` on a simulated file is recorded in its disk's trace.
//! - `fstatvfs` and `fstatfs` on a simulated file report its disk's capacity
//!   and free space.
//!
//! The functions must never panic or unwind: they are called through C
//! signatures.

#![allow(unsafe_code)]

pub(crate) mod clock;
mod dup;
mod elf;
pub(crate) mod entropy;
pub(crate) mod escape;
mod fds;
mod host;
mod ids;
mod passwd;
mod socket;
mod socket_io;
mod support;
mod syscall;

pub(crate) use self::support::{internal, is_internal, lookup, real, self_test, set_errno};
