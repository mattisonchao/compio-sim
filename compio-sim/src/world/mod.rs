//! The in-memory world behind compio's simulation driver.
//!
//! Built only with `--cfg compio_sim`, where compio forwards every socket and
//! file operation to the [`SimWorld`] installed on the thread. This world
//! keeps a queue of future events ordered by virtual time; when nothing can
//! run, the driver asks it to [`poll`](SimWorld::poll), and it jumps the
//! clock to the next event or timer.
//!
//! Latencies come from a random stream of their own, derived from the seed,
//! so the same seed delivers the same bytes at the same virtual instants.

mod cmsg;
pub(crate) mod disk;
pub(crate) mod fs;
pub(crate) mod net;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::{self, IoSlice};
use std::net::{Shutdown, SocketAddr};
use std::path::PathBuf;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::driver::op::{FileAttr, Mode, OFlags, RecvFlags, SendFlags};
use compio::driver::sim::{LockKind, OpCx, OpId, RecvMeta, SimDirEntry, SimHandle, SimWorld};
use socket2::SockAddr;

use self::disk::{Admit, Disk, DiskOp, Gate};
use self::fs::{Fs, OpenFile};
use self::net::Socket;
use crate::Stream;
use crate::context::Shared;

/// Latency ranges of the world.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    /// One-way network delay, drawn per packet.
    pub(crate) net_latency: (Duration, Duration),
    /// Delay of a file operation.
    pub(crate) disk_latency: (Duration, Duration),
    /// Probability that a UDP datagram is lost.
    pub(crate) udp_loss: f64,
    /// The most bytes one read of a stream returns.
    pub(crate) max_read_chunk: usize,
    /// How long a TCP connect waits for its handshake; `None` waits until
    /// the network delivers it.
    pub(crate) connect_timeout: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            net_latency: (Duration::from_micros(50), Duration::from_millis(2)),
            disk_latency: (Duration::from_micros(10), Duration::from_micros(500)),
            udp_loss: 0.0,
            max_read_chunk: usize::MAX,
            connect_timeout: None,
        }
    }
}

pub(crate) enum Object {
    Socket(Socket),
    File(OpenFile),
}

/// Who opened an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) host: Host,
    pub(crate) process: Option<crate::process::Process>,
}

/// Something that happens at a virtual instant.
pub(crate) enum Event {
    /// Wake an op whose simulated delay is over.
    Wake(Waker),
    /// A packet reaches the network stack.
    Net(net::Packet),
    /// The connect timeout of a socket's attempt expires.
    ConnectTimeout(SimHandle),
    /// A keep-alive probe of a socket is due.
    KeepAlive(SimHandle),
}

/// The machine whose network stack and disk an op uses. The root host is the
/// code outside any process; machine `m` is host `m + 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub(crate) struct Host(pub(crate) u32);

impl Host {
    pub(crate) const ROOT: Self = Self(0);

    pub(crate) fn of(machine: crate::machine::Machine) -> Self {
        Self(machine.id() + 1)
    }
}

pub(crate) struct State {
    config: Config,
    // The host of the code calling into the world right now.
    pub(crate) host: Host,
    // The process calling into the world right now, if any.
    pub(crate) process: Option<crate::process::Process>,
    // Draws go to the simulation's `Net` and `Disk` streams.
    shared: Rc<Shared>,
    now: Duration,
    seq: u64,
    events: BTreeMap<(Duration, u64), Event>,
    next_handle: u64,
    objects: BTreeMap<SimHandle, Object>,
    // Who opened each object.
    owners: BTreeMap<SimHandle, Owner>,
    pub(crate) net: net::Net,
    // The disk of each host, made at its first use.
    pub(crate) disks: BTreeMap<Host, Disk>,
}

impl State {
    fn new(shared: Rc<Shared>, config: Config) -> Self {
        Self {
            config,
            host: Host::ROOT,
            process: None,
            shared,
            now: Duration::ZERO,
            seq: 0,
            events: BTreeMap::new(),
            next_handle: 0,
            objects: BTreeMap::new(),
            owners: BTreeMap::new(),
            net: net::Net::default(),
            disks: BTreeMap::new(),
        }
    }

    pub(crate) fn now(&self) -> Duration {
        self.now
    }

    /// Make `h` owned by whoever owns `from`, as an accepted connection is
    /// owned by the owner of its listener.
    pub(crate) fn inherit_owner(&mut self, h: SimHandle, from: SimHandle) {
        if let Some(owner) = self.owners.get(&from).copied() {
            self.owners.insert(h, owner);
        }
    }

