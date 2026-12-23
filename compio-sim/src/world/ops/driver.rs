//! The driver operations the world answers: its `SimWorld` impl.

use std::ffi::CStr;
use std::io::{self, IoSlice};
use std::net::{Shutdown, SocketAddr};
use std::task::Poll;
use std::time::Duration;

use compio::driver::op::{Mode, OFlags, RecvFlags, SendFlags, Stat};
use compio::driver::sim::{LockKind, OpCx, OpId, RecvMeta, SimDirEntry, SimHandle, SimWorld};
use socket2::SockAddr;

use super::World;
use crate::Stream;
use crate::world::disk::DiskOp;
use crate::world::fs::Fs;
use crate::world::net::Socket;
use crate::world::state::OpDesc;
use crate::world::{Object, disk, errno, net};

impl SimWorld for World {
    fn poll(&self, timeout: Option<Duration>) -> io::Result<()> {
        // The driver passes zero exactly when it has work of its own.
        self.driver_busy.set(timeout == Some(Duration::ZERO));
        let now = self.shared.clock.elapsed();
        let next = self.state.borrow().events.keys().next().map(|(at, _)| *at);
        let target = match (timeout.map(|t| now.saturating_add(t)), next) {
            (Some(t), Some(n)) => t.min(n),
            (Some(t), None) => t,
            (None, Some(n)) => n,
            (None, None) => now,
        };
        if target > now {
            self.shared.advance(target - now);
        }
        self.deliver(target.max(now));
        Ok(())
    }

    fn cancel(&self, op: OpId) {
        self.cancelled.set(true);
        self.with_state(|st| {
            // The op waits on the disk of the machine it was started on, which
            // need not be the caller's: a kill from outside cancels the ops
            // of its victim.
            let host = st
                .disks
                .iter()
                .find(|(_, disk)| disk.gates.contains_key(&op))
                .map(|(host, _)| *host);
            if let Some(host) = host {
                let caller = std::mem::replace(&mut st.host, host);
                let gate = st.disk_mut().gates.remove(&op).expect("found");
                st.cancel_disk_op(gate);
                st.host = caller;
            }
            net::cancel(st, op);
        });
    }

    fn close(&self, h: SimHandle) {
        self.with_state(|st| st.close_object(h, true));
    }

    fn socket(
        &self,
        _: &mut OpCx<'_>,
        domain: i32,
        ty: i32,
        protocol: i32,
    ) -> Poll<io::Result<SimHandle>> {
        Poll::Ready(self.with_state(|st| {
            let socket = Socket::new(st.host, domain, ty, protocol)?;
            Ok(st.new_handle(Object::Socket(socket)))
        }))
    }

    fn bind(&self, _: &mut OpCx<'_>, h: SimHandle, addr: &SockAddr) -> Poll<io::Result<()>> {
        Poll::Ready(self.with_state(|st| net::bind(st, h, addr)))
    }

    fn listen(&self, _: &mut OpCx<'_>, h: SimHandle, _: i32) -> Poll<io::Result<()>> {
        Poll::Ready(self.with_state(|st| net::listen(st, h)))
    }

    fn accept(&self, cx: &mut OpCx<'_>, h: SimHandle) -> Poll<io::Result<(SimHandle, SockAddr)>> {
        self.with_state(|st| {
            st.hold(h);
            let accepted = net::accept(st, cx, h);
            if let Poll::Ready(Ok((conn, _))) = &accepted {
                st.hold(*conn);
            }
            accepted
        })
    }

