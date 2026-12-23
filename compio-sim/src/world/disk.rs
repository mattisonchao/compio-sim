//! Exact-operation control and the op trace of a disk.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use compio::driver::sim::OpId;

use super::fs::{Fs, OpenFile};

/// The kinds of disk operations, for [`OpFilter`] and the op trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum DiskOp {
    /// Opening or creating a file or directory.
    Open,
    /// Reading file content.
    Read,
    /// Writing file content.
    Write,
    /// `fsync` of a file.
    Sync,
    /// `fdatasync` of a file.
    DataSync,
    /// `fsync` of a directory.
    DirSync,
    /// Renaming.
    Rename,
    /// Removing a file or directory.
    Unlink,
    /// Creating a hard link.
    Link,
    /// Creating a symbolic link.
    Symlink,
    /// Creating a directory.
    Mkdir,
    /// Changing a file's size.
    Truncate,
    /// Reading metadata.
    Stat,
    /// Changing permission bits.
    Chmod,
    /// Listing a directory.
    ReadDir,
    /// Taking or releasing a file lock.
    Lock,
    /// Advice about the access pattern (`posix_fadvise`). It changes
    /// nothing; the trace entry records the advice.
    Advise,
}

/// Selects the disk operations a control counts: those under a path prefix
/// and of the given kinds. The default selects every operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpFilter {
    prefix: Option<PathBuf>,
    kinds: Option<BTreeSet<DiskOp>>,
}

impl OpFilter {
    /// Every operation.
    #[must_use]
    pub fn any() -> Self {
        Self::default()
    }

    /// Only operations on paths under `prefix` (or `prefix` itself).
    #[must_use]
    pub fn under(mut self, prefix: impl AsRef<Path>) -> Self {
        self.prefix = Some(prefix.as_ref().to_path_buf());
        self
    }

    /// Only operations of these kinds.
    #[must_use]
    pub fn kinds(mut self, kinds: impl IntoIterator<Item = DiskOp>) -> Self {
        self.kinds = Some(kinds.into_iter().collect());
        self
    }

    fn matches(&self, kind: DiskOp, paths: &[PathBuf]) -> bool {
        self.kinds.as_ref().is_none_or(|k| k.contains(&kind))
            && self
                .prefix
                .as_ref()
                .is_none_or(|p| paths.iter().any(|path| path.starts_with(p)))
    }
}

/// When [`Disk::crash_at`](crate::fs::Disk::crash_at) loses power, relative
/// to the chosen operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CrashPoint {
    /// The operation does not happen; it fails with `EIO`.
    Before,
    /// The operation happens and returns its result, then power is lost.
    /// An operation cancelled before it completes ends there: power is lost
    /// then, whether a write of it landed or not. One that a `fail_at` fails
    /// returns its error, then power is lost.
    After,
}

/// One disk operation in the trace.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TraceEntry {
    /// The operation's number on its disk, from 1.
    pub number: u64,
    /// The kind of operation.
    pub kind: DiskOp,
    /// The paths it names: the file's path for an operation on an open file,
    /// both paths for a rename or link.
    pub paths: Vec<PathBuf>,
    /// The offset of a read, a write or an advised range, the new size of a
    /// truncate.
    pub offset: Option<u64>,
    /// The length of a read, a write or an advised range (zero: to the end
    /// of the file).
    pub len: Option<usize>,
    /// The advice of an [`Advise`](DiskOp::Advise) operation, a
    /// `POSIX_FADV_*` value.
    pub advice: Option<i32>,
    /// The result: a byte count, or the `errno` it failed with. `None` while
    /// the operation is in flight.
    pub result: Option<Result<usize, i32>>,
    /// Virtual time the operation started.
    pub at: Duration,
}

#[derive(Debug, Clone, Copy)]
enum Action {
    Fail(i32),
    Crash(CrashPoint),
    Pause(Duration),
    Land,
}

#[derive(Debug, Clone)]
struct Rule {
    filter: OpFilter,
    remaining: u64,
    action: Action,
}

