//! The simulated file system of one machine's disk.
//!
//! Each file has durable content and a page cache: the writes and size changes
//! made since its last sync, in order. Each directory change (create, link,
//! rename, unlink) is pending until the directory it touches is fsynced; a
//! rename needs both parents. Readers always see the live state.
//!
//! On a power loss every pending write, independently and from the seed, is
//! lost, kept, or torn by sector; the pending directory changes are kept as a
//! prefix in order, possibly empty; and a file whose size grew may keep the
//! grown size with a zero tail.
//!
//! With [`RenameOrdering::Lenient`], a rename that replaces an existing file
//! also orders the moved file's unsynced changes made before it: a power loss
//! that keeps the rename keeps those changes whole, as ext4 does in its
//! default `data=ordered` mode with `auto_da_alloc`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::task::Waker;
use std::time::Duration;

use compio::driver::op::{Mode, OFlags, Stat};
use compio::driver::sim::{LockKind, SimDirEntry, SimHandle};

use super::errno;

/// The user and group every simulated file belongs to. Not root, so that
/// permission bits are enforced.
const UID: u32 = 1000;
const GID: u32 = 1000;
const UMASK: u32 = 0o022;
const MAX_SYMLINKS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink,
    Socket,
}

impl Kind {
    fn mode_bits(self) -> u32 {
        match self {
            Kind::File => libc::S_IFREG,
            Kind::Dir => libc::S_IFDIR,
            Kind::Symlink => libc::S_IFLNK,
            Kind::Socket => libc::S_IFSOCK,
        }
    }
}

/// How a rename that replaces an existing file is ordered against the moved
/// file's unsynced writes, as [`Disk::set_rename_ordering`] sets.
///
/// [`Disk::set_rename_ordering`]: crate::fs::Disk::set_rename_ordering
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenameOrdering {
    /// The rename and the file's writes reach the disk independently: after
    /// a power loss the new name may hold a file whose unsynced writes were
    /// lost or torn. This is all POSIX promises, and the default.
    #[default]
    Strict,
    /// A rename over an existing file reaches the disk only after the moved
    /// file's writes and size changes made before it: after a power loss
    /// that keeps the rename, the name holds the whole new content. This is
    /// ext4 with its default `data=ordered` and `auto_da_alloc` mount
    /// options, which detect the replace-via-rename pattern. A rename to a
    /// name that does not exist yet is not ordered, as on ext4, and the
    /// rename itself is still durable only once both directories are synced.
    Lenient,
}

/// A change to file content not yet synced.
#[derive(Debug, Clone)]
enum Dirty {
    Write { offset: usize, data: Vec<u8> },
    SetLen(usize),
}

#[derive(Debug)]
struct Inode {
    kind: Kind,
    mode: u32,
    durable_mode: u32,
    data: Vec<u8>,
    durable: Vec<u8>,
    // Unsynced changes in order, each with its number from `dirty_seq`.
    dirty: Vec<(u64, Dirty)>,
    dirty_seq: u64,
    target: PathBuf,
    mtime: Duration,
    ctime: Duration,
    locks: Vec<(SimHandle, LockKind)>,
    lock_waiters: Vec<Waker>,
    // Byte ranges with a latent error: reads fail until they are rewritten.
    bad: Vec<(usize, usize)>,
}

impl Inode {
    fn new(kind: Kind, mode: u32, now: Duration) -> Self {
        Self {
            kind,
            mode,
            durable_mode: mode,
            data: Vec::new(),
            durable: Vec::new(),
            dirty: Vec::new(),
            dirty_seq: 0,
            target: PathBuf::new(),
            mtime: now,
            ctime: now,
            locks: Vec::new(),
            lock_waiters: Vec::new(),
            bad: Vec::new(),
        }
    }

    fn push_dirty(&mut self, dirty: Dirty) {
        self.dirty.push((self.dirty_seq, dirty));
        self.dirty_seq += 1;
    }

    fn wake_lock_waiters(&mut self) {
        for w in self.lock_waiters.drain(..) {
            w.wake();
        }
    }
}

