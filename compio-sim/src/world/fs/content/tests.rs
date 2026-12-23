use super::*;

/// A dense model of a file, as the content was stored before it was
/// sparse.
#[derive(Default)]
struct Dense(Vec<u8>);

impl Dense {
    fn write(&mut self, offset: usize, data: &[u8]) {
        let end = offset + data.len();
        if self.0.len() < end {
            self.0.resize(end, 0);
        }
        self.0[offset..end].copy_from_slice(data);
    }

    fn read(&self, offset: usize, buf: &mut [u8]) -> usize {
        let data = self.0.get(offset..).unwrap_or_default();
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        n
    }
}

/// A small generator for the operations, so the test needs no seed of its
/// own.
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

/// The extents are sorted, non-empty, below the length, and neither
/// overlap nor touch.
fn check_extents(content: &Content) {
    let mut end = None;
    for (s, extent) in &content.extents {
        assert!(!extent.is_empty(), "an empty extent at {s}");
        if let Some(end) = end {
            assert!(*s > end, "extents at {s} and before {end} touch");
        }
        end = Some(s + extent.len());
    }
    assert!(end.unwrap_or(0) <= content.len(), "an extent past the end");
}

#[test]
fn content_reads_as_the_dense_model() {
    for seed in 0..64 {
        let mut rng = Lcg(seed);
        let mut sparse = Content::default();
        let mut dense = Dense::default();
        for step in 0..200 {
            match rng.below(10) {
                0 => {
                    let len = rng.below(5000) as usize;
                    sparse.set_len(len);
                    dense.0.resize(len, 0);
                }
                _ => {
                    let offset = rng.below(4096) as usize;
                    let len = rng.below(300) as usize;
                    let byte = rng.below(256) as u8;
                    let data = vec![byte; len];
                    sparse.write(offset, &data);
                    dense.write(offset, &data);
                }
            }
            check_extents(&sparse);
            assert_eq!(sparse.len(), dense.0.len(), "seed {seed} step {step}");
            assert_eq!(sparse.to_vec(), dense.0, "seed {seed} step {step}");
            let offset = rng.below(5000) as usize;
            let mut a = vec![0xaa; rng.below(700) as usize];
            let mut b = a.clone();
            assert_eq!(sparse.read(offset, &mut a), dense.read(offset, &mut b));
            assert_eq!(a, b, "seed {seed} step {step}: read at {offset}");
        }
    }
}

#[test]
fn holes_hold_nothing() {
    let mut content = Content::default();
    content.write(1 << 40, b"ab");
    assert_eq!(content.len(), (1 << 40) + 2);
    assert_eq!(content.stored(), 2);
    assert_eq!(content.unstored_in(0, 10), 10);
    assert_eq!(content.unstored_in((1 << 40) - 1, (1 << 40) + 3), 2);
    content.set_len(1 << 50);
    assert_eq!(content.stored(), 2);
    content.set_len(1 << 40);
    assert_eq!(content.stored(), 0);
    let mut buf = [1u8; 4];
    assert_eq!(content.read((1 << 40) - 4, &mut buf), 4);
    assert_eq!(buf, [0; 4]);
}

#[test]
fn a_write_merges_the_extents_it_touches() {
    let mut content = Content::default();
    content.write(10, b"aa");
    content.write(20, b"bb");
    content.write(30, b"cc");
    assert_eq!(content.extents.len(), 3);
    // Touches the first at its end and the third at its start.
    content.write(12, &[b'x'; 18]);
    assert_eq!(content.extents.len(), 1);
    check_extents(&content);
    let mut buf = [0u8; 24];
    assert_eq!(content.read(10, &mut buf), 22);
    let mut expected = b"aa".to_vec();
    expected.extend([b'x'; 18]);
    expected.extend(b"cc\0\0");
    assert_eq!(buf.to_vec(), expected);
}

#[test]
fn blocks_count_each_block_with_data_once() {
    let mut c = Content::default();
    assert_eq!(c.blocks(4096), 0);
    c.write(0, &[1; 5]);
    assert_eq!(c.blocks(4096), 1);
    // Another extent in the same block takes no more.
    c.write(100, &[1; 5]);
    assert_eq!(c.blocks(4096), 1);
    c.write(4095, &[1; 2]);
    assert_eq!(c.blocks(4096), 2);
    c.write(1 << 20, &[1]);
    assert_eq!(c.blocks(4096), 3);
    c.set_len(4 << 20);
    assert_eq!(c.blocks(4096), 3);
}
