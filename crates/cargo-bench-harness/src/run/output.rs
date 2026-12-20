// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/output.rs
// Purpose:   A run's directory: its record, reads, invocations, verdict lines and table
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A run's directory, `runs/<run_id>/`: `run.json`, `reads.json`, `invocations.jsonl`, one verdict
//! line a row in `verdicts.jsonl`, and `table.md`.
//!
//! The formats are exploratory: nothing promises they stay as they are.

use std::fs;
use std::io::Read;
use std::path::Path;

use bench_harness::verdict::{Line, RowKind, is_win};
use serde_json::{Value, json};

use super::compare::{Extra, Outcome};

/// A run id: the UTC start to the second and six hex digits, as hyperi-ci names runs.
#[must_use]
pub fn run_id(started: jiff::Timestamp) -> String {
    let mut random = [0_u8; 3];
    if let Ok(mut source) = fs::File::open("/dev/urandom") {
        source.read_exact(&mut random).ok();
    }
    format!(
        "{}-{}",
        started.strftime("%Y%m%dT%H%M%SZ"),
        crate::bundle::sums::hex(&random)
    )
}

const fn kind(line: &Line) -> &'static str {
    match line.kind {
        RowKind::Whole => "whole",
        RowKind::Net => "net",
        RowKind::Sink => "sink",
    }
}

/// One row's verdict line.
#[must_use]
pub fn verdict_line(line: &Line, extra: &Extra) -> Value {
    json!({
        "id": line.id, "row_kind": kind(line), "metric": extra.metric, "cold": extra.cold,
        "status": line.status, "verdict": line.verdict, "win": is_win(&line.verdict),
        "gate": extra.gate, "control_id": extra.control_id,
        "control_delta_pct": extra.control_delta_pct, "unit": extra.unit, "n": line.n,
        "b": extra.b, "before": line.before, "after": line.after, "delta_pct": line.delta_pct,
        "delta_min": line.delta_min, "delta_max": line.delta_max, "pairs": line.pairs,
        "recheck_delta_pct": line.recheck_delta_pct, "sink_arm": line.sink_arm,
        "noise_floor": line.noise_floor, "build_floor": line.build_floor,
        "net_floor": line.net_floor, "fingerprint": extra.fingerprint,
        "expect_before": extra.expect[0], "expect_after": extra.expect[1],
        "view_id_before": line.view_id_before, "view_id_after": line.view_id_after,
        "failed": extra.failed,
    })
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// The rows as a markdown table, with each row's workload control and its change.
#[must_use]
pub fn table(outcome: &Outcome) -> String {
    let mut lines = vec![
        "| Arm | Row | Verdict | Change % | Range % | Before | After | Floor % | Control | Control % | Status |".to_owned(),
        "|---|---|---|---|---|---|---|---|---|---|---|".to_owned(),
    ];
    for (line, extra) in outcome.lines.iter().zip(&outcome.extras) {
        let range = if line.delta_min.is_empty() {
            String::new()
        } else {
            format!("{} to {}", line.delta_min, line.delta_max)
        };
        let floor = if line.kind == RowKind::Net {
            &line.net_floor
        } else {
            &line.noise_floor
        };
        lines.push(format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell(&line.id),
            kind(line),
            cell(&line.verdict),
            line.delta_pct,
            range,
            line.before,
            line.after,
            floor,
            cell(&extra.control_id),
            extra.control_delta_pct,
            cell(&line.status)
        ));
    }
    lines.join("\n") + "\n"
}

/// Writes `value` as JSON to `path`.
///
/// # Errors
///
/// The file can't be written.
pub fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|why| why.to_string())?;
    fs::write(path, text + "\n").map_err(|why| format!("{}: {why}", path.display()))
}

/// Writes the run's directory: the record, the reads, the invocations, the verdict lines and the
/// table.
///
/// # Errors
///
/// A file can't be written.
pub fn write_run(
    dir: &Path,
    record: &Value,
    reads: Vec<Value>,
    invocations: &[Value],
    outcome: &Outcome,
) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|why| format!("{}: {why}", dir.display()))?;
    write_json(&dir.join("run.json"), record)?;
    let mut log = record.clone();
    log["reads"] = Value::Array(reads);
    write_json(&dir.join("reads.json"), &log)?;
    let lines = |values: &mut dyn Iterator<Item = Value>| -> String {
        values.map(|value| value.to_string() + "\n").collect()
    };
    let path = dir.join("invocations.jsonl");
    fs::write(&path, lines(&mut invocations.iter().cloned()))
        .map_err(|why| format!("{}: {why}", path.display()))?;
    let path = dir.join("verdicts.jsonl");
    let mut verdicts = outcome
        .lines
        .iter()
        .zip(&outcome.extras)
        .map(|(line, extra)| verdict_line(line, extra));
    fs::write(&path, lines(&mut verdicts)).map_err(|why| format!("{}: {why}", path.display()))?;
    let path = dir.join("table.md");
    fs::write(&path, table(outcome)).map_err(|why| format!("{}: {why}", path.display()))
}
