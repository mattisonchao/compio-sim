//! What a sweep ran, and the JSON line it adds to the report directory.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

use crate::coverage;

/// What a sweep ran: the seeds, all of which passed, and the coverage they
/// added up to. [`Config::run`] and [`Config::run_test`] return it, and
/// [`Config::report_dir`] writes it as JSON.
///
/// [`Config::run`]: super::Config::run
/// [`Config::run_test`]: super::Config::run_test
/// [`Config::report_dir`]: super::Config::report_dir
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sweep {
    /// The seeds that ran.
    pub seeds: Range<u64>,
    /// How often each assertion and `buggify!` failpoint was reached and
    /// true, over every seed.
    pub report: coverage::Report,
}

/// Appends `sweep` of the test `name` to its binary's file in `dir`.
pub(super) fn write_sweep(dir: &Path, name: &str, sweep: &Sweep) {
    let binary = env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "compio-sim".to_owned());
    let path = dir.join(format!("{binary}.jsonl"));
    let line = sweep_json(name, sweep);
    // One write per line, so the lines of tests that end at once don't mix.
    let written = std::fs::create_dir_all(dir).and_then(|()| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?
            .write_all(line.as_bytes())
    });
    if let Err(e) = written {
        panic!(
            "compio-sim: cannot write the sweep of `{name}` to {}: {e}",
            path.display()
        );
    }
}

/// The JSON line, ending in a newline, that
/// [`Config::report_dir`](super::Config::report_dir) writes.
fn sweep_json(name: &str, sweep: &Sweep) -> String {
    let assertions: Vec<String> = sweep
        .report
        .sites()
        .iter()
        .map(|(site, counts)| {
            let kind = if counts.always { "always" } else { "sometimes" };
            format!(
                "{}:{{\"kind\":\"{kind}\",\"reached\":{},\"true\":{},\"runs\":{},\"runs_true\":{}}}",
                json_string(site),
                counts.reached,
                counts.hit,
                counts.runs,
                counts.runs_hit
            )
        })
        .collect();
    let failpoints: Vec<String> = sweep
        .report
        .buggify()
        .iter()
        .map(|(site, counts)| {
            format!(
                "{}:{{\"reached\":{},\"fired\":{},\"runs\":{},\"runs_fired\":{}}}",
                json_string(site),
                counts.reached,
                counts.hit,
                counts.runs,
                counts.runs_hit
            )
        })
        .collect();
    format!(
        "{{\"test\":{},\"seeds\":{{\"start\":{},\"end\":{}}},\"assertions\":{{{}}},\"buggify\":{{{}}}}}\n",
        json_string(name),
        sweep.seeds.start,
        sweep.seeds.end,
        assertions.join(","),
        failpoints.join(",")
    )
}

/// `text` as a JSON string, quoted and escaped.
pub(super) fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
