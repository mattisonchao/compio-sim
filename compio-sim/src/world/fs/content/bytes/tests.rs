use super::*;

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

fn to_vec(bytes: &Bytes) -> Vec<u8> {
    let mut out = vec![0; bytes.len()];
    bytes.copy_to(0, &mut out);
    out
}

/// Every chunk but the last is full, and the last isn't empty.
fn check_chunks(bytes: &Bytes) {
    let n = bytes.chunks.len();
    for (i, c) in bytes.chunks.iter().enumerate() {
        if i + 1 < n {
            assert_eq!(c.len(), CHUNK, "chunk {i} of {n} is not full");
        } else {
            assert!(!c.is_empty(), "the last chunk is empty");
        }
    }
    assert_eq!(
        bytes.chunks.iter().map(|c| c.len()).sum::<usize>(),
        bytes.len()
    );
}

#[test]
fn bytes_hold_what_a_vector_would_across_chunks() {
    for seed in 0..16 {
        let mut rng = Lcg(seed);
        let mut bytes = Bytes::from_vec(vec![7; rng.below(3 * CHUNK as u64) as usize]);
        let mut model = to_vec(&bytes);
        // A copy taken now keeps what it held, whatever the other does.
        let mut copies = vec![(bytes.clone(), model.clone())];
        for step in 0..300 {
            match rng.below(4) {
                0 => {
                    let len = rng.below(4 * CHUNK as u64) as usize;
                    if len > bytes.len() {
                        bytes.grow(len);
                        model.resize(len, 0);
                    } else {
                        bytes.truncate(len);
                        model.truncate(len);
                    }
                }
                1 if !model.is_empty() => {
                    let at = rng.below(model.len() as u64) as usize;
                    let n = rng.below((model.len() - at) as u64 + 1) as usize;
                    let data = vec![rng.below(256) as u8; n];
                    bytes.write_at(at, &data);
                    model[at..at + n].copy_from_slice(&data);
                }
                2 if !model.is_empty() => {
                    let at = rng.below(model.len() as u64) as usize;
                    let other =
                        Bytes::from_vec(vec![3; rng.below((model.len() - at) as u64 + 1) as usize]);
                    bytes.write_bytes_at(at, &other);
                    model[at..at + other.len()].fill(3);
                }
                _ => copies.push((bytes.clone(), model.clone())),
            }
            check_chunks(&bytes);
            assert_eq!(to_vec(&bytes), model, "seed {seed} step {step}");
            let at = rng.below(model.len() as u64 + 1) as usize;
            let n = rng.below((model.len() - at) as u64 + 1) as usize;
            let mut out = vec![0xaa; n];
            bytes.copy_to(at, &mut out);
            assert_eq!(
                out,
                model[at..at + n],
                "seed {seed} step {step}: read at {at}"
            );
        }
        for (copy, held) in &copies {
            assert_eq!(to_vec(copy), *held, "seed {seed}: a copy changed");
            assert_eq!(copy == &bytes, *held == model);
        }
    }
}

#[test]
fn a_write_copies_only_the_chunks_it_touches() {
    let mut bytes = Bytes::from_vec(vec![1; 4 * CHUNK]);
    let copy = bytes.clone();
    bytes.write_at(CHUNK + 10, &[2; 20]);
    let shared = bytes
        .chunks
        .iter()
        .zip(&copy.chunks)
        .filter(|(a, b)| Rc::ptr_eq(a, b))
        .count();
    assert_eq!(shared, 3, "only the chunk written to was copied");
}