/// An operation admitted to a disk, waiting out its latency.
#[derive(Debug, Clone)]
pub(crate) struct Gate {
    pub(crate) ready_at: Duration,
    pub(crate) entry: usize,
    pub(crate) crash_after: bool,
    // What a write would store, should it land although cancelled.
    pub(crate) landing: Option<Landing>,
    // `land_cancelled_at` chose it: if cancelled, its write lands for sure.
    pub(crate) land: bool,
    // In flight when the disk restarted: it failed with `EIO`, traced so,
    // and fails so when it is next polled.
    pub(crate) lost: bool,
}

/// What a disk does with a new operation.
pub(crate) enum Admit {
    /// Fail it with this errno, without effect; with `crash_after`, a
    /// `crash_at` chose it too, and power is lost after the failure.
    Fail { errno: i32, crash_after: bool },
    /// Lose power now; the operation fails with `EIO`.
    CrashBefore,
    /// Run it after `extra` virtual time on top of the latency. With `land`,
    /// a write that is cancelled lands.
    Run {
        extra: Duration,
        crash_after: bool,
        land: bool,
    },
}

/// One machine's disk: the file system and its controls.
pub(crate) struct Disk {
    pub(crate) fs: Fs,
    rules: Vec<Rule>,
    trace: Vec<TraceEntry>,
    /// Lost power through `crash_at`: every operation fails until a restart.
    pub(crate) crashed: bool,
    pub(crate) gates: HashMap<OpId, Gate>,
    pub(crate) faults: DiskFaults,
    // The bytes its files may hold, if limited.
    pub(crate) capacity: Option<u64>,
}

impl Disk {
    /// A new disk, its standard directories made at `now`.
    pub(crate) fn new(now: Duration) -> Self {
        Self {
            fs: Fs::new(now),
            rules: Vec::new(),
            trace: Vec::new(),
            crashed: false,
            gates: HashMap::new(),
            faults: DiskFaults::default(),
            capacity: None,
        }
    }

    pub(crate) fn fail_at(&mut self, n: u64, errno: i32, filter: OpFilter) {
        self.add_rule(n, Action::Fail(errno), filter);
    }

    pub(crate) fn crash_at(&mut self, n: u64, point: CrashPoint, filter: OpFilter) {
        self.add_rule(n, Action::Crash(point), filter);
    }

    pub(crate) fn pause_at(&mut self, n: u64, pause: Duration, filter: OpFilter) {
        self.add_rule(n, Action::Pause(pause), filter);
    }

    pub(crate) fn land_cancelled_at(&mut self, n: u64, filter: OpFilter) {
        self.add_rule(n, Action::Land, filter);
    }

    fn add_rule(&mut self, n: u64, action: Action, filter: OpFilter) {
        assert!(n >= 1, "compio-sim: operations are numbered from 1");
        self.rules.push(Rule {
            filter,
            remaining: n,
            action,
        });
    }

    pub(crate) fn stop_failing(&mut self) {
        self.rules.clear();
    }

    pub(crate) fn ops(&self, filter: &OpFilter) -> u64 {
        self.trace
            .iter()
            .filter(|e| filter.matches(e.kind, &e.paths))
            .count() as u64
    }

    pub(crate) fn trace(&self, path: &Path) -> Vec<TraceEntry> {
        self.trace
            .iter()
            .filter(|e| e.paths.iter().any(|p| p == path))
            .cloned()
            .collect()
    }