    fn connect(&self, cx: &mut OpCx<'_>, h: SimHandle, addr: &SockAddr) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            st.hold(h);
            net::connect(st, cx, h, addr)
        })
    }

    fn shutdown(&self, _: &mut OpCx<'_>, h: SimHandle, how: Shutdown) -> Poll<io::Result<()>> {
        Poll::Ready(self.with_state(|st| net::shutdown(st, h, how)))
    }

    fn send_msg(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        bufs: &[IoSlice<'_>],
        control: &[u8],
        addr: Option<&SockAddr>,
        flags: SendFlags,
    ) -> Poll<io::Result<usize>> {
        self.with_state(|st| {
            // As on Linux, a datagram socket sends no urgent data.
            let oob = flags.bits() & libc::MSG_OOB.cast_unsigned() != 0;
            if oob && st.socket(h)?.is_datagram() {
                return Poll::Ready(Err(errno(libc::EOPNOTSUPP)));
            }
            st.hold(h);
            net::send(st, cx, h, bufs, control, addr)
        })
    }

    fn recv_msg(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        bufs: &mut [&mut [u8]],
        control: &mut [u8],
        flags: RecvFlags,
    ) -> Poll<io::Result<RecvMeta>> {
        self.with_state(|st| {
            let oob = flags.bits() & libc::MSG_OOB.cast_unsigned() != 0;
            // Only a read with the flag looks at the socket here: any other
            // goes to `net::recv`, which also ends its wait.
            if oob && let Some(e) = st.socket(h)?.oob_read_error() {
                return Poll::Ready(Err(errno(e)));
            }
            st.hold(h);
            net::recv(st, cx, h, bufs, control, flags)
        })
    }

    fn open(
        &self,
        cx: &mut OpCx<'_>,
        dir: Option<SimHandle>,
        path: &CStr,
        flags: OFlags,
        mode: Mode,
    ) -> Poll<io::Result<SimHandle>> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::Open, Fs::op_path(&base, path));
            st.disk_op(cx, desc, |st| {
                let now = st.file_time();
                let file = st.fs().open(&base, path, flags, mode, now)?;
                Poll::Ready(Ok(st.new_handle(Object::File(file))))
            })
        })
    }

    fn read_at(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        offset: u64,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.read_vectored_at(cx, h, offset, &mut [buf])
    }

    fn read_vectored_at(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        offset: u64,
        bufs: &mut [&mut [u8]],
    ) -> Poll<io::Result<usize>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let len = bufs.iter().map(|b| b.len()).sum();
            let desc = OpDesc::new(DiskOp::Read, file.path().to_path_buf()).range(offset, len);
            st.disk_op(cx, desc, |st| {
                st.fs().read_range(&file, offset, len)?;
                let p = st.disk_mut().faults.read_error;
                if st.chance(Stream::Disk, p) {
                    st.fs().mark_bad(file.ino(), offset, len as u64);
                }
                let mut total = 0;
                for buf in bufs.iter_mut() {
                    let n = st.fs().read_at(&file, offset + total as u64, buf)?;
                    total += n;
                    if n < buf.len() {
                        break;
                    }
                }
                let p = st.disk_mut().faults.bit_flip;
                if total > 0 && st.chance(Stream::Disk, p) {
                    let bit = st.shared.draw(Stream::Disk) % (total as u64 * 8);
                    let (mut byte, mask) = ((bit / 8) as usize, 1u8 << (bit % 8));
                    for buf in bufs.iter_mut() {
                        if byte < buf.len() {
                            buf[byte] ^= mask;
                            break;
                        }
                        byte -= buf.len();
                    }
                }
                Poll::Ready(Ok(total))
            })
        })
    }

    fn write_at(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        offset: u64,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write_vectored_at(cx, h, offset, &[IoSlice::new(buf)])
    }

    fn write_vectored_at(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        offset: u64,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let data: Vec<u8> = bufs.iter().flat_map(|b| b.iter().copied()).collect();
            let desc =
                OpDesc::new(DiskOp::Write, file.path().to_path_buf()).range(offset, data.len());
            let id = cx.id();
            let res = st.disk_op(cx, desc, |st| {
                Poll::Ready(st.write_file(&file, offset, &data))
            });
            // Remember the bytes, should the op be cancelled but land anyway.
            if res.is_pending()
                && let Some(gate) = st.disk_mut().gates.get_mut(&id)
                && gate.landing.is_none()
            {
                gate.landing = Some(disk::Landing {
                    file: file.clone(),
                    offset,
                    data: data.clone(),
                });
            }
            res
        })
    }

    fn sync(&self, cx: &mut OpCx<'_>, h: SimHandle, datasync: bool) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let kind = if st.fs().is_dir(&file) {
                DiskOp::DirSync
            } else if datasync {
                DiskOp::DataSync
            } else {
                DiskOp::Sync
            };
            let desc = OpDesc::new(kind, file.path().to_path_buf());
            st.disk_op(cx, desc, |st| {
                let p = st.disk_mut().faults.fsync_failure;
                if kind != DiskOp::DirSync && st.chance(Stream::Disk, p) {
                    st.fs().drop_dirty(file.ino());
                    return Poll::Ready(Err(errno(libc::EIO)));
                }
                st.fs().sync(&file, datasync);
                Poll::Ready(Ok(()))
            })
        })
    }

    fn stat(&self, cx: &mut OpCx<'_>, h: SimHandle) -> Poll<io::Result<Stat>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let desc = OpDesc::new(DiskOp::Stat, file.path().to_path_buf());
            st.disk_op(cx, desc, |st| Poll::Ready(Ok(st.fs().stat_ino(file.ino()))))
        })
    }

    fn path_stat(
        &self,
        cx: &mut OpCx<'_>,
        dir: Option<SimHandle>,
        path: &CStr,
        follow_symlink: bool,
    ) -> Poll<io::Result<Stat>> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::Stat, Fs::op_path(&base, path));
            st.disk_op(cx, desc, |st| {
                Poll::Ready(st.fs().path_stat(&base, path, follow_symlink))
            })
        })
    }

    fn truncate(&self, cx: &mut OpCx<'_>, h: SimHandle, size: u64) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let desc = OpDesc::new(DiskOp::Truncate, file.path().to_path_buf()).range(size, 0);
            st.disk_op(cx, desc, |st| {
                let now = st.file_time();
                Poll::Ready(st.fs().truncate(&file, size, now))
            })
        })
    }

    fn mkdir(
        &self,
        cx: &mut OpCx<'_>,
        dir: Option<SimHandle>,
        path: &CStr,
        mode: Mode,
    ) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::Mkdir, Fs::op_path(&base, path));
            st.disk_op(cx, desc, |st| {
                let now = st.file_time();
                Poll::Ready(st.fs().mkdir(&base, path, mode, now))
            })
        })
    }

    fn rename(
        &self,
        cx: &mut OpCx<'_>,
        old_dir: Option<SimHandle>,
        old_path: &CStr,
        new_dir: Option<SimHandle>,
        new_path: &CStr,
    ) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let old_base = st.dir_path(old_dir)?;
            let new_base = st.dir_path(new_dir)?;
            let desc = OpDesc::new(DiskOp::Rename, Fs::op_path(&old_base, old_path))
                .and(Fs::op_path(&new_base, new_path));
            st.disk_op(cx, desc, |st| {
                Poll::Ready(st.fs().rename(&old_base, old_path, &new_base, new_path))
            })
        })
    }

    fn unlink(
        &self,
        cx: &mut OpCx<'_>,
        dir: Option<SimHandle>,
        path: &CStr,
        is_dir: bool,
    ) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::Unlink, Fs::op_path(&base, path));
            st.disk_op(cx, desc, |st| {
                Poll::Ready(st.fs().unlink(&base, path, is_dir))
            })
        })
    }

    fn hard_link(
        &self,
        cx: &mut OpCx<'_>,
        src_dir: Option<SimHandle>,
        src: &CStr,
        dst_dir: Option<SimHandle>,
        dst: &CStr,
    ) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let src_base = st.dir_path(src_dir)?;
            let dst_base = st.dir_path(dst_dir)?;
            let desc = OpDesc::new(DiskOp::Link, Fs::op_path(&src_base, src))
                .and(Fs::op_path(&dst_base, dst));
            st.disk_op(cx, desc, |st| {
                Poll::Ready(st.fs().hard_link(&src_base, src, &dst_base, dst))
            })
        })
    }

    fn symlink(
        &self,
        cx: &mut OpCx<'_>,
        target: &CStr,
        dir: Option<SimHandle>,
        link: &CStr,
    ) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::Symlink, Fs::op_path(&base, link));
            st.disk_op(cx, desc, |st| {
                let now = st.file_time();
                Poll::Ready(st.fs().symlink(target, &base, link, now))
            })
        })
    }

    fn read_dir(
        &self,
        cx: &mut OpCx<'_>,
        dir: Option<SimHandle>,
        path: &CStr,
    ) -> Poll<io::Result<Vec<SimDirEntry>>> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::ReadDir, Fs::op_path(&base, path));
            st.disk_op(cx, desc, |st| Poll::Ready(st.fs().read_dir(&base, path)))
        })
    }

    fn lock(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        kind: LockKind,
        wait: bool,
    ) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let desc = OpDesc::new(DiskOp::Lock, file.path().to_path_buf());
            let waker = cx.waker().clone();
            st.disk_op(cx, desc, |st| {
                // A lock belongs to the open file description, and so to the
                // process that opened it: other processes and other opens
                // conflict. A process kill closes its files, which releases
                // them.
                if st.fs().lock(h, &file, kind, wait.then_some(&waker)) {
                    Poll::Ready(Ok(()))
                } else if wait {
                    Poll::Pending
                } else {
                    Poll::Ready(Err(errno(libc::EWOULDBLOCK)))
                }
            })
        })
    }

    fn unlock(&self, cx: &mut OpCx<'_>, h: SimHandle) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let desc = OpDesc::new(DiskOp::Lock, file.path().to_path_buf());
            st.disk_op(cx, desc, |st| {
                st.fs().unlock(h, &file);
                Poll::Ready(Ok(()))
            })
        })
    }

    fn local_addr(&self, h: SimHandle) -> io::Result<SockAddr> {
        self.with_state(|st| Ok(st.socket(h)?.local_addr()))
    }

    fn peer_addr(&self, h: SimHandle) -> io::Result<SockAddr> {
        self.with_state(|st| st.socket(h)?.peer_addr())
    }

    fn getsockopt(&self, h: SimHandle, level: i32, name: i32, buf: &mut [u8]) -> io::Result<usize> {
        self.with_state(|st| {
            let now = st.now;
            st.socket_mut(h)?.getsockopt(level, name, buf, now)
        })
    }

    fn setsockopt(&self, h: SimHandle, level: i32, name: i32, value: &[u8]) -> io::Result<()> {
        self.with_state(|st| net::set_option(st, h, level, name, value))
    }

    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.with_state(|st| st.net.resolve(host, port))
    }

    fn set_permissions(&self, dir: Option<SimHandle>, path: &CStr, mode: u32) -> io::Result<()> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            let desc = OpDesc::new(DiskOp::Chmod, Fs::op_path(&base, path));
            st.disk_op_now(desc, |st| st.fs().set_permissions(&base, path, mode))
        })
    }

    fn set_file_permissions(&self, h: SimHandle, mode: u32) -> io::Result<()> {
        self.with_state(|st| {
            let file = st.file(h)?.clone();
            let desc = OpDesc::new(DiskOp::Chmod, file.path().to_path_buf());
            st.disk_op_now(desc, |st| {
                st.fs().set_mode(file.ino(), mode);
                Ok(())
            })
        })
    }
}
