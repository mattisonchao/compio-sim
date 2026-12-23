//! [`RuntimePicker::pick_ready`]'s choice, among the runtimes with tasks
//! queued that the run loop keeps in a set once it has many: it is given how
//! many there are, the n-th of them in run-loop order, and the first after an
//! index, instead of a list of them.

use compio::runtime::Runtime;

use super::{RuntimePicker, Scheduling};
use crate::Stream;
use crate::context::{self, Active};

impl RuntimePicker {
    /// Of `n` runtimes with tasks queued, `nth` giving the index in
    /// `runtimes` of the n-th in run-loop order and `after` the first after
    /// an index, picks the one to tick as [`pick_ready`](Self::pick_ready)
    /// does from the list of them: the same draws, the same turns. `None`
    /// for none.
    pub(crate) fn pick_among(
        &mut self,
        n: usize,
        nth: impl Fn(usize) -> usize,
        after: impl Fn(usize) -> Option<usize>,
        runtimes: &[(Active, Runtime)],
    ) -> Option<usize> {
        let index = match n {
            0 => return None,
            1 => nth(0),
            n => match self.scheduling {
                Scheduling::Random => {
                    nth(context::with(|shared| shared.below(Stream::Sched, n as u64)) as usize)
                }
                Scheduling::Fifo => after(self.last).unwrap_or_else(|| nth(0)),
                Scheduling::Pct { .. } => {
                    let ready: Vec<usize> = (0..n).map(&nth).collect();
                    let keys: Vec<_> = ready.iter().map(|&i| runtimes[i].0).collect();
                    let pct = self.pct.as_mut().expect("made for Pct");
                    let key = pct.pick(&keys);
                    ready[keys.iter().position(|k| *k == key).expect("picked")]
                }
            },
        };
        self.last = index;
        Some(index)
    }
}