    /// Close object `h`, if it is still open. A socket sends FIN or RST when
    /// `announce`, and vanishes silently otherwise, as on a power loss; a file
    /// releases its lock on its own disk.
    pub(crate) fn close_object(&mut self, h: SimHandle, announce: bool) {
        let host = self.owners.get(&h).map_or(self.host, |o| o.host);
        match self.remove_object(h) {
            Some(Object::Socket(s)) if announce => net::close(self, h, s),
            Some(Object::Socket(s)) => net::forget(self, h, s),
            Some(Object::File(f)) => {
                let caller = std::mem::replace(&mut self.host, host);
                self.fs().close(h, f);
                self.host = caller;
            }
            None => {}
        }
    }

    /// A process died: close everything it opened, as its OS would.
    pub(crate) fn close_owned_by(&mut self, process: crate::process::Process) {
        let owned: Vec<_> = self
            .owners
            .iter()
            .filter(|(_, o)| o.process == Some(process))
            .map(|(h, _)| *h)
            .collect();
        for h in owned {
            self.close_object(h, true);
        }
    }

    /// `host` lost power: every object of its processes vanishes without a
    /// word to the peers, and its disk loses what was not synced.
    pub(crate) fn power_off(&mut self, host: Host) {
        self.net.down.insert(host);
        let owned: Vec<_> = self
            .owners
            .iter()
            .filter(|(_, o)| o.host == host && o.process.is_some())
            .map(|(h, _)| *h)
            .collect();
        for h in owned {
            self.close_object(h, false);
        }
        let caller = std::mem::replace(&mut self.host, host);
        self.power_loss();
        self.host = caller;
    }

    /// Replace the disk of `host` with an empty one. Its files are closed.
    pub(crate) fn wipe(&mut self, host: Host) {
        let files: Vec<_> = self
            .owners
            .iter()
            .filter(|(h, o)| o.host == host && matches!(self.objects.get(h), Some(Object::File(_))))
            .map(|(h, _)| *h)
            .collect();
        for h in files {
            self.remove_object(h);
        }
        self.disks.insert(host, Disk::new());
    }

    /// `host` boots: its disk serves operations again after a crash.
    pub(crate) fn power_on(&mut self, host: Host) {
        self.net.down.remove(&host);
        let caller = std::mem::replace(&mut self.host, host);
        self.restart(None);
        self.host = caller;
    }

    /// Forget an object without closing it.
    pub(crate) fn remove_object(&mut self, h: SimHandle) -> Option<Object> {
        self.owners.remove(&h);
        self.objects.remove(&h)
    }

    fn new_handle(&mut self, object: Object) -> SimHandle {
        self.next_handle += 1;
        let h = SimHandle::new(self.next_handle);
        self.objects.insert(h, object);
        self.owners.insert(
            h,
            Owner {
                host: self.host,
                process: self.process,
            },
        );
        h
    }

    /// Schedule `event` at `at` (or now, if that has passed), and return its
    /// key in the queue.
    fn schedule(&mut self, at: Duration, event: Event) -> (Duration, u64) {
        self.seq += 1;
        let key = (at.max(self.now), self.seq);
        self.events.insert(key, event);
        key
    }

    fn draw(&mut self, stream: Stream, (min, max): (Duration, Duration)) -> Duration {
        let span = max.saturating_sub(min).as_nanos() as u64;
        let extra = if span == 0 {
            0
        } else {
            self.shared.draw(stream) % (span + 1)
        };
        min + Duration::from_nanos(extra)
    }

    /// Whether a UDP datagram is lost. Draws only when loss is configured, so
    /// that the latencies of a seed stay the same without it.
    fn lose_datagram(&mut self) -> bool {
        let p = self.net.faults.udp_loss.unwrap_or(self.config.udp_loss);
        self.chance(Stream::Net, p)
    }

    /// Draws `true` with probability `p`. Draws nothing when `p` is zero, so
    /// that a fault that is off leaves the rest of a seed's draws alone.
    pub(crate) fn chance(&mut self, stream: Stream, p: f64) -> bool {
        p > 0.0 && ((self.shared.draw(stream) >> 11) as f64) * (1.0 / (1u64 << 53) as f64) < p
    }

    /// A disk op was cancelled before it completed. A write may still land,
    /// as the kernel may already have taken it: for sure when
    /// `land_cancelled_at` chose it, else with the disk's probability.
    fn cancel_disk_op(&mut self, gate: Gate) {
        let p = self.disk_mut().faults.cancelled_write_lands;
        let result = match gate.landing {
            Some(landing) if gate.land || self.chance(Stream::Disk, p) => {
                let now = self.now;
                self.fs()
                    .write_at(&landing.file, landing.offset, &landing.data, now)
                    .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
            }
            _ => Err(libc::ECANCELED),
        };
        self.disk_mut().finish(gate.entry, result);
    }

