//! The simulated file system (`--cfg compio_sim` only).
//!
//! compio's file operations work on an in-memory tree. Writes are visible at
//! once; only what `sync_all` or `sync_data` flushed survives a
//! [`power_loss`].

use std::{io, path::Path};

use crate::context;

/// Creates a directory and its missing parents, without waiting for the
/// simulated disk. For setting up a test.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    context::with(|shared| {
        let world = shared.world();
        world.with_state(|st| {
            let now = st.now();
            st.fs.create_dir_all(path.as_ref(), now)
        })
    })
}

/// Simulates a power loss of the disk: every file falls back to the
/// contents it had at its last sync.
///
/// Open files stay open. TODO(model): directory changes are kept.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn power_loss() {
    context::with(|shared| shared.world().with_state(|st| st.fs.power_loss()));
}
