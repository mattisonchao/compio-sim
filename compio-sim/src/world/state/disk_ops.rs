//! Disk ops of the world: their controls, latency and trace, and the disk's power.

use std::io::{self};
use std::path::PathBuf;
use std::task::Poll;
use std::time::Duration;

use compio::driver::op::Stat;
use compio::driver::sim::{OpCx, SimDirEntry, SimHandle};

use super::{Event, Host, Object, State, errno};
use crate::Stream;
use crate::world::disk::{Admit, Disk, DiskOp, Gate};
use crate::world::fs;
use crate::world::fs::Fs;

impl State {
    /// A disk op was cancelled before it completed. A write may still land,
    /// as the kernel may already have taken it: for sure when
    /// `land_cancelled_at` chose it, else with the disk's probability. A
    /// write still in flight when a crash cut the power never lands. The op
    /// ends here: a `crash_at` after it loses power now, landed or not.
    pub(in crate::world) fn cancel_disk_op(&mut self, gate: Gate) {
        if gate.lost {
            return;
        }
        if self.disk_mut().crashed {
            self.disk_mut().finish(gate.entry, Err(libc::EIO));
            return;
        }
        let p = self.disk_mut().faults.cancelled_write_lands;
        let result = match gate.landing {
            Some(landing) if gate.land || self.chance(Stream::Disk, p) => self
                .write_file(&landing.file, landing.offset, &landing.data)
                .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO)),
            _ => Err(libc::ECANCELED),
        };
        self.disk_mut().finish(gate.entry, result);
        if gate.crash_after {
            self.crash();
        }
    }

    /// Write `data` to `file` at `offset`, as a write op that runs, or one
    /// that lands although cancelled: one that would grow the files past
    /// the disk's capacity fails with `ENOSPC`, without effect.
    pub(in crate::world) fn write_file(
        &mut self,
        file: &fs::OpenFile,
        offset: u64,
        data: &[u8],
    ) -> io::Result<usize> {
        if let Some(capacity) = self.disk_mut().capacity {
            let growth = self.fs().growth(file, offset, data.len());
            if growth > 0 && self.fs().used() + growth > capacity {
                return Err(errno(libc::ENOSPC));
            }
        }
        let now = self.file_time();
        self.fs().write_at(file, offset, data, now)
    }

    /// The extra latency of a disk op, when the disk is slow.
    pub(in crate::world) fn slow_disk(&mut self) -> Duration {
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

    /// The time a file change takes, as Linux stamps it from the machine's
    /// wall clock: the simulation's wall-clock start
    /// ([`Builder::wall_clock`](crate::Builder::wall_clock)), the virtual time
    /// since, and the skew of the machine whose disk it is. Comparing a
    /// file's times with `SystemTime::now()` then gives its age.
    pub(crate) fn file_time(&self) -> Duration {
        self.file_time_on(self.host)
    }

    /// [`file_time`](Self::file_time) on the disk of `host`: the skew is the
    /// disk's machine's, whoever calls (an op that lands after its latency,
    /// or the test driver through `Disk::from_machine`); the root host has
    /// none.
    pub(crate) fn file_time_on(&self, host: Host) -> Duration {
        let wall = self.shared.wall_epoch() + self.now;
        let skew = match host.0 {
            0 => 0,
            n => self
                .shared
                .clock_skews
                .borrow()
                .get(&crate::machine::Machine(n - 1))
                .copied()
                .unwrap_or(0),
        };
        if skew >= 0 {
            wall + Duration::from_nanos(skew.unsigned_abs())
        } else {
            wall.saturating_sub(Duration::from_nanos(skew.unsigned_abs()))
        }
    }

    /// The disk of the machine ops run on, made on first use with the
    /// standard directories stamped at that time.
    pub(crate) fn disk_mut(&mut self) -> &mut Disk {
        if !self.disks.contains_key(&self.host) {
            let now = self.file_time();
            self.disks.insert(self.host, Disk::new(now));
        }
        self.disks.get_mut(&self.host).expect("made above")
    }

    /// The file mode creation mask of the calling process.
    pub(crate) fn umask(&self) -> u32 {
        self.umasks
            .get(&self.process)
            .copied()
            .unwrap_or(fs::DEFAULT_UMASK)
    }

    pub(crate) fn fs(&mut self) -> &mut Fs {
        let now = self.file_time();
        let umask = self.umask();
        let fs = &mut self.disk_mut().fs;
        fs.set_now(now);
        fs.set_umask(umask);
        fs
    }

    /// Lose power on the disk: unsynced state is lost or torn, from the seed.
    pub(crate) fn power_loss(&mut self) {
        let shared = self.shared.clone();
        self.fs().power_loss(|| shared.draw(Stream::Disk));
    }

    /// A power loss from `crash_at`: the disk fails every op until restart.
    pub(in crate::world) fn crash(&mut self) {
        self.power_loss();
        self.disk_mut().crashed = true;
    }

    /// Bring the disk back after a crash, or onto a new image: every open
    /// file of it is closed, releasing its locks, and it serves ops again.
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
            self.close_object(h, false);
        }
        // An op in flight was cut by the power loss, or targets a disk that
        // is gone: it fails, and never runs on the restarted disk.
        self.lose_in_flight();
        let now = self.file_time();
        let disk = self.disk_mut();
        disk.crashed = false;
        if let Some(image) = image {
            // An image keeps no times: what it holds is stamped at the boot.
            disk.fs.set_now(now);
            disk.fs.boot(image);
        }
    }

    /// The power of the disk was cut: every op in flight on it fails with
    /// `EIO`, traced so, when next polled, and a write of them that is
    /// cancelled never lands.
    pub(in crate::world) fn lose_in_flight(&mut self) {
        let disk = self.disk_mut();
        let mut lost: Vec<usize> = Vec::new();
        for gate in disk.gates.values_mut().filter(|g| !g.lost) {
            gate.lost = true;
            lost.push(gate.entry);
        }
        for entry in lost {
            disk.finish(entry, Err(libc::EIO));
        }
    }

    /// Run a disk op: count it, apply the disk's controls and latency, run
    /// `f` once the latency is over, and trace the result. `f` may return
    /// `Pending` (after storing the waker) to wait without being counted
    /// again.
    pub(in crate::world) fn disk_op<T>(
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
            Some(gate) if gate.lost => {
                self.disk_mut().gates.remove(&id);
                return Poll::Ready(Err(errno(libc::EIO)));
            }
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
                    Admit::Fail {
                        errno: e,
                        crash_after,
                    } => {
                        self.disk_mut().finish(entry, Err(e));
                        if crash_after {
                            self.crash();
                        }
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
                                lost: false,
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
    pub(in crate::world) fn disk_op_now<T: OpSize>(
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
            Admit::Fail {
                errno: e,
                crash_after,
            } => (Err(errno(e)), crash_after),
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
}

/// What an op names, for the disk's controls and trace.
pub(in crate::world) struct OpDesc {
    pub(in crate::world) kind: DiskOp,
    pub(in crate::world) paths: Vec<PathBuf>,
    pub(in crate::world) offset: Option<u64>,
    pub(in crate::world) len: Option<usize>,
    pub(in crate::world) advice: Option<i32>,
}

impl OpDesc {
    pub(in crate::world) fn new(kind: DiskOp, path: PathBuf) -> Self {
        Self {
            kind,
            paths: vec![path],
            offset: None,
            len: None,
            advice: None,
        }
    }

    pub(in crate::world) fn and(mut self, path: PathBuf) -> Self {
        self.paths.push(path);
        self
    }

    pub(in crate::world) fn range(mut self, offset: u64, len: usize) -> Self {
        self.offset = Some(offset);
        self.len = Some(len);
        self
    }
}

/// The byte count an op result shows in the trace.
pub(in crate::world) trait OpSize {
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
