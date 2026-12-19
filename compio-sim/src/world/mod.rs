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

mod fs;
mod net;

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::CStr,
    io::{self, IoSlice},
    net::{Shutdown, SocketAddr},
    rc::Rc,
    task::{Poll, Waker},
    time::Duration,
};

use compio::driver::{
    op::{FileAttr, Mode, OFlags, RecvFlags, SendFlags},
    sim::{OpCx, OpId, RecvMeta, SimHandle, SimWorld},
};
use socket2::SockAddr;

pub(crate) use self::fs::Fs;
use self::{fs::OpenFile, net::Socket};
use crate::{context::Shared, rand::Rng};

/// A salt that separates the world's random stream from the user's.
const WORLD_STREAM: u64 = 0x776f_726c_645f_7631;

/// Latency ranges of the world.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    /// One-way network delay, drawn per packet.
    pub(crate) net_latency: (Duration, Duration),
    /// Delay of a file operation.
    pub(crate) disk_latency: (Duration, Duration),
}

impl Default for Config {
    fn default() -> Self {
        Self {
            net_latency: (Duration::from_micros(50), Duration::from_millis(2)),
            disk_latency: (Duration::from_micros(10), Duration::from_micros(500)),
        }
    }
}

pub(crate) enum Object {
    Socket(Socket),
    File(OpenFile),
}

/// Something that happens at a virtual instant.
pub(crate) enum Event {
    /// Wake an op whose simulated delay is over.
    Wake(Waker),
    /// A packet reaches the network stack.
    Net(net::Packet),
}

pub(crate) struct State {
    config: Config,
    rng: Rng,
    now: Duration,
    seq: u64,
    events: BTreeMap<(Duration, u64), Event>,
    next_handle: u64,
    objects: BTreeMap<SimHandle, Object>,
    // Ops waiting out a simulated delay: when the delay ends.
    delays: HashMap<OpId, Duration>,
    pub(crate) net: net::Net,
    pub(crate) fs: Fs,
}

impl State {
    fn new(seed: u64, config: Config) -> Self {
        Self {
            config,
            rng: Rng::new(seed ^ WORLD_STREAM),
            now: Duration::ZERO,
            seq: 0,
            events: BTreeMap::new(),
            next_handle: 0,
            objects: BTreeMap::new(),
            delays: HashMap::new(),
            net: net::Net::default(),
            fs: Fs::new(),
        }
    }

    pub(crate) fn now(&self) -> Duration {
        self.now
    }

    fn new_handle(&mut self, object: Object) -> SimHandle {
        self.next_handle += 1;
        let h = SimHandle::new(self.next_handle);
        self.objects.insert(h, object);
        h
    }

    fn schedule(&mut self, at: Duration, event: Event) {
        self.seq += 1;
        self.events.insert((at.max(self.now), self.seq), event);
    }

    fn draw(&mut self, (min, max): (Duration, Duration)) -> Duration {
        let span = max.saturating_sub(min).as_nanos() as u64;
        let extra = if span == 0 {
            0
        } else {
            self.rng.next_u64() % (span + 1)
        };
        min + Duration::from_nanos(extra)
    }

    fn net_delay(&mut self) -> Duration {
        let latency = self.config.net_latency;
        self.draw(latency)
    }

    /// Hold an op for a simulated disk delay. `Ready` once the delay is over.
    fn disk_delay(&mut self, cx: &OpCx<'_>) -> Poll<()> {
        match self.delays.get(&cx.id()) {
            Some(&at) if at <= self.now => {
                self.delays.remove(&cx.id());
                Poll::Ready(())
            }
            Some(_) => Poll::Pending,
            None => {
                let latency = self.config.disk_latency;
                let at = self.now + self.draw(latency);
                self.delays.insert(cx.id(), at);
                self.schedule(at, Event::Wake(cx.waker().clone()));
                Poll::Pending
            }
        }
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
}

impl World {
    pub(crate) fn new(shared: Rc<Shared>, config: Config) -> Self {
        let state = State::new(shared.seed, config);
        Self {
            shared,
            state: RefCell::new(state),
        }
    }

    pub(crate) fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.borrow_mut();
        state.now = self.shared.clock.elapsed();
        f(&mut state)
    }

    /// Virtual time until the next event, if any.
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
            }
        }
    }
}

