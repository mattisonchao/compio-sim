//! The `#[compio_sim::test]` attribute next to helpers named like the
//! functions it generates.

use std::time::Duration;

use compio_sim::workload::{ClusterSpec, Member, TestSpec};

/// A server that runs forever.
async fn idle(_: Member) {
    std::future::pending::<()>().await;
}

/// A helper with the name the attribute once gave its spec function.
fn spec() -> TestSpec {
    TestSpec::new()
        .cluster(ClusterSpec::new().class("server", 1..=1, idle))
        .duration(Duration::from_secs(1))
}

/// A helper with the name the attribute once gave its async body.
async fn body() {
    compio::time::sleep(Duration::from_secs(1)).await;
}

#[compio_sim::test]
fn a_spec_test_calls_a_helper_named_spec() -> TestSpec {
    spec()
}

#[compio_sim::test]
async fn an_async_test_calls_a_helper_named_body() {
    body().await;
    assert_eq!(compio_sim::time::elapsed(), Duration::from_secs(1));
}
