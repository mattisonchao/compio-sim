//! The simulated disks (`--cfg compio_sim` only).
//!
//! compio's file operations work on an in-memory disk with Linux-like,
//! strict durability:
//!
//! - `sync_all` makes a file's content, size and permissions durable;
//!   `sync_data` makes its content and size durable, but not its permissions.
//!   A write to a file opened with `O_DSYNC` is durable when it returns, as
//!   if `sync_data` followed it, and with `O_SYNC` as if `sync_all` did. A
//!   new file's name still waits for its directory's sync. `O_DIRECT` is
//!   ignored.
//! - A new name, a rename, an unlink or a link is durable only once the
//!   directory it changes is fsynced (open the directory and call
//!   `sync_all`); a rename needs both directories.
//! - On a [power loss](Disk::power_loss) each unsynced write is lost, kept or
//!   torn by 512-byte sector, the pending directory changes survive as a
//!   prefix in order, and a file that grew may keep its size with a zero
//!   tail. Every choice comes from the seed.
//! - By default a rename over an existing file is ordered like any other
//!   rename: it may survive a power loss while the moved file's unsynced
//!   writes do not. [`Disk::set_rename_ordering`] with
//!   [`RenameOrdering::Lenient`] orders those writes before the rename, as
//!   ext4 does in its default `data=ordered` mode (the `auto_da_alloc` mount
//!   option, also a default, detects the replace-via-rename pattern; see
//!   <https://docs.kernel.org/admin-guide/ext4.html>).
//! - An offset or size past `i64::MAX` fails with `EINVAL`, as on Linux.
//!   File data, holes included, is held in memory, as zeros: a write or
//!   `set_len` at offset `n` takes `n` bytes of the host's memory. Where the
//!   host refuses the allocation it fails with `ENOSPC`. Where the host
//!   overcommits (`vm.overcommit_memory = 1`, common in containers) the
//!   allocation succeeds and filling it can exhaust memory and kill the test
//!   process. A [capacity](Disk::set_capacity), checked first, makes a write
//!   that would grow the files past it fail with `ENOSPC`, so set one for
//!   code that may write at large offsets; `set_len` is not checked against
//!   it, so keep its sizes small. 0.5.0 stores files sparsely.
//!
//! [`Disk`] also counts operations and can fail, crash or pause the n-th one
//! of those an [`OpFilter`] selects, keeps a per-path op trace, and takes and
//! boots [`DiskImage`]s. It can also fail at random, as [`DiskFaults`]
//! sets: failed fsyncs that drop dirty pages, latent read errors, bit flips,
//! slow operations and cancelled writes that land anyway; and run out of
//! space past a [capacity](Disk::set_capacity).
//!
//! ```no_run
//! use compio_sim::fs::{CrashPoint, Disk, DiskOp, OpFilter};
//!
//! # async fn store() {}
//! # compio_sim::Builder::new().build().unwrap().block_on(async {
//! let disk = Disk::current();
//! // Lose power right after the third write under /data.
//! let writes = OpFilter::any().under("/data").kinds([DiskOp::Write]);
//! disk.crash_at(3, CrashPoint::After, writes);
//! store().await;
//! if disk.is_crashed() {
//!     disk.restart();
//! }
//! # }).unwrap();
//! ```

use std::io;
use std::path::Path;
use std::time::Duration;

use crate::context;
use crate::machine::Machine;
pub use crate::world::disk::{CrashPoint, DiskFaults, DiskOp, OpFilter, TraceEntry};
pub use crate::world::fs::{DiskImage, ImageEntry, RenameOrdering};
use crate::world::{Host, State};

/// The disk of a machine in the running simulation.
///
/// Every [`Machine`] has one, and so does the code outside any process. A
/// disk outlives the processes of its machine: a process restart finds the
/// files where it left them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    host: Host,
}

impl Disk {
    /// The disk the calling code uses: the disk of its process's machine, or
    /// the disk of the code outside any process.
    ///
    /// # Panics
    ///
    /// Panics when called outside a simulation.
    #[must_use]
    pub fn current() -> Self {
        Self {
            host: context::with(|shared| shared.host()),
        }
    }

