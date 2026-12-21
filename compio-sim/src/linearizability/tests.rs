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

#[test]
fn an_open_write_seen_only_through_an_open_compare_and_set_is_kept() {
    // b moves the value from 2 to 1 and c finds 1, so a, which writes the 2,
    // must have taken effect: a, b, c is the order.
    let h: History<KvOp<u8, u8>, KvRet<u8>> = History::new();
    let b = h.invoke(1, KvOp::Cas(0, Some(2), 1));
    let c = h.invoke(2, KvOp::Cas(0, Some(1), 1));
    let a = h.invoke(3, KvOp::Cas(0, None, 2));
    c.complete(KvRet::Cas(true));
    drop((a, b));
    assert_eq!(check_kv(&h), Ok(()));
}

/// One operation of a generated history: what it did, what it returned (if
/// it completed), and when it was invoked and completed, in event order.
#[derive(Clone, Debug)]
struct Gen {
    op: KvOp<u8, u8>,
    ret: Option<KvRet<u8>>,
    invoked: usize,
    completed: Option<usize>,
}

/// Whether some subset of the open operations and some order of them and the
/// completed ones, consistent with real time, explains every result: the
/// definition, tried exhaustively.
fn brute_force(ops: &[Gen]) -> bool {
    let open: Vec<usize> = (0..ops.len()).filter(|&i| ops[i].ret.is_none()).collect();
    (0..1u32 << open.len()).any(|mask| {
        let chosen: Vec<usize> = (0..ops.len())
            .filter(|&i| match open.iter().position(|&o| o == i) {
                Some(bit) => mask & (1 << bit) != 0,
                None => true,
            })
            .collect();
        orders(&chosen, &mut Vec::new(), ops)
    })
}

/// Whether some order of `left` after `placed` is consistent with real time
/// and with the register.
fn orders(left: &[usize], placed: &mut Vec<usize>, ops: &[Gen]) -> bool {
    if left.is_empty() {
        return replay(placed, ops);
    }
    for (k, &i) in left.iter().enumerate() {
        // `i` may go next only if nothing left completed before it was invoked.
        let blocked = left
            .iter()
            .any(|&j| j != i && ops[j].completed.is_some_and(|c| c < ops[i].invoked));
        if blocked {
            continue;
        }
        let rest: Vec<usize> = left
            .iter()
            .enumerate()
            .filter(|&(m, _)| m != k)
            .map(|(_, &j)| j)
            .collect();
        placed.push(i);
        let ok = orders(&rest, placed, ops);
        placed.pop();
        if ok {
            return true;
        }
    }
    false
}

/// Whether running `order` on a register that starts absent gives every
/// completed operation its result.
fn replay(order: &[usize], ops: &[Gen]) -> bool {
    let mut value: Option<u8> = None;
    for &i in order {
        let Gen { op, ret, .. } = &ops[i];
        match op {
            KvOp::Read(_) => {
                if let Some(KvRet::Read(seen)) = ret
                    && *seen != value
                {
                    return false;
                }
            }
            KvOp::Write(_, v) => value = Some(*v),
            KvOp::Cas(_, from, to) => {
                let ok = *from == value;
                if let Some(KvRet::Cas(said)) = ret
                    && *said != ok
                {
                    return false;
                }
                if ok {
                    value = Some(*to);
                }
            }
        }
    }
    true
}

/// An operation of a generated history that has not completed.
type PendingKv = Pending<KvOp<u8, u8>, KvRet<u8>>;

/// A small generator, so the test needs no simulation.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

#[test]
fn check_kv_agrees_with_brute_force_on_small_histories() {
    let mut rng = Lcg(7);
    let value = |rng: &mut Lcg| match rng.below(3) {
        0 => None,
        n => Some(n as u8),
    };
    let (mut linearizable, mut not) = (0, 0);
    for case in 0..4000 {
        let n = 1 + rng.below(6) as usize;
        let mut ops: Vec<Gen> = (0..n)
            .map(|_| {
                let op = match rng.below(3) {
                    0 => KvOp::Read(0),
                    1 => KvOp::Write(0, 1 + rng.below(2) as u8),
                    _ => KvOp::Cas(0, value(&mut rng), 1 + rng.below(2) as u8),
                };
                Gen {
                    op,
                    ret: None,
                    invoked: 0,
                    completed: None,
                }
            })
            .collect();
        // A random interleaving of the invocations and completions; about a
        // fifth of the operations never complete.
        let mut events: Vec<(usize, bool)> = Vec::new();
        let mut invoked = vec![false; n];
        let mut finished = vec![false; n];
        let open: Vec<bool> = (0..n).map(|_| rng.below(5) == 0).collect();
        loop {
            let ready: Vec<(usize, bool)> = (0..n)
                .flat_map(|i| {
                    let call = (!invoked[i]).then_some((i, true));
                    let ret = (invoked[i] && !finished[i] && !open[i]).then_some((i, false));
                    call.into_iter().chain(ret)
                })
                .collect();
            if ready.is_empty() {
                break;
            }
            let (i, call) = ready[rng.below(ready.len() as u64) as usize];
            if call {
                invoked[i] = true;
            } else {
                finished[i] = true;
            }
            events.push((i, call));
        }
        let history = History::new();
        let mut pending: Vec<Option<PendingKv>> = (0..n).map(|_| None).collect();
        for (seq, &(i, call)) in events.iter().enumerate() {
            if call {
                ops[i].invoked = seq;
                pending[i] = Some(history.invoke(i as u64, ops[i].op.clone()));
            } else {
                let ret = match ops[i].op {
                    KvOp::Read(_) => KvRet::Read(value(&mut rng)),
                    KvOp::Write(..) => KvRet::Write,
                    KvOp::Cas(..) => KvRet::Cas(rng.below(2) == 0),
                };
                ops[i].ret = Some(ret.clone());
                ops[i].completed = Some(seq);
                pending[i].take().expect("invoked").complete(ret);
            }
        }
        // The open operations stay open.
        drop(pending);
        let expected = brute_force(&ops);
        let got = check_kv(&history).is_ok();
        assert_eq!(
            got, expected,
            "case {case}: check_kv says {got}, brute force {expected} for {ops:#?}"
        );
        if expected {
            linearizable += 1;
        } else {
            not += 1;
        }
    }
    // Both outcomes are well represented.
    assert!(
        linearizable > 400 && not > 400,
        "{linearizable} linearizable, {not} not"
    );
}
