//! Paths: making them absolute and resolving their symlinks.

use std::ffi::{CStr, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use super::{Fs, Kind, MAX_SYMLINKS};
use crate::world::errno;

pub(super) fn cpath(path: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(path.to_bytes()))
}

/// Join `path` to `base` and resolve `.` and `..` lexically: the path an op
/// names in its trace. To find what a path names, [`Fs::resolve`] takes
/// [`joined`].
pub(super) fn absolute(base: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in base.join(path).components() {
        match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// Join `path` to `base`, dropping `.` and keeping each `..` for
/// [`Fs::resolve`], which takes it after the symlinks before it, as Linux
/// does: `link/..` is the parent of where the link points, and `file/..`
/// is not a directory.
pub(super) fn joined(base: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in base.join(path).components() {
        match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => out.push(".."),
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// Whether the last component of a path, as the caller wrote it, is `.` or
/// `..`: the ops that change a directory refuse those, as Linux does.
/// [`Path`] drops a trailing `.`, so the bytes are read.
pub(super) fn last_is_dot(path: &CStr) -> Option<Dot> {
    let bytes = path.to_bytes();
    let end = bytes.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
    let last = bytes[..end].rsplit(|b| *b == b'/').next()?;
    match last {
        b"." => Some(Dot::Current),
        b".." => Some(Dot::Parent),
        _ => None,
    }
}

/// A last component that is not a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dot {
    /// `.`
    Current,
    /// `..`
    Parent,
}

pub(super) fn parent(path: &Path) -> PathBuf {
    path.parent().unwrap_or(Path::new("/")).to_path_buf()
}

impl Fs {
    /// Resolve symlinks in every component but the last, and in the last too
    /// when `follow`. Returns the path of the entry, which may not exist.
    pub(super) fn resolve(&self, path: &Path, follow: bool) -> io::Result<PathBuf> {
        self.resolve_ino(path, follow).map(|(path, _)| path)
    }

    /// [`resolve`](Self::resolve), with the inode the entry names, if it
    /// exists: found on the way, so the caller needs no second lookup.
    pub(super) fn resolve_ino(
        &self,
        path: &Path,
        follow: bool,
    ) -> io::Result<(PathBuf, Option<u64>)> {
        let mut pending: Vec<PathBuf> = vec![path.to_path_buf()];
        let mut hops = 0;
        'restart: while let Some(path) = pending.pop() {
            let mut cur = PathBuf::from("/");
            // The inode of `cur` when the step before found it, so that its
            // search check needs no second lookup.
            let mut cur_ino = None;
            let comps: Vec<_> = path.components().skip(1).collect();
            for (i, c) in comps.iter().enumerate() {
                let last = i + 1 == comps.len();
                // As on Linux, looking anything up in a directory needs its
                // search (x) permission.
                self.check_search(cur_ino.take().or_else(|| self.lookup(&cur)))?;
                // Every component before this one is resolved, so `..` goes
                // up from a directory, never from a symlink.
                if *c == Component::ParentDir {
                    cur.pop();
                    if last {
                        let ino = self.lookup(&cur);
                        return Ok((cur, ino));
                    }
                    continue;
                }
                cur.push(c);
                let Some(ino) = self.entries.get(&cur) else {
                    if last {
                        return Ok((cur, None));
                    }
                    return Err(errno(libc::ENOENT));
                };
                cur_ino = Some(*ino);
                let inode = &self.inodes[ino];
                match inode.kind {
                    Kind::Symlink if !last || follow => {
                        hops += 1;
                        if hops > MAX_SYMLINKS {
                            return Err(errno(libc::ELOOP));
                        }
                        let mut next = joined(&parent(&cur), &inode.target);
                        for rest in &comps[i + 1..] {
                            next.push(rest);
                        }
                        pending.push(next);
                        continue 'restart;
                    }
                    Kind::Dir | Kind::Symlink => {}
                    _ if last => {}
                    _ => return Err(errno(libc::ENOTDIR)),
                }
            }
            // The last component's inode, or `/`'s when there was none.
            let ino = cur_ino.or_else(|| self.lookup(&cur));
            return Ok((cur, ino));
        }
        unreachable!("resolve always returns from inside the loop")
    }

    /// Resolve `path`, as a caller wrote it, from `base`, with the inode the
    /// entry names if it exists; see [`resolve_ino`](Self::resolve_ino). A
    /// last `.` names the directory before it, its symlink followed: that
    /// must be a directory (`ENOTDIR`) that exists (`ENOENT`), as on Linux.
    /// [`Path`] drops a last `.`, so it is read from the bytes.
    pub(super) fn resolve_path_ino(
        &self,
        base: &Path,
        path: &CStr,
        follow: bool,
    ) -> io::Result<(PathBuf, Option<u64>)> {
        let dot = last_is_dot(path) == Some(Dot::Current);
        let (resolved, ino) = self.resolve_ino(&joined(base, cpath(path)), follow || dot)?;
        if dot {
            match ino.map(|ino| self.inodes[&ino].kind) {
                Some(Kind::Dir) => {}
                Some(_) => return Err(errno(libc::ENOTDIR)),
                None => return Err(errno(libc::ENOENT)),
            }
        }
        Ok((resolved, ino))
    }

    pub(super) fn lookup(&self, path: &Path) -> Option<u64> {
        self.entries.get(path).copied()
    }

    /// A directory, the inode `dir` if any, must grant search (x)
    /// permission, or the lookup fails with `EACCES`.
    fn check_search(&self, dir: Option<u64>) -> io::Result<()> {
        match dir.map(|ino| &self.inodes[&ino]) {
            Some(inode) if inode.kind == Kind::Dir && inode.mode & 0o100 == 0 => {
                Err(errno(libc::EACCES))
            }
            _ => Ok(()),
        }
    }

    /// Adding or removing an entry of the directory at `dir` needs its write
    /// and search (wx) permission, as on Linux: `EACCES` otherwise.
    pub(super) fn check_writable(&self, dir: &Path) -> io::Result<()> {
        match self.lookup(dir).map(|ino| &self.inodes[&ino]) {
            Some(inode) if inode.kind == Kind::Dir && inode.mode & 0o300 != 0o300 => {
                Err(errno(libc::EACCES))
            }
            _ => Ok(()),
        }
    }

    /// The parent of a resolved path must be an existing directory.
    pub(super) fn check_parent(&self, path: &Path) -> io::Result<()> {
        match self.lookup(&parent(path)).map(|ino| self.inodes[&ino].kind) {
            Some(Kind::Dir) => Ok(()),
            Some(_) => Err(errno(libc::ENOTDIR)),
            None => Err(errno(libc::ENOENT)),
        }
    }

    /// The absolute path an op names, for the op trace and filters.
    pub(crate) fn op_path(base: &Path, path: &CStr) -> PathBuf {
        absolute(base, cpath(path))
    }

    /// The inode at `path`, symlinks followed, and whether it is a socket's.
    pub(crate) fn node(&self, path: &Path) -> Option<(u64, bool)> {
        let path = self.resolve(&joined(Path::new("/"), path), true).ok()?;
        let ino = self.lookup(&path)?;
        Some((ino, self.inodes[&ino].kind == Kind::Socket))
    }
}