    /// The disk of `machine`.
    #[must_use]
    pub fn from_machine(machine: Machine) -> Self {
        Self {
            host: Host::of(machine),
        }
    }

    fn with<T>(self, f: impl FnOnce(&mut State) -> T) -> T {
        context::with(|shared| {
            shared.world().with_state(|st| {
                st.host = self.host;
                f(st)
            })
        })
    }

    /// Operations started on this disk that `filter` selects. Run once to
    /// count, then sweep `fail_at` or `crash_at` over `1..=n`.
    #[must_use]
    pub fn ops(self, filter: &OpFilter) -> u64 {
        self.with(|st| st.disk_mut().ops(filter))
    }

    /// Fail the `n`-th operation from now that `filter` selects with `errno`
    /// (for example `libc::EIO`), with no effect.
    pub fn fail_at(self, n: u64, errno: i32, filter: OpFilter) {
        self.with(|st| st.disk_mut().fail_at(n, errno, filter));
    }

    /// Lose power before or after the `n`-th operation from now that
    /// `filter` selects. The disk then fails every operation with `EIO`
    /// until [`restart`](Self::restart).
    pub fn crash_at(self, n: u64, point: CrashPoint, filter: OpFilter) {
        self.with(|st| st.disk_mut().crash_at(n, point, filter));
    }

    /// Hold the `n`-th operation from now that `filter` selects for `pause`
    /// of virtual time before it runs.
    pub fn pause_at(self, n: u64, pause: Duration, filter: OpFilter) {
        self.with(|st| st.disk_mut().pause_at(n, pause, filter));
    }

    /// Make the `n`-th operation from now that `filter` selects land although
    /// it is cancelled: if its future is dropped before the operation
    /// completes, a write still reaches the page cache, as when the kernel
    /// had already taken it. The caller sees the cancellation, not the
    /// result. Other kinds of operation are cancelled as usual.
    ///
    /// [`DiskFaults::cancelled_write_lands`] does the same at random.
    pub fn land_cancelled_at(self, n: u64, filter: OpFilter) {
        self.with(|st| st.disk_mut().land_cancelled_at(n, filter));
    }

    /// Remove every `fail_at`, `crash_at`, `pause_at` and `land_cancelled_at`
    /// not triggered yet. A restart does not: see [`restart`](Self::restart).
    pub fn stop_failing(self) {
        self.with(|st| st.disk_mut().stop_failing());
    }

    /// The operations that named `path`, in order.
    pub fn trace(self, path: impl AsRef<Path>) -> Vec<TraceEntry> {
        self.with(|st| st.disk_mut().trace(path.as_ref()))
    }

    /// Lose power now. Unsynced state is lost, kept or torn as the seed
    /// decides; file locks are released. Open files stay usable.
    pub fn power_loss(self) {
        self.with(|st| st.power_loss());
    }

    /// Whether a `crash_at` lost power and the disk waits for a restart.
    #[must_use]
    pub fn is_crashed(self) -> bool {
        self.with(|st| st.disk_mut().crashed)
    }

    /// Restart after a crash: every file open on the disk is closed (its
    /// handles fail with `EBADF`), and the disk serves operations again. An
    /// operation still in flight fails, with `EIO` (or `EBADF` on a file it
    /// closed): it never runs on the restarted disk.
    ///
    /// The `fail_at`, `crash_at`, `pause_at` and `land_cancelled_at` rules
    /// not triggered yet, and the [`DiskFaults`], last across a restart or a
    /// [`boot`](Self::boot), and keep counting operations where they were:
    /// a test can set a crash for after the restart. [`stop_failing`]
    /// removes the rules; a [machine wipe](crate::machine::wipe) replaces the
    /// disk, rules and faults with it.
    ///
    /// [`stop_failing`]: Self::stop_failing
    pub fn restart(self) {
        self.with(|st| st.restart(None));
    }

