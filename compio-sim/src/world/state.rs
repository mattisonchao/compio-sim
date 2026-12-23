//! The state of the world: its configuration, hosts, objects and pending events.

use std::collections::BTreeMap;
use std::io::{self};
use std::rc::Rc;
use std::task::Waker;
use std::time::Duration;

use compio::driver::sim::SimHandle;

use super::disk::Disk;
use super::fs::OpenFile;
use super::net;
use super::net::Socket;
use crate::Stream;
use crate::context::Shared;

mod disk_ops;
mod handles;

pub(super) use self::disk_ops::OpDesc;
use self::handles::HandleMap;
pub(crate) use self::handles::IdHasher;

/// Latency ranges of the world.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    /// One-way network delay, drawn per packet.
    pub(crate) net_latency: (Duration, Duration),
    /// How the network delay is drawn between its bounds.
    pub(crate) net_latency_distribution: crate::net::LatencyDistribution,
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
    /// How TCP connections between machines break at random.
    pub(crate) tcp_failure: crate::net::TcpFailure,
    /// Whether the network logs each message it handles; see
    /// `net::log`.
    pub(crate) net_log: bool,
    /// The range hosts pick ephemeral ports from.
    pub(crate) ephemeral_ports: std::ops::RangeInclusive<u16>,
    /// The default send and receive buffer sizes of TCP and UDP sockets.
    pub(crate) tcp_buffers: (usize, usize),
    pub(crate) udp_buffers: (usize, usize),
}

impl Default for Config {
    fn default() -> Self {
        Self {
            net_latency: (Duration::from_micros(50), Duration::from_millis(2)),
            net_latency_distribution: crate::net::LatencyDistribution::Uniform,
            disk_latency: (Duration::from_micros(10), Duration::from_micros(500)),
            udp_loss: 0.0,
            cancelled_accept_lands: 0.0,
            max_read_chunk: usize::MAX,
            connect_timeout: None,
            // Linux's `TCP_TIMEWAIT_LEN`.
            time_wait: Some(Duration::from_secs(60)),
            tcp_failure: crate::net::TcpFailure::new(),
            net_log: net::log_from_env(),
            // Linux's `net.ipv4.ip_local_port_range`.
            ephemeral_ports: 32768..=60999,
            tcp_buffers: net::DEFAULT_TCP_BUFFERS,
            udp_buffers: net::DEFAULT_UDP_BUFFERS,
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
    Net(net::Flight),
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

    /// The machine this host is, or `None` for the code outside any process.
    pub(crate) fn machine(self) -> Option<crate::machine::Machine> {
        self.0.checked_sub(1).map(crate::machine::Machine)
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
    pub(super) objects: HandleMap<Object>,
    // Who opened each object.
    pub(super) owners: HandleMap<Owner>,
    pub(crate) net: net::Net,
    // The disk of each host, made at its first use.
    pub(crate) disks: BTreeMap<Host, Disk>,
}

impl State {
    pub(super) fn new(shared: Rc<Shared>, config: Config) -> Self {
        let mut net = net::Net::with_log(config.net_log);
        net.set_default_ports(config.ephemeral_ports.clone());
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
            objects: HandleMap::default(),
            owners: HandleMap::default(),
            net,
            disks: BTreeMap::new(),
        }
    }

    pub(crate) fn now(&self) -> Duration {
        self.now
    }

    /// Make `h` owned by whoever owns `from`, as an accepted connection is
    /// owned by the owner of its listener.
    pub(crate) fn inherit_owner(&mut self, h: SimHandle, from: SimHandle) {
        if let Some(owner) = self.owners.find(&from).copied() {
            self.owners.insert(h, owner);
        }
    }

    /// Close object `h`, if it is still open. A socket sends FIN or RST when
    /// `announce`, and vanishes silently otherwise, as on a power loss; a file
    /// releases its lock on its own disk.
    pub(crate) fn close_object(&mut self, h: SimHandle, announce: bool) {
        let host = self.owners.find(&h).map_or(self.host, |o| o.host);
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
                    && matches!(self.objects.find(h), Some(Object::Socket(_)))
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
        if let Some(owner) = self.owners.find_mut(&h)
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
        net::drop_held_from(self, host);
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
        // Before the processes' ops are cancelled: what was in flight was
        // cut, and a write of it does not land after the power is gone.
        self.lose_in_flight();
        self.host = caller;
    }

    /// Replace the disk of `host` with an empty one. Its files are closed.
    pub(crate) fn wipe(&mut self, host: Host) {
        let files: Vec<_> = self
            .owners
            .iter()
            .filter(|(h, o)| {
                o.host == host && matches!(self.objects.find(h), Some(Object::File(_)))
            })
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
        let object = self.objects.remove(&h);
        if let Some(Object::Socket(socket)) = &object {
            self.net.unlist_stream(h, socket);
        }
        object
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

    pub(super) fn socket_mut(&mut self, h: SimHandle) -> io::Result<&mut Socket> {
        match self.objects.find_mut(&h) {
            Some(Object::Socket(s)) => Ok(s),
            Some(_) => Err(errno(libc::ENOTSOCK)),
            None => Err(errno(libc::EBADF)),
        }
    }

    pub(super) fn socket(&self, h: SimHandle) -> io::Result<&Socket> {
        match self.objects.find(&h) {
            Some(Object::Socket(s)) => Ok(s),
            Some(_) => Err(errno(libc::ENOTSOCK)),
            None => Err(errno(libc::EBADF)),
        }
    }

    pub(super) fn file(&self, h: SimHandle) -> io::Result<&OpenFile> {
        match self.objects.find(&h) {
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
