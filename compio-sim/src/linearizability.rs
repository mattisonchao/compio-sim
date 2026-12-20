//! Records the operations clients run against a system and checks that they
//! are linearizable.
//!
//! A [`History`] records each operation when a client invokes it and when it
//! completes. An operation that never completes (its client crashed, or gave
//! up on a timeout) stays open: it may have taken effect at any point after
//! it was invoked, or not at all. [`check`] then searches for an order of the
//! operations that respects real time (an operation that completed before
//! another was invoked comes first) and that a sequential [`Model`] accepts.
//!
//! [`check_kv`] does this for key-value histories, one key at a time, with
//! the [`Register`] model.
//!
//! ```
//! use compio_sim::linearizability::{History, KvOp, KvRet, check_kv};
//!
//! let history = History::new();
//! let write = history.invoke(1, KvOp::Write("x", 1));
//! let read = history.invoke(2, KvOp::Read("x"));
//! // The read overlaps the write, so it may see either value.
//! read.complete(KvRet::Read(Some(1)));
//! write.complete(KvRet::Write);
//! assert!(check_kv(&history).is_ok());
//!
//! // A read after the write completed must see it.
//! history.invoke(3, KvOp::Read("x")).complete(KvRet::Read(None));
//! assert!(check_kv(&history).is_err());
//! ```
//!
//! The search is the one of Wing and Gong, with the states already explored
//! remembered (as Lowe proposed), so it stays fast on the histories of a
//! simulated run: a few thousand operations, a handful concurrent at a time.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Debug};
use std::hash::Hash;
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Duration;

use crate::context;

/// A sequential specification: the state of the object being checked.
///
/// `step` applies one operation to the state, returning every state it may
/// lead to when it returns `ret`. An empty result means the operation cannot
/// return `ret` from this state. For an open operation `ret` is `None`: any
/// result goes, and the operation may or may not have taken effect.
pub trait Model: Clone + Eq + Hash {
    /// An operation a client invokes.
    type Op: Debug;
    /// What an operation returns.
    type Ret: Debug;

    /// The states the model may be in after `op` returned `ret`.
    fn step(&self, op: &Self::Op, ret: Option<&Self::Ret>) -> Vec<Self>;
}

/// One recorded operation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry<O, R> {
    /// The client that invoked it, as the caller numbered it.
    pub client: u64,
    /// The operation.
    pub op: O,
    /// What it returned, or `None` while it is open.
    pub ret: Option<R>,
    /// Virtual time it was invoked.
    pub invoked: Duration,
    /// Virtual time it completed, or `None` while it is open.
    pub completed: Option<Duration>,
    // The order of the invocation and completion among every event of the
    // history; time alone cannot order events at the same instant.
    invoke_seq: u64,
    complete_seq: Option<u64>,
}

struct Inner<O, R> {
    next_seq: u64,
    entries: Vec<Option<Entry<O, R>>>,
}

/// The operations clients ran, with when each was invoked and completed.
///
/// Cloning gives another handle to the same history, so that every client
/// task can record into it.
pub struct History<O, R> {
    inner: Rc<RefCell<Inner<O, R>>>,
}

impl<O, R> Clone for History<O, R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<O, R> Default for History<O, R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<O: Debug, R: Debug> Debug for History<O, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.inner.borrow().entries.iter().flatten())
            .finish()
    }
}

fn now() -> Duration {
    context::try_with(|shared| shared.clock.elapsed()).unwrap_or_default()
}

impl<O, R> History<O, R> {
    /// An empty history.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                next_seq: 0,
                entries: Vec::new(),
            })),
        }
    }

    /// Records that `client` invoked `op` now. Complete it through the
    /// returned [`Pending`]; dropping that leaves the operation open.
    pub fn invoke(&self, client: u64, op: O) -> Pending<O, R> {
        let mut inner = self.inner.borrow_mut();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.entries.push(Some(Entry {
            client,
            op,
            ret: None,
            invoked: now(),
            completed: None,
            invoke_seq: seq,
            complete_seq: None,
        }));
        Pending {
            history: self.clone(),
            index: inner.entries.len() - 1,
        }
    }

    /// The number of operations recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.borrow().entries.iter().flatten().count()
    }

    /// Whether no operation was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<O: Clone, R: Clone> History<O, R> {
    /// The recorded operations, in the order they were invoked.
    #[must_use]
    pub fn entries(&self) -> Vec<Entry<O, R>> {
        self.inner
            .borrow()
            .entries
            .iter()
            .flatten()
            .cloned()
            .collect()
    }
}