    /// The durable state, as a power loss now would keep it with every
    /// unsynced write lost. A name under a directory whose own name is not
    /// durable is left out, as a power loss would lose it.
    #[must_use]
    pub fn snapshot(self) -> DiskImage {
        self.with(|st| st.fs().snapshot())
    }

    /// What the disk holds now, as a read would see it: unsynced writes and
    /// names included. Use it to check the files of a stopped process, or of
    /// a machine that is down, without running code on it.
    #[must_use]
    pub fn image(self) -> DiskImage {
        self.with(|st| st.fs().image())
    }

    /// Replace the disk with `image`, as a restart onto another disk: open
    /// files are closed, operations in flight fail with `EIO`, and
    /// everything in the image is durable.
    pub fn boot(self, image: &DiskImage) {
        self.with(|st| st.restart(Some(image)));
    }

    /// Turns on the random [`DiskFaults`] of this disk, replacing earlier
    /// ones. `DiskFaults::new()` turns them all off.
    pub fn set_faults(self, faults: DiskFaults) {
        self.with(|st| st.disk_mut().faults = faults);
    }

    /// The random faults of this disk.
    #[must_use]
    pub fn faults(self) -> DiskFaults {
        self.with(|st| st.disk_mut().faults.clone())
    }

    /// Limits the bytes the files of this disk may hold together; a write
    /// that would grow them past it fails with `ENOSPC`. `None` lifts the
    /// limit, the default.
    pub fn set_capacity(self, bytes: impl Into<Option<u64>>) {
        let bytes = bytes.into();
        self.with(|st| st.disk_mut().capacity = bytes);
    }

    /// The limit [`Disk::set_capacity`] set, if any.
    pub(crate) fn capacity(self) -> Option<u64> {
        self.with(|st| st.disk_mut().capacity)
    }

    /// Sets how a rename that replaces an existing file is ordered against
    /// the moved file's unsynced writes. [`RenameOrdering::Strict`], the
    /// default, promises only what POSIX does; [`RenameOrdering::Lenient`]
    /// follows ext4's default `data=ordered` mode, where writing a temporary
    /// file and renaming it over the old one without an fsync leaves either
    /// the old content or the whole new content after a power loss.
    ///
    /// The setting applies to renames made after the call. It lasts across
    /// restarts and boots of the disk; a [machine wipe](crate::machine::wipe)
    /// resets it with the rest of the disk.
    pub fn set_rename_ordering(self, ordering: RenameOrdering) {
        self.with(|st| st.fs().set_rename_ordering(ordering));
    }

    /// How this disk orders a rename over an existing file.
    #[must_use]
    pub fn rename_ordering(self) -> RenameOrdering {
        self.with(|st| st.fs().rename_ordering())
    }

    /// The bytes the files of this disk hold, as they read now.
    #[must_use]
    pub fn usage(self) -> u64 {
        self.with(|st| st.fs().used())
    }

    /// Gives `len` bytes of the file at `path` from `offset` a latent error:
    /// reads that touch them fail with `EIO` until they are written again.
    ///
    /// # Errors
    ///
    /// Fails with `NotFound` if no file is at `path`.
    pub fn latent_error(self, path: impl AsRef<Path>, offset: u64, len: u64) -> io::Result<()> {
        self.with(|st| {
            let ino = st
                .fs()
                .ino_of(path.as_ref())
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            st.fs().mark_bad(ino, offset, len);
            Ok(())
        })
    }

    /// Create a directory and its missing parents, durable at once and not
    /// counted as operations. For test setup.
    pub fn create_dir_all(self, path: impl AsRef<Path>) -> io::Result<()> {
        self.with(|st| {
            let now = st.file_time();
            st.fs().create_dir_all(path.as_ref(), now)
        })
    }
}

/// Create a directory and its missing parents on the current disk, durable
/// at once. For test setup.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    Disk::current().create_dir_all(path)
}

/// Lose power on the current disk; see [`Disk::power_loss`].
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn power_loss() {
    Disk::current().power_loss();
}
