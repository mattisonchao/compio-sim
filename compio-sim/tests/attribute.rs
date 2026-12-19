//! Tests of the `#[compio_sim::test]` attribute.

use std::time::Duration;

use compio::time::sleep;

#[compio_sim::test]
async fn attribute_runs_the_body() {
    sleep(Duration::from_secs(3600)).await;
    assert_eq!(compio_sim::time::elapsed(), Duration::from_secs(3600));
}

#[compio_sim::test]
async fn attribute_accepts_results() -> Result<(), String> {
    let n = compio_sim::rand::below(3);
    if n < 3 { Ok(()) } else { Err(format!("{n}")) }
}

#[compio_sim::test]
#[should_panic(expected = "test returned an error")]
async fn attribute_fails_on_errors() -> Result<(), &'static str> {
    Err("nope")
}
