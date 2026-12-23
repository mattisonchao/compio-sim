---
name: crash-recovery
description: Test that a program keeps the data it acknowledged through a power loss, on the simulated disk. Use when writing code that persists data (a log, a queue, a store) and must survive a crash, or when a crash test loses data.
---

# Crash recovery

A program that tells a client "saved" must still have the data after the machine loses power. On a real disk that depends on rules that are easy to get wrong and hard to test: the bug only shows when the power goes at the wrong moment. With `--cfg compio_sim`, each machine has a simulated disk that loses power on demand, at a moment drawn from the seed, so a test can cut the power thousands of times and replay any run that lost data.

## What a power loss does to the simulated disk

- A write sits in the page cache until it is synced (`sync_data`, `sync_all`). The power loss drops what was not synced, or keeps part of it: the end of a file can be torn.
- Creating, renaming or removing a file changes its directory. That change is not durable until the directory itself is synced. A file whose name was never synced can vanish, with every synced byte in it.
- `machine::kill` cuts the power; `machine::reboot` boots the machine again and starts its processes, which then recover from what the disk kept.

## The example

[`src/queue.rs`](src/queue.rs) is a queue of records in one file, and keeps three rules:

1. **Sync before acknowledging.** `append` returns only after `sync_data`; the caller acknowledges the record then.
2. **Recover a torn tail.** Each record carries its length and a checksum, so `open` keeps the whole records and cuts a torn one at the end.
3. **Sync the directory.** `open` syncs the queue's directory and its parent after creating the file.

[`tests/power_loss.rs`](tests/power_loss.rs) runs a writer process that appends records and notes each one acknowledged. The machine loses power at a random moment and boots again, and the writer reopens the queue. Every acknowledged record must be there:

```rust
#[compio_sim::test]
async fn acknowledged_records_survive_a_power_loss() -> Result<(), String> {
    power_loss(true).await
}
```

## The mistake

`Queue::open_without_syncing_the_directory` keeps rules 1 and 2 but forgets rule 3. Every record is synced before it is acknowledged, and the queue still loses them all: the file's name did not survive. The second test runs it, expects the sweep to fail, and the sweep prints the seed and how to replay it:

```text
test returned an error: "record 0 was acknowledged but lost: 47 acknowledged, 0 recovered"
compio-sim: `forgot_the_directory` failed with seed 0
replay with COMPIO_SIM_SEED=0 cargo test forgot_the_directory
```

On a real machine this bug passes most tests: the directory usually reaches the disk soon after the file is created, so the window in which a power loss takes the file is short. In the simulation, the seed decides what reached the disk, and the replay shows the same loss every time.

## Next

- Disk faults beyond power loss (failed syncs, a full disk, slow writes): `compio_sim::fs::DiskFaults` and the [workloads](../workloads/SKILL.md) skill's `DiskFailures`.
- Many machines and processes, crashing and restarting: the [cluster](../cluster/SKILL.md) skill.
