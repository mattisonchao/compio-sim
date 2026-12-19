//! The simulated network (`--cfg compio_sim` only).
//!
//! compio's sockets talk to an in-memory network: TCP and Unix streams and
//! UDP datagrams between the sockets of the simulation, each packet delayed
//! by a random latency drawn from the seed.

use std::net::IpAddr;

use crate::context;

/// Registers `ip` as an address of the host `name` for name resolution, as an
/// entry in `/etc/hosts` would. `localhost` resolves to `127.0.0.1` unless
/// registered.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn add_host(name: &str, ip: IpAddr) {
    context::with(|shared| shared.world().with_state(|st| st.net.add_host(name, ip)));
}
