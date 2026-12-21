//! The world handle and the driver operations it answers.

use std::cell::{Cell, RefCell};
use std::ffi::CStr;
use std::io::{self, IoSlice};
use std::net::{Shutdown, SocketAddr};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::driver::op::{Mode, OFlags, RecvFlags, SendFlags, Stat};
use compio::driver::sim::{LockKind, OpCx, OpId, RecvMeta, SimDirEntry, SimHandle, SimWorld};
use socket2::SockAddr;

use super::disk::DiskOp;
use super::fs::Fs;
use super::net::Socket;
use super::state::OpDesc;
use super::{Config, Event, Object, State, disk, errno, net};
use crate::Stream;
use crate::context::Shared;

/// The simulated network and disks of one simulation.
pub(crate) struct World {
    pub(super) shared: Rc<Shared>,
    pub(super) state: RefCell<State>,
    // Whether the driver had work of its own at its last poll.
    pub(super) driver_busy: Cell<bool>,
    // Whether an op was cancelled since the run loop last asked; see
    // [`World::take_cancelled`].
    pub(super) cancelled: Cell<bool>,
}

impl World {
    pub(crate) fn new(shared: Rc<Shared>, config: Config) -> Self {
        let state = State::new(shared.clone(), config);
        Self {
            shared,
            state: RefCell::new(state),
            driver_busy: Cell::new(false),
            cancelled: Cell::new(false),
        }
    }

