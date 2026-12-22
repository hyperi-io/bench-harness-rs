// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/record.rs
// Purpose:   The BENCH_ROW records a bench prints, and one run of one side's arms merged from them
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The `BENCH_ROW` records a bench prints, and one run of one side's arms merged from them.
//!
//! The harness's crate docs list every field. A field this command doesn't read is ignored, so a
//! newer harness's rows still parse.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU64;
use std::ops::Deref;

use bench_harness::row::ROW_PREFIX;
use bench_harness::verdict::{Cpu, Host};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};

/// Text with something in it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct Name(String);

impl TryFrom<String> for Name {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.is_empty() {
            Err("is empty")
        } else {
            Ok(Self(text))
        }
    }
}

impl Deref for Name {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// A fingerprint or a digest: a number from the harness, either from a command source.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(untagged)]
pub enum Print {
    /// A number.
    Number(u64),
    /// Text.
    Text(String),
}

impl fmt::Display for Print {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(number) => number.fmt(f),
            Self::Text(text) => f.write_str(text),
        }
    }
}

/// An `inventory` record: an arm as its bench declares it, before any arm runs.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is one of the record's own flags"
)]
pub struct Declared {
    /// `<workload>/<arm>`.
    pub id: Name,
    /// Iterations a run.
    pub n: NonZeroU64,
    /// Operations an iteration.
    pub b: NonZeroU64,
    /// What one operation is.
    pub unit: Name,
    /// The workload.
    pub workload: Name,
    /// The key of the arm's gungraun result.
    pub bench_key: Option<Name>,
    /// The workload's drift check.
    #[serde(default)]
    pub control: bool,
    /// One iteration a process, counted cold.
    #[serde(default)]
    pub cold: bool,
    /// Whether setup can rewind the workload.
    pub resettable: Option<bool>,
    /// Whether a busy sibling can move the count, unknown from an older harness.
    pub interference_sensitive: Option<bool>,
    /// The worker threads' names.
    #[serde(default)]
    threads: Vec<String>,
    #[serde(default)]
    diagnosis_n: bool,
}

/// An `observed` record: what an arm's teardown saw.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Observed {
    /// The arm.
    pub id: Name,
    /// The selected records.
    pub fingerprint: Print,
    /// One iteration's committed digest, `None` on a pending arm.
    pub expect: Option<Print>,
    /// The workload's state when counting starts.
    pub state_digest: Option<Print>,
    /// And when it ends.
    pub end_state_digest: Option<Print>,
    /// The cold flag as teardown saw it.
    pub cold: Option<bool>,
    /// The warm iteration's instructions.
    pub warm_count: Option<u64>,
    /// The pinned CPUs, empty from a harness that records none.
    #[serde(default, deserialize_with = "cpus")]
    pub cpus: Vec<Cpu>,
    /// The host.
    #[serde(default, deserialize_with = "host")]
    pub host: Option<Host>,
    #[serde(default)]
    diagnosis_n: bool,
}

/// A `result` record, or a line with no `record`: a value a command source measured.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Measured {
    /// The arm.
    pub id: Name,
    /// Iterations a run.
    pub n: NonZeroU64,
    /// Operations an iteration.
    pub b: NonZeroU64,
    /// What one operation is.
    pub unit: Name,
    /// What it counts.
    pub metric: Name,
    /// The metric for one operation.
    pub value: f64,
    /// The selected records.
    pub fingerprint: Option<Print>,
    #[serde(default)]
    diagnosis_n: bool,
}

/// Which record a line holds.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Inventory,
    Observed,
    #[default]
    Result,
}

#[derive(Deserialize)]
struct Tag {
    #[serde(default)]
    record: Kind,
}

/// A pinned CPU as a row writes it. Both sibling fields are written, null together without SMT.
#[derive(Deserialize)]
struct RowCpu {
    cpu: usize,
    interval_ticks: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    sibling_cpu: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    sibling_busy_ticks: Option<u64>,
}

