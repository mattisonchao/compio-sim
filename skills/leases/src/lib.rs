//! A lease lock: the example of the leases skill.
//!
//! The server grants the lock to one client at a time, for [`LEASE`] by its
//! own monotonic clock. A client counts its lease from before its request
//! leaves, so its count ends no later than the server's, and works only
//! while its own clock says time is left.
//!
//! A lease does not protect a resource from a holder that pauses after its
//! last check (a long pause, a slow write already sent): the resource must
//! also reject such writes, usually by fencing tokens, a number that grows
//! with each grant and that the resource checks.

mod lease;

pub use self::lease::{Clock, LEASE, Lease, MARGIN, acquire, serve};
