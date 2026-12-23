//! Directory changes: mkdir, read_dir, unlink, rename and links.

use std::ffi::CStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use compio::driver::op::Mode;
use compio::driver::sim::SimDirEntry;

use super::path::{Dot, PATH_MAX, cpath, last_is_dot, parent, trailing_slash};
use super::{ChangeOp, Fs, Kind, RenameOrdering, UMASK};
use crate::world::errno;

impl Fs {
    pub(crate) fn mkdir(
        &mut self,
        base: &Path,
        path: &CStr,
        mode: Mode,
        now: Duration,
    ) -> io::Result<()> {
        let path = self.resolve_path(base, path, false)?;
        if self.lookup(&path).is_some() {
            return Err(errno(libc::EEXIST));
        }
        self.check_parent(&path)?;
        self.check_writable(&parent(&path))?;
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
        let path = self.resolve_path(base, path, true)?;
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        if self.inodes[&ino].kind != Kind::Dir {
            return Err(errno(libc::ENOTDIR));
        }
        // Listing a directory needs its read permission.
        if self.inodes[&ino].mode & 0o400 == 0 {
            return Err(errno(libc::EACCES));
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
        let dot = last_is_dot(path);
        let slash = trailing_slash(path);
        let path = self.resolve_path(base, path, false)?;
        // As Linux: rmdir of `.` is invalid, and of `..` finds it not empty.
        match (is_dir, dot) {
            (true, Some(Dot::Current)) => return Err(errno(libc::EINVAL)),
            (true, Some(Dot::Parent)) => return Err(errno(libc::ENOTEMPTY)),
            _ => {}
        }
        let ino = self.lookup(&path).ok_or_else(|| errno(libc::ENOENT))?;
        // As Linux's unlinkat: a trailing slash, not followed, names a
        // directory, which unlink refuses; anything else is not one.
        if slash && !is_dir {
            let dir = self.inodes[&ino].kind == Kind::Dir;
            return Err(errno(if dir { libc::EISDIR } else { libc::ENOTDIR }));
        }
        // As Linux's may_delete: the directory's permission, then the kind.
        self.check_writable(&parent(&path))?;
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
        let dots = last_is_dot(old).is_some() || last_is_dot(new).is_some();
        let slashes = trailing_slash(old) || trailing_slash(new);
        let old = self.resolve_path(old_base, old, false)?;
        let new = self.resolve_path(new_base, new, false)?;
        // As Linux: `.` or `..` can't be renamed, nor renamed over.
        if dots {
            return Err(errno(libc::EBUSY));
        }
        let ino = self.lookup(&old).ok_or_else(|| errno(libc::ENOENT))?;
        self.check_parent(&new)?;
        // As Linux: a trailing slash on either side moves only a directory.
        if slashes && self.inodes[&ino].kind != Kind::Dir {
            return Err(errno(libc::ENOTDIR));
        }
        // Two names of one file: rename(2) does nothing and keeps both.
        if old == new || self.lookup(&new) == Some(ino) {
            return Ok(());
        }
        let is_dir = self.inodes[&ino].kind == Kind::Dir;
        if is_dir && new.starts_with(&old) {
            return Err(errno(libc::EINVAL));
        }
        // As Linux: a destination that holds the source fails before its
        // kind is looked at.
        if old.starts_with(&new) {
            return Err(errno(libc::ENOTEMPTY));
        }
        // Both directories must let entries be removed and added.
        self.check_writable(&parent(&old))?;
        self.check_writable(&parent(&new))?;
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
        // A directory that moves to another parent has its `..` changed, so
        // Linux needs write permission on it too.
        if is_dir && parent(&old) != parent(&new) && self.inodes[&ino].mode & 0o200 == 0 {
            return Err(errno(libc::EACCES));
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
        // As Linux, the source must exist before the destination is looked at.
        // A trailing slash on the source follows it and needs a directory.
        let src = self.resolve_path(src_base, src, trailing_slash(src))?;
        let ino = self.lookup(&src).ok_or_else(|| errno(libc::ENOENT))?;
        let slash = trailing_slash(dst);
        let dst = self.resolve_path(dst_base, dst, false)?;
        if self.lookup(&dst).is_some() {
            return Err(errno(libc::EEXIST));
        }
        // As Linux, a new name with a trailing slash can only be a directory.
        if slash {
            return Err(errno(libc::ENOENT));
        }
        self.check_parent(&dst)?;
        self.check_writable(&parent(&dst))?;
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
        // As Linux, the target is taken first: it must name something, and
        // fit in PATH_MAX.
        if target.is_empty() {
            return Err(errno(libc::ENOENT));
        }
        if target.to_bytes().len() >= PATH_MAX {
            return Err(errno(libc::ENAMETOOLONG));
        }
        let slash = trailing_slash(link);
        let link = self.resolve_path(base, link, false)?;
        if self.lookup(&link).is_some() {
            return Err(errno(libc::EEXIST));
        }
        if slash {
            return Err(errno(libc::ENOENT));
        }
        self.check_parent(&link)?;
        self.check_writable(&parent(&link))?;
        let ino = self.new_inode(Kind::Symlink, 0o777, now);
        self.inodes.get_mut(&ino).expect("inode").target = cpath(target).to_path_buf();
        self.change(ChangeOp::Add { path: link, ino });
        Ok(())
    }
}