    /// Count a new operation and decide what happens to it. Returns the
    /// index of its trace entry.
    pub(crate) fn admit(
        &mut self,
        kind: DiskOp,
        paths: Vec<PathBuf>,
        offset: Option<u64>,
        len: Option<usize>,
        advice: Option<i32>,
        now: Duration,
    ) -> (usize, Admit) {
        let mut fail = None;
        let mut crash = None;
        let mut extra = Duration::ZERO;
        let mut land = false;
        self.rules.retain_mut(|rule| {
            if !rule.filter.matches(kind, &paths) {
                return true;
            }
            rule.remaining -= 1;
            if rule.remaining > 0 {
                return true;
            }
            match rule.action {
                Action::Fail(e) => fail = fail.or(Some(e)),
                Action::Crash(p) => crash = crash.or(Some(p)),
                Action::Pause(d) => extra += d,
                Action::Land => land = true,
            }
            false
        });
        self.trace.push(TraceEntry {
            number: self.trace.len() as u64 + 1,
            kind,
            paths,
            offset,
            len,
            advice,
            result: None,
            at: now,
        });
        let entry = self.trace.len() - 1;
        let admit = match (crash, fail) {
            (Some(CrashPoint::Before), _) => Admit::CrashBefore,
            (crash, Some(e)) => Admit::Fail {
                errno: e,
                crash_after: crash == Some(CrashPoint::After),
            },
            (crash, None) => Admit::Run {
                extra,
                crash_after: crash == Some(CrashPoint::After),
                land,
            },
        };
        (entry, admit)
    }

    pub(crate) fn finish(&mut self, entry: usize, result: Result<usize, i32>) {
        self.trace[entry].result = Some(result);
    }
}

/// A write in flight: where its bytes go.
#[derive(Debug, Clone)]
pub(crate) struct Landing {
    pub(crate) file: OpenFile,
    pub(crate) offset: u64,
    pub(crate) data: Vec<u8>,
}

/// Random faults of a disk, each off (probability zero) by default.
///
/// Every fault is drawn from the seed, per operation. Set them with
/// [`Disk::set_faults`](crate::fs::Disk::set_faults):
///
/// ```
/// use std::time::Duration;
///
/// use compio_sim::fs::DiskFaults;
///
/// let faults = DiskFaults::new()
///     .fsync_failure(0.01)
///     .slow(0.1, Duration::from_millis(200));
/// assert_eq!(faults.fsync_failure, 0.01);
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct DiskFaults {
    /// Probability that an `fsync` or `fdatasync` of a file fails with
    /// `EIO`. Its unsynced writes are then dropped, as Linux drops dirty
    /// pages after a failed writeback: the file reads its durable content
    /// again, and the next sync succeeds with nothing to write. Code that
    /// retries the sync and trusts it loses data.
    pub fsync_failure: f64,
    /// Probability that a read hits a latent error: it fails with `EIO`, and
    /// so does every read of that range until it is written again.
    pub read_error: f64,
    /// Probability that a read returns its data with one bit flipped. The
    /// data on the disk stays intact.
    pub bit_flip: f64,
    /// Probability that an operation is slow, taking up to
    /// [`slow_latency`](Self::slow_latency) more.
    pub slow: f64,
    /// The most a slow operation takes on top of the usual latency.
    pub slow_latency: Duration,
    /// Probability that a write whose op was cancelled before it completed
    /// still reaches the page cache, as when the kernel had already taken
    /// it.
    pub cancelled_write_lands: f64,
}

impl DiskFaults {
    /// No faults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`fsync_failure`](Self::fsync_failure).
    #[must_use]
    pub fn fsync_failure(mut self, p: f64) -> Self {
        self.fsync_failure = p;
        self
    }

    /// Sets [`read_error`](Self::read_error).
    #[must_use]
    pub fn read_error(mut self, p: f64) -> Self {
        self.read_error = p;
        self
    }

    /// Sets [`bit_flip`](Self::bit_flip).
    #[must_use]
    pub fn bit_flip(mut self, p: f64) -> Self {
        self.bit_flip = p;
        self
    }

    /// Makes an operation slow with probability `p`, by up to `latency`.
    #[must_use]
    pub fn slow(mut self, p: f64, latency: Duration) -> Self {
        self.slow = p;
        self.slow_latency = latency;
        self
    }

    /// Sets [`cancelled_write_lands`](Self::cancelled_write_lands).
    #[must_use]
    pub fn cancelled_write_lands(mut self, p: f64) -> Self {
        self.cancelled_write_lands = p;
        self
    }
}
