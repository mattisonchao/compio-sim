use super::Rng;

#[test]
fn same_seed_same_stream() {
    let mut a = Rng::new(42);
    let mut b = Rng::new(42);
    for _ in 0..100 {
        assert_eq!(a.next_u64(), b.next_u64());
    }
}

#[test]
fn nearby_seeds_differ() {
    let a: Vec<u64> = {
        let mut r = Rng::new(0);
        (0..4).map(|_| r.next_u64()).collect()
    };
    let b: Vec<u64> = {
        let mut r = Rng::new(1);
        (0..4).map(|_| r.next_u64()).collect()
    };
    assert_ne!(a, b);
}

#[test]
fn state_is_never_all_zero() {
    // xoshiro gets stuck at an all-zero state; splitmix64 never yields
    // four zeros in a row, so no seed reaches it.
    for seed in [0, 1, u64::MAX] {
        assert_ne!(Rng::new(seed).state, [0; 4]);
    }
}
