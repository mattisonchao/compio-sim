use super::*;

fn u32_at(info: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(info[at..at + 4].try_into().unwrap())
}

fn u64_at(info: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(info[at..at + 8].try_into().unwrap())
}

#[test]
fn rtt_is_smoothed_as_rfc_6298_says() {
    let mut c = Counters::new(Duration::ZERO);
    c.sent(10, Some(Duration::from_micros(800)));
    assert_eq!(c.srtt, Some(Duration::from_micros(800)));
    assert_eq!(c.rttvar, Duration::from_micros(400));
    c.sent(10, Some(Duration::from_micros(1600)));
    // rttvar = 3/4 * 400 + 1/4 * |800 - 1600|; srtt = 7/8 * 800 + 1/8 * 1600.
    assert_eq!(c.rttvar, Duration::from_micros(500));
    assert_eq!(c.srtt, Some(Duration::from_micros(900)));
    assert_eq!(c.min_rtt, Duration::from_micros(800));
    // A packet held back by a partition gives no sample.
    c.sent(10, None);
    assert_eq!(c.srtt, Some(Duration::from_micros(900)));
}

#[test]
fn the_struct_carries_the_counters() {
    let mut c = Counters::new(Duration::from_secs(1));
    c.sent(1000, Some(Duration::from_millis(2)));
    c.acked(1000);
    c.received(300);
    let info = encode(TcpState::Established, Some(&c), Duration::from_secs(3));
    assert_eq!(info.len(), LEN);
    assert_eq!(info[STATE], 1);
    assert_eq!(u32_at(&info, RTT), 2000);
    assert_eq!(u32_at(&info, RTTVAR), 1000);
    assert_eq!(u32_at(&info, SND_CWND), 10);
    assert_eq!(u64_at(&info, BYTES_SENT), 1000);
    assert_eq!(u64_at(&info, BYTES_ACKED), 1000);
    assert_eq!(u64_at(&info, BYTES_RECEIVED), 300);
    assert_eq!((u32_at(&info, SEGS_OUT), u32_at(&info, SEGS_IN)), (2, 2));
    assert_eq!(
        (u32_at(&info, DATA_SEGS_OUT), u32_at(&info, DATA_SEGS_IN)),
        (1, 1)
    );
    // 1000 bytes over the 2 seconds since it was established.
    assert_eq!(u64_at(&info, DELIVERY_RATE), 500);

    let listening = encode(TcpState::Listen, None, Duration::ZERO);
    assert_eq!(listening[STATE], 10);
    assert!(listening[1..].iter().all(|b| *b == 0));
}
