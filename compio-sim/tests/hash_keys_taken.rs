//! The hash-map keys the simulation takes from the program's thread.
//!
//! std gives each `RandomState` the thread's keys, the first one plus one
//! for each made before it. A simulation runs on the program's thread, so a
//! std hash map that compio-sim or the runtime makes with `RandomState`
//! moves the keys of every map the program makes after it, and so the order
//! the program iterates its maps in: a map added, removed or moved changes
//! how seeds replay, though every run of one build stays deterministic.
//!
//! These tests count the keys each operation takes, by finding how many
//! `RandomState`s of its own the program must make to reach the same keys,
//! and pin the counts. A change to a count is a change to how seeds replay:
//! keep the count, by giving a new map fixed keys
//! (`BuildHasherDefault<DefaultHasher>`), or say so in the CHANGELOG.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::hash::{BuildHasher, RandomState};
use std::time::Duration;

use compio::time::sleep;
use compio_sim::linearizability::{History, KvOp, KvRet, check_kv};
use compio_sim::{Builder, machine, on_fresh_thread, process};

/// The operations whose keys are counted. Each runs inside the simulation,
/// between two `RandomState`s of the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Nothing,
    AddMachine,
    SpawnProcess,
    SpawnTwoCores,
    RestartProcess,
    RebootMachine,
    WriteFile,
    CheckHistory,
}

async fn run(op: Op) {
    let machine = || machine::add("m", machine::add_datacenter());
    match op {
        Op::Nothing => {}
        Op::AddMachine => {
            machine();
        }
        Op::SpawnProcess => {
            process::spawn_on(machine(), "p", || async {});
        }
        Op::SpawnTwoCores => {
            process::Builder::new("p")
                .machine(machine())
                .cores(2)
                .spawn(|| async {});
        }
        Op::RestartProcess => {
            let p = process::spawn_on(machine(), "p", std::future::pending::<()>);
            sleep(Duration::from_millis(1)).await;
            process::restart(p);
        }
        Op::RebootMachine => {
            let m = machine();
            sleep(Duration::from_millis(1)).await;
            machine::reboot(m);
        }
        Op::WriteFile => {
            compio::fs::write("/f", b"x".to_vec()).await.0.unwrap();
        }
        Op::CheckHistory => {
            let h: History<KvOp<&str, u32>, KvRet<u32>> = History::new();
            h.invoke(1, KvOp::Write("a", 1)).complete(KvRet::Write);
            h.invoke(2, KvOp::Read("a")).complete(KvRet::Read(Some(1)));
            check_kv(&h).unwrap();
        }
    }
    sleep(Duration::from_millis(10)).await;
}

const PROBE: u64 = 0x5eed_cafe;

/// The program's hash of `PROBE` with a `RandomState` made after `op`.
fn hash_after(op: Op) -> u64 {
    on_fresh_thread(move || {
        let mut sim = Builder::new().seed(3).build().unwrap();
        sim.block_on(async move {
            let _first = RandomState::new();
            run(op).await;
            RandomState::new().hash_one(PROBE)
        })
        .unwrap()
    })
}

/// The program's hash of `PROBE` with a `RandomState` made after `n` of
/// its own.
fn hash_after_own(n: usize) -> u64 {
    on_fresh_thread(move || {
        let mut sim = Builder::new().seed(3).build().unwrap();
        sim.block_on(async move {
            let _first = RandomState::new();
            for _ in 0..n {
                let _ = RandomState::new();
            }
            RandomState::new().hash_one(PROBE)
        })
        .unwrap()
    })
}

/// How many keys `op` takes from the program's thread.
fn keys_taken(op: Op, own: &[u64]) -> Option<usize> {
    let hash = hash_after(op);
    own.iter().position(|h| *h == hash)
}

#[test]
fn each_operation_takes_a_fixed_number_of_hash_keys() {
    let own: Vec<u64> = (0..32).map(hash_after_own).collect();
    let taken: Vec<(Op, Option<usize>)> = [
        Op::Nothing,
        Op::AddMachine,
        Op::SpawnProcess,
        Op::SpawnTwoCores,
        Op::RestartProcess,
        Op::RebootMachine,
        Op::WriteFile,
        Op::CheckHistory,
    ]
    .into_iter()
    .map(|op| (op, keys_taken(op, &own)))
    .collect();
    // Each count names the std maps that take the keys; all are made at a
    // point the program decides, so every run of a seed takes the same.
    assert_eq!(
        taken,
        [
            (Op::Nothing, Some(0)),
            // A machine's disk is made at its first disk operation.
            (Op::AddMachine, Some(0)),
            // compio-runtime's `RuntimeBuilder::thread_affinity`, one per
            // core's runtime, at boot and at each restart.
            (Op::SpawnProcess, Some(1)),
            (Op::SpawnTwoCores, Some(2)),
            (Op::RestartProcess, Some(1)),
            // `Disk::gates`, when a reboot first touches the disk.
            (Op::RebootMachine, Some(1)),
            // `Disk::gates`, at the machine's first disk operation.
            (Op::WriteFile, Some(1)),
            // The `seen` set of each linearizability search.
            (Op::CheckHistory, Some(1)),
        ],
        "a change here changes how seeds replay: see the module docs"
    );
}
