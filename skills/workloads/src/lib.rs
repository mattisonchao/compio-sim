//! A tiny replicated register: the example of the workloads skill.
//!
//! Each server keeps one value, tagged with a version, durably on its disk.
//! Clients read and write through majorities of the servers, in two rounds
//! each (the ABD algorithm), which keeps the register linearizable while a
//! minority of servers is down or cut off:
//!
//! - a write asks a majority for their versions, then stores its value with
//!   a higher version on a majority;
//! - a read asks a majority for their values, then stores the newest one
//!   back on a majority before it returns it, so that no later read can see
//!   an older value.
//!
//! The protocol is one text request per TCP connection: `get`, answered with
//! `val <version> <writer> <value>`, and `set <version> <writer> <value>`,
//! answered with `ok` once the value, or a newer one, is durable.

mod register;

pub use self::register::{PORT, Tagged, read, serve, write};