/// An operation that was invoked and has not completed yet.
///
/// Dropping it leaves the operation open, which is right when its outcome is
/// unknown. Call [`fail`](Self::fail) when it surely had no effect.
#[must_use = "dropping it leaves the operation open"]
pub struct Pending<O, R> {
    history: History<O, R>,
    index: usize,
}

impl<O, R> Pending<O, R> {
    /// Records that the operation returned `ret` now.
    ///
    /// # Panics
    ///
    /// Only on a bug in compio-sim: the entry of a pending operation stays
    /// until it completes or fails, and both take the `Pending` by value.
    pub fn complete(self, ret: R) {
        let mut inner = self.history.inner.borrow_mut();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let entry = inner.entries[self.index]
            .as_mut()
            .expect("an operation completes once");
        entry.ret = Some(ret);
        entry.completed = Some(now());
        entry.complete_seq = Some(seq);
    }

    /// Removes the operation: it failed in a way that shows it had no effect,
    /// such as a refused connection.
    pub fn fail(self) {
        self.history.inner.borrow_mut().entries[self.index] = None;
    }
}

/// The operations of a history that no order explains.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("history is not linearizable{}:\n{}", key.as_ref().map(|k| format!(" for key {k}")).unwrap_or_default(), ops.join("\n"))]
#[non_exhaustive]
#[must_use]
pub struct Violation {
    /// The key whose operations failed the check, for [`check_kv`].
    pub key: Option<String>,
    /// The operations that were checked, one per line, in invocation order.
    pub ops: Vec<String>,
}

/// Checks that `history` is linearizable with respect to `model`, starting
/// from the state `initial`.
///
/// # Errors
///
/// Returns a [`Violation`] listing the operations when no order of them is
/// both consistent with real time and accepted by the model.
pub fn check<M>(initial: M, history: &[Entry<M::Op, M::Ret>]) -> Result<(), Violation>
where
    M: Model,
{
    let refs: Vec<_> = history.iter().collect();
    if search(initial, &refs) {
        Ok(())
    } else {
        Err(Violation {
            key: None,
            ops: describe(&refs),
        })
    }
}

fn describe<O: Debug, R: Debug>(entries: &[&Entry<O, R>]) -> Vec<String> {
    entries
        .iter()
        .map(|e| {
            let end = match (&e.ret, e.completed) {
                (Some(ret), Some(at)) => format!("{ret:?} at {at:?}"),
                _ => "open".to_owned(),
            };
            format!(
                "  client {} invoked {:?} at {:?} -> {end}",
                e.client, e.op, e.invoked
            )
        })
        .collect()
}

/// A node of the list of call and return events the search walks.
#[derive(Clone, Copy)]
struct Node {
    prev: usize,
    next: usize,
    op: usize,
    call: bool,
}

/// A set of operation indexes.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Self {
        Self(vec![0; n.div_ceil(64)])
    }

    fn set(&mut self, i: usize, on: bool) {
        let (word, bit) = (i / 64, 1u64 << (i % 64));
        if on {
            self.0[word] |= bit;
        } else {
            self.0[word] &= !bit;
        }
    }
}

/// A step of the search: `op` was linearized from `prev`, taking the
/// `alt`-th of the states the model allowed.
struct Frame<M> {
    op: usize,
    prev: M,
    alt: usize,
}

