//! Tests of the compact disk op trace.

use super::*;

#[test]
fn an_op_is_48_bytes() {
    assert_eq!(size_of::<Op>(), 48);
}

#[test]
fn entries_read_back_as_recorded() {
    let mut t = OpTrace::default();
    let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
    let at = Duration::new(3, 7);
    let i = t.push(
        DiskOp::Write,
        vec![a.clone()],
        Some(u64::MAX),
        Some(usize::MAX),
        None,
        at,
    );
    t.finish(i, Ok(usize::MAX));
    let j = t.push(
        DiskOp::Rename,
        vec![a.clone(), b.clone()],
        None,
        None,
        None,
        at,
    );
    t.finish(j, Err(i32::MIN));
    let k = t.push(
        DiskOp::Advise,
        vec![b.clone()],
        Some(0),
        Some(0),
        Some(i32::MIN),
        at,
    );
    let entries = t.naming(&a);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0],
        TraceEntry {
            number: 1,
            kind: DiskOp::Write,
            paths: vec![a.clone()],
            offset: Some(u64::MAX),
            len: Some(usize::MAX),
            advice: None,
            result: Some(Ok(usize::MAX)),
            at,
        }
    );
    assert_eq!(entries[1].paths, vec![a.clone(), b.clone()]);
    assert_eq!(entries[1].result, Some(Err(i32::MIN)));
    let last = &t.naming(&b)[1];
    assert_eq!(
        (last.number, last.advice, last.result),
        (k as u64 + 1, Some(i32::MIN), None)
    );
    assert!(t.naming(Path::new("/c")).is_empty());
    assert_eq!(t.count(&OpFilter::any().under("/b")), 2);
    assert_eq!(t.count(&OpFilter::any().kinds([DiskOp::Write])), 1);
    assert_eq!(t.count(&OpFilter::any()), 3);
}

#[test]
fn a_path_spelled_two_ways_is_one_path_to_read() {
    let mut t = OpTrace::default();
    let at = Duration::ZERO;
    t.push(
        DiskOp::Stat,
        vec![PathBuf::from("/a/b")],
        None,
        None,
        None,
        at,
    );
    t.push(
        DiskOp::Stat,
        vec![PathBuf::from("/a//b/")],
        None,
        None,
        None,
        at,
    );
    assert_eq!(t.naming(Path::new("/a/b/")).len(), 2);
    assert_eq!(t.count(&OpFilter::any().under("/a/b")), 2);
}
