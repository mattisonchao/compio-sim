//! The simulated file system: one tree, with a page cache and a durable copy
//! of every file.
//!
//! Writes are visible at once to every reader. Only what `sync` (or
//! `sync_data`) flushed survives [`Fs::power_loss`].
//!
//! TODO(model): directory entries are durable at once; a crash should also
//! lose creates, renames and unlinks whose directory was not synced.
//! TODO(faults): disk errors and torn writes hook in at the op methods.

use std::{
    collections::BTreeMap,
    ffi::{CStr, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

use compio::driver::op::{FileAttr, Mode, OFlags, Stat};

use super::errno;

/// The user and group every simulated file belongs to. Not root, so that
/// permission bits are enforced.
const UID: u32 = 1000;
const GID: u32 = 1000;
const UMASK: u32 = 0o022;
const MAX_SYMLINKS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink,
    Socket,
}

#[derive(Debug, Clone)]
struct Inode {
    kind: Kind,
    mode: u32,
    nlink: u64,
    data: Vec<u8>,
    durable: Vec<u8>,
    target: PathBuf,
    mtime: Duration,
    ctime: Duration,
}

/// An open file or directory.
#[derive(Debug, Clone)]
pub(crate) struct OpenFile {
    ino: u64,
    path: PathBuf,
    read: bool,
    write: bool,
    append: bool,
}

impl OpenFile {
    pub(crate) fn ino(&self) -> u64 {
        self.ino
    }

    /// The path a relative path is resolved against, when this handle is a
    /// directory.
    pub(crate) fn dir_path(&self) -> io::Result<PathBuf> {
        Ok(self.path.clone())
    }
}

pub(crate) struct Fs {
    entries: BTreeMap<PathBuf, u64>,
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
}

fn cpath(path: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(path.to_bytes()))
}

