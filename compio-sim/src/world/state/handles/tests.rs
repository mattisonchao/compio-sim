use super::*;

fn h(id: u64) -> SimHandle {
    SimHandle::new(id)
}

fn keys(map: &HandleMap<u64>) -> Vec<u64> {
    map.iter().map(|(h, _)| h.get()).collect()
}

#[test]
fn walks_go_in_handle_order_whatever_the_insert_order() {
    let mut map = HandleMap::default();
    for id in [5, 9, 2, 7, 1] {
        assert_eq!(map.insert(h(id), id * 10), None);
    }
    assert_eq!(keys(&map), [1, 2, 5, 7, 9]);
    for (_, v) in map.iter_mut() {
        *v += 1;
    }
    let values: Vec<u64> = map.values().copied().collect();
    assert_eq!(values, [11, 21, 51, 71, 91]);
    assert_eq!(map.find(&h(7)), Some(&71));
    assert_eq!(map.find(&h(3)), None);
}

#[test]
fn a_handle_removed_and_inserted_again_keeps_its_place() {
    let mut map = HandleMap::default();
    for id in 1..=4 {
        map.insert(h(id), id);
    }
    assert_eq!(map.remove(&h(2)), Some(2));
    assert_eq!(map.find(&h(2)), None);
    assert_eq!(map.remove(&h(2)), None);
    assert_eq!(keys(&map), [1, 3, 4]);
    assert_eq!(map.insert(h(2), 20), None);
    assert_eq!(keys(&map), [1, 2, 3, 4]);
    assert_eq!(map.insert(h(2), 21), Some(20));
    assert_eq!(
        map.find_mut(&h(2)).map(|v| std::mem::replace(v, 22)),
        Some(21)
    );
    assert_eq!(map.find(&h(2)), Some(&22));
}

#[test]
fn removing_most_entries_compacts_and_keeps_lookups_right() {
    let mut map = HandleMap::default();
    for id in 1..=100 {
        map.insert(h(id), id);
    }
    for id in (1..=100).filter(|id| id % 10 != 0) {
        assert_eq!(map.remove(&h(id)), Some(id));
    }
    assert!(map.slots.len() < 100, "the empty slots were compacted away");
    assert_eq!(keys(&map), (1..=10).map(|i| i * 10).collect::<Vec<_>>());
    for id in 1..=100 {
        let expected = (id % 10 == 0).then_some(id);
        assert_eq!(map.find(&h(id)).copied(), expected, "handle {id}");
    }
    // A handle below the last, after compaction dropped its slot.
    assert_eq!(map.insert(h(55), 55), None);
    assert_eq!(map.find(&h(55)), Some(&55));
    assert_eq!(map.find(&h(60)), Some(&60));
    assert_eq!(keys(&map), [10, 20, 30, 40, 50, 55, 60, 70, 80, 90, 100]);
}