fn search<M: Model>(initial: M, ops: &[&Entry<M::Op, M::Ret>]) -> bool {
    const HEAD: usize = 0;
    let n = ops.len();
    // Every call and return, in real-time order. Open operations return
    // after everything else.
    let mut events: Vec<(u64, usize, bool)> = Vec::with_capacity(2 * n);
    for (i, e) in ops.iter().enumerate() {
        events.push((e.invoke_seq, i, true));
        events.push((e.complete_seq.unwrap_or(u64::MAX), i, false));
    }
    events.sort_by_key(|&(seq, op, call)| (seq, !call, op));
    // Node 0 is the head; event k is node k + 1.
    let mut nodes = vec![Node {
        prev: HEAD,
        next: HEAD,
        op: usize::MAX,
        call: false,
    }];
    let mut call_node = vec![0; n];
    let mut ret_node = vec![0; n];
    for (k, &(_, op, call)) in events.iter().enumerate() {
        let id = k + 1;
        nodes.push(Node {
            prev: k,
            next: if k + 1 == events.len() { HEAD } else { id + 1 },
            op,
            call,
        });
        if call {
            call_node[op] = id;
        } else {
            ret_node[op] = id;
        }
    }
    nodes[HEAD].next = if events.is_empty() { HEAD } else { 1 };
    nodes[HEAD].prev = events.len();

    let unlink = |nodes: &mut Vec<Node>, id: usize| {
        let Node { prev, next, .. } = nodes[id];
        nodes[prev].next = next;
        nodes[next].prev = prev;
    };
    // Reinserts a node removed by `unlink`; removals are undone in reverse.
    let relink = |nodes: &mut Vec<Node>, id: usize| {
        let Node { prev, next, .. } = nodes[id];
        nodes[prev].next = id;
        nodes[next].prev = id;
    };

    let mut state = initial;
    let mut done = Bits::new(n);
    let mut seen: HashSet<(Bits, M)> = HashSet::new();
    let mut stack: Vec<Frame<M>> = Vec::new();

    // Linearizes `op` next with the first allowed state from `alt` on that
    // leads somewhere new.
    let mut try_op = |state: &mut M,
                      done: &mut Bits,
                      stack: &mut Vec<Frame<M>>,
                      nodes: &mut Vec<Node>,
                      op: usize,
                      alt: usize|
     -> bool {
        let entry = ops[op];
        let next = state.step(&entry.op, entry.ret.as_ref());
        for (k, candidate) in next.into_iter().enumerate().skip(alt) {
            let mut bits = done.clone();
            bits.set(op, true);
            if seen.insert((bits.clone(), candidate.clone())) {
                let prev = std::mem::replace(state, candidate);
                stack.push(Frame { op, prev, alt: k });
                *done = bits;
                unlink(nodes, call_node[op]);
                unlink(nodes, ret_node[op]);
                return true;
            }
        }
        false
    };

    let mut cur = nodes[HEAD].next;
    while nodes[HEAD].next != HEAD {
        let node = nodes[cur];
        if node.call {
            if try_op(&mut state, &mut done, &mut stack, &mut nodes, node.op, 0) {
                cur = nodes[HEAD].next;
            } else {
                cur = node.next;
            }
        } else {
            // An operation returned before any order could place it:
            // undo the last choice and try the next one.
            let Some(frame) = stack.pop() else {
                return false;
            };
            state = frame.prev;
            done.set(frame.op, false);
            relink(&mut nodes, ret_node[frame.op]);
            relink(&mut nodes, call_node[frame.op]);
            if try_op(
                &mut state,
                &mut done,
                &mut stack,
                &mut nodes,
                frame.op,
                frame.alt + 1,
            ) {
                cur = nodes[HEAD].next;
            } else {
                cur = nodes[call_node[frame.op]].next;
            }
        }
    }
    true
}

/// An operation on a key-value store.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KvOp<K, V> {
    /// Read the value of a key.
    Read(K),
    /// Set the value of a key.
    Write(K, V),
    /// Set a key to the third value if it holds the second (`None`: absent).
    Cas(K, Option<V>, V),
}

impl<K, V> KvOp<K, V> {
    /// The key the operation names.
    pub fn key(&self) -> &K {
        match self {
            Self::Read(k) | Self::Write(k, _) | Self::Cas(k, _, _) => k,
        }
    }
}

/// What a [`KvOp`] returned.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KvRet<V> {
    /// A read saw this value (`None`: absent).
    Read(Option<V>),
    /// A write took effect.
    Write,
    /// Whether a compare-and-set took effect.
    Cas(bool),
}

/// The model of one key of a key-value store: its value, or `None` while
/// absent. `K` is the key type of the [`KvOp`]s it checks.
pub struct Register<K, V> {
    /// The value of the key.
    pub value: Option<V>,
    key: PhantomData<fn() -> K>,
}

impl<K, V> Register<K, V> {
    /// A register holding `value`.
    pub fn new(value: Option<V>) -> Self {
        Self {
            value,
            key: PhantomData,
        }
    }
}

impl<K, V> Default for Register<K, V> {
    fn default() -> Self {
        Self::new(None)
    }
}

impl<K, V: Clone> Clone for Register<K, V> {
    fn clone(&self) -> Self {
        Self::new(self.value.clone())
    }
}

impl<K, V: PartialEq> PartialEq for Register<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<K, V: Eq> Eq for Register<K, V> {}

impl<K, V: Hash> Hash for Register<K, V> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

impl<K, V: Debug> Debug for Register<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Register").field(&self.value).finish()
    }
}

impl<K: Debug, V: Clone + Eq + Hash + Debug> Model for Register<K, V> {
    type Op = KvOp<K, V>;
    type Ret = KvRet<V>;

