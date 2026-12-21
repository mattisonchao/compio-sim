use super::Tagged;

#[test]
fn records_round_trip_and_reject_damage() {
    let t = Tagged {
        version: 3,
        writer: 2,
        value: 99,
    };
    let mut bytes = t.encode();
    assert_eq!(Tagged::decode(&bytes), t);
    bytes[17] ^= 1;
    assert_eq!(Tagged::decode(&bytes), Tagged::default());
    assert_eq!(Tagged::decode(&[0; 32]), Tagged::default());
    assert_eq!(Tagged::decode(&[]), Tagged::default());
}