    /// The extra latency of a disk op, when the disk is slow.
    fn slow_disk(&mut self) -> Duration {
        let (p, max) = {
            let faults = &self.disk_mut().faults;
            (faults.slow, faults.slow_latency)
        };
        if self.chance(Stream::Disk, p) {
            self.draw(Stream::Disk, (Duration::ZERO, max))
        } else {
            Duration::ZERO
        }
    }

    fn net_delay(&mut self) -> Duration {
        let latency = self.config.net_latency;
        self.draw(Stream::Net, latency)
    }

    /// The disk of the machine ops run on.
    pub(crate) fn disk_mut(&mut self) -> &mut Disk {
        self.disks.entry(self.host).or_insert_with(Disk::new)
    }

    pub(crate) fn fs(&mut self) -> &mut Fs {
        &mut self.disk_mut().fs
    }

    /// Lose power on the disk: unsynced state is lost or torn, from the seed.
    pub(crate) fn power_loss(&mut self) {
        let shared = self.shared.clone();
        self.fs().power_loss(|| shared.draw(Stream::Disk));
    }

    /// A power loss from `crash_at`: the disk fails every op until restart.
    fn crash(&mut self) {
        self.power_loss();
        self.disk_mut().crashed = true;
    }

    /// Bring the disk back after a crash, or onto a new image: every open
    /// file of it is gone, and it serves ops again.
    pub(crate) fn restart(&mut self, image: Option<&fs::DiskImage>) {
        let host = self.host;
        let files: Vec<_> = self
            .objects
            .iter()
            .filter(|(h, o)| {
                matches!(o, Object::File(_)) && self.owners.get(h).map(|o| o.host) == Some(host)
            })
            .map(|(h, _)| *h)
            .collect();
        for h in files {
            self.remove_object(h);
        }
        let disk = self.disk_mut();
        disk.crashed = false;
        disk.gates.clear();
        if let Some(image) = image {
            disk.fs.boot(image);
        }
    }

    /// Run a disk op: count it, apply the disk's controls and latency, run
    /// `f` once the latency is over, and trace the result. `f` may return
    /// `Pending` (after storing the waker) to wait without being counted
    /// again.
    fn disk_op<T>(
        &mut self,
        cx: &OpCx<'_>,
        desc: OpDesc,
        f: impl FnOnce(&mut State) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>>
    where
        T: OpSize,
    {
        let id = cx.id();
        let gate = match self.disk_mut().gates.get(&id).cloned() {
            Some(gate) => gate,
            None => {
                if self.disk_mut().crashed {
                    return Poll::Ready(Err(errno(libc::EIO)));
                }
                let now = self.now;
                let (entry, admit) = self.disk_mut().admit(
                    desc.kind,
                    desc.paths,
                    desc.offset,
                    desc.len,
                    desc.advice,
                    now,
                );
                match admit {
                    Admit::Fail(e) => {
                        self.disk_mut().finish(entry, Err(e));
                        return Poll::Ready(Err(errno(e)));
                    }
                    Admit::CrashBefore => {
                        self.crash();
                        self.disk_mut().finish(entry, Err(libc::EIO));
                        return Poll::Ready(Err(errno(libc::EIO)));
                    }
                    Admit::Run {
                        extra,
                        crash_after,
                        land,
                    } => {
                        let latency = self.config.disk_latency;
                        let slow = self.slow_disk();
                        let ready_at = now + self.draw(Stream::Disk, latency) + extra + slow;
                        self.disk_mut().gates.insert(
                            id,
                            Gate {
                                ready_at,
                                entry,
                                crash_after,
                                landing: None,
                                land,
                            },
                        );
                        self.schedule(ready_at, Event::Wake(cx.waker().clone()));
                        return Poll::Pending;
                    }
                }
            }
        };
        if gate.ready_at > self.now {
            return Poll::Pending;
        }
        self.disk_mut().gates.remove(&id);
        if self.disk_mut().crashed {
            self.disk_mut().finish(gate.entry, Err(libc::EIO));
            return Poll::Ready(Err(errno(libc::EIO)));
        }
        let res = match f(self) {
            Poll::Pending => {
                // Waiting (for a lock): keep the admission.
                self.disk_mut().gates.insert(id, gate);
                return Poll::Pending;
            }
            Poll::Ready(res) => res,
        };
        let traced = res
            .as_ref()
            .map(OpSize::size)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
        self.disk_mut().finish(gate.entry, traced);
        if gate.crash_after {
            self.crash();
        }
        Poll::Ready(res)
    }

    /// A disk op that completes in the call: counted and traced, without
    /// latency. `pause_at` does not apply.
    fn disk_op_now<T: OpSize>(
        &mut self,
        desc: OpDesc,
        f: impl FnOnce(&mut State) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.disk_mut().crashed {
            return Err(errno(libc::EIO));
        }
        let now = self.now;
        let (entry, admit) = self.disk_mut().admit(
            desc.kind,
            desc.paths,
            desc.offset,
            desc.len,
            desc.advice,
            now,
        );
        let (res, crash_after) = match admit {
            Admit::Fail(e) => (Err(errno(e)), false),
            Admit::CrashBefore => {
                self.crash();
                (Err(errno(libc::EIO)), false)
            }
            Admit::Run { crash_after, .. } => (f(self), crash_after),
        };
        let traced = res
            .as_ref()
            .map(OpSize::size)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
        self.disk_mut().finish(entry, traced);
        if crash_after {
            self.crash();
        }
        res
    }

    fn socket_mut(&mut self, h: SimHandle) -> io::Result<&mut Socket> {
        match self.objects.get_mut(&h) {
            Some(Object::Socket(s)) => Ok(s),
            Some(_) => Err(errno(libc::ENOTSOCK)),
            None => Err(errno(libc::EBADF)),
        }
    }

    fn socket(&self, h: SimHandle) -> io::Result<&Socket> {
        match self.objects.get(&h) {
            Some(Object::Socket(s)) => Ok(s),
            Some(_) => Err(errno(libc::ENOTSOCK)),
            None => Err(errno(libc::EBADF)),
        }
    }

    fn file(&self, h: SimHandle) -> io::Result<&OpenFile> {
        match self.objects.get(&h) {
            Some(Object::File(f)) => Ok(f),
            Some(_) => Err(errno(libc::ESPIPE)),
            None => Err(errno(libc::EBADF)),
        }
    }

    /// The directory a path argument is relative to.
    fn dir_path(&self, dir: Option<SimHandle>) -> io::Result<std::path::PathBuf> {
        match dir {
            None => Ok(std::path::PathBuf::from("/")),
            Some(h) => self.file(h)?.dir_path(),
        }
    }
}

pub(crate) fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// The simulated network and disks of one simulation.
pub(crate) struct World {
    shared: Rc<Shared>,
    state: RefCell<State>,
    // Whether the driver had work of its own at its last poll.
    driver_busy: Cell<bool>,
}

impl World {
    pub(crate) fn new(shared: Rc<Shared>, config: Config) -> Self {
        let state = State::new(shared.clone(), config);
        Self {
            shared,
            state: RefCell::new(state),
            driver_busy: Cell::new(false),
        }
    }