/// A directory change waiting for its directories to be synced.
#[derive(Debug, Clone)]
struct Change {
    op: ChangeOp,
    // Directories whose fsync the change still waits for.
    waiting: Vec<PathBuf>,
    // A lenient rename over an existing file: the moved inode, and the number
    // below which its dirty changes are durable whenever this change is.
    ordered: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
enum ChangeOp {
    Add { path: PathBuf, ino: u64 },
    Remove { path: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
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

    /// The path the file was opened at.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The path a relative path is resolved against, when this handle is a
    /// directory.
    pub(crate) fn dir_path(&self) -> io::Result<PathBuf> {
        Ok(self.path.clone())
    }
}

/// An entry of a [`DiskImage`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageEntry {
    /// A regular file with its content and permission bits.
    File {
        /// The content.
        data: Vec<u8>,
        /// The permission bits.
        mode: u32,
    },
    /// A directory with its permission bits.
    Dir {
        /// The permission bits.
        mode: u32,
    },
    /// A symbolic link.
    Symlink {
        /// Where it points.
        target: PathBuf,
    },
}

/// The files of a disk. [`Disk::snapshot`](crate::fs::Disk::snapshot) takes
/// the durable state, as a power loss right now would keep it with every
/// unsynced write lost; [`Disk::image`](crate::fs::Disk::image) takes what
/// reads see now. Either can be edited and booted with
/// [`Disk::boot`](crate::fs::Disk::boot).
///
/// Hard links become independent files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskImage {
    entries: BTreeMap<PathBuf, ImageEntry>,
}

impl DiskImage {
    /// The paths in the image, in order.
    #[must_use]
    pub fn list(&self) -> Vec<PathBuf> {
        self.entries.keys().cloned().collect()
    }

    /// The entry at `path`.
    pub fn entry(&self, path: impl AsRef<Path>) -> Option<&ImageEntry> {
        self.entries.get(path.as_ref())
    }

    /// The content of the file at `path`.
    pub fn read(&self, path: impl AsRef<Path>) -> Option<&[u8]> {
        match self.entries.get(path.as_ref()) {
            Some(ImageEntry::File { data, .. }) => Some(data),
            _ => None,
        }
    }

    fn file_mut(&mut self, path: &Path) -> &mut Vec<u8> {
        match self
            .entries
            .entry(path.to_path_buf())
            .or_insert(ImageEntry::File {
                data: Vec::new(),
                mode: 0o644,
            }) {
            ImageEntry::File { data, .. } => data,
            _ => panic!("compio-sim: {} is not a file in the image", path.display()),
        }
    }