fn cpus<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Cpu>, D::Error> {
    Vec::<RowCpu>::deserialize(from)?
        .into_iter()
        .map(|row| {
            if row.sibling_cpu.is_some() != row.sibling_busy_ticks.is_some() {
                return Err(D::Error::custom(
                    "sibling_cpu and sibling_busy_ticks are neither both null nor both set",
                ));
            }
            Ok(Cpu::new(
                row.cpu,
                row.sibling_cpu,
                row.interval_ticks,
                row.sibling_busy_ticks,
            ))
        })
        .collect()
}

fn host<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Host>, D::Error> {
    let host = Option::<Host>::deserialize(from)?;
    let missing = host.as_ref().and_then(|host| {
        ["hostname", "cpu_model", "kernel"]
            .into_iter()
            .find(|part| !host.contains_key(*part))
    });
    missing.map_or(Ok(host), |part| Err(D::Error::missing_field(part)))
}

/// One arm of one run: the last record of each kind, and its value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Arm {
    /// The source that ran it.
    pub source: String,
    /// Its inventory record.
    pub declared: Option<Declared>,
    /// What teardown saw.
    pub observed: Option<Observed>,
    /// What a command source measured.
    pub measured: Option<Measured>,
    /// One operation's count, `None` when it wasn't read.
    pub value: Option<f64>,
}

impl Arm {
    /// Iterations a run.
    #[must_use]
    pub fn n(&self) -> Option<NonZeroU64> {
        self.declared
            .as_ref()
            .map(|row| row.n)
            .or_else(|| self.measured.as_ref().map(|row| row.n))
    }

    /// Whether the inventory marks it cold.
    #[must_use]
    pub fn is_cold(&self) -> bool {
        self.declared.as_ref().is_some_and(|row| row.cold)
    }

    /// What its value counts.
    #[must_use]
    pub fn metric(&self) -> &str {
        self.measured
            .as_ref()
            .map_or("instructions", |row| &row.metric)
    }

    /// Its workload, empty with no inventory record.
    #[must_use]
    pub fn workload(&self) -> &str {
        self.declared.as_ref().map_or("", |row| &row.workload)
    }

    /// The records it selected.
    #[must_use]
    pub const fn fingerprint(&self) -> Option<&Print> {
        match (&self.observed, &self.measured) {
            (Some(row), _) => Some(&row.fingerprint),
            (None, Some(row)) => row.fingerprint.as_ref(),
            (None, None) => None,
        }
    }

    /// `newer`'s records over these.
    pub fn merge(&mut self, newer: Self) {
        self.source = newer.source;
        self.declared = newer.declared.or_else(|| self.declared.take());
        self.observed = newer.observed.or_else(|| self.observed.take());
        self.measured = newer.measured.or_else(|| self.measured.take());
        self.value = newer.value.or(self.value);
    }
}

/// One run of one side, by row id.
pub type SideRun = BTreeMap<String, Arm>;

fn read<T: DeserializeOwned>(row: &str) -> Result<T, String> {
    serde_json::from_str(row).map_err(|why| format!("{why} in the BENCH_ROW {row}"))
}

/// Refuses a row from a run whose `BENCH_N` replaced the declared N.
fn gate_reading(id: &str, diagnosis_n: bool) -> Result<(), String> {
    if diagnosis_n {
        return Err(format!(
            "{id} is from a diagnosis run (BENCH_N), not a gate reading"
        ));
    }
    Ok(())
}

fn arm<'a>(run: &'a mut SideRun, source: &str, id: &str) -> &'a mut Arm {
    let arm = run.entry(id.to_owned()).or_default();
    source.clone_into(&mut arm.source);
    arm
}

