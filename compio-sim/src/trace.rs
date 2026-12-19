use std::{fmt, time::Duration};

/// One nondeterministic choice the simulation made.
///
/// Two runs of the same seed must produce the same events in the same order;
/// the first place they differ is where determinism was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Event {
    /// Nothing could run, so virtual time jumped to the next timer.
    ///
    /// `to` is the virtual time elapsed since the simulation started.
    Advance {
        /// The new virtual time.
        to: Duration,
    },
    /// A random value was drawn with [`rand`](crate::rand).
    Random {
        /// The raw 64-bit draw.
        value: u64,
    },
    /// Code asked the operating system for random bytes (`getrandom`,
    /// `getentropy`), for example to seed a hash map or a TLS library, and got
    /// them from the simulation's entropy stream instead.
    Entropy {
        /// How many bytes were handed out.
        len: u64,
    },
    /// A `buggify!` site was reached for the first time, and was enabled or
    /// not for this seed.
    BuggifySite {
        /// The file of the site.
        file: &'static str,
        /// Its line.
        line: u32,
        /// Its column.
        column: u32,
        /// Whether it may fire in this run.
        enabled: bool,
    },
    /// An enabled `buggify!` site was reached, and fired or not.
    Buggify {
        /// The file of the site.
        file: &'static str,
        /// Its line.
        line: u32,
        /// Its column.
        column: u32,
        /// Whether it fired.
        fired: bool,
    },
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Advance { to } => write!(f, "advance time to {to:?}"),
            Self::Random { value } => write!(f, "draw random value {value:#018x}"),
            Self::Entropy { len } => write!(f, "hand out {len} bytes of entropy"),
            Self::BuggifySite {
                file,
                line,
                column,
                enabled,
            } => {
                let state = if *enabled { "enabled" } else { "disabled" };
                write!(f, "buggify site {file}:{line}:{column} {state}")
            }
            Self::Buggify {
                file,
                line,
                column,
                fired,
            } => {
                let state = if *fired { "fired" } else { "did not fire" };
                write!(f, "buggify at {file}:{line}:{column} {state}")
            }
        }
    }
}

/// The events of a simulation, in order.
///
/// Compare two traces with [`Trace::first_divergence`], or keep only the
/// [`Trace::hash`] of a run to compare against later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    events: Vec<Event>,
    hash: u64,
}

impl Trace {
    pub(crate) fn push(&mut self, event: Event) {
        let (tag, value) = match event {
            Event::Advance { to } => (1, u64::try_from(to.as_nanos()).unwrap_or(u64::MAX)),
            Event::Random { value } => (2, value),
            Event::Entropy { len } => (3, len),
            Event::BuggifySite {
                file,
                line,
                column,
                enabled,
            } => (4, site_hash(file, line, column) ^ u64::from(enabled)),
            Event::Buggify {
                file,
                line,
                column,
                fired,
            } => (5, site_hash(file, line, column) ^ u64::from(fired)),
        };
        self.hash = mix(mix(self.hash ^ tag) ^ value);
        self.events.push(event);
    }

    /// The recorded events, oldest first.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The number of recorded events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether no event was recorded.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// A hash of every event in order: the value two runs of one seed must
    /// agree on.
    ///
    /// It is stable across platforms and releases of the same compio-sim
    /// minor version, so it can be stored and compared later.
    pub fn hash(&self) -> u64 {
        self.hash
    }

    /// Finds the first event where `self` and `other` differ.
    ///
    /// Returns `None` if the traces are equal.
    pub fn first_divergence(&self, other: &Trace) -> Option<Divergence> {
        let len = self.events.len().max(other.events.len());
        (0..len).find_map(|step| {
            let left = self.events.get(step).copied();
            let right = other.events.get(step).copied();
            (left != right).then_some(Divergence { step, left, right })
        })
    }
}

/// Where two [`Trace`]s first differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divergence {
    /// The index of the first differing event.
    pub step: usize,
    /// The event of the first trace at `step`, or `None` if it ended there.
    pub left: Option<Event>,
    /// The event of the second trace at `step`, or `None` if it ended there.
    pub right: Option<Event>,
}

impl fmt::Display for Divergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |event: &Option<Event>| match event {
            Some(event) => event.to_string(),
            None => "end of trace".to_owned(),
        };
        write!(
            f,
            "at step {}: first run: {}; second run: {}",
            self.step,
            show(&self.left),
            show(&self.right)
        )
    }
}

/// A hash of a source location, the same on every platform.
fn site_hash(file: &str, line: u32, column: u32) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in file.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    mix(h ^ (u64::from(line) << 32 | u64::from(column))) << 1
}

/// A 64-bit finalizer that spreads every input bit over the output.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    z = (z ^ (z >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    z ^ (z >> 33)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(events: &[Event]) -> Trace {
        let mut trace = Trace::default();
        for event in events {
            trace.push(*event);
        }
        trace
    }

    #[test]
    fn hash_depends_on_order_and_kind() {
        let a = Event::Random { value: 1 };
        let b = Event::Random { value: 2 };
        let t = Event::Advance {
            to: Duration::from_nanos(1),
        };
        assert_eq!(trace(&[a, b]).hash(), trace(&[a, b]).hash());
        assert_ne!(trace(&[a, b]).hash(), trace(&[b, a]).hash());
        assert_ne!(trace(&[a]).hash(), trace(&[t]).hash());
        assert_ne!(trace(&[]).hash(), trace(&[a]).hash());
    }

    #[test]
    fn divergence_finds_first_difference() {
        let a = Event::Random { value: 1 };
        let b = Event::Random { value: 2 };
        assert_eq!(trace(&[a, b]).first_divergence(&trace(&[a, b])), None);
        assert_eq!(
            trace(&[a, a]).first_divergence(&trace(&[a, b])),
            Some(Divergence {
                step: 1,
                left: Some(a),
                right: Some(b)
            })
        );
        assert_eq!(
            trace(&[a]).first_divergence(&trace(&[a, b])),
            Some(Divergence {
                step: 1,
                left: None,
                right: Some(b)
            })
        );
    }
}