    /// Write `bytes` at `offset` of the file at `path`, creating it (but not
    /// its directories) and extending it with zeros as needed.
    pub fn write(&mut self, path: impl AsRef<Path>, offset: usize, bytes: &[u8]) {
        let data = self.file_mut(path.as_ref());
        if data.len() < offset + bytes.len() {
            data.resize(offset + bytes.len(), 0);
        }
        data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// Cut or extend (with zeros) the file at `path` to `len` bytes.
    pub fn truncate(&mut self, path: impl AsRef<Path>, len: usize) {
        self.file_mut(path.as_ref()).resize(len, 0);
    }

    /// Overwrite `range` of the file at `path` with zeros.
    pub fn zero(&mut self, path: impl AsRef<Path>, range: std::ops::Range<usize>) {
        let data = self.file_mut(path.as_ref());
        let end = range.end.min(data.len());
        data[range.start.min(end)..end].fill(0);
    }

    /// Flip every bit of `range` of the file at `path`.
    pub fn corrupt(&mut self, path: impl AsRef<Path>, range: std::ops::Range<usize>) {
        let data = self.file_mut(path.as_ref());
        let end = range.end.min(data.len());
        for b in &mut data[range.start.min(end)..end] {
            *b = !*b;
        }
    }

    /// Remove `path` and everything under it.
    pub fn remove(&mut self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        self.entries.retain(|p, _| !p.starts_with(path));
    }
}

/// The file system of one disk.
pub(crate) struct Fs {
    /// The live namespace.
    entries: BTreeMap<PathBuf, u64>,
    /// The durable namespace.
    durable: BTreeMap<PathBuf, u64>,
    pending: Vec<Change>,
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    sector: usize,
    rename_ordering: RenameOrdering,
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

fn parent(path: &Path) -> PathBuf {
    path.parent().unwrap_or(Path::new("/")).to_path_buf()
}

/// Apply a directory change to a namespace.
fn apply(entries: &mut BTreeMap<PathBuf, u64>, op: &ChangeOp) {
    match op {
        ChangeOp::Add { path, ino } => {
            entries.insert(path.clone(), *ino);
        }
        ChangeOp::Remove { path } => {
            entries.remove(path);
        }
        ChangeOp::Rename { from, to } => {
            let Some(ino) = entries.remove(from) else {
                return;
            };
            entries.retain(|p, _| !p.starts_with(to) || p == to);
            entries.insert(to.clone(), ino);
            let moved: Vec<_> = entries
                .keys()
                .filter(|p| p.starts_with(from) && *p != from)
                .cloned()
                .collect();
            for child in moved {
                let ino = entries.remove(&child).expect("child");
                entries.insert(to.join(child.strip_prefix(from).expect("child")), ino);
            }
        }
    }
}

impl Fs {
    pub(crate) fn new() -> Self {
        let mut fs = Self {
            entries: BTreeMap::new(),
            durable: BTreeMap::new(),
            pending: Vec::new(),
            inodes: BTreeMap::new(),
            next_ino: 1,
            sector: 512,
            rename_ordering: RenameOrdering::Strict,
        };
        let mut image = DiskImage::default();
        image
            .entries
            .insert(PathBuf::from("/"), ImageEntry::Dir { mode: 0o755 });
        for dir in ["/tmp", "/var", "/var/tmp"] {
            image
                .entries
                .insert(PathBuf::from(dir), ImageEntry::Dir { mode: 0o1777 });
        }
        let mut cur = PathBuf::from("/");
        for c in std::env::temp_dir().components().skip(1) {
            cur.push(c);
            image
                .entries
                .entry(cur.clone())
                .or_insert(ImageEntry::Dir { mode: 0o755 });
        }
        fs.boot(&image);
        fs
    }

    /// Replace everything with `image`, durable at once.
    pub(crate) fn boot(&mut self, image: &DiskImage) {
        self.entries.clear();
        self.durable.clear();
        self.pending.clear();
        self.inodes.clear();
        for (path, entry) in &image.entries {
            let (kind, mode) = match entry {
                ImageEntry::File { mode, .. } => (Kind::File, *mode),
                ImageEntry::Dir { mode } => (Kind::Dir, *mode),
                ImageEntry::Symlink { .. } => (Kind::Symlink, 0o777),
            };
            self.next_ino += 1;
            let ino = self.next_ino;
            let mut inode = Inode::new(kind, mode, Duration::ZERO);
            match entry {
                ImageEntry::File { data, .. } => {
                    inode.data = data.clone();
                    inode.durable = data.clone();
                }
                ImageEntry::Symlink { target } => inode.target = target.clone(),
                ImageEntry::Dir { .. } => {}
            }
            self.inodes.insert(ino, inode);
            self.entries.insert(path.clone(), ino);
        }
        if !self.entries.contains_key(Path::new("/")) {
            self.next_ino += 1;
            self.inodes
                .insert(self.next_ino, Inode::new(Kind::Dir, 0o755, Duration::ZERO));
            self.entries.insert(PathBuf::from("/"), self.next_ino);
        }
        self.durable = self.entries.clone();
    }

    /// The durable state, as a power loss now would keep it with every
    /// unsynced write lost.
    pub(crate) fn snapshot(&self) -> DiskImage {
        self.image_of(&self.durable, true)
    }

    /// The state reads see now, unsynced changes included.
    pub(crate) fn image(&self) -> DiskImage {
        self.image_of(&self.entries, false)
    }

    /// The entries of `names` reachable from `/`: an entry whose parent is
    /// missing, or is not a directory, is left out with everything under it.
    fn reachable<'a>(
        &'a self,
        names: &'a BTreeMap<PathBuf, u64>,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a u64)> {
        // Paths sort component by component, so a parent comes before its
        // children.
        let mut dirs = BTreeSet::new();
        names.iter().filter(move |(path, ino)| {
            let kept = path.as_path() == Path::new("/") || dirs.contains(&parent(path));
            if kept && self.inodes[*ino].kind == Kind::Dir {
                dirs.insert((*path).clone());
            }
            kept
        })
    }

