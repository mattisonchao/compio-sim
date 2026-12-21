//! The hashes behind [`Trace::digest`](super::Trace::digest), the same on
//! every platform.

use crate::process::Process;

/// A hash of a source location, the same on every platform.
/// Its failpoint's name counts too; an unnamed site hashes as it always did.
pub(super) fn site_hash(name: Option<&str>, file: &str, line: u32, column: u32) -> u64 {
    let at = mix(str_hash(file) ^ (u64::from(line) << 32 | u64::from(column))) << 1;
    match name {
        Some(name) => at ^ (str_hash(name) << 1),
        None => at,
    }
}

/// A process and one of its cores as one value, the same on every platform.
pub(super) fn core_code(process: Process, core: usize) -> u64 {
    u64::from(process.id()) << 32 | core as u64
}

/// A runtime as one value: a process's core, or the runtime outside any
/// process.
pub(super) fn runtime_code(process: Option<Process>, core: usize) -> u64 {
    match process {
        Some(process) => core_code(process, core),
        None => u64::MAX << 32 | core as u64,
    }
}

/// A hash of a string, the same on every platform.
pub(super) fn str_hash(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in s.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A 64-bit finalizer that spreads every input bit over the output.
pub(super) fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    z = (z ^ (z >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    z ^ (z >> 33)
}
