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

use serde_json::{Value, json};

use super::compare::Row;
use crate::bundle::out::RUNS;
use crate::error::{Error, at};
use crate::verdict::Verdict;

/// What a run says under its table, since a reader of the table alone would take it for a gate.
pub const EXPLORATORY: &str =
    "Exploratory: the floors come from this run alone, so no verdict here gates a change.";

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

/// One row's verdict line, its numbers in full.
#[must_use]
pub fn verdict_line(row: &Row) -> Value {
    let (deltas, control) = (row.deltas.as_ref(), row.control.as_ref());
    json!({
        "id": row.id, "workload": row.workload, "metric": row.metric, "unit": row.unit,
        "n": row.n, "b": row.b, "cold": row.cold, "before": row.before, "after": row.after,
        "delta_pct": deltas.map(|deltas| deltas.median),
        "delta_min": deltas.map(|deltas| deltas.low),
        "delta_max": deltas.map(|deltas| deltas.high),
        "pairs": deltas.map(|deltas| &deltas.pairs), "recheck_delta_pct": row.recheck,
        "noise_floor": row.floors.map(|floors| floors.noise),
        "build_floor": row.floors.and_then(|floors| floors.build),
        "control_id": control.map(|control| &control.id),
        "control_delta_pct": control.and_then(|control| control.change),
        "exploratory": true, "verdict": row.verdict_text(),
        "win": row.failed.is_none() && row.builds.is_empty()
            && row.verdict.as_ref().is_some_and(Verdict::is_win),
        "notes": row.notes, "failed": row.failed,
    })
}

/// The rows as a markdown table, with each row's workload control and its change.
#[must_use]
pub fn table(rows: &[Row]) -> String {
    let cell = |text: &str| text.replace('|', "\\|");
    let percent = |value: Option<f64>| value.map_or_default(|value| format!("{value:+.3}"));
    let count = |value: Option<f64>| value.map_or_default(|value| format!("{value:.1}"));
    let mut text = "\
| Arm | Verdict | Change % | Range % | Before | After | Floor % | Control | Control % | Notes |
|---|---|---|---|---|---|---|---|---|---|
"
    .to_owned();
    for row in rows {
        let (deltas, control) = (row.deltas.as_ref(), row.control.as_ref());
        let _ = writeln!(
            text,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell(&row.id),
            cell(&row.outcome()),
            percent(deltas.map(|deltas| deltas.median)),
            deltas.map_or_default(|deltas| format!("{:+.3} to {:+.3}", deltas.low, deltas.high)),
            count(row.before),
            count(row.after),
            row.floors
                .map_or_default(|floors| format!("{:.3}", floors.larger())),
            control.map_or_default(|control| cell(&control.id)),
            percent(control.and_then(|control| control.change)),
            cell(&row.notes.join("; "))
        );
    }
    let _ = writeln!(text, "\n{EXPLORATORY}");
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