/// Join `path` to `base` and resolve `.` and `..` lexically.
fn absolute(base: &Path, path: &Path) -> PathBuf {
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

impl Fs {
    pub(crate) fn new() -> Self {
        let mut fs = Self {
            entries: BTreeMap::new(),
            inodes: BTreeMap::new(),
            next_ino: 1,
        };
        fs.insert(PathBuf::from("/"), Kind::Dir, 0o755, Duration::ZERO);
        for dir in ["/tmp", "/var", "/var/tmp"] {
            fs.insert(PathBuf::from(dir), Kind::Dir, 0o1777, Duration::ZERO);
        }
        let _ = fs.create_dir_all(&std::env::temp_dir(), Duration::ZERO);
        fs
    }

    fn insert(&mut self, path: PathBuf, kind: Kind, mode: u32, now: Duration) -> u64 {
        self.next_ino += 1;
        let ino = self.next_ino;
        self.inodes.insert(
            ino,
            Inode {
                kind,
                mode,
                nlink: 1,
                data: Vec::new(),
                durable: Vec::new(),
                target: PathBuf::new(),
                mtime: now,
                ctime: now,
            },
        );
        self.entries.insert(path, ino);
        ino
    }

    /// Create a directory and its missing parents.
    pub(crate) fn create_dir_all(&mut self, path: &Path, now: Duration) -> io::Result<()> {
        let path = absolute(Path::new("/"), path);
        let mut cur = PathBuf::from("/");
        for c in path.components().skip(1) {
            cur.push(c);
            match self.entries.get(&cur).map(|ino| self.inodes[ino].kind) {
                Some(Kind::Dir) => {}
                Some(_) => return Err(errno(libc::ENOTDIR)),
                None => {
                    self.insert(cur.clone(), Kind::Dir, 0o755, now);
                }
            }
        }
        Ok(())
    }

    /// Resolve symlinks in every component but the last, and in the last too
    /// when `follow`. Returns the path of the entry, which may not exist.
    fn resolve(&self, path: &Path, follow: bool) -> io::Result<PathBuf> {
        let mut pending: Vec<PathBuf> = vec![path.to_path_buf()];
        let mut hops = 0;
        'restart: while let Some(path) = pending.pop() {
            let mut cur = PathBuf::from("/");
            let comps: Vec<_> = path.components().skip(1).collect();
            for (i, c) in comps.iter().enumerate() {
                let last = i + 1 == comps.len();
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
                        let parent = cur.parent().unwrap_or(Path::new("/")).to_path_buf();
                        let mut next = absolute(&parent, &inode.target);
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

    fn lookup(&self, path: &Path) -> Option<u64> {
        self.entries.get(path).copied()
    }

    /// The parent of a resolved path must be an existing directory.
    fn check_parent(&self, path: &Path) -> io::Result<()> {
        let parent = path.parent().unwrap_or(Path::new("/"));
        match self.lookup(parent).map(|ino| self.inodes[&ino].kind) {
            Some(Kind::Dir) => Ok(()),
            Some(_) => Err(errno(libc::ENOTDIR)),
            None => Err(errno(libc::ENOENT)),
        }
    }

    pub(crate) fn exists(&self, path: &Path) -> bool {
        self.resolve(&absolute(Path::new("/"), path), true)
            .is_ok_and(|p| self.lookup(&p).is_some())
    }

    pub(crate) fn make_socket_node(&mut self, path: &Path, now: Duration) -> io::Result<()> {
        let path = self.resolve(&absolute(Path::new("/"), path), false)?;
        if self.lookup(&path).is_some() {
            return Err(errno(libc::EADDRINUSE));
        }
        self.check_parent(&path)?;
        self.insert(path, Kind::Socket, 0o755 & !UMASK, now);
        Ok(())
    }

    pub(crate) fn open(
        &mut self,
        base: &Path,
        path: &CStr,
        flags: OFlags,
        mode: Mode,
        now: Duration,
    ) -> io::Result<OpenFile> {
        let access = flags & OFlags::RWMODE;
        let read = access == OFlags::RDONLY || access == OFlags::RDWR;
        let write = access == OFlags::WRONLY || access == OFlags::RDWR;
        let path = absolute(base, cpath(path));
        let resolved = self.resolve(&path, !flags.contains(OFlags::NOFOLLOW))?;
        let ino = match self.lookup(&resolved) {
            Some(ino) => {
                if flags.contains(OFlags::CREATE) && flags.contains(OFlags::EXCL) {
                    return Err(errno(libc::EEXIST));
                }
                let inode = &self.inodes[&ino];
                match inode.kind {
                    Kind::Dir if write => return Err(errno(libc::EISDIR)),
                    Kind::Dir => {}
                    _ if flags.contains(OFlags::DIRECTORY) => return Err(errno(libc::ENOTDIR)),
                    Kind::Symlink => return Err(errno(libc::ELOOP)),
                    Kind::Socket => return Err(errno(libc::ENXIO)),
                    Kind::File => {}
                }
                if (read && inode.mode & 0o400 == 0) || (write && inode.mode & 0o200 == 0) {
                    return Err(errno(libc::EACCES));
                }
                if write && flags.contains(OFlags::TRUNC) {
                    let inode = self.inodes.get_mut(&ino).expect("inode");
                    inode.data.clear();
                    inode.mtime = now;
                }
                ino
            }
            None => {
                if !flags.contains(OFlags::CREATE) {
                    return Err(errno(libc::ENOENT));
                }
                self.check_parent(&resolved)?;
                self.insert(
                    resolved.clone(),
                    Kind::File,
                    mode.as_raw_mode() & 0o7777 & !UMASK,
                    now,
                )
            }
        };
        Ok(OpenFile {
            ino,
            path: resolved,
            read,
            write,
            append: flags.contains(OFlags::APPEND),
        })
    }

    pub(crate) fn close(&mut self, _: OpenFile) {}

    pub(crate) fn read_at(
        &self,
        file: &OpenFile,
        offset: u64,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        let inode = &self.inodes[&file.ino];
        if inode.kind == Kind::Dir {
            return Err(errno(libc::EISDIR));
        }
        if !file.read {
            return Err(errno(libc::EBADF));
        }
        let data = inode.data.get(offset as usize..).unwrap_or_default();
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }

    pub(crate) fn write_at(
        &mut self,
        file: &OpenFile,
        offset: u64,
        data: &[u8],
        now: Duration,
    ) -> io::Result<usize> {
        if !file.write {
            return Err(errno(libc::EBADF));
        }
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        if inode.kind == Kind::Dir {
            return Err(errno(libc::EISDIR));
        }
        // Linux ignores the offset of a positional write to an O_APPEND file.
        let start = if file.append {
            inode.data.len()
        } else {
            offset as usize
        };
        let end = start + data.len();
        if inode.data.len() < end {
            inode.data.resize(end, 0);
        }
        inode.data[start..end].copy_from_slice(data);
        inode.mtime = now;
        Ok(data.len())
    }

    pub(crate) fn sync(&mut self, file: &OpenFile) {
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        inode.durable = inode.data.clone();
    }

    pub(crate) fn truncate(&mut self, file: &OpenFile, size: u64, now: Duration) -> io::Result<()> {
        if !file.write {
            return Err(errno(libc::EINVAL));
        }
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        inode.data.resize(size as usize, 0);
        inode.mtime = now;
        Ok(())
    }

    pub(crate) fn stat_ino(&self, ino: u64) -> FileAttr {
        let inode = &self.inodes[&ino];
        let kind = match inode.kind {
            Kind::File => libc::S_IFREG,
            Kind::Dir => libc::S_IFDIR,
            Kind::Symlink => libc::S_IFLNK,
            Kind::Socket => libc::S_IFSOCK,
        };
        let size = match inode.kind {
            Kind::File => inode.data.len() as u64,
            Kind::Dir => 4096,
            Kind::Symlink => inode.target.as_os_str().len() as u64,
            Kind::Socket => 0,
        };
        let mut stat = zeroed_stat();
        stat.st_dev = 1;
        stat.st_ino = ino as _;
        stat.st_mode = kind | inode.mode;
        stat.st_nlink = inode.nlink as _;
        stat.st_uid = UID;
        stat.st_gid = GID;
        stat.st_size = size as _;
        stat.st_blksize = 4096;
        stat.st_blocks = size.div_ceil(512) as _;
        stat.st_mtime = inode.mtime.as_secs() as _;
        stat.st_mtime_nsec = inode.mtime.subsec_nanos() as _;
        stat.st_atime = stat.st_mtime;
        stat.st_atime_nsec = stat.st_mtime_nsec;
        stat.st_ctime = inode.ctime.as_secs() as _;
        stat.st_ctime_nsec = inode.ctime.subsec_nanos() as _;
        FileAttr::from_stat(stat)
    }

    pub(crate) fn path_stat(&self, base: &Path, path: &CStr, follow: bool) -> io::Result<FileAttr> {
        let path = self.resolve(&absolute(base, cpath(path)), follow)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        Ok(self.stat_ino(ino))
    }

    pub(crate) fn mkdir(
        &mut self,
        base: &Path,
        path: &CStr,
        mode: Mode,
        now: Duration,
    ) -> io::Result<()> {
        let path = self.resolve(&absolute(base, cpath(path)), false)?;
        if self.lookup(&path).is_some() {
            return Err(errno(libc::EEXIST));
        }
        self.check_parent(&path)?;
        self.insert(path, Kind::Dir, mode.as_raw_mode() & 0o7777 & !UMASK, now);
        Ok(())
    }

    fn children(&self, dir: &Path) -> Vec<PathBuf> {
        self.entries
            .range(dir.to_path_buf()..)
            .skip(1)
            .take_while(|(p, _)| p.starts_with(dir))
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn unlink_entry(&mut self, path: &Path) {
        if let Some(ino) = self.entries.remove(path)
            && let Some(inode) = self.inodes.get_mut(&ino)
        {
            // Open handles keep the inode; it is never reclaimed.
            inode.nlink = inode.nlink.saturating_sub(1);
        }
    }

    pub(crate) fn unlink(&mut self, base: &Path, path: &CStr, is_dir: bool) -> io::Result<()> {
        let path = self.resolve(&absolute(base, cpath(path)), false)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        let kind = self.inodes[&ino].kind;
        if is_dir {
            if kind != Kind::Dir {
                return Err(errno(libc::ENOTDIR));
            }
            if path == Path::new("/") {
                return Err(errno(libc::EBUSY));
            }
            if !self.children(&path).is_empty() {
                return Err(errno(libc::ENOTEMPTY));
            }
        } else if kind == Kind::Dir {
            return Err(errno(libc::EISDIR));
        }
        self.unlink_entry(&path);
        Ok(())
    }

    pub(crate) fn rename(
        &mut self,
        old_base: &Path,
        old: &CStr,
        new_base: &Path,
        new: &CStr,
    ) -> io::Result<()> {
        let old = self.resolve(&absolute(old_base, cpath(old)), false)?;
        let new = self.resolve(&absolute(new_base, cpath(new)), false)?;
        let ino = self.lookup(&old).ok_or_else(|| errno(libc::ENOENT))?;
        self.check_parent(&new)?;
        if old == new {
            return Ok(());
        }
        let is_dir = self.inodes[&ino].kind == Kind::Dir;
        if is_dir && new.starts_with(&old) {
            return Err(errno(libc::EINVAL));
        }
        if let Some(existing) = self.lookup(&new) {
            let existing_dir = self.inodes[&existing].kind == Kind::Dir;
            match (is_dir, existing_dir) {
                (true, true) if !self.children(&new).is_empty() => {
                    return Err(errno(libc::ENOTEMPTY));
                }
                (true, false) => return Err(errno(libc::ENOTDIR)),
                (false, true) => return Err(errno(libc::EISDIR)),
                _ => {}
            }
            self.unlink_entry(&new);
        }
        let moved: Vec<PathBuf> = if is_dir {
            self.children(&old)
        } else {
            Vec::new()
        };
        self.entries.remove(&old);
        self.entries.insert(new.clone(), ino);
        for child in moved {
            let ino = self.entries.remove(&child).expect("child");
            let rel = child.strip_prefix(&old).expect("child of old");
            self.entries.insert(new.join(rel), ino);
        }
        Ok(())
    }

    pub(crate) fn hard_link(
        &mut self,
        src_base: &Path,
        src: &CStr,
        dst_base: &Path,
        dst: &CStr,
    ) -> io::Result<()> {
        let src = self.resolve(&absolute(src_base, cpath(src)), false)?;
        let dst = self.resolve(&absolute(dst_base, cpath(dst)), false)?;
        let ino = self.lookup(&src).ok_or_else(|| errno(libc::ENOENT))?;
        if self.lookup(&dst).is_some() {
            return Err(errno(libc::EEXIST));
        }
        self.check_parent(&dst)?;
        if self.inodes[&ino].kind == Kind::Dir {
            return Err(errno(libc::EPERM));
        }
        self.inodes.get_mut(&ino).expect("inode").nlink += 1;
        self.entries.insert(dst, ino);
        Ok(())
    }

    pub(crate) fn symlink(
        &mut self,
        target: &CStr,
        base: &Path,
        link: &CStr,
        now: Duration,
    ) -> io::Result<()> {
        let link = self.resolve(&absolute(base, cpath(link)), false)?;
        if self.lookup(&link).is_some() {
            return Err(errno(libc::EEXIST));
        }
        self.check_parent(&link)?;
        let ino = self.insert(link, Kind::Symlink, 0o777, now);
        self.inodes.get_mut(&ino).expect("inode").target = cpath(target).to_path_buf();
        Ok(())
    }

    pub(crate) fn set_permissions(
        &mut self,
        base: &Path,
        path: &CStr,
        mode: u32,
    ) -> io::Result<()> {
        let path = self.resolve(&absolute(base, cpath(path)), true)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        self.set_mode(ino, mode);
        Ok(())
    }

    pub(crate) fn set_mode(&mut self, ino: u64, mode: u32) {
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.mode = mode & 0o7777;
        }
    }

    /// Lose everything not synced: every file falls back to its durable copy.
    pub(crate) fn power_loss(&mut self) {
        for inode in self.inodes.values_mut() {
            inode.data = inode.durable.clone();
        }
    }
}

#[allow(unsafe_code)]
fn zeroed_stat() -> Stat {
    // SAFETY: `struct stat` is plain old data; all zeroes is a valid value.
    unsafe { std::mem::zeroed() }
}
