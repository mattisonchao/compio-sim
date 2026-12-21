use super::*;

#[test]
fn advances_only_when_told() {
    let clock = VirtualClock::new();
    let start = clock.now();
    assert_eq!(clock.now(), start);
    assert_eq!(
        clock.advance(Duration::from_secs(3)),
        Duration::from_secs(3)
    );
    assert_eq!(clock.now() - start, Duration::from_secs(3));
    assert_eq!(clock.elapsed(), Duration::from_secs(3));
}
