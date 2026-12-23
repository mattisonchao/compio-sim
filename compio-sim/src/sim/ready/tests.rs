use super::Bits;

#[test]
fn bits_walk_in_order_from_any_place() {
    let mut bits = Bits::all(130);
    assert_eq!(bits.next(0), Some(0));
    assert_eq!(bits.next(129), Some(129));
    assert_eq!(bits.next(130), None, "only the first 130 are in");
    for i in 0..130 {
        bits.clear(i);
    }
    assert_eq!(bits.next(0), None);
    bits.set(70);
    bits.set(5);
    bits.set(128);
    assert_eq!(bits.next(0), Some(5));
    assert_eq!(bits.next(6), Some(70));
    assert_eq!(bits.next(71), Some(128));
    assert_eq!(bits.next(129), None);
    assert_eq!(bits.len, 3);
    assert_eq!([bits.nth(0), bits.nth(1), bits.nth(2)], [5, 70, 128]);
}

#[test]
fn a_full_word_is_all_in() {
    let bits = Bits::all(64);
    assert_eq!(bits.next(63), Some(63));
    assert_eq!(bits.next(64), None);
}

/// Real runtimes in a world of their own, each with the key of a process.
mod walks {
    use std::io;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use compio::driver::sim::{SimContext, SimWorld, WorldGuard};
    use compio::runtime::Runtime;

    use super::super::Ready;
    use crate::context::Active;
    use crate::process::Process;

    struct Idle;

    impl SimWorld for Idle {
        fn poll(&self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
    }

    fn runtimes(n: u32) -> (WorldGuard, Vec<(Active, Runtime)>) {
        let context = SimContext::new(Rc::new(Idle)).unwrap();
        context.closes_are_reported();
        let guard = context.enter();
        let runtimes = (0..n)
            .map(|i| (Some((Process(i), 0)), Runtime::new().unwrap()))
            .collect();
        (guard, runtimes)
    }

    /// A pass walks the sets with a cursor, so work that comes up while it
    /// goes is found if it is ahead of the cursor, and left for the next
    /// pass if it is behind, as when the pass asks every runtime in turn.
    #[test]
    fn a_walk_finds_tasks_queued_ahead_of_it_and_leaves_those_behind() {
        let (_guard, runtimes) = runtimes(6);
        let mut ready = Ready::new();
        ready.follow(1, &runtimes);
        assert_eq!(ready.next_with_task(&runtimes, 0), None, "all idle");

        // While the walk is at 2: a task queued on 4, and one on 1.
        runtimes[4].1.spawn(async {}).detach();
        runtimes[1].1.spawn(async {}).detach();
        assert_eq!(
            ready.next_with_task(&runtimes, 3),
            Some(4),
            "ahead: this pass"
        );
        assert_eq!(
            ready.next_with_task(&runtimes, 5),
            None,
            "behind: not this pass"
        );
        assert_eq!(ready.with_tasks(&runtimes), 2, "the next pass finds both");
        assert_eq!([ready.nth_with_task(0), ready.nth_with_task(1)], [1, 4]);
        assert_eq!(ready.with_task_after(1), Some(4));
        assert_eq!(ready.with_task_after(4), None);
    }

    #[test]
    fn a_walk_finds_drivers_woken_ahead_of_it_and_leaves_those_behind() {
        let (_guard, runtimes) = runtimes(6);
        for (_, rt) in &runtimes {
            rt.poll_with(Some(Duration::ZERO));
        }
        let mut ready = Ready::new();
        ready.follow(1, &runtimes);
        #[allow(
            clippy::disallowed_methods,
            reason = "these runtimes are outside a simulation, on the real clock"
        )]
        let now = Instant::now();
        assert_eq!(
            ready.next_needing_poll(&runtimes, 0, now),
            None,
            "none needs a poll"
        );

        // While the walk is at 2: a poll wakes the drivers of 4 and of 1.
        runtimes[4].1.waker().wake();
        runtimes[1].1.waker().wake();
        assert_eq!(
            ready.next_needing_poll(&runtimes, 3, now),
            Some(4),
            "ahead: this pass"
        );
        assert_eq!(
            ready.next_needing_poll(&runtimes, 5, now),
            None,
            "behind: not this pass"
        );
        assert_eq!(
            ready.next_needing_poll(&runtimes, 0, now),
            Some(1),
            "the next pass"
        );
    }

    /// The list changed: every index now names another runtime, so nothing
    /// is kept by index, and a deadline of the runtime that had an index is
    /// not taken for the one that has it now.
    #[test]
    fn a_new_list_carries_nothing_over_by_index() {
        let (_guard, runtimes) = runtimes(4);
        let mut ready = Ready::new();
        ready.follow(1, &runtimes);
        runtimes[3]
            .1
            .spawn(compio::time::sleep(Duration::from_secs(5)))
            .detach();
        runtimes[3].1.enter(|| runtimes[3].1.run());
        ready.ran(3, &runtimes[3].1);
        let timeout = ready.timeout(&runtimes).expect("a timer");
        assert!(timeout > Duration::from_secs(4));

        // Runtime 3 moves to 0; a new idle one takes 3.
        let moved: Vec<(Active, Runtime)> = vec![
            runtimes[3].clone(),
            runtimes[0].clone(),
            runtimes[1].clone(),
            (Some((Process(9), 0)), Runtime::new().unwrap()),
        ];
        ready.follow(2, &moved);
        assert!(ready.timeout(&moved).is_some(), "the timer is found at 0");
        moved[0].1.spawn(async {}).detach();
        assert_eq!(ready.next_with_task(&moved, 0), Some(0));
        // The old runtime 3's hook still reports to the sets, under its key.
        assert_eq!(ready.next_with_task(&moved, 1), None);
    }
}
