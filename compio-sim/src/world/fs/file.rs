//! Open files: opening, reading, writing, syncing, truncating and closing them.

use std::ffi::CStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use compio::driver::op::{Mode, OFlags};
use compio::driver::sim::SimHandle;

use super::path::{c_path, parent, trailing_slash};
use super::{ChangeOp, Dirty, Fs, KEPT_FLAGS, Kind, MAX_OFFSET, OpenFile, WriteSync};
use crate::world::errno;

impl Fs {
    /// Makes the file of a Unix socket bound to `path`, and returns its
    /// inode. As Linux, the path is looked up as a new name: a name that is
    /// there is in use, and a new one with a trailing slash is missing.
    pub(crate) fn make_socket_node(&mut self, path: &Path, now: Duration) -> io::Result<u64> {
        let path = c_path(path)?;
        let slash = trailing_slash(&path);
        let path = self.resolve_path(Path::new("/"), &path, false)?;
        if self.lookup(&path).is_some() {
            return Err(errno(libc::EADDRINUSE));
        }
        if slash {
            return Err(errno(libc::ENOENT));
        }
        self.check_parent(&path)?;
        self.check_writable(&parent(&path))?;
        let ino = self.new_inode(Kind::Socket, 0o755 & !self.umask, now);
        self.change(ChangeOp::Add { path, ino });
        Ok(ino)
    }

    pub(crate) fn open(
        &mut self,
        base: &Path,
        path: &CStr,
        flags: OFlags,
        mode: Mode,
        now: Duration,
    ) -> io::Result<OpenFile> {
        // Linux (since 6.4) refuses to create a directory this way before it
        // looks at the path.
        if flags.contains(OFlags::CREATE | OFlags::DIRECTORY) {
            return Err(errno(libc::EINVAL));
        }
        let access = flags & OFlags::RWMODE;
        let read = access == OFlags::RDONLY || access == OFlags::RDWR;
        let write = access == OFlags::WRONLY || access == OFlags::RDWR;
        // O_TMPFILE (which holds O_DIRECTORY) makes an unnamed regular file
        // in the directory `path` names, as Linux does: it needs write
        // access (EINVAL), a directory (ENOTDIR), and the directory's write
        // and search permission (EACCES). Linux names it `#<ino>` in /proc.
        if flags.contains(OFlags::TMPFILE) {
            if !write {
                return Err(errno(libc::EINVAL));
            }
            let dir = self.resolve_path(base, path, true)?;
            match self.lookup(&dir).map(|ino| self.inodes[&ino].kind) {
                Some(Kind::Dir) => {}
                Some(_) => return Err(errno(libc::ENOTDIR)),
                None => return Err(errno(libc::ENOENT)),
            }
            self.check_writable(&dir)?;
            let ino = self.new_inode(Kind::File, mode.as_raw_mode() & 0o7777 & !self.umask, now);
            let path = dir.join(format!("#{ino}"));
            return Ok(self.opened(ino, path, read, write, flags));
        }
        let exclusive = flags.contains(OFlags::CREATE) && flags.contains(OFlags::EXCL);
        // With O_EXCL, Linux never follows a final symlink: the link itself
        // is there, dangling or not.
        // As Linux, O_CREAT on a path that ends in a slash fails with
        // EISDIR once the directories before its last name are found, and
        // without O_CREAT a trailing slash follows a last symlink.
        let slash = trailing_slash(path);
        if slash && flags.contains(OFlags::CREATE) {
            self.resolve_path(base, path, false)?;
            return Err(errno(libc::EISDIR));
        }
        let follow = (!flags.contains(OFlags::NOFOLLOW) && !exclusive) || slash;
        let resolved = self.resolve_path(base, path, follow)?;
        let ino = match self.lookup(&resolved) {
            Some(ino) => {
                if exclusive {
                    return Err(errno(libc::EEXIST));
                }
                let inode = &self.inodes[&ino];
                match inode.kind {
                    // Linux refuses O_CREAT on a directory whatever the access,
                    // and O_TRUNC, which it counts as a write.
                    Kind::Dir if write || flags.intersects(OFlags::CREATE | OFlags::TRUNC) => {
                        return Err(errno(libc::EISDIR));
                    }
                    Kind::Dir => {}
                    _ if flags.contains(OFlags::DIRECTORY) => return Err(errno(libc::ENOTDIR)),
                    Kind::Symlink => return Err(errno(libc::ELOOP)),
                    Kind::Socket => return Err(errno(libc::ENXIO)),
                    Kind::File => {}
                }
                // As on Linux, O_TRUNC empties a file even when it is opened
                // only for reading, if it could be written.
                let truncate = flags.contains(OFlags::TRUNC) && inode.kind == Kind::File;
                if (read && inode.mode & 0o400 == 0)
                    || ((write || truncate) && inode.mode & 0o200 == 0)
                {
                    return Err(errno(libc::EACCES));
                }
                if truncate {
                    let inode = self.inodes.get_mut(&ino).expect("inode");
                    inode.set_len(0);
                    inode.mtime = now;
                    inode.drop_privileges();
                }
                ino
            }
            None => {
                if !flags.contains(OFlags::CREATE) {
                    return Err(errno(libc::ENOENT));
                }
                self.check_parent(&resolved)?;
                self.check_writable(&parent(&resolved))?;
                let ino =
                    self.new_inode(Kind::File, mode.as_raw_mode() & 0o7777 & !self.umask, now);
                self.change(ChangeOp::Add {
                    path: resolved.clone(),
                    ino,
                });
                ino
            }
        };
        Ok(self.opened(ino, resolved, read, write, flags))
    }