    fn step(&self, op: &Self::Op, ret: Option<&Self::Ret>) -> Vec<Self> {
        let value = &self.value;
        let next = match (op, ret) {
            (KvOp::Read(_), None) => vec![value.clone()],
            (KvOp::Read(_), Some(KvRet::Read(seen))) if seen == value => vec![value.clone()],
            (KvOp::Write(_, v), None | Some(KvRet::Write)) => vec![Some(v.clone())],
            // An open compare-and-set that could succeed may or may not have.
            (KvOp::Cas(_, from, to), None) if from == value => {
                vec![Some(to.clone()), value.clone()]
            }
            (KvOp::Cas(_, from, to), Some(KvRet::Cas(true))) if from == value => {
                vec![Some(to.clone())]
            }
            (KvOp::Cas(_, from, _), None | Some(KvRet::Cas(false))) if from != value => {
                vec![value.clone()]
            }
            _ => Vec::new(),
        };
        next.into_iter().map(Self::new).collect()
    }
}

/// Checks a key-value history: each key on its own, as a [`Register`] that
/// starts absent.
///
/// An open write or compare-and-set whose value no completed operation saw
/// is left out: it may have taken effect last, unseen. Writing unique values
/// keeps the search fast even with many operations left open.
///
/// # Errors
///
/// Returns the [`Violation`] of the first key, in key order, whose
/// operations are not linearizable.
pub fn check_kv<K, V>(history: &History<KvOp<K, V>, KvRet<V>>) -> Result<(), Violation>
where
    K: Ord + Clone + Debug,
    V: Clone + Eq + Hash + Debug,
{
    let entries = history.entries();
    type KvEntry<K, V> = Entry<KvOp<K, V>, KvRet<V>>;
    // Values some completed operation saw, per key.
    let mut seen: BTreeMap<&K, Vec<&V>> = BTreeMap::new();
    for entry in &entries {
        let observed = match (&entry.op, &entry.ret) {
            (KvOp::Read(_), Some(KvRet::Read(Some(v)))) => Some(v),
            (KvOp::Cas(_, Some(from), _), Some(KvRet::Cas(true))) => Some(from),
            _ => None,
        };
        if let Some(v) = observed {
            seen.entry(entry.op.key()).or_default().push(v);
        }
    }
    let mut by_key: BTreeMap<&K, Vec<&KvEntry<K, V>>> = BTreeMap::new();
    for entry in &entries {
        // An open operation nobody observed can be placed after everything
        // else, where it changes nothing anyone saw: leave it out, as each
        // one left in doubles the orders to search. A read is never
        // observed.
        let unobserved = match (&entry.op, &entry.ret) {
            (KvOp::Read(_), None) => true,
            (KvOp::Write(k, v) | KvOp::Cas(k, _, v), None) => {
                !seen.get(k).is_some_and(|vs| vs.contains(&v))
            }
            _ => false,
        };
        if unobserved {
            continue;
        }
        by_key.entry(entry.op.key()).or_default().push(entry);
    }
    for (key, ops) in by_key {
        if !search(Register::<K, V>::default(), &ops) {
            return Err(Violation {
                key: Some(format!("{key:?}")),
                ops: describe(&ops),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Kv = History<KvOp<&'static str, u32>, KvRet<u32>>;

    #[test]
    fn sequential_reads_see_the_last_write() {
        let h = Kv::new();
        h.invoke(1, KvOp::Write("a", 1)).complete(KvRet::Write);
        h.invoke(1, KvOp::Read("a")).complete(KvRet::Read(Some(1)));
        h.invoke(1, KvOp::Write("b", 2)).complete(KvRet::Write);
        h.invoke(2, KvOp::Read("b")).complete(KvRet::Read(Some(2)));
        assert_eq!(check_kv(&h), Ok(()));

        h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(Some(2)));
        let err = check_kv(&h).unwrap_err();
        assert_eq!(err.key.as_deref(), Some("\"a\""));
    }

    #[test]
    fn concurrent_operations_may_take_either_order() {
        let h = Kv::new();
        let w1 = h.invoke(1, KvOp::Write("a", 1));
        let w2 = h.invoke(2, KvOp::Write("a", 2));
        let r = h.invoke(3, KvOp::Read("a"));
        r.complete(KvRet::Read(Some(1)));
        w2.complete(KvRet::Write);
        w1.complete(KvRet::Write);
        h.invoke(3, KvOp::Read("a")).complete(KvRet::Read(Some(1)));
        // w2 then w1 explains both reads.
        assert_eq!(check_kv(&h), Ok(()));
        // Both writes completed and a read saw 1, so 1 is the final value: no
        // later read may see 2.
        h.invoke(3, KvOp::Read("a")).complete(KvRet::Read(Some(2)));
        assert!(check_kv(&h).is_err());
    }

    #[test]
    fn a_read_cannot_go_back_in_time() {
        // The classic stale read: once a read saw the new value, a later
        // read must not see the old one.
        let h = Kv::new();
        h.invoke(1, KvOp::Write("a", 1)).complete(KvRet::Write);
        let w = h.invoke(1, KvOp::Write("a", 2));
        h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(Some(2)));
        h.invoke(3, KvOp::Read("a")).complete(KvRet::Read(Some(1)));
        w.complete(KvRet::Write);
        assert!(check_kv(&h).is_err());
    }

    #[test]
    fn open_operations_may_or_may_not_take_effect() {
        let h = Kv::new();
        drop(h.invoke(1, KvOp::Write("a", 1)));
        h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(None));
        h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(Some(1)));
        assert_eq!(check_kv(&h), Ok(()));
        // ...but once seen, it stays.
        h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(None));
        assert!(check_kv(&h).is_err());

        // A failed operation had no effect at all.
        let h = Kv::new();
        h.invoke(1, KvOp::Write("a", 1)).fail();
        h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(Some(1)));
        assert!(check_kv(&h).is_err());
    }

    #[test]
    fn compare_and_set() {
        let h = Kv::new();
        h.invoke(1, KvOp::Cas("a", None, 1))
            .complete(KvRet::Cas(true));
        let open = h.invoke(2, KvOp::Cas("a", Some(1), 2));
        h.invoke(3, KvOp::Cas("a", Some(1), 3))
            .complete(KvRet::Cas(true));
        drop(open);
        h.invoke(3, KvOp::Read("a")).complete(KvRet::Read(Some(3)));
        assert_eq!(check_kv(&h), Ok(()));
        h.invoke(3, KvOp::Cas("a", Some(1), 4))
            .complete(KvRet::Cas(true));
        assert!(check_kv(&h).is_err());
    }

    #[test]
    fn many_concurrent_clients_finish_quickly() {
        // 8 clients, 200 rounds of overlapping writes and reads of one key,
        // where each read sees the value of the last write to complete.
        let h = Kv::new();
        let mut last = None;
        for round in 0..200u32 {
            let writes: Vec<_> = (0..4u32)
                .map(|c| {
                    (
                        round * 4 + c,
                        h.invoke(u64::from(c), KvOp::Write("k", round * 4 + c)),
                    )
                })
                .collect();
            let reads: Vec<_> = (4..8u64).map(|c| h.invoke(c, KvOp::Read("k"))).collect();
            for (v, w) in writes {
                w.complete(KvRet::Write);
                last = Some(v);
            }
            for r in reads {
                r.complete(KvRet::Read(last));
            }
        }
        assert_eq!(check_kv(&h), Ok(()));
    }

    #[test]
    fn many_open_writes_finish_quickly() {
        // 40 writes left open, all overlapping hundreds of completed ones.
        let h = Kv::new();
        let open: Vec<_> = (0..40)
            .map(|i| h.invoke(100 + i, KvOp::Write("k", 1000 + i as u32)))
            .collect();
        for v in 0..300u32 {
            h.invoke(1, KvOp::Write("k", v)).complete(KvRet::Write);
            h.invoke(2, KvOp::Read("k")).complete(KvRet::Read(Some(v)));
        }
        // One of them was seen: it stays in, and must fit.
        h.invoke(2, KvOp::Read("k"))
            .complete(KvRet::Read(Some(1007)));
        drop(open);
        assert_eq!(check_kv(&h), Ok(()));
        h.invoke(2, KvOp::Read("k"))
            .complete(KvRet::Read(Some(299)));
        assert!(check_kv(&h).is_err());
    }

    #[test]
    fn a_custom_model() {
        // A counter that only goes up by one.
        #[derive(Clone, PartialEq, Eq, Hash)]
        struct Counter(u32);
        impl Model for Counter {
            type Op = ();
            type Ret = u32;
            fn step(&self, _: &(), ret: Option<&u32>) -> Vec<Self> {
                match ret {
                    Some(&r) if r != self.0 + 1 => Vec::new(),
                    _ => vec![Self(self.0 + 1)],
                }
            }
        }
        let h = History::<(), u32>::new();
        let a = h.invoke(1, ());
        let b = h.invoke(2, ());
        b.complete(1);
        a.complete(2);
        assert_eq!(check(Counter(0), &h.entries()), Ok(()));
        h.invoke(1, ()).complete(2);
        assert!(check(Counter(0), &h.entries()).is_err());
    }
}