/// Merges an arm's inventory record into `run`.
fn declare(run: &mut SideRun, source: &str, row: Declared) -> Result<(), String> {
    let id: &str = &row.id;
    gate_reading(id, row.diagnosis_n)?;
    if row.interference_sensitive == Some(false) && !row.threads.is_empty() {
        return Err(format!(
            "{id} declares worker threads {:?} and interference_sensitive false",
            row.threads
        ));
    }
    if row.cold && row.n.get() != 1 {
        return Err(format!(
            "{id} is cold with n {}: a cold arm runs n 1",
            row.n
        ));
    }
    let arm = arm(run, source, id);
    arm.declared = Some(row);
    Ok(())
}

/// Merges `source`'s inventory file into `run`, one record a line, the prefix optional.
///
/// # Errors
///
/// A line isn't an inventory record, is from a diagnosis run, declares an insensitive arm with
/// threads, or a cold arm whose N isn't 1.
pub fn inventory(run: &mut SideRun, source: &str, text: &str) -> Result<(), String> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .try_for_each(|line| {
            let row = read(line.strip_prefix(ROW_PREFIX).unwrap_or(line))?;
            declare(run, source, row)
        })
}

/// Merges the `BENCH_ROW` lines `source` printed into `run`, skipping every other line.
///
/// # Errors
///
/// A record doesn't parse, is from a diagnosis run, or fails [`inventory`]'s checks.
pub fn collect(run: &mut SideRun, source: &str, text: &str) -> Result<(), String> {
    for row in text
        .lines()
        .filter_map(|line| line.strip_prefix(ROW_PREFIX))
    {
        match read::<Tag>(row)?.record {
            Kind::Inventory => declare(run, source, read(row)?)?,
            Kind::Observed => {
                let row: Observed = read(row)?;
                gate_reading(&row.id, row.diagnosis_n)?;
                let arm = arm(run, source, &row.id);
                arm.observed = Some(row);
            }
            Kind::Result => {
                let row: Measured = read(row)?;
                gate_reading(&row.id, row.diagnosis_n)?;
                let arm = arm(run, source, &row.id);
                arm.value = Some(row.value);
                arm.measured = Some(row);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use serde_json::{Value, json};

    use super::*;

    fn merged(mut base: Value, extra: &Value) -> Value {
        for (key, value) in extra.as_object().expect("an object") {
            let fields = base.as_object_mut().expect("an object");
            if value == "gone" {
                fields.remove(key);
            } else {
                fields.insert(key.clone(), value.clone());
            }
        }
        base
    }

    fn inventory_row(extra: &Value) -> Value {
        merged(
            json!({"record": "inventory", "id": "W1/a", "kind": "w", "tool": "gungraun",
                   "build_class": "bench", "n": 1000, "b": 2, "unit": "record", "workload": "W1",
                   "bench_key": "instr::w1::a", "threads": [], "view_id": "none"}),
            extra,
        )
    }

    fn observed_row(extra: &Value) -> Value {
        merged(
            json!({"record": "observed", "id": "W1/a", "fingerprint": 7, "expect": 9,
                   "warm_count": 10, "state_digest": 0,
                   "cpus": [{"cpu": 0, "sibling_cpu": 1, "interval_ticks": 400, "sibling_busy_ticks": 2}],
                   "host": {"hostname": "h", "cpu_model": "m", "kernel": ""}}),
            extra,
        )
    }

    fn result_row(extra: &Value) -> Value {
        merged(
            json!({"id": "W1/a", "kind": "instructions", "tool": "perf", "build_class": "release",
                   "n": 1000, "b": 64, "unit": "record", "metric": "instructions", "value": 123.5}),
            extra,
        )
    }

    fn collected(rows: &[Value]) -> Result<SideRun, String> {
        let mut text = "gungraun prints this\n".to_owned();
        for row in rows {
            writeln!(text, "{ROW_PREFIX}{row}").unwrap();
        }
        let mut run = SideRun::new();
        collect(&mut run, "app", &text).map(|()| run)
    }

    #[test]
    fn an_arms_records_merge_and_a_newer_one_replaces_its_kind() {
        let run = collected(&[
            inventory_row(&json!({"cold": true, "n": 1, "note": "a newer harness's field"})),
            observed_row(&json!({"fingerprint": "text"})),
            observed_row(&json!({"warm_count": null})),
            result_row(&json!({"id": "vs/crate", "metric": "cycles", "fingerprint": 3})),
        ])
        .expect("good rows");
        let arm = &run["W1/a"];
        assert_eq!(
            (arm.source.as_str(), arm.is_cold(), arm.metric()),
            ("app", true, "instructions")
        );
        assert_eq!(arm.n().map(NonZeroU64::get), Some(1));
        assert_eq!(arm.fingerprint(), Some(&Print::Number(7)));
        let observed = arm.observed.as_ref().expect("an observed row");
        assert_eq!(observed.warm_count, None);
        assert_eq!(observed.cpus, [Cpu::new(0, Some(1), 400, Some(2))]);
        let command = &run["vs/crate"];
        assert_eq!(
            (command.metric(), command.value, command.fingerprint()),
            ("cycles", Some(123.5), Some(&Print::Number(3)))
        );
    }

    /// An inventory file's lines are records whether or not they name themselves.
    #[test]
    fn an_inventory_file_may_leave_out_the_prefix_and_the_record_name() {
        let text = format!(
            "{}\n\n{ROW_PREFIX}{}\n",
            inventory_row(&json!({"record": "gone"})),
            inventory_row(&json!({"id": "W1/b"}))
        );
        let mut run = SideRun::new();
        inventory(&mut run, "app", &text).expect("two arms");
        assert_eq!(run.keys().collect::<Vec<_>>(), ["W1/a", "W1/b"]);
        assert!(inventory(&mut run, "app", "[1]").is_err());
    }

    #[test]
    fn a_bad_row_is_refused_and_named() {
        let half = json!({"cpus": [{"cpu": 0, "interval_ticks": 1, "sibling_cpu": null,
                                    "sibling_busy_ticks": 3}]});
        let cases = [
            (
                inventory_row(&json!({"n": 0})),
                "invalid value: integer `0`, expected a nonzero u64",
            ),
            (
                inventory_row(&json!({"b": 1.5})),
                "invalid type: floating point `1.5`",
            ),
            (inventory_row(&json!({"id": ""})), "is empty"),
            (
                inventory_row(&json!({"unit": "gone"})),
                "missing field `unit`",
            ),
            (
                inventory_row(&json!({"cold": 1})),
                "invalid type: integer `1`, expected a boolean",
            ),
            (
                inventory_row(&json!({"cold": true})),
                "W1/a is cold with n 1000: a cold arm runs n 1",
            ),
            (
                inventory_row(&json!({"threads": ["w"], "interference_sensitive": false})),
                "W1/a declares worker threads [\"w\"]",
            ),
            (
                inventory_row(&json!({"diagnosis_n": true})),
                "W1/a is from a diagnosis run",
            ),
            (
                observed_row(&json!({"fingerprint": "gone"})),
                "missing field `fingerprint`",
            ),
            (
                observed_row(&json!({"cpus": [{"cpu": 0, "interval_ticks": 1}]})),
                "missing field `sibling_cpu`",
            ),
            (observed_row(&half), "neither both null nor both set"),
            (
                observed_row(&json!({"host": {"hostname": "h", "cpu_model": "m"}})),
                "missing field `kernel`",
            ),
            (
                result_row(&json!({"value": true})),
                "invalid type: boolean `true`, expected f64",
            ),
            (
                result_row(&json!({"record": "teardown"})),
                "unknown variant `teardown`",
            ),
        ];
        for (row, want) in cases {
            let why = collected(std::slice::from_ref(&row)).expect_err("a bad row");
            assert!(why.contains(want), "{row}: {why}");
        }
        let mut run = SideRun::new();
        let why = collect(&mut run, "app", "BENCH_ROW {not json").expect_err("not JSON");
        assert!(why.ends_with("in the BENCH_ROW {not json"), "{why}");
    }
}
