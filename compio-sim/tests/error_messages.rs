//! Each error a simulation ends with says what happened on its first line
//! and what to do next on its second (#255).

use std::time::Duration;

use compio_sim::{Builder, Error};

/// The first two lines of `err`'s message.
fn lines(err: &Error) -> (String, String) {
    let message = err.to_string();
    let mut lines = message.lines().map(str::to_owned);
    (
        lines.next().unwrap_or_default(),
        lines.next().unwrap_or_default(),
    )
}

#[test]
fn a_deadlock_says_what_to_look_for() {
    let err = Builder::new()
        .build()
        .unwrap()
        .block_on(std::future::pending::<()>())
        .unwrap_err();
    let (cause, next) = lines(&err);
    assert!(cause.starts_with("deadlock at virtual time 0ns:"), "{err}");
    assert!(
        next.starts_with("look for a wait that nothing ends"),
        "{err}"
    );
}

#[test]
fn a_livelock_names_the_limit() {
    let err = Builder::new()
        .livelock_limit(1000)
        .build()
        .unwrap()
        .block_on(async {
            loop {
                compio::runtime::spawn(async {}).await.unwrap();
            }
        })
        .unwrap_err();
    let (cause, next) = lines(&err);
    assert!(cause.ends_with("1000 steps without time moving"), "{err}");
    assert!(next.contains("Builder::livelock_limit"), "{err}");
}

#[cfg(compio_sim)]
#[test]
fn a_forced_site_never_reached_names_both_causes() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async { compio_sim::buggify::force("never") })
        .unwrap();
    let err = sim.check_forced().unwrap_err();
    let (cause, next) = lines(&err);
    assert_eq!(cause, "forced site \"never\" never reached");
    assert!(
        next.contains("another compio-sim-buggify version")
            && next.contains("compio_sim::buggify::allow_unreached"),
        "{err}"
    );
}

#[cfg(all(compio_sim, target_os = "linux"))]
#[test]
fn an_escape_says_how_to_let_it_through() {
    let err = Builder::new()
        .build()
        .unwrap()
        .block_on(async {
            let _ = std::fs::read("/etc/hostname");
            compio::time::sleep(Duration::from_millis(1)).await;
        })
        .unwrap_err();
    let (cause, next) = lines(&err);
    assert_eq!(
        cause,
        "`open` (\"/etc/hostname\") reached the real machine from inside the simulation"
    );
    assert_eq!(
        next,
        "use compio's API instead, or let it through with Escapes::fail().allow(\"open\"); see \
         compio_sim::escape"
    );
}

#[cfg(not(all(compio_sim, target_os = "linux")))]
const _: Duration = Duration::ZERO;
