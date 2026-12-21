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
