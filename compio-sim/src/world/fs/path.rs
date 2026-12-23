//! Paths: making them absolute and resolving their symlinks.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use super::{Fs, Kind, MAX_SYMLINKS};
use crate::world::errno;

/// The longest name Linux takes in a path (`NAME_MAX`).
const NAME_MAX: usize = 255;
/// The size of the longest path Linux takes, its NUL counted (`PATH_MAX`).
pub(super) const PATH_MAX: usize = 4096;

pub(super) fn cpath(path: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(path.to_bytes()))
}

/// `path` as the C string an op takes, as a Unix socket's name gives it.
pub(super) fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| errno(libc::EINVAL))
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

/// Whether the path, as the caller wrote it, ends in a slash after a name:
/// on Linux it then names a directory. [`Path`] drops a trailing slash, so
/// the bytes are read.
pub(super) fn trailing_slash(path: &CStr) -> bool {
    let bytes = path.to_bytes();
    bytes.last() == Some(&b'/') && bytes.iter().any(|b| *b != b'/')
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
        let mut pending: Vec<PathBuf> = vec![path.to_path_buf()];
        let mut hops = 0;
        'restart: while let Some(path) = pending.pop() {
            let mut cur = PathBuf::from("/");
            let comps: Vec<_> = path.components().skip(1).collect();
            for (i, c) in comps.iter().enumerate() {
                let last = i + 1 == comps.len();
                // As on Linux, looking anything up in a directory needs its
                // search (x) permission.
                self.check_search(&cur)?;
                // Every component before this one is resolved, so `..` goes
                // up from a directory, never from a symlink.
                if *c == Component::ParentDir {
                    cur.pop();
                    if last {
                        return Ok(cur);
                    }
                    continue;
                }
                // As Linux, a name longer than NAME_MAX fails as it is walked,
                // before it is looked up.
                if c.as_os_str().len() > NAME_MAX {
                    return Err(errno(libc::ENAMETOOLONG));
                }
                cur.push(c);
                let Some(ino) = self.entries.get(&cur) else {
                    if last {
                        return Ok(cur);
                    }
                    return Err(errno(libc::ENOENT));
                };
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
            return Ok(cur);
        }
        unreachable!("resolve always returns from inside the loop")
    }

    /// Resolve `path`, as a caller wrote it, from `base`; see
    /// [`resolve`](Self::resolve). A last `.` names the directory before
    /// it, its symlink followed: that must be a directory (`ENOTDIR`) that
    /// exists (`ENOENT`), as on Linux. [`Path`] drops a last `.`, so it is
    /// read from the bytes. A path of PATH_MAX bytes or more, or with a name
    /// longer than NAME_MAX, fails with `ENAMETOOLONG`. An empty path fails
    /// with `ENOENT`.
    ///
    /// When `follow`, a path that ends in a slash must not name anything but
    /// a directory (`ENOTDIR`); the ops that do not follow a last symlink
    /// judge a trailing slash themselves, as Linux does.
    pub(super) fn resolve_path(
        &self,
        base: &Path,
        path: &CStr,
        follow: bool,
    ) -> io::Result<PathBuf> {
        // As Linux, an empty path names nothing.
        if path.is_empty() {
            return Err(errno(libc::ENOENT));
        }
        if path.to_bytes().len() >= PATH_MAX {
            return Err(errno(libc::ENAMETOOLONG));
        }
        let dot = last_is_dot(path) == Some(Dot::Current);
        let resolved = self.resolve(&joined(base, cpath(path)), follow || dot)?;
        if dot {
            match self.lookup(&resolved).map(|ino| self.inodes[&ino].kind) {
                Some(Kind::Dir) => {}
                Some(_) => return Err(errno(libc::ENOTDIR)),
                None => return Err(errno(libc::ENOENT)),
            }
        } else if follow && trailing_slash(path) {
            // A trailing slash: what the path names, if anything, must be a
            // directory. A missing one is the op's to judge.
            if self
                .lookup(&resolved)
                .is_some_and(|ino| self.inodes[&ino].kind != Kind::Dir)
            {
                return Err(errno(libc::ENOTDIR));
            }
        }
        Ok(resolved)
    }

    pub(super) fn lookup(&self, path: &Path) -> Option<u64> {
        self.entries.get(path).copied()
    }

    /// A directory at `dir` must grant search (x) permission, or the lookup
    /// fails with `EACCES`.
    fn check_search(&self, dir: &Path) -> io::Result<()> {
        match self.lookup(dir).map(|ino| &self.inodes[&ino]) {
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

    /// The inode a Unix socket's `path` names, and whether it is a
    /// socket's, looked up as Linux's `unix_find_bsd` does: symlinks
    /// followed, a trailing slash asking for a directory, and the lookup's
    /// own error (`ENOENT`, `ENOTDIR`, `EACCES`, ...) returned as it is.
    /// Connecting or sending to a socket writes to it, so its file must
    /// grant write permission (`EACCES`), checked before its kind.
    pub(crate) fn socket_node(&self, path: &Path) -> io::Result<(u64, bool)> {
        let path = self.resolve_path(Path::new("/"), &c_path(path)?, true)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        let inode = &self.inodes[&ino];
        if inode.mode & 0o200 == 0 {
            return Err(errno(libc::EACCES));
        }
        Ok((ino, inode.kind == Kind::Socket))
    }
}
