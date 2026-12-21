//! The state of the world: its configuration, hosts, objects and pending events.

use std::collections::BTreeMap;
use std::io::{self};
use std::path::PathBuf;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::driver::op::Stat;
use compio::driver::sim::{OpCx, SimDirEntry, SimHandle};

use super::disk::{Admit, Disk, DiskOp, Gate};
use super::fs::{Fs, OpenFile};
use super::net::Socket;
use super::{fs, net};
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
    /// Probability that an accept cancelled while a connection waits takes
    /// and closes it.
    pub(crate) cancelled_accept_lands: f64,
    /// The most bytes one read of a stream returns.
    pub(crate) max_read_chunk: usize,
    /// How long a TCP connect waits for its handshake; `None` waits until
    /// the network delivers it.
    pub(crate) connect_timeout: Option<Duration>,
    /// How long a TCP connection closed first holds its address in
    /// TIME_WAIT; `None` turns TIME_WAIT off.
    pub(crate) time_wait: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            net_latency: (Duration::from_micros(50), Duration::from_millis(2)),
            disk_latency: (Duration::from_micros(10), Duration::from_micros(500)),
            udp_loss: 0.0,
            cancelled_accept_lands: 0.0,
            max_read_chunk: usize::MAX,
            connect_timeout: None,
            // Linux's `TCP_TIMEWAIT_LEN`.
            time_wait: Some(Duration::from_secs(60)),
        }
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "most objects are sockets, so boxing them would only add an indirection"
)]
pub(crate) enum Object {
    Socket(Socket),
    File(OpenFile),
}

/// Who opened an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) host: Host,
    pub(crate) process: Option<crate::process::Process>,
    // The core of `process` that holds the object: the one that opened it,
    // or the last one that used it, since a connection can be handed over
    // to another core.
    pub(crate) core: Option<usize>,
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
    pub(super) config: Config,
    // The host of the code calling into the world right now.
    pub(crate) host: Host,
    // The process calling into the world right now, if any.
    pub(crate) process: Option<crate::process::Process>,
    // The core of `process` calling into the world right now, if any.
    pub(crate) core: Option<usize>,
    // Draws go to the simulation's `Net` and `Disk` streams.
    pub(super) shared: Rc<Shared>,
    pub(super) now: Duration,
    pub(super) seq: u64,
    pub(super) events: BTreeMap<(Duration, u64), Event>,
    pub(super) next_handle: u64,
    pub(super) objects: BTreeMap<SimHandle, Object>,
    // Who opened each object.
    pub(super) owners: BTreeMap<SimHandle, Owner>,
    pub(crate) net: net::Net,
    // The disk of each host, made at its first use.
    pub(crate) disks: BTreeMap<Host, Disk>,
}

impl State {
    pub(super) fn new(shared: Rc<Shared>, config: Config) -> Self {
        Self {
            config,
            host: Host::ROOT,
            process: None,
            core: None,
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

    /// A core of `process` stopped: close the sockets it holds, as its OS
    /// would if each core were a process of its own.
    pub(crate) fn close_sockets_of_core(&mut self, process: crate::process::Process, core: usize) {
        let held: Vec<_> = self
            .owners
            .iter()
            .filter(|(h, o)| {
                o.process == Some(process)
                    && o.core == Some(core)
                    && matches!(self.objects.get(h), Some(Object::Socket(_)))
            })
            .map(|(h, _)| *h)
            .collect();
        for h in held {
            self.close_object(h, true);
        }
    }

    /// The calling core uses `h`: if its process owns `h`, the calling core
    /// now holds it.
    pub(crate) fn hold(&mut self, h: SimHandle) {
        let (process, core) = (self.process, self.core);
        if let Some(owner) = self.owners.get_mut(&h)
            && owner.process == process
            && process.is_some()
        {
            owner.core = core;
        }
    }

    /// `host` lost power: every object of its processes vanishes without a
    /// word to the peers, and its disk loses what was not synced.
    pub(crate) fn power_off(&mut self, host: Host) {
        self.net.down.insert(host);
        self.net.forget_time_wait(host);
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

    pub(super) fn new_handle(&mut self, object: Object) -> SimHandle {
        self.next_handle += 1;
        let h = SimHandle::new(self.next_handle);
        self.objects.insert(h, object);
        self.owners.insert(
            h,
            Owner {
                host: self.host,
                process: self.process,
                core: self.core,
            },
        );
        h
    }

    /// Schedule `event` at `at` (or now, if that has passed), and return its
    /// key in the queue.
    pub(super) fn schedule(&mut self, at: Duration, event: Event) -> (Duration, u64) {
        self.seq += 1;
        let key = (at.max(self.now), self.seq);
        self.events.insert(key, event);
        key
    }

    pub(super) fn draw(&mut self, stream: Stream, (min, max): (Duration, Duration)) -> Duration {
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
    pub(super) fn lose_datagram(&mut self) -> bool {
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
    pub(super) fn cancel_disk_op(&mut self, gate: Gate) {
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
    pub(super) fn slow_disk(&mut self) -> Duration {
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

    pub(super) fn net_delay(&mut self) -> Duration {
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
    pub(super) fn crash(&mut self) {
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
    pub(super) fn disk_op<T>(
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
    pub(super) fn disk_op_now<T: OpSize>(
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

    pub(super) fn socket_mut(&mut self, h: SimHandle) -> io::Result<&mut Socket> {
        match self.objects.get_mut(&h) {
            Some(Object::Socket(s)) => Ok(s),
            Some(_) => Err(errno(libc::ENOTSOCK)),
            None => Err(errno(libc::EBADF)),
        }
    }

    pub(super) fn socket(&self, h: SimHandle) -> io::Result<&Socket> {
        match self.objects.get(&h) {
            Some(Object::Socket(s)) => Ok(s),
            Some(_) => Err(errno(libc::ENOTSOCK)),
            None => Err(errno(libc::EBADF)),
        }
    }

    pub(super) fn file(&self, h: SimHandle) -> io::Result<&OpenFile> {
        match self.objects.get(&h) {
            Some(Object::File(f)) => Ok(f),
            Some(_) => Err(errno(libc::ESPIPE)),
            None => Err(errno(libc::EBADF)),
        }
    }

    /// The directory a path argument is relative to.
    pub(super) fn dir_path(&self, dir: Option<SimHandle>) -> io::Result<std::path::PathBuf> {
        match dir {
            None => Ok(std::path::PathBuf::from("/")),
            Some(h) => self.file(h)?.dir_path(),
        }
    }
}

pub(crate) fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// What an op names, for the disk's controls and trace.
pub(super) struct OpDesc {
    pub(super) kind: DiskOp,
    pub(super) paths: Vec<PathBuf>,
    pub(super) offset: Option<u64>,
    pub(super) len: Option<usize>,
    pub(super) advice: Option<i32>,
}

impl OpDesc {
    pub(super) fn new(kind: DiskOp, path: PathBuf) -> Self {
        Self {
            kind,
            paths: vec![path],
            offset: None,
            len: None,
            advice: None,
        }
    }

    pub(super) fn and(mut self, path: PathBuf) -> Self {
        self.paths.push(path);
        self
    }

    pub(super) fn range(mut self, offset: u64, len: usize) -> Self {
        self.offset = Some(offset);
        self.len = Some(len);
        self
    }
}

/// The byte count an op result shows in the trace.
pub(super) trait OpSize {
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
impl OpSize for Stat {}

impl OpSize for Vec<SimDirEntry> {
    fn size(&self) -> usize {
        self.len()
    }
}
