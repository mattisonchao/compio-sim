---
name: leases
description: Test that a lease lock stays exclusive when machines' wall clocks are skewed or stepped, and see why a lease must be timed with the monotonic clock. Use when writing code that holds a lock, a leadership or a cache entry for a time.
---

# Leases

A lease gives one client the right to act for a while: hold a lock, lead, serve a cached value. It stays exclusive only if the holder stops before the grantor thinks the lease has ended. Machines' clocks disagree, so that depends on which clock each side reads. With `--cfg compio_sim`, `compio_sim::time::set_clock_skew` sets how far a machine's wall clock (`SystemTime`, `gettimeofday`) is off, and a test can step it in the middle of a run. The monotonic clock (`Instant`) is never skewed.

## The example

[`src/lib.rs`](src/lib.rs) is a lease lock. The server grants it to one client at a time, for 300 ms by its own monotonic clock. A client counts its lease from before its request leaves, so its count ends no later than the server's. It works only while `Lease::remaining` says time is left, checking often.

[`tests/skew.rs`](tests/skew.rs) runs four clients on their own machines, against the faults below. No two clients may hold the lock at once:

- their wall clocks stepped by up to 30 s either way;
- slow links, clogs and partitions to the server.

```rust
#[compio_sim::test]
async fn a_monotonic_lease_stays_exclusive() -> Result<(), String> {
    exclusive(Clock::Monotonic).await
}
```

## The mistake

`Clock::Wall` times the same lease with `SystemTime`. When a holder's wall clock is stepped back while it works (NTP does this), its lease seems to have more time left, and it keeps working after the server has granted the lock to someone else. The second test expects the sweep to fail:

```text
test returned an error: "client 0 held the lock until 405.684211ms, client 1 took it at 349.848901ms"
compio-sim: `wall_clock_lease` failed with seed 17
replay with COMPIO_SIM_SEED=17 cargo test wall_clock_lease
```

## What a lease doesn't cover

A holder that pauses after its last check (a long pause, a write already on its way) still acts after its lease ends. The resource itself must reject such late writes, usually with a fencing token: a number that grows with every grant, which the resource checks before it accepts a write.
