use super::*;

#[test]
fn round_trip() {
    let mut buf = [0u8; 128];
    let (used, truncated) = write(&mut buf, &[(1, 2, &[7]), (3, 4, &[1, 2, 3, 4, 5])]);
    assert!(!truncated);
    assert_eq!(used, 2 * header_space() + 2 * size_of::<usize>());
    assert_eq!(
        parse(&buf[..used]),
        vec![(1, 2, &[7][..]), (3, 4, &[1, 2, 3, 4, 5][..])]
    );
}

#[test]
fn reports_truncation() {
    let mut buf = [0u8; 20];
    let (used, truncated) = write(&mut buf, &[(1, 2, &[0; 8])]);
    assert_eq!((used, truncated), (0, true));
}
