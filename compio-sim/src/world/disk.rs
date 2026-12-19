//! Exact-operation control and the op trace of a disk.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::Duration,
};

use compio::driver::sim::OpId;

use super::fs::Fs;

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
    pub fn any() -> Self {
        Self::default()
    }

    /// Only operations on paths under `prefix` (or `prefix` itself).
    pub fn under(mut self, prefix: impl AsRef<Path>) -> Self {
        self.prefix = Some(prefix.as_ref().to_path_buf());
        self
    }

    /// Only operations of these kinds.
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
pub enum CrashPoint {
    /// The operation does not happen; it fails with `EIO`.
    Before,
    /// The operation happens and returns its result, then power is lost.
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
    /// The offset of a read or write, the new size of a truncate.
    pub offset: Option<u64>,
    /// The length of a read or write.
    pub len: Option<usize>,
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
}

/// What a disk does with a new operation.
pub(crate) enum Admit {
    /// Fail it with this errno, without effect.
    Fail(i32),
    /// Lose power now; the operation fails with `EIO`.
    CrashBefore,
    /// Run it after `extra` virtual time on top of the latency.
    Run { extra: Duration, crash_after: bool },
}

/// One machine's disk: the file system and its controls.
pub(crate) struct Disk {
    pub(crate) fs: Fs,
    rules: Vec<Rule>,
    trace: Vec<TraceEntry>,
    /// Lost power through `crash_at`: every operation fails until a restart.
    pub(crate) crashed: bool,
    pub(crate) gates: HashMap<OpId, Gate>,
}

impl Disk {
    pub(crate) fn new() -> Self {
        Self {
            fs: Fs::new(),
            rules: Vec::new(),
            trace: Vec::new(),
            crashed: false,
            gates: HashMap::new(),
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
        now: Duration,
    ) -> (usize, Admit) {
        let mut fail = None;
        let mut crash = None;
        let mut extra = Duration::ZERO;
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
            }
            false
        });
        self.trace.push(TraceEntry {
            number: self.trace.len() as u64 + 1,
            kind,
            paths,
            offset,
            len,
            result: None,
            at: now,
        });
        let entry = self.trace.len() - 1;
        let admit = match (crash, fail) {
            (Some(CrashPoint::Before), _) => Admit::CrashBefore,
            (_, Some(e)) => Admit::Fail(e),
            (crash, None) => Admit::Run {
                extra,
                crash_after: crash == Some(CrashPoint::After),
            },
        };
        (entry, admit)
    }

    pub(crate) fn finish(&mut self, entry: usize, result: Result<usize, i32>) {
        self.trace[entry].result = Some(result);
    }
}
