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
    // No room for a header: nothing is written.
    let mut buf = [0u8; 12];
    let (used, truncated) = write(&mut buf, &[(1, 2, &[0; 8])]);
    assert_eq!((used, truncated), (0, true));
}

#[test]
fn a_message_that_does_not_fit_is_cut() {
    // As in Linux's put_cmsg: the header records what was copied, and the
    // messages after it are dropped.
    let len = header_space() + 4;
    let mut buf = vec![0u8; len];
    let (used, truncated) = write(&mut buf, &[(1, 2, &[1, 2, 3, 4, 5, 6, 7, 8]), (3, 4, &[9])]);
    assert_eq!((used, truncated), (len, true));
    assert_eq!(parse(&buf[..used]), vec![(1, 2, &[1, 2, 3, 4][..])]);
}

#[test]
fn a_last_message_fits_in_its_unpadded_length() {
    // Linux's put_cmsg needs only CMSG_LEN for a message, not CMSG_SPACE:
    // the padding after the last one may be cut.
    let len = header_space() + 4;
    assert_ne!(len, align(len), "the message needs padding");
    let mut buf = vec![0u8; len];
    let (used, truncated) = write(&mut buf, &[(1, 2, &[1, 2, 3, 4])]);
    assert_eq!((used, truncated), (len, false));
    assert_eq!(parse(&buf[..used]), vec![(1, 2, &[1, 2, 3, 4][..])]);
}
