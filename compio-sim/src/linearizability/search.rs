//! The search for an order of a history's operations that the model accepts.

use std::collections::HashSet;

use super::{Entry, Model};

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

pub(super) fn search<M: Model>(initial: M, ops: &[&Entry<M::Op, M::Ret>]) -> bool {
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