    /// A new handle on `ino`, opened at `path` with `flags`.
    fn opened(
        &mut self,
        ino: u64,
        path: PathBuf,
        read: bool,
        write: bool,
        flags: OFlags,
    ) -> OpenFile {
        let inode = self.inodes.get_mut(&ino).expect("inode");
        inode.opens += 1;
        OpenFile {
            ino,
            generation: inode.generation,
            path,
            read,
            write,
            append: flags.contains(OFlags::APPEND),
            sync: write_sync(flags),
            status: flags.bits().cast_signed() & KEPT_FLAGS,
        }
    }

    pub(crate) fn is_dir(&self, file: &OpenFile) -> bool {
        self.inode_of(file)
            .is_some_and(|inode| inode.kind == Kind::Dir)
    }

    /// A handle closed: drop its lock, and free the file if it has no name
    /// left.
    pub(crate) fn close(&mut self, h: SimHandle, file: OpenFile) {
        let Some(inode) = self.inode_of_mut(&file) else {
            return;
        };
        inode.opens = inode.opens.saturating_sub(1);
        if inode.locks.iter().any(|(o, _)| *o == h) {
            inode.locks.retain(|(o, _)| *o != h);
            inode.wake_lock_waiters();
        }
        if inode.opens == 0 {
            self.collect();
        }
    }

    /// As Linux, `O_DIRECT` I/O must be aligned to the disk's logical block
    /// (512 bytes): an unaligned offset or length fails with `EINVAL`.
    fn check_direct(&self, file: &OpenFile, offset: u64, len: usize) -> io::Result<()> {
        if len > 0 && file.status & libc::O_DIRECT != 0 && !aligned(self.sector, offset, len) {
            return Err(errno(libc::EINVAL));
        }
        Ok(())
    }

