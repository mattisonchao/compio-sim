//! The `#[compio_sim::test]` attribute next to a helper named `spec`.

use std::time::Duration;

use compio_sim::workload::{ClusterSpec, Member, TestSpec};

/// A server that runs forever.
async fn idle(_: Member) {
    std::future::pending::<()>().await;
}

/// A helper with the name the attribute might use for its own items.
fn spec() -> TestSpec {
    TestSpec::new()
        .cluster(ClusterSpec::new().class("server", 1..=1, idle))
        .duration(Duration::from_secs(1))
}

#[compio_sim::test]
fn a_spec_test_calls_a_helper_named_spec() -> TestSpec {
    spec()
}
