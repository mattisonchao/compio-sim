use super::*;

#[test]
fn merge_adds_runs() {
    let mut a = Report::default();
    a.record("x", false, false);
    a.record("x", false, true);
    let mut b = Report::default();
    b.record("x", false, false);
    let mut sweep = Report::default();
    sweep.merge(&a);
    sweep.merge(&b);
    let x = sweep.sites()["x"];
    assert_eq!((x.reached, x.hit, x.runs, x.runs_hit), (3, 1, 2, 1));
    assert!(sweep.never_hit().is_empty());
    sweep.record("y", false, false);
    assert_eq!(sweep.never_hit(), ["y"]);
}
