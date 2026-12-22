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

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use bench_harness::verdict::is_win;
use serde_json::{Value, json};

use super::compare::Row;
use crate::bundle::out::RUNS;
use crate::error::{Error, at};

/// A new directory `out/runs/<run_id>`, which stays. The run id is the UTC start to the second and
/// six characters no other run there has.
///
/// # Errors
///
/// It can't be made.
pub fn run_dir(out: &Path, started: jiff::Timestamp) -> Result<PathBuf, Error> {
    let runs = out.join(RUNS);
    fs::create_dir_all(&runs).map_err(at(&runs))?;
    let dir = tempfile::Builder::new()
        .prefix(&format!("{}-", started.strftime("%Y%m%dT%H%M%SZ")))
        .permissions(fs::Permissions::from_mode(0o777))
        .tempdir_in(&runs)
        .map_err(at(&runs))?;
    Ok(dir.keep())
}

/// One row's verdict line.
#[must_use]
pub fn verdict_line(row: &Row) -> Value {
    let line = &row.line;
    json!({
        "id": line.id, "metric": row.metric, "cold": row.cold, "status": line.status,
        "verdict": line.verdict, "win": is_win(&line.verdict), "gate": row.gate,
        "control_id": row.control_id, "control_delta_pct": row.control_delta_pct,
        "unit": row.unit, "n": line.n, "b": row.b, "before": line.before, "after": line.after,
        "delta_pct": line.delta_pct, "delta_min": line.delta_min, "delta_max": line.delta_max,
        "pairs": line.pairs, "recheck_delta_pct": line.recheck_delta_pct,
        "noise_floor": line.noise_floor, "build_floor": line.build_floor,
        "fingerprint": row.fingerprint, "expect_before": row.expect[0],
        "expect_after": row.expect[1], "failed": row.failed,
    })
}

/// The rows as a markdown table, with each row's workload control and its change.
#[must_use]
pub fn table(rows: &[Row]) -> String {
    let cell = |text: &str| text.replace('|', "\\|");
    let mut text = "\
| Arm | Verdict | Change % | Range % | Before | After | Floor % | Control | Control % | Status |
|---|---|---|---|---|---|---|---|---|---|
"
    .to_owned();
    for row in rows {
        let line = &row.line;
        let range = if line.delta_min.is_empty() {
            String::new()
        } else {
            format!("{} to {}", line.delta_min, line.delta_max)
        };
        let _ = writeln!(
            text,
            "| {} | {} | {} | {range} | {} | {} | {} | {} | {} | {} |",
            cell(&line.id),
            cell(&line.verdict),
            line.delta_pct,
            line.before,
            line.after,
            line.noise_floor,
            cell(&row.control_id),
            row.control_delta_pct,
            cell(&line.status)
        );
    }
    text
}

/// Writes into the run's directory: the record, the reads, the invocations, the verdict lines and
/// the table.
///
/// # Errors
///
/// A file can't be written.
pub fn write_run(
    dir: &Path,
    record: &Value,
    reads: Vec<Value>,
    invocations: &[Value],
    rows: &[Row],
) -> Result<(), Error> {
    let lines = |values: Vec<Value>| {
        let mut text = String::new();
        for value in values {
            let _ = writeln!(text, "{value}");
        }
        text
    };
    let mut log = record.clone();
    log["reads"] = Value::Array(reads);
    for (name, text) in [
        ("run.json", format!("{record:#}\n")),
        ("reads.json", format!("{log:#}\n")),
        ("invocations.jsonl", lines(invocations.to_vec())),
        (
            "verdicts.jsonl",
            lines(rows.iter().map(verdict_line).collect()),
        ),
        ("table.md", table(rows)),
    ] {
        let path = dir.join(name);
        fs::write(&path, text).map_err(at(&path))?;
    }
    Ok(())
}