impl SimWorld for World {
    fn poll(&self, timeout: Option<Duration>) -> io::Result<()> {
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
            st.delays.remove(&op);
            net::cancel(st, op);
        });
    }

    fn close(&self, h: SimHandle) {
        self.with_state(|st| match st.objects.remove(&h) {
            Some(Object::Socket(s)) => net::close(st, h, s),
            Some(Object::File(f)) => st.fs.close(f),
            None => {}
        });
    }

    fn socket(
        &self,
        _: &mut OpCx<'_>,
        domain: i32,
        ty: i32,
        protocol: i32,
    ) -> Poll<io::Result<SimHandle>> {
        Poll::Ready(self.with_state(|st| {
            let socket = Socket::new(domain, ty, protocol)?;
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
        _: &mut OpCx<'_>,
        h: SimHandle,
        bufs: &[IoSlice<'_>],
        _: &[u8],
        addr: Option<&SockAddr>,
        _: SendFlags,
    ) -> Poll<io::Result<usize>> {
        let data: Vec<u8> = bufs.iter().flat_map(|b| b.iter().copied()).collect();
        Poll::Ready(self.with_state(|st| net::send(st, h, data, addr)))
    }

    fn recv_msg(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        bufs: &mut [&mut [u8]],
        _: &mut [u8],
        flags: RecvFlags,
    ) -> Poll<io::Result<RecvMeta>> {
        self.with_state(|st| net::recv(st, cx, h, bufs, flags))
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
            std::task::ready!(st.disk_delay(cx));
            let base = st.dir_path(dir)?;
            let now = st.now;
            let file = st.fs.open(&base, path, flags, mode, now)?;
            Poll::Ready(Ok(st.new_handle(Object::File(file))))
        })
    }

    fn read_at(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        offset: u64,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.with_state(|st| {
            std::task::ready!(st.disk_delay(cx));
            let file = st.file(h)?;
            Poll::Ready(st.fs.read_at(file, offset, buf))
        })
    }

    fn read_vectored_at(
        &self,
        cx: &mut OpCx<'_>,
        h: SimHandle,
        offset: u64,
        bufs: &mut [&mut [u8]],
    ) -> Poll<io::Result<usize>> {
        self.with_state(|st| {
            std::task::ready!(st.disk_delay(cx));
            let file = st.file(h)?;
            let mut total = 0;
            for buf in bufs.iter_mut() {
                let n = st.fs.read_at(file, offset + total as u64, buf)?;
                total += n;
                if n < buf.len() {
                    break;
                }
            }
            Poll::Ready(Ok(total))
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
            std::task::ready!(st.disk_delay(cx));
            let data: Vec<u8> = bufs.iter().flat_map(|b| b.iter().copied()).collect();
            let file = st.file(h)?.clone();
            let now = st.now;
            Poll::Ready(st.fs.write_at(&file, offset, &data, now))
        })
    }

    fn sync(&self, cx: &mut OpCx<'_>, h: SimHandle, _: bool) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            std::task::ready!(st.disk_delay(cx));
            let file = st.file(h)?.clone();
            st.fs.sync(&file);
            Poll::Ready(Ok(()))
        })
    }

    fn stat(&self, cx: &mut OpCx<'_>, h: SimHandle) -> Poll<io::Result<FileAttr>> {
        self.with_state(|st| {
            std::task::ready!(st.disk_delay(cx));
            let file = st.file(h)?;
            Poll::Ready(Ok(st.fs.stat_ino(file.ino())))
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
            std::task::ready!(st.disk_delay(cx));
            let base = st.dir_path(dir)?;
            Poll::Ready(st.fs.path_stat(&base, path, follow_symlink))
        })
    }

    fn truncate(&self, cx: &mut OpCx<'_>, h: SimHandle, size: u64) -> Poll<io::Result<()>> {
        self.with_state(|st| {
            std::task::ready!(st.disk_delay(cx));
            let file = st.file(h)?.clone();
            let now = st.now;
            Poll::Ready(st.fs.truncate(&file, size, now))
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
            std::task::ready!(st.disk_delay(cx));
            let base = st.dir_path(dir)?;
            let now = st.now;
            Poll::Ready(st.fs.mkdir(&base, path, mode, now))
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
            std::task::ready!(st.disk_delay(cx));
            let old_base = st.dir_path(old_dir)?;
            let new_base = st.dir_path(new_dir)?;
            Poll::Ready(st.fs.rename(&old_base, old_path, &new_base, new_path))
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
            std::task::ready!(st.disk_delay(cx));
            let base = st.dir_path(dir)?;
            Poll::Ready(st.fs.unlink(&base, path, is_dir))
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
            std::task::ready!(st.disk_delay(cx));
            let src_base = st.dir_path(src_dir)?;
            let dst_base = st.dir_path(dst_dir)?;
            Poll::Ready(st.fs.hard_link(&src_base, src, &dst_base, dst))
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
            std::task::ready!(st.disk_delay(cx));
            let base = st.dir_path(dir)?;
            let now = st.now;
            Poll::Ready(st.fs.symlink(target, &base, link, now))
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
        self.with_state(|st| st.socket_mut(h)?.setsockopt(level, name, value))
    }

    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.with_state(|st| st.net.resolve(host, port))
    }

    fn set_permissions(&self, dir: Option<SimHandle>, path: &CStr, mode: u32) -> io::Result<()> {
        self.with_state(|st| {
            let base = st.dir_path(dir)?;
            st.fs.set_permissions(&base, path, mode)
        })
    }

    fn set_file_permissions(&self, h: SimHandle, mode: u32) -> io::Result<()> {
        self.with_state(|st| {
            let ino = st.file(h)?.ino();
            st.fs.set_mode(ino, mode);
            Ok(())
        })
    }
}

impl std::fmt::Debug for World {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("World").finish_non_exhaustive()
    }
}
