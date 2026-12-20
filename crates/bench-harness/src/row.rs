// Project:   bench-harness
// File:      crates/bench-harness/src/row.rs
// Purpose:   The BENCH_ROW line both the inventory and teardown write
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The crate docs list the fields, under "Row format". A reader of rows takes the prefix, the
//! rows file's variable and the id and key forms from here.

use std::io::Write;
use std::sync::Once;

use serde_json::{Value, json};

use crate::arm::Meta;

/// What starts every row line, ahead of its JSON object.
pub const ROW_PREFIX: &str = "BENCH_ROW ";

/// The file a run collects each arm's observed row in, because Gungraun captures a perf run's stdout.
pub const ROWS_VAR: &str = "BENCH_ROWS_FILE";

/// Says once a process that a plain `cargo bench` (no rows file, or an empty one) records no rows.
pub(crate) static ROWS_UNSET: Once = Once::new();

/// Whether this run records rows: `BENCH_ROWS_FILE` is set and not empty.
#[must_use]
pub fn rows_recorded() -> bool {
    std::env::var_os(ROWS_VAR).is_some_and(|rows| !rows.is_empty())
}

/// The name Gungraun gives an arm's bench id: the arm's name as a Rust identifier.
#[must_use]
pub fn bench_id(arm: &str) -> String {
    arm.replace('-', "_")
}

/// The id a row of `arm` in `workload` is keyed by, as the inventory writes it.
#[must_use]
pub fn row_id(workload: &str, arm: &str) -> String {
    format!("{workload}/{}", bench_id(arm))
}

/// The key of an arm's Gungraun result: its module path, then its bench id.
#[must_use]
pub fn bench_key(module: &str, function: &str, arm: &str) -> String {
    format!("{module}::{function}::{}", bench_id(arm))
}

/// One `BENCH_ROW ` line in the crate's row format, `record` naming its kind and `extra` its own fields.
pub(crate) fn line(m: &Meta, workload: &str, class: &str, record: &str, extra: Value) -> String {
    let id = row_id(workload, &m.name);
    let unit = format!("{:?}", m.unit).to_lowercase();
    let mut row = json!({
        "record": record, "id": id, "kind": "w", "tool": "gungraun", "build_class": class,
        "n": m.n, "b": m.b, "unit": unit, "path_label": m.path, "arm": m.name, "workload": workload,
    });
    if m.diagnosis_n {
        row["diagnosis_n"] = json!(true);
    }
    if let (Some(row), Value::Object(extra)) = (row.as_object_mut(), extra) {
        row.extend(extra);
    }
    format!("{ROW_PREFIX}{row}")
}

/// `row` and its newline in one write, so rows from two processes never share a line.
pub(crate) fn append_row(out: &mut impl Write, row: &str) -> std::io::Result<()> {
    out.write_all(format!("{row}\n").as_bytes())
}
