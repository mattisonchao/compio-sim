//! The events of a trace, stored compactly: a long run records millions,
//! so each common one takes 16 bytes instead of an [`Event`]'s 48. The
//! events are built back when read.

use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use crate::process::Process;

use super::{Event, Stream};

// What a record holds.
const ADVANCE: u8 = 0;
const RANDOM: u8 = 1;
const ENTROPY: u8 = 2;
const WAKE: u8 = 3;
const POLL: u8 = 4;
// Any other event, or one whose fields do not fit: kept whole, at the index
// `small` of the side table.
const OTHER: u8 = 5;

/// One event, by its kind and two fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Record {
    value: u64,
    small: u32,
    tag: u8,
}

/// The events of a trace, in order.
#[derive(Clone, Default)]
pub(super) struct Events {
    records: Vec<Record>,
    // The events kept whole, which records of kind `OTHER` point into.
    others: Vec<Event>,
    // The events built back, for `Trace::events`; emptied by every change.
    built: OnceLock<Vec<Event>>,
}

impl Events {
    #[inline]
    pub(super) fn push(&mut self, event: &Event) {
        let record = self.record(event);
        self.records.push(record);
        if self.built.get().is_some() {
            self.built = OnceLock::new();
        }
    }

    #[inline]
    fn record(&mut self, event: &Event) -> Record {
        let compact = match *event {
            Event::Advance { to } => u64::try_from(to.as_nanos())
                .ok()
                .map(|nanos| (ADVANCE, 0, nanos)),
            Event::Random { stream, value } => Some((RANDOM, stream.index() as u32, value)),
            Event::Entropy { len } => Some((ENTROPY, 0, len)),
            Event::Wake {
                process,
                core,
                task,
            } => runtime_code(process, core).map(|code| (WAKE, code, task)),
            Event::Poll {
                process,
                core,
                task,
            } => runtime_code(process, core).map(|code| (POLL, code, task)),
            _ => None,
        };
        let (tag, small, value) = compact.unwrap_or_else(|| {
            let index = u32::try_from(self.others.len()).expect("fewer than 2^32 rare events");
            self.others.push(*event);
            (OTHER, index, 0)
        });
        Record { value, small, tag }
    }

    fn event(&self, record: Record) -> Event {
        match record.tag {
            ADVANCE => Event::Advance {
                to: Duration::from_nanos(record.value),
            },
            RANDOM => Event::Random {
                stream: Stream::ALL[record.small as usize],
                value: record.value,
            },
            ENTROPY => Event::Entropy { len: record.value },
            WAKE | POLL => {
                let (process, core) = runtime_of(record.small);
                let task = record.value;
                if record.tag == WAKE {
                    Event::Wake {
                        process,
                        core,
                        task,
                    }
                } else {
                    Event::Poll {
                        process,
                        core,
                        task,
                    }
                }
            }
            _ => self.others[record.small as usize],
        }
    }

    pub(super) fn len(&self) -> usize {
        self.records.len()
    }

    pub(super) fn get(&self, index: usize) -> Option<Event> {
        self.records.get(index).map(|r| self.event(*r))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = Event> + '_ {
        self.records.iter().map(|r| self.event(*r))
    }

    /// Every event, built when first asked for after a change.
    pub(super) fn as_slice(&self) -> &[Event] {
        self.built.get_or_init(|| self.iter().collect())
    }

    /// Drop the `n` oldest events, and the rare ones only they pointed to.
    pub(super) fn drop_oldest(&mut self, n: usize) {
        self.records.drain(..n);
        if !self.others.is_empty() {
            let old = std::mem::take(&mut self.others);
            for record in &mut self.records {
                if record.tag == OTHER {
                    let event = old[record.small as usize];
                    record.small = self.others.len() as u32;
                    self.others.push(event);
                }
            }
        }
        self.built = OnceLock::new();
    }
}

impl PartialEq for Events {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .records
                .iter()
                .zip(&other.records)
                .all(|(a, b)| match (a.tag, b.tag) {
                    (OTHER, OTHER) => self.event(*a) == other.event(*b),
                    _ => a == b,
                })
    }
}

impl Eq for Events {}

impl fmt::Debug for Events {
    /// As a `Vec<Event>` shows.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// `process` and `core` in 32 bits: the process's number plus one (zero
/// for none) above 8 bits of core, if they fit.
fn runtime_code(process: Option<Process>, core: usize) -> Option<u32> {
    let process = process.map_or(Some(0), |p| p.id().checked_add(1))?;
    let core = u32::try_from(core).ok().filter(|c| *c < 1 << 8)?;
    (process < 1 << 24).then_some(process << 8 | core)
}

fn runtime_of(code: u32) -> (Option<Process>, usize) {
    let process = (code >> 8).checked_sub(1).map(Process);
    (process, (code & 0xff) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_16_bytes() {
        assert_eq!(size_of::<Record>(), 16);
    }

    /// Events of every kind, with fields at the edges of what a record
    /// holds and past them.
    fn edge_events() -> Vec<Event> {
        let site = Event::BuggifySite {
            name: Some("f"),
            file: "a.rs",
            line: 1,
            column: 2,
            enabled: true,
        };
        let mut events = vec![
            Event::Advance { to: Duration::ZERO },
            Event::Advance {
                to: Duration::from_nanos(u64::MAX),
            },
            Event::Advance { to: Duration::MAX },
            Event::Entropy { len: u64::MAX },
            site,
            Event::CoreStop {
                process: Process(3),
                core: 1,
            },
        ];
        for stream in Stream::ALL {
            events.push(Event::Random {
                stream,
                value: u64::MAX,
            });
        }
        for (process, core) in [
            (None, 0),
            (None, 255),
            (None, 256),
            (Some(Process(0)), 7),
            (Some(Process((1 << 24) - 2)), 255),
            (Some(Process((1 << 24) - 1)), 0),
            (Some(Process(u32::MAX)), usize::MAX),
        ] {
            let task = u64::MAX;
            events.push(Event::Wake {
                process,
                core,
                task,
            });
            events.push(Event::Poll {
                process,
                core,
                task,
            });
        }
        events
    }

    #[test]
    fn every_event_reads_back_as_recorded() {
        let mut store = Events::default();
        let events = edge_events();
        for event in &events {
            store.push(event);
        }
        assert_eq!(store.as_slice(), &events[..]);
        assert!(store.iter().eq(events.iter().copied()));
        assert_eq!(format!("{store:?}"), format!("{events:?}"));
        store.push(&Event::Entropy { len: 1 });
        assert_eq!(
            store.as_slice().len(),
            events.len() + 1,
            "a push empties what was built"
        );
    }

    #[test]
    fn dropping_the_oldest_keeps_the_rare_events_of_the_rest() {
        let events = edge_events();
        let mut store = Events::default();
        for event in events.iter().chain(&events) {
            store.push(event);
        }
        store.drop_oldest(events.len() + 3);
        assert_eq!(store.as_slice(), &events[3..]);
        let mut other = Events::default();
        for event in &events[3..] {
            other.push(event);
        }
        assert!(
            store == other,
            "equal events, whatever the side table holds"
        );
    }
}
