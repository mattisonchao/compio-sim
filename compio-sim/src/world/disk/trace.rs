//! A disk's op trace, stored compactly: every op is kept for the whole run,
//! so each takes 48 bytes and no allocation of its own. Paths are interned,
//! and a [`TraceEntry`] is built only when the trace is read.

use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{BuildHasherDefault, DefaultHasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{DiskOp, OpFilter, TraceEntry};

/// No path in this slot: the op names one path.
const NO_PATH: u32 = u32::MAX;

// Which of an op's optional fields it has.
const OFFSET: u8 = 1;
const LEN: u8 = 2;
const ADVICE: u8 = 4;
const DONE: u8 = 8;
const FAILED: u8 = 16;

/// One op. Its number is its index plus one; a field whose flag is not set
/// is zero.
#[derive(Debug, Clone, Copy)]
struct Op {
    /// Virtual time it started, in nanoseconds.
    at: u64,
    offset: u64,
    len: u64,
    /// A byte count, or with `FAILED` an errno.
    result: u64,
    /// The interned paths it names: one, or two for a rename or link.
    paths: [u32; 2],
    advice: i32,
    kind: DiskOp,
    flags: u8,
}

impl Op {
    fn paths(&self) -> impl Iterator<Item = u32> {
        self.paths.into_iter().filter(|p| *p != NO_PATH)
    }
}

/// The ops of one disk, in the order they were admitted.
#[derive(Debug, Default)]
pub(super) struct OpTrace {
    ops: Vec<Op>,
    paths: Vec<PathBuf>,
    /// Each path's id, by its bytes: hashing a `Path` walks its
    /// components, and the paths ops name are normalized already. Its
    /// hasher has fixed keys: a `RandomState` made here would take the next
    /// keys of the thread, and change the order of every hash map the
    /// program makes after it, so seeds would replay differently.
    ids: HashMap<OsString, u32, BuildHasherDefault<DefaultHasher>>,
}

impl OpTrace {
    /// Record a new op, in flight, and return its index.
    pub(super) fn push(
        &mut self,
        kind: DiskOp,
        paths: Vec<PathBuf>,
        offset: Option<u64>,
        len: Option<usize>,
        advice: Option<i32>,
        at: Duration,
    ) -> usize {
        assert!(
            (1..=2).contains(&paths.len()),
            "compio-sim: a disk op names one or two paths"
        );
        let mut ids = [NO_PATH; 2];
        for (slot, path) in ids.iter_mut().zip(paths) {
            *slot = self.intern(path);
        }
        let mut flags = 0;
        let mut set = |flag: u8, present: bool| {
            if present {
                flags |= flag;
            }
        };
        set(OFFSET, offset.is_some());
        set(LEN, len.is_some());
        set(ADVICE, advice.is_some());
        self.ops.push(Op {
            at: u64::try_from(at.as_nanos()).expect("virtual time fits in u64 nanoseconds"),
            offset: offset.unwrap_or(0),
            len: len.map_or(0, |n| n as u64),
            result: 0,
            paths: ids,
            advice: advice.unwrap_or(0),
            kind,
            flags,
        });
        self.ops.len() - 1
    }

    fn intern(&mut self, path: PathBuf) -> u32 {
        if let Some(id) = self.ids.get(path.as_os_str()) {
            return *id;
        }
        let id = u32::try_from(self.paths.len())
            .ok()
            .filter(|id| *id != NO_PATH)
            .expect("compio-sim: fewer than 2^32 - 1 distinct paths on a disk");
        self.paths.push(path.clone());
        self.ids.insert(path.into_os_string(), id);
        id
    }

    /// Record the result of the op at `index`.
    pub(super) fn finish(&mut self, index: usize, result: Result<usize, i32>) {
        let op = &mut self.ops[index];
        op.flags &= !FAILED;
        op.flags |= DONE;
        match result {
            Ok(n) => op.result = n as u64,
            Err(e) => {
                op.flags |= FAILED;
                op.result = u64::from(e.cast_unsigned());
            }
        }
    }

    /// The number of ops `filter` selects.
    pub(super) fn count(&self, filter: &OpFilter) -> u64 {
        // Each path is checked against the prefix once, not once per op.
        let under: Vec<bool> = match &filter.prefix {
            Some(prefix) => self.paths.iter().map(|p| p.starts_with(prefix)).collect(),
            None => Vec::new(),
        };
        self.ops
            .iter()
            .filter(|op| {
                filter.kinds.as_ref().is_none_or(|k| k.contains(&op.kind))
                    && (filter.prefix.is_none() || op.paths().any(|p| under[p as usize]))
            })
            .count() as u64
    }

    /// The ops that name `path`, compared as paths are: by component.
    pub(super) fn naming(&self, path: &Path) -> Vec<TraceEntry> {
        let named: Vec<bool> = self.paths.iter().map(|p| p == path).collect();
        if !named.contains(&true) {
            return Vec::new();
        }
        self.ops
            .iter()
            .enumerate()
            .filter(|(_, op)| op.paths().any(|p| named[p as usize]))
            .map(|(i, op)| self.entry(i, op))
            .collect()
    }

    fn entry(&self, index: usize, op: &Op) -> TraceEntry {
        let has = |flag: u8| op.flags & flag != 0;
        TraceEntry {
            number: index as u64 + 1,
            kind: op.kind,
            paths: op.paths().map(|p| self.paths[p as usize].clone()).collect(),
            offset: has(OFFSET).then_some(op.offset),
            len: has(LEN).then_some(op.len as usize),
            advice: has(ADVICE).then_some(op.advice),
            result: has(DONE).then(|| {
                if has(FAILED) {
                    Err(u32::try_from(op.result)
                        .expect("an errno fits in 32 bits")
                        .cast_signed())
                } else {
                    Ok(op.result as usize)
                }
            }),
            at: Duration::from_nanos(op.at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_op_is_48_bytes() {
        assert_eq!(size_of::<Op>(), 48);
    }

    #[test]
    fn entries_read_back_as_recorded() {
        let mut t = OpTrace::default();
        let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        let at = Duration::new(3, 7);
        let i = t.push(
            DiskOp::Write,
            vec![a.clone()],
            Some(u64::MAX),
            Some(usize::MAX),
            None,
            at,
        );
        t.finish(i, Ok(usize::MAX));
        let j = t.push(
            DiskOp::Rename,
            vec![a.clone(), b.clone()],
            None,
            None,
            None,
            at,
        );
        t.finish(j, Err(i32::MIN));
        let k = t.push(
            DiskOp::Advise,
            vec![b.clone()],
            Some(0),
            Some(0),
            Some(i32::MIN),
            at,
        );
        let entries = t.naming(&a);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            TraceEntry {
                number: 1,
                kind: DiskOp::Write,
                paths: vec![a.clone()],
                offset: Some(u64::MAX),
                len: Some(usize::MAX),
                advice: None,
                result: Some(Ok(usize::MAX)),
                at,
            }
        );
        assert_eq!(entries[1].paths, vec![a.clone(), b.clone()]);
        assert_eq!(entries[1].result, Some(Err(i32::MIN)));
        let last = &t.naming(&b)[1];
        assert_eq!(
            (last.number, last.advice, last.result),
            (k as u64 + 1, Some(i32::MIN), None)
        );
        assert!(t.naming(Path::new("/c")).is_empty());
        assert_eq!(t.count(&OpFilter::any().under("/b")), 2);
        assert_eq!(t.count(&OpFilter::any().kinds([DiskOp::Write])), 1);
        assert_eq!(t.count(&OpFilter::any()), 3);
    }

    #[test]
    fn a_path_spelled_two_ways_is_one_path_to_read() {
        let mut t = OpTrace::default();
        let at = Duration::ZERO;
        t.push(
            DiskOp::Stat,
            vec![PathBuf::from("/a/b")],
            None,
            None,
            None,
            at,
        );
        t.push(
            DiskOp::Stat,
            vec![PathBuf::from("/a//b/")],
            None,
            None,
            None,
            at,
        );
        assert_eq!(t.naming(Path::new("/a/b/")).len(), 2);
        assert_eq!(t.count(&OpFilter::any().under("/a/b")), 2);
    }
}