    pub(crate) fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.borrow_mut();
        state.now = self.shared.clock.elapsed();
        state.process = self.shared.active();
        state.host = self.shared.host();
        f(&mut state)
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
    fn deliver(&self, until: Duration) {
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
        self.with_state(|st| net::accept(st, cx, h))
    }

    fn connect(&self, cx: &mut OpCx<'_>, h: SimHandle, addr: &SockAddr) -> Poll<io::Result<()>> {
        self.with_state(|st| net::connect(st, cx, h, addr))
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
        self.with_state(|st| net::send(st, cx, h, bufs, control, addr))
    }

    fn recv_msg(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        bufs: &mut [&mut [u8]],
        control: &mut [u8],
        flags: RecvFlags,
    ) -> Poll<io::Result<RecvMeta>> {
        self.with_state(|st| net::recv(st, cx, h, bufs, control, flags))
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

    fn stat(&self, cx: &mut OpCx<'_>, h: SimHandle) -> Poll<io::Result<FileAttr>> {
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
    ) -> Poll<io::Result<FileAttr>> {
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
        self.with_state(|st| st.socket(h)?.getsockopt(level, name, buf))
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

/// What an op names, for the disk's controls and trace.
struct OpDesc {
    kind: DiskOp,
    paths: Vec<PathBuf>,
    offset: Option<u64>,
    len: Option<usize>,
    advice: Option<i32>,
}

impl OpDesc {
    fn new(kind: DiskOp, path: PathBuf) -> Self {
        Self {
            kind,
            paths: vec![path],
            offset: None,
            len: None,
            advice: None,
        }
    }

    fn and(mut self, path: PathBuf) -> Self {
        self.paths.push(path);
        self
    }

    fn range(mut self, offset: u64, len: usize) -> Self {
        self.offset = Some(offset);
        self.len = Some(len);
        self
    }
}

/// The byte count an op result shows in the trace.
trait OpSize {
    fn size(&self) -> usize {
        0
    }
}

impl OpSize for usize {
    fn size(&self) -> usize {
        *self
    }
}

impl OpSize for () {}
impl OpSize for SimHandle {}
impl OpSize for FileAttr {}

impl OpSize for Vec<SimDirEntry> {
    fn size(&self) -> usize {
        self.len()
    }
}
