//! The world handle and the driver operations it answers.

use std::cell::{Cell, RefCell};
use std::io::{self};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use compio::driver::sim::{OpCx, OpId, SimHandle, SimWorld};
use socket2::SockAddr;

use super::disk::DiskOp;
use super::fs::OpenFile;
use super::state::OpDesc;
use super::{Config, Event, Object, State, errno, net};
use crate::context::Shared;

mod driver;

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
        self.with_state(|st| st.owners.find(&h).is_some_and(|o| o.process == st.process))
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
            let next = self.first_event_at();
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
                    .then(|| state.events.first_key_value().map(|(&(at, _), _)| at))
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
                Ok(file) => Some(file.clone()),
                // Linux takes the advice on a socket too, and does nothing.
                Err(_) if st.socket(h).is_ok() => None,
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
            let Some(file) = file else {
                return 0;
            };
            let mut desc = OpDesc::new(DiskOp::Advise, file.path().to_path_buf())
                .range(offset as u64, len as usize);
            desc.advice = Some(advice);
            match st.disk_op_now(desc, |_| Ok(())) {
                Ok(()) => 0,
                Err(e) => e.raw_os_error().unwrap_or(libc::EIO),
            }
        })
    }

    /// What `fcntl(F_GETFL)` reports for `h`, whose placeholder fd has status
    /// flags `placeholder`: a socket is read-write, with the blocking mode
    /// its placeholder carries; a file as it was opened. `None` for a handle
    /// that is neither.
    pub(crate) fn status_flags(&self, h: SimHandle, placeholder: i32) -> Option<i32> {
        self.with_state(|st| {
            if st.socket(h).is_ok() {
                return Some((placeholder & !libc::O_ACCMODE) | libc::O_RDWR);
            }
            st.file(h).ok().map(OpenFile::status_flags)
        })
    }

    /// `fcntl(F_SETFL, flags)` on `h`: for a file, the status flags change on
    /// the open file itself, which every fd of it shares and later ops see.
    /// `None` for a handle that isn't a file, whose placeholder carries them.
    pub(crate) fn set_status_flags(&self, h: SimHandle, flags: i32) -> Option<i32> {
        self.with_state(|st| match st.objects.find_mut(&h) {
            Some(Object::File(file)) => {
                file.set_status_flags(flags);
                Some(0)
            }
            _ => None,
        })
    }

    /// Whether an op was cancelled since the last call. A cancelled op keeps
    /// its resources, such as a clone of its socket's fd, until its driver
    /// next polls; the run loop then polls at once, as compio's own
    /// `block_on` does after each tick, so a dropped listener's fd closes
    /// before another task runs.
    /// Whether an op was cancelled since [`take_cancelled`](Self::take_cancelled)
    /// last looked.
    pub(crate) fn cancelled_pending(&self) -> bool {
        self.cancelled.get()
    }

    pub(crate) fn take_cancelled(&self) -> bool {
        self.cancelled.replace(false)
    }

    /// Whether a world event is due, which any driver's poll runs: then a
    /// poll of any runtime does something, whether its driver and timers
    /// have work or not.
    pub(crate) fn event_due(&self) -> bool {
        self.first_event_at()
            .is_some_and(|at| at <= self.shared.clock.elapsed())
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
                .first_key_value()
                .map(|(&(at, _), _)| at.saturating_sub(st.now))
        })
    }

    /// When the first event in the queue is due, if any.
    fn first_event_at(&self) -> Option<Duration> {
        let st = self.state.borrow();
        st.events.first_key_value().map(|(&(at, _), _)| at)
    }

    /// A driver's poll: move the clock to the first event, or to the end of
    /// `timeout` if that comes first, and run the events then due.
    fn poll_events(&self, timeout: Option<Duration>) {
        // The driver passes zero exactly when it has work of its own.
        self.driver_busy.set(timeout == Some(Duration::ZERO));
        let now = self.shared.clock.elapsed();
        let next = self.first_event_at();
        let target = match (timeout.map(|t| now.saturating_add(t)), next) {
            (Some(t), Some(n)) => t.min(n),
            (Some(t), None) => t,
            (None, Some(n)) => n,
            (None, None) => now,
        };
        if target > now {
            self.shared.advance(target - now);
        }
        // Moving the clock schedules nothing, so `next` is still the first
        // event. Every driver polls the world at each idle step, and mostly
        // nothing is due: then there is nothing to deliver.
        let until = target.max(now);
        if next.is_some_and(|at| at <= until) {
            self.deliver(until);
        }
    }

    /// Run every event due at or before `until`, in order.
    pub(super) fn deliver(&self, until: Duration) {
        loop {
            let event = {
                let mut st = self.state.borrow_mut();
                st.events
                    .first_entry()
                    .filter(|due| due.key().0 <= until)
                    .map(|due| due.remove())
            };
            let Some(event) = event else { break };
            match event {
                Event::Wake(waker) => waker.wake(),
                Event::Net(flight) => self.with_state(|st| net::deliver(st, flight)),
                Event::ConnectTimeout(socket) => {
                    self.with_state(|st| net::connect_timed_out(st, socket));
                }
                Event::KeepAlive(socket) => self.with_state(|st| net::keepalive_due(st, socket)),
            }
        }
    }
}

impl std::fmt::Debug for World {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("World").finish_non_exhaustive()
    }
}