    pub(crate) fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.borrow_mut();
        state.now = self.shared.clock.elapsed();
        state.process = self.shared.active();
        state.core = self.shared.active_core();
        state.host = self.shared.host();
        f(&mut state)
    }

    /// Whether the calling code may see `h` through a libc call on its fd:
    /// only the process that opened it (or accepted it on a listener of its
    /// own) has it in its fd table. Code outside any process sees what was
    /// opened outside any process.
    pub(crate) fn is_callers(&self, h: SimHandle) -> bool {
        self.with_state(|st| st.owners.get(&h).is_some_and(|o| o.process == st.process))
    }

    /// `SO_ATTACH_REUSEPORT_CBPF` on socket `h`, with the program's
    /// instructions; see [`net::attach_program`].
    pub(crate) fn attach_reuseport_program(
        &self,
        h: SimHandle,
        insns: Vec<super::bpf::Insn>,
    ) -> io::Result<()> {
        self.with_state(|st| net::attach_program(st, h, insns))
    }

    /// A blocking `connect(2)` of socket `h` through libc, as `std::net::TcpStream::connect`
    /// makes it: the calling thread, and so the whole simulation, waits until
    /// the connect completes. While it waits the world runs its own events
    /// (packets, timeouts), moving virtual time to each; no task runs. With
    /// nothing left that could finish the handshake, or after the Linux
    /// default of about 127 s of SYN retries (or the
    /// [connect timeout](crate::Builder::connect_timeout), if shorter), the
    /// attempt is abandoned with `ETIMEDOUT`. A datagram or Unix connect
    /// completes at once.
    pub(crate) fn connect_blocking(&self, h: SimHandle, addr: &SockAddr) -> io::Result<()> {
        // Linux gives up after 6 SYN retries: 1 + 2 + 4 + 8 + 16 + 32 + 64 s.
        const SYN_RETRIES: Duration = Duration::from_secs(127);
        // No driver op runs while the thread is blocked here, so no op can be
        // cancelled under this id; it only names the attempt to the world.
        let id = OpId::new(u64::MAX);
        let mut cx = OpCx::new(id, Waker::noop());
        let wait = self
            .with_state(|st| st.config.connect_timeout)
            .map_or(SYN_RETRIES, |t| t.min(SYN_RETRIES));
        let deadline = self.shared.clock.elapsed().saturating_add(wait);
        loop {
            if let Poll::Ready(result) = SimWorld::connect(self, &mut cx, h, addr) {
                return result;
            }
            let now = self.shared.clock.elapsed();
            let next = self.state.borrow().events.keys().next().map(|(at, _)| *at);
            match next {
                Some(at) if at <= deadline => {
                    if at > now {
                        self.shared.advance(at - now);
                    }
                    self.deliver(at.max(now));
                }
                _ => {
                    if deadline > now {
                        self.shared.advance(deadline - now);
                    }
                    SimWorld::cancel(self, id);
                    // The attempt is over; the socket can try again.
                    self.with_state(|st| net::reset_aborted(st, h));
                    return Err(errno(libc::ETIMEDOUT));
                }
            }
        }
    }

    /// A blocking socket call through libc (`send`, `recv`, ...): offers `op`
    /// to the world until it is ready. While packets are on the network the
    /// world delivers its own events, moving virtual time to each, as the
    /// kernel would while the thread sleeps; no task runs. `None` when the op
    /// would still block with nothing left on the network: only another task
    /// could unblock it, and none can run while the thread is blocked.
    pub(crate) fn run_blocking<T>(
        &self,
        mut op: impl FnMut(&mut OpCx<'_>) -> Poll<io::Result<T>>,
    ) -> Option<io::Result<T>> {
        // As in `connect_blocking`: no driver op runs meanwhile.
        let id = OpId::new(u64::MAX - 1);
        let mut cx = OpCx::new(id, Waker::noop());
        loop {
            if let Poll::Ready(result) = op(&mut cx) {
                return Some(result);
            }
            let next = {
                let state = self.state.borrow();
                let in_flight = state.events.values().any(|e| matches!(e, Event::Net(_)));
                in_flight
                    .then(|| state.events.keys().next().map(|(at, _)| *at))
                    .flatten()
            };
            let Some(at) = next else {
                SimWorld::cancel(self, id);
                return None;
            };
            let now = self.shared.clock.elapsed();
            if at > now {
                self.shared.advance(at - now);
            }
            self.deliver(at.max(now));
        }
    }

    /// The program closes the fd of socket `h`: its address is released now,
    /// before the driver reports the close.
    pub(crate) fn release_on_close(&self, h: SimHandle) {
        self.with_state(|st| net::release_on_close(st, h));
    }

    /// Whether `h` is a socket (and not a file or directory).
    pub(crate) fn is_socket(&self, h: SimHandle) -> bool {
        self.state.borrow().socket(h).is_ok()
    }

    /// `posix_fadvise` on `h`: counted and traced as a disk op that changes
    /// nothing. Returns 0 or an `errno`, as `posix_fadvise` does.
    pub(crate) fn advise(&self, h: SimHandle, offset: i64, len: i64, advice: i32) -> i32 {
        self.with_state(|st| {
            let file = match st.file(h) {
                Ok(file) => file.clone(),
                Err(e) => return e.raw_os_error().unwrap_or(libc::EBADF),
            };
            let known = [
                libc::POSIX_FADV_NORMAL,
                libc::POSIX_FADV_RANDOM,
                libc::POSIX_FADV_SEQUENTIAL,
                libc::POSIX_FADV_WILLNEED,
                libc::POSIX_FADV_DONTNEED,
                libc::POSIX_FADV_NOREUSE,
            ];
            if len < 0 || !known.contains(&advice) {
                return libc::EINVAL;
            }
            let mut desc = OpDesc::new(DiskOp::Advise, file.path().to_path_buf())
                .range(offset as u64, len as usize);
            desc.advice = Some(advice);
            match st.disk_op_now(desc, |_| Ok(())) {
                Ok(()) => 0,
                Err(e) => e.raw_os_error().unwrap_or(libc::EIO),
            }
        })
    }

    /// Whether an op was cancelled since the last call. A cancelled op keeps
    /// its resources, such as a clone of its socket's fd, until its driver
    /// next polls; the run loop then polls at once, as compio's own
    /// `block_on` does after each tick, so a dropped listener's fd closes
    /// before another task runs.
    pub(crate) fn take_cancelled(&self) -> bool {
        self.cancelled.replace(false)
    }

    /// Whether the driver had work of its own — ops to offer, results to
    /// deliver — when it last polled the world.
    pub(crate) fn driver_was_busy(&self) -> bool {
        self.driver_busy.get()
    }

    /// Virtual time until the next event, if any.
    /// See [`net::Net::datagram_digest`].
    pub(crate) fn datagram_digest(&self) -> u64 {
        self.state.borrow().net.datagram_digest()
    }

    pub(crate) fn next_event_in(&self) -> Option<Duration> {
        self.with_state(|st| {
            st.events
                .keys()
                .next()
                .map(|(at, _)| at.saturating_sub(st.now))
        })
    }

    /// Run every event due at or before `until`, in order.
    pub(super) fn deliver(&self, until: Duration) {
        loop {
            let event = {
                let mut st = self.state.borrow_mut();
                match st.events.first_key_value() {
                    Some((&(at, _), _)) if at <= until => st.events.pop_first().map(|(_, e)| e),
                    _ => None,
                }
            };
            let Some(event) = event else { break };
            match event {
                Event::Wake(waker) => waker.wake(),
                Event::Net(packet) => self.with_state(|st| net::arrive(st, packet)),
                Event::ConnectTimeout(socket) => {
                    self.with_state(|st| net::connect_timed_out(st, socket));
                }
                Event::KeepAlive(socket) => self.with_state(|st| net::keepalive_due(st, socket)),
            }
        }
    }
}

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
        _: SendFlags,
    ) -> Poll<io::Result<usize>> {
        self.with_state(|st| {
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
                let now = st.now;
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
                let now = st.now;
                if let Some(capacity) = st.disk_mut().capacity {
                    let growth = st.fs().growth(&file, offset, data.len());
                    if growth > 0 && st.fs().used() + growth > capacity {
                        return Poll::Ready(Err(errno(libc::ENOSPC)));
                    }
                }
                Poll::Ready(st.fs().write_at(&file, offset, &data, now))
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
                let now = st.now;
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
                let now = st.now;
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
                let now = st.now;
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
        self.with_state(|st| st.socket(h)?.getsockopt(level, name, buf, st.now))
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

impl std::fmt::Debug for World {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("World").finish_non_exhaustive()
    }
}