    fn image_of(&self, names: &BTreeMap<PathBuf, u64>, durable: bool) -> DiskImage {
        let mut image = DiskImage::default();
        for (path, ino) in self.reachable(names) {
            let inode = &self.inodes[ino];
            let (data, mode) = if durable {
                (&inode.durable, inode.durable_mode)
            } else {
                (&inode.data, inode.mode)
            };
            let entry = match inode.kind {
                Kind::File => ImageEntry::File {
                    data: data.clone(),
                    mode,
                },
                Kind::Dir => ImageEntry::Dir { mode },
                Kind::Symlink => ImageEntry::Symlink {
                    target: inode.target.clone(),
                },
                Kind::Socket => continue,
            };
            image.entries.insert(path.clone(), entry);
        }
        image
    }

    fn new_inode(&mut self, kind: Kind, mode: u32, now: Duration) -> u64 {
        self.next_ino += 1;
        self.inodes
            .insert(self.next_ino, Inode::new(kind, mode, now));
        self.next_ino
    }

    /// Record a directory change: apply it to the live namespace and queue it
    /// for the durable one until `dirs` are synced.
    fn change(&mut self, op: ChangeOp) {
        self.change_ordered(op, None);
    }

    /// Record a directory change that, when it is durable, makes the dirty
    /// changes `ordered` names durable too.
    fn change_ordered(&mut self, op: ChangeOp, ordered: Option<(u64, u64)>) {
        let mut waiting = match &op {
            ChangeOp::Add { path, .. } | ChangeOp::Remove { path } => vec![parent(path)],
            ChangeOp::Rename { from, to } => vec![parent(from), parent(to)],
        };
        waiting.dedup();
        apply(&mut self.entries, &op);
        self.pending.push(Change {
            op,
            waiting,
            ordered,
        });
    }

    /// Make the changes of directory `dir` durable.
    fn sync_dir(&mut self, dir: &Path) {
        for change in &mut self.pending {
            change.waiting.retain(|d| d != dir);
        }
        // Changes apply in order; one still waiting holds back nothing else,
        // as each touches its own entries.
        let mut rest = Vec::new();
        for change in std::mem::take(&mut self.pending) {
            if change.waiting.is_empty() {
                apply(&mut self.durable, &change.op);
            } else {
                rest.push(change);
            }
        }
        self.pending = rest;
    }

