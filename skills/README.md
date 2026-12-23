# compio-sim skills

A skill is a folder holding a `SKILL.md`: a short guide to one task. You can read it here on GitHub, and coding agents can load it. When a skill has code, the code sits next to the guide as a workspace crate, so CI builds and tests it.

## Start here

| Skill | Use it to |
|---|---|
| [getting-started](getting-started/SKILL.md) | Add compio-sim to a project, write a simulated test, and replay a failing seed |
| [determinism](determinism/SKILL.md) | Make a test replay exactly: std clocks, hash maps, `rand`, `getrandom` and TLS under the simulation |
| [escapes](escapes/SKILL.md) | Find and allow code that goes around compio to the real machine |
| [buggify](buggify/SKILL.md) | Inject rare behaviour with `buggify!`, force named failpoints from a test, and keep per-process state with `process_local!` and per-core state with `core_local!` |
| [cluster](cluster/SKILL.md) | Simulate processes that crash and restart, machines, datacenters and multi-core servers, and choose how tasks interleave |
| [workloads](workloads/SKILL.md) | Test a cluster under crashes, partitions and disk faults with test specs, workloads and a linearizability checker |
| [crash-recovery](crash-recovery/SKILL.md) | Test that a program keeps the data it acknowledged through a power loss, and see the directory sync it is easy to forget |
| [leases](leases/SKILL.md) | Test that a lease lock stays exclusive under clock skew, and see why it must be timed with the monotonic clock |

The full API documentation is in rustdoc: run `cargo doc --open -p compio-sim`.
