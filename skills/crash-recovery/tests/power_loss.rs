//! The queue through a power loss: every record `append` acknowledged must
//! be there when the machine boots again.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "catches the failure the forgotten directory sync must cause"
)]

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use compio::time::sleep;
use compio_sim::runner::Config;
use compio_sim::{machine, process, rand};
use crash_recovery::Queue;

/// What the writer saw: the records `append` acknowledged before the power
/// loss, and those `open` recovered after it.
#[derive(Default)]
struct Seen {
    acknowledged: RefCell<Vec<u64>>,
    recovered: RefCell<Option<Vec<u64>>>,
    crashed: Cell<bool>,
}

/// A machine whose process appends numbered records until it loses power
/// at a random moment, then boots and opens the queue again. Fails if a
/// record acknowledged before the power loss is not recovered after it.
async fn power_loss(sync_directories: bool) -> Result<(), String> {
    let seen = Rc::new(Seen::default());
    let dc = machine::add_datacenter();
    let m = machine::add("queue", dc);
    let writer = seen.clone();
    process::spawn_on(m, "writer", move || {
        let seen = writer.clone();
        async move {
            let dir = Path::new("/data");
            let opened = if sync_directories {
                Queue::open(dir).await
            } else {
                Queue::open_without_syncing_the_directory(dir).await
            };
            let (mut queue, records) = opened.expect("the disk works");
            if seen.crashed.get() {
                // After the power loss: report what came back, and stop.
                let ids = records
                    .iter()
                    .map(|r| u64::from_le_bytes(r[..8].try_into().unwrap()));
                *seen.recovered.borrow_mut() = Some(ids.collect());
                return;
            }
            for id in 0..10_000 {
                let mut payload = u64::to_le_bytes(id).to_vec();
                payload.resize(8 + rand::below(200) as usize, b'x');
                queue.append(&payload).await.expect("the disk works");
                // Durable now: the writer may acknowledge it.
                seen.acknowledged.borrow_mut().push(id);
                sleep(Duration::from_millis(rand::below(20))).await;
            }
        }
    });
    // The power goes at a random moment, then comes back.
    sleep(Duration::from_millis(rand::below(500))).await;
    seen.crashed.set(true);
    machine::kill(m);
    machine::reboot(m);
    sleep(Duration::from_millis(100)).await;

    let acknowledged = seen.acknowledged.borrow();
    let recovered = seen
        .recovered
        .borrow()
        .clone()
        .ok_or("the writer did not boot again")?;
    match acknowledged.iter().find(|id| !recovered.contains(id)) {
        Some(lost) => Err(format!(
            "record {lost} was acknowledged but lost: {} acknowledged, {} recovered",
            acknowledged.len(),
            recovered.len()
        )),
        None => Ok(()),
    }
}

#[compio_sim::test]
async fn acknowledged_records_survive_a_power_loss() -> Result<(), String> {
    power_loss(true).await
}

/// Without rule 3 the queue loses acknowledged records: the sweep fails,
/// and prints the seed that failed and the command that replays it.
#[test]
fn forgetting_the_directory_sync_loses_acknowledged_records() {
    let failure = catch_unwind(AssertUnwindSafe(|| {
        Config::default()
            .seeds(0..16)
            .run("forgot_the_directory", || power_loss(false));
    }))
    .expect_err("a seed loses acknowledged records");
    let message = failure.downcast_ref::<String>().expect("a message");
    assert!(message.contains("was acknowledged but lost"), "{message}");
}