    /// Create a directory and its missing parents, durable at once. For test
    /// setup.
    pub(crate) fn create_dir_all(&mut self, path: &Path, now: Duration) -> io::Result<()> {
        let path = absolute(Path::new("/"), path);
        let mut cur = PathBuf::from("/");
        for c in path.components().skip(1) {
            cur.push(c);
            match self.lookup(&cur).map(|ino| self.inodes[&ino].kind) {
                Some(Kind::Dir) => {}
                Some(_) => return Err(errno(libc::ENOTDIR)),
                None => {
                    let ino = self.new_inode(Kind::Dir, 0o755, now);
                    self.entries.insert(cur.clone(), ino);
                    self.durable.insert(cur.clone(), ino);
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
                        let mut next = absolute(&parent(&cur), &inode.target);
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
        let ino = self.new_inode(Kind::Socket, 0o755 & !UMASK, now);
        self.change(ChangeOp::Add { path, ino });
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
                    inode.push_dirty(Dirty::SetLen(0));
                    inode.mtime = now;
                }
                ino
            }
            None => {
                if !flags.contains(OFlags::CREATE) {
                    return Err(errno(libc::ENOENT));
                }
                self.check_parent(&resolved)?;
                let ino = self.new_inode(Kind::File, mode.as_raw_mode() & 0o7777 & !UMASK, now);
                self.change(ChangeOp::Add {
                    path: resolved.clone(),
                    ino,
                });
                ino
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

    pub(crate) fn is_dir(&self, file: &OpenFile) -> bool {
        self.inodes[&file.ino].kind == Kind::Dir
    }

    /// A handle closed: drop its lock.
    pub(crate) fn close(&mut self, h: SimHandle, file: OpenFile) {
        if let Some(inode) = self.inodes.get_mut(&file.ino)
            && inode.locks.iter().any(|(o, _)| *o == h)
        {
            inode.locks.retain(|(o, _)| *o != h);
            inode.wake_lock_waiters();
        }
    }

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
        let (start, end) = (offset as usize, offset as usize + n);
        if inode.bad.iter().any(|&(s, e)| s < end && start < e) {
            return Err(errno(libc::EIO));
        }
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
        // A rewrite clears a latent error under it.
        inode.bad = std::mem::take(&mut inode.bad)
            .into_iter()
            .flat_map(|(s, e)| [(s, e.min(start)), (s.max(end), e)])
            .filter(|(s, e)| s < e)
            .collect();
        inode.push_dirty(Dirty::Write {
            offset: start,
            data: data.to_vec(),
        });
        inode.mtime = now;
        Ok(data.len())
    }

    /// `fsync` (`datasync == false`) or `fdatasync`. On a directory it makes
    /// the directory's entry changes durable.
    pub(crate) fn sync(&mut self, file: &OpenFile, datasync: bool) {
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        if inode.kind == Kind::Dir {
            if !datasync {
                inode.durable_mode = inode.mode;
            }
            let path = file.path.clone();
            self.sync_dir(&path);
            return;
        }
        let old = std::mem::replace(&mut inode.durable, inode.data.clone());
        inode.dirty.clear();
        if datasync {
            // fdatasync makes the size durable only when it grew: a shrink
            // stays pending over the old tail.
            let len = inode.data.len();
            if len < old.len() {
                inode.durable.extend_from_slice(&old[len..]);
                inode.push_dirty(Dirty::SetLen(len));
            }
        } else {
            inode.durable_mode = inode.mode;
        }
    }

    pub(crate) fn truncate(&mut self, file: &OpenFile, size: u64, now: Duration) -> io::Result<()> {
        if !file.write {
            return Err(errno(libc::EINVAL));
        }
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        inode.data.resize(size as usize, 0);
        inode.push_dirty(Dirty::SetLen(size as usize));
        inode.mtime = now;
        Ok(())
    }

    pub(crate) fn stat_ino(&self, ino: u64) -> Stat {
        let inode = &self.inodes[&ino];
        let size = match inode.kind {
            Kind::File => inode.data.len() as u64,
            Kind::Dir => 4096,
            Kind::Symlink => inode.target.as_os_str().len() as u64,
            Kind::Socket => 0,
        };
        let nlink = self.entries.values().filter(|i| **i == ino).count();
        let mut stat = zeroed_stat();
        stat.st_dev = 1;
        stat.st_ino = ino as _;
        stat.st_mode = inode.kind.mode_bits() | inode.mode;
        stat.st_nlink = nlink as _;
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
        stat
    }

    pub(crate) fn path_stat(&self, base: &Path, path: &CStr, follow: bool) -> io::Result<Stat> {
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
        let ino = self.new_inode(Kind::Dir, mode.as_raw_mode() & 0o7777 & !UMASK, now);
        self.change(ChangeOp::Add { path, ino });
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

    pub(crate) fn read_dir(&self, base: &Path, path: &CStr) -> io::Result<Vec<SimDirEntry>> {
        let path = self.resolve(&absolute(base, cpath(path)), true)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        if self.inodes[&ino].kind != Kind::Dir {
            return Err(errno(libc::ENOTDIR));
        }
        Ok(self
            .children(&path)
            .into_iter()
            .filter(|p| p.parent() == Some(path.as_path()))
            .map(|p| {
                let ino = self.entries[&p];
                SimDirEntry {
                    name: p.file_name().expect("child").to_os_string(),
                    file_type: self.inodes[&ino].kind.mode_bits(),
                    ino,
                }
            })
            .collect())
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
        self.change(ChangeOp::Remove { path });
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
        let mut ordered = None;
        if let Some(existing) = self.lookup(&new) {
            let existing_kind = self.inodes[&existing].kind;
            match (is_dir, existing_kind == Kind::Dir) {
                (true, true) if !self.children(&new).is_empty() => {
                    return Err(errno(libc::ENOTEMPTY));
                }
                (true, false) => return Err(errno(libc::ENOTDIR)),
                (false, true) => return Err(errno(libc::EISDIR)),
                _ => {}
            }
            // ext4's replace-via-rename: a file renamed over another file.
            let moved = &self.inodes[&ino];
            if self.rename_ordering == RenameOrdering::Lenient
                && moved.kind == Kind::File
                && existing_kind == Kind::File
            {
                ordered = Some((ino, moved.dirty_seq));
            }
        }
        self.change_ordered(ChangeOp::Rename { from: old, to: new }, ordered);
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
        self.change(ChangeOp::Add { path: dst, ino });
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
        let ino = self.new_inode(Kind::Symlink, 0o777, now);
        self.inodes.get_mut(&ino).expect("inode").target = cpath(target).to_path_buf();
        self.change(ChangeOp::Add { path: link, ino });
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

    /// Take or convert the lock of handle `h`. `Ok(false)` on a conflict.
    pub(crate) fn lock(
        &mut self,
        h: SimHandle,
        file: &OpenFile,
        kind: LockKind,
        waker: Option<&Waker>,
    ) -> bool {
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        let conflict = inode
            .locks
            .iter()
            .any(|(o, k)| *o != h && (kind == LockKind::Exclusive || *k == LockKind::Exclusive));
        if conflict {
            if let Some(w) = waker {
                inode.lock_waiters.push(w.clone());
            }
            return false;
        }
        inode.locks.retain(|(o, _)| *o != h);
        inode.locks.push((h, kind));
        // A conversion to shared may let others in.
        inode.wake_lock_waiters();
        true
    }

    pub(crate) fn unlock(&mut self, h: SimHandle, file: &OpenFile) {
        let inode = self.inodes.get_mut(&file.ino).expect("inode");
        inode.locks.retain(|(o, _)| *o != h);
        inode.wake_lock_waiters();
    }

    /// How a rename over an existing file is ordered against the moved
    /// file's unsynced changes.
    pub(crate) fn rename_ordering(&self) -> RenameOrdering {
        self.rename_ordering
    }

    pub(crate) fn set_rename_ordering(&mut self, ordering: RenameOrdering) {
        self.rename_ordering = ordering;
    }

    /// Lose power. `draw` is the seeded random stream.
    pub(crate) fn power_loss(&mut self, mut draw: impl FnMut() -> u64) {
        let sector = self.sector;
        // Draw the fate of each file's unsynced changes, then of the pending
        // directory changes, which survive as a prefix, possibly empty.
        let mut fates: Vec<Fate> = self
            .inodes
            .values()
            .map(|inode| Fate::draw(inode, sector, &mut draw))
            .collect();
        let keep = (draw() % (self.pending.len() as u64 + 1)) as usize;
        let kept: Vec<Change> = self.pending.drain(..).take(keep).collect();
        // A lenient rename that survives keeps the changes ordered before it.
        for change in &kept {
            if let Some((ino, upto)) = change.ordered
                && let Some(index) = self.inodes.keys().position(|i| *i == ino)
            {
                fates[index].forced = fates[index].forced.max(upto);
            }
        }
        for (inode, fate) in self.inodes.values_mut().zip(fates) {
            fate.apply(inode, sector);
            inode.mode = inode.durable_mode;
            inode.locks.clear();
            inode.wake_lock_waiters();
        }
        for change in &kept {
            apply(&mut self.durable, &change.op);
        }
        // A name whose directory did not reach the disk is lost with it.
        self.durable = self
            .reachable(&self.durable)
            .map(|(path, ino)| (path.clone(), *ino))
            .collect();
        self.entries = self.durable.clone();
    }
}

/// What a power loss keeps of one file's unsynced changes.
struct Fate {
    // Per dirty change: for a size change whether it is kept, for a write
    // which of its sectors are.
    kept: Vec<Vec<bool>>,
    // Whether a grown size reached the disk where its data did not.
    grown: bool,
    // Dirty changes numbered below this are kept whole.
    forced: u64,
}

impl Fate {
    /// Draw what survives of `inode`'s unsynced changes.
    fn draw(inode: &Inode, sector: usize, draw: &mut impl FnMut() -> u64) -> Self {
        // The size on disk: writes past it are kept only if the grown size
        // reached the disk too.
        let mut size = inode.durable.len();
        let mut kept = Vec::with_capacity(inode.dirty.len());
        for (_, dirty) in &inode.dirty {
            kept.push(match dirty {
                Dirty::SetLen(len) => {
                    let keep = draw().is_multiple_of(2);
                    if keep {
                        size = *len;
                    }
                    vec![keep]
                }
                Dirty::Write { offset, data } => {
                    let first = offset / sector;
                    let last = (offset + data.len()).div_ceil(sector);
                    let sectors = last - first;
                    match draw() % 4 {
                        0 => vec![false; sectors],
                        1 => vec![true; sectors],
                        // Torn: a prefix of the sectors reached the disk.
                        2 => {
                            let n = (draw() % (sectors as u64 + 1)) as usize;
                            (0..sectors).map(|i| i < n).collect()
                        }
                        // Torn: any subset of the sectors.
                        _ => (0..sectors).map(|_| draw().is_multiple_of(2)).collect(),
                    }
                }
            });
        }
        let grown = inode.data.len() > size && draw().is_multiple_of(2);
        Self {
            kept,
            grown,
            forced: 0,
        }
    }

    /// Make what survives the durable and the live content of `inode`.
    fn apply(self, inode: &mut Inode, sector: usize) {
        let live_len = inode.data.len();
        let mut data = inode.durable.clone();
        let mut size = data.len();
        // The size reads saw after each change.
        let mut live = data.len();
        let dirty = std::mem::take(&mut inode.dirty);
        for ((seq, dirty), kept) in dirty.into_iter().zip(self.kept) {
            let forced = seq < self.forced;
            match dirty {
                Dirty::SetLen(len) => {
                    live = len;
                    if forced || kept[0] {
                        data.resize(len, 0);
                        size = len;
                    }
                }
                Dirty::Write {
                    offset,
                    data: bytes,
                } => {
                    let end = offset + bytes.len();
                    live = live.max(end);
                    let first = offset / sector;
                    for (i, kept) in kept.into_iter().enumerate() {
                        if !(forced || kept) {
                            continue;
                        }
                        let s = ((first + i) * sector).max(offset);
                        let e = ((first + i + 1) * sector).min(end);
                        if data.len() < e {
                            data.resize(e, 0);
                        }
                        data[s..e].copy_from_slice(&bytes[s - offset..e - offset]);
                    }
                    if forced {
                        size = live;
                    }
                }
            }
        }
        // A grown size reached the disk, or not; where its data did not, the
        // file reads zeros.
        if live_len > size && self.grown {
            size = live_len;
        }
        data.resize(size, 0);
        inode.data = data.clone();
        inode.durable = data;
    }
}

#[allow(unsafe_code)]
fn zeroed_stat() -> Stat {
    // SAFETY: `struct stat` is plain old data; all zeroes is a valid value.
    unsafe { std::mem::zeroed() }
}

impl Fs {
    /// Give `len` bytes of `file` from `offset` a latent error: reads that
    /// touch them fail with `EIO` until they are written again.
    pub(crate) fn mark_bad(&mut self, ino: u64, offset: u64, len: u64) {
        if let Some(inode) = self.inodes.get_mut(&ino)
            && len > 0
        {
            let start = offset as usize;
            inode.bad.push((start, start + len as usize));
        }
    }

    /// An fsync that failed: the unsynced writes are dropped as if written,
    /// so the file reads its durable content again and a later sync has
    /// nothing to make durable.
    pub(crate) fn drop_dirty(&mut self, ino: u64) {
        if let Some(inode) = self.inodes.get_mut(&ino) {
            inode.data = inode.durable.clone();
            inode.dirty.clear();
        }
    }

    /// The bytes all regular files hold.
    pub(crate) fn used(&self) -> u64 {
        self.inodes
            .values()
            .filter(|i| i.kind == Kind::File)
            .map(|i| i.data.len() as u64)
            .sum()
    }

    /// How many bytes writing `len` at `offset` of `file` adds to it.
    pub(crate) fn growth(&self, file: &OpenFile, offset: u64, len: usize) -> u64 {
        let Some(inode) = self.inodes.get(&file.ino) else {
            return 0;
        };
        let start = if file.append {
            inode.data.len()
        } else {
            offset as usize
        };
        (start + len).saturating_sub(inode.data.len()) as u64
    }

    /// The inode of the live file named `path`, if any.
    pub(crate) fn ino_of(&self, path: &Path) -> Option<u64> {
        self.entries.get(path).copied()
    }
}