    /// Check a read of `len` bytes at `offset` as a whole, before any of
    /// its buffers is read: as Linux's rw_verify_area, a range that ends
    /// past the largest offset is invalid.
    pub(crate) fn read_range(&self, file: &OpenFile, offset: u64, len: usize) -> io::Result<()> {
        let inode = self.inode_of(file).ok_or_else(|| errno(libc::EBADF))?;
        if inode.kind == Kind::Dir {
            return Err(errno(libc::EISDIR));
        }
        if !file.read {
            return Err(errno(libc::EBADF));
        }
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > MAX_OFFSET)
        {
            return Err(errno(libc::EINVAL));
        }
        self.check_direct(file, offset, len)?;
        Ok(())
    }

    pub(crate) fn read_at(
        &self,
        file: &OpenFile,
        offset: u64,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        // An op that outlived its handle finds the file freed.
        let inode = self.inode_of(file).ok_or_else(|| errno(libc::EBADF))?;
        if inode.kind == Kind::Dir {
            return Err(errno(libc::EISDIR));
        }
        if !file.read {
            return Err(errno(libc::EBADF));
        }
        if offset > MAX_OFFSET {
            return Err(errno(libc::EINVAL));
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
        let sector = self.sector;
        let Some(inode) = self.inode_of_mut(file) else {
            return Err(errno(libc::EBADF));
        };
        if inode.kind == Kind::Dir {
            return Err(errno(libc::EISDIR));
        }
        let start = write_start(inode.data.len(), file.append, offset, data.len())?;
        if !data.is_empty()
            && file.status & libc::O_DIRECT != 0
            && !aligned(sector, start as u64, data.len())
        {
            return Err(errno(libc::EINVAL));
        }
        // As on Linux, writing nothing changes nothing: past the end, the
        // file doesn't grow, and its time stays.
        if data.is_empty() {
            return Ok(0);
        }
        let end = start + data.len();
        if inode.data.len() < end {
            reserve(&mut inode.data, end)?;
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
        inode.drop_privileges();
        match file.sync {
            WriteSync::Off => {}
            WriteSync::Data => self.sync(file, true),
            WriteSync::All => self.sync(file, false),
        }
        Ok(data.len())
    }

    /// `fsync` (`datasync == false`) or `fdatasync`. On a directory it makes
    /// the directory's entry changes durable.
    pub(crate) fn sync(&mut self, file: &OpenFile, datasync: bool) {
        let Some(inode) = self.inode_of_mut(file) else {
            return;
        };
        if inode.kind == Kind::Dir {
            if !datasync {
                inode.durable_mode = inode.mode;
            }
            self.sync_dir(file.ino);
            return;
        }
        // fdatasync makes the size durable both ways, as reading the data
        // back needs it; only the mode and times wait for fsync.
        inode.durable = inode.data.clone();
        inode.dirty.clear();
        inode.durable_mtime = inode.mtime;
        if !datasync {
            inode.durable_mode = inode.mode;
        }
    }

    pub(crate) fn truncate(&mut self, file: &OpenFile, size: u64, now: Duration) -> io::Result<()> {
        if !file.write {
            return Err(errno(libc::EINVAL));
        }
        if size > MAX_OFFSET {
            return Err(errno(libc::EINVAL));
        }
        let Some(inode) = self.inode_of_mut(file) else {
            return Err(errno(libc::EBADF));
        };
        reserve(&mut inode.data, size as usize)?;
        inode.set_len(size as usize);
        inode.mtime = now;
        inode.drop_privileges();
        Ok(())
    }
}

/// Whether an I/O of `len` bytes at `offset` is aligned to `sector`, as
/// Linux requires of `O_DIRECT` I/O: offset and length in whole logical blocks.
fn aligned(sector: usize, offset: u64, len: usize) -> bool {
    offset.is_multiple_of(sector as u64) && len.is_multiple_of(sector)
}

/// What the writes of a file opened with `flags` make durable. `O_SYNC`
/// includes `O_DSYNC`'s bit, and the raw bits are tested because rustix's
/// raw Linux backend names `O_SYNC` as `OFlags::DSYNC`.
fn write_sync(flags: OFlags) -> WriteSync {
    let bits = flags.bits();
    let has = |flag: i32| bits & flag.cast_unsigned() == flag.cast_unsigned();
    if has(libc::O_SYNC) {
        WriteSync::All
    } else if has(libc::O_DSYNC) {
        WriteSync::Data
    } else {
        WriteSync::Off
    }
}

/// Where a write of `len` bytes at `offset` starts in a file of `size`
/// bytes. As on Linux, an O_APPEND file ignores the offset, and a range
/// past the largest offset is invalid.
pub(super) fn write_start(size: usize, append: bool, offset: u64, len: usize) -> io::Result<usize> {
    let start = if append { size as u64 } else { offset };
    if start
        .checked_add(len as u64)
        .is_none_or(|end| end > MAX_OFFSET)
    {
        return Err(errno(libc::EINVAL));
    }
    Ok(start as usize)
}

/// Make room for a file's data to grow to `len` bytes. The data, holes
/// included, is held in memory, so a size the host can't allocate fails
/// with `ENOSPC` rather than aborting.
fn reserve(data: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let more = len.saturating_sub(data.len());
    data.try_reserve(more).map_err(|_| errno(libc::ENOSPC))
}
