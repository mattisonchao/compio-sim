//! The key-value model, and the check that splits a history by key.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Debug};
use std::hash::Hash;
use std::marker::PhantomData;

use super::search::search;
use super::{Entry, History, Model, Violation, describe};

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
/// An open write or compare-and-set whose value no completed operation saw,
/// directly or through the open compare-and-sets that are kept, is left
/// out: it may have taken effect last, unseen. Writing unique values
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
    // Keys a compare-and-set failed on: it saw a value other than the one it
    // expected, which an open operation may have written.
    let mut failed_cas: BTreeSet<&K> = BTreeSet::new();
    for entry in &entries {
        if let (KvOp::Cas(k, _, _), Some(KvRet::Cas(false))) = (&entry.op, &entry.ret) {
            failed_cas.insert(k);
        }
        let observed = match (&entry.op, &entry.ret) {
            (KvOp::Read(_), Some(KvRet::Read(Some(v)))) => Some(v),
            (KvOp::Cas(_, Some(from), _), Some(KvRet::Cas(true))) => Some(from),
            _ => None,
        };
        if let Some(v) = observed {
            seen.entry(entry.op.key()).or_default().push(v);
        }
    }
    // An open compare-and-set that is kept may have taken effect, and only
    // after something wrote the value it expects: count that value as seen
    // too, so an open operation that wrote it is kept, and repeat until
    // nothing more is kept.
    loop {
        let mut grew = false;
        for entry in &entries {
            if let (KvOp::Cas(k, Some(from), to), None) = (&entry.op, &entry.ret) {
                let values = seen.entry(k).or_default();
                let kept = failed_cas.contains(k) || values.contains(&to);
                if kept && !values.contains(&from) {
                    values.push(from);
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    let mut by_key: BTreeMap<&K, Vec<&KvEntry<K, V>>> = BTreeMap::new();
    for entry in &entries {
        // An open operation nobody observed can be placed after everything
        // else, where it changes nothing anyone saw: leave it out, as each
        // one left in doubles the orders to search. A read is never
        // observed. A write is kept on a key where a compare-and-set failed,
        // as it may be what that compare-and-set saw.
        let unobserved = match (&entry.op, &entry.ret) {
            (KvOp::Read(_), None) => true,
            (KvOp::Write(k, v) | KvOp::Cas(k, _, v), None) => {
                !failed_cas.contains(k) && !seen.get(k).is_some_and(|vs| vs.contains(&v))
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
