// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/record.rs
// Purpose:   The BENCH_ROW records a bench prints, and one run of one side's arms read from them
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The `BENCH_ROW` records a bench prints, and one run of one side's arms read from them.
//!
//! The harness's crate docs list every field. A field this command doesn't read is ignored, so a
//! newer harness's rows still parse. A record that repeats another is an error, because either of the
//! two could be the wrong one.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::num::NonZeroU64;
use std::ops::Deref;

use bench_harness::internal::ROW_PREFIX;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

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
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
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

/// What one run of an arm does, which every record says.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Work {
    /// Iterations a run.
    pub n: NonZeroU64,
    /// Records an iteration.
    pub b: NonZeroU64,
    /// What one operation is.
    pub unit: Name,
    /// What ran it.
    pub tool: Name,
    /// The build's label, its cargo profile.
    pub build_class: Name,
}

impl Work {
    /// The operations a run counts: N times B records, or N batches or prepares. `None` for a unit the
    /// harness doesn't have, or a product past 2^64.
    #[must_use]
    pub fn operations(&self) -> Option<u64> {
        match &*self.unit {
            "record" => self.n.get().checked_mul(self.b.get()),
            "batch" | "prepare" => Some(self.n.get()),
            _ => None,
        }
    }
}

const fn yes() -> bool {
    true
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
    /// What it does.
    #[serde(flatten)]
    pub work: Work,
    /// The workload.
    pub workload: Name,
    /// The key of the arm's gungraun result.
    pub bench_key: Option<Name>,
    /// Whether a run without it fails.
    #[serde(default = "yes")]
    pub required: bool,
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

/// A CPU a run was pinned to, with its ticks over the counted interval.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Cpu {
    /// The CPU.
    pub cpu: usize,
    /// Its ticks over the interval.
    pub interval_ticks: u64,
    /// Its SMT sibling, `null` without SMT.
    #[serde(deserialize_with = "Option::deserialize")]
    pub sibling_cpu: Option<usize>,
    /// The sibling's busy ticks over the interval, `null` without one.
    #[serde(deserialize_with = "Option::deserialize")]
    pub sibling_busy_ticks: Option<u64>,
}

/// The host a run measured on. A part that can't be read is empty.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Host {
    /// Its name.
    pub hostname: String,
    /// The pinned CPU's model.
    pub cpu_model: String,
    /// The kernel's release.
    pub kernel: String,
}

impl Host {
    /// Whether every part was read.
    #[must_use]
    pub fn is_readable(&self) -> bool {
        let parts = [&self.hostname, &self.cpu_model, &self.kernel];
        parts.into_iter().all(|part| !part.is_empty())
    }
}

/// An `observed` record: what an arm's teardown saw.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Observed {
    /// The arm.
    pub id: Name,
    /// What it did.
    #[serde(flatten)]
    pub work: Work,
    /// The selected records.
    pub fingerprint: Print,
    /// The records the run completed.
    pub count: u64,
    /// One iteration's committed digest, `None` on a pending arm.
    pub expect: Option<Print>,
    /// Whether teardown checked the run against it.
    pub digest_checked: bool,
    /// The workload's state when counting starts.
    pub state_digest: Option<Print>,
    /// And when it ends.
    pub end_state_digest: Option<Print>,
    /// The cold flag as teardown saw it.
    pub cold: Option<bool>,
    /// The warm iteration's instructions.
    pub warm_count: Option<u64>,
    /// The pinned CPUs, empty from a harness that records none.
    #[serde(default)]
    pub cpus: Vec<Cpu>,
    /// The host.
    pub host: Option<Host>,
    #[serde(default)]
    diagnosis_n: bool,
}

/// A `result` record, or a line with no `record`: a value a command source measured.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Measured {
    /// The arm.
    pub id: Name,
    /// What it did.
    #[serde(flatten)]
    pub work: Work,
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

/// One arm of one run: a record of each kind it has, and its value.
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
    /// What a run of it does, as its result has it before its inventory.
    #[must_use]
    pub fn work(&self) -> Option<&Work> {
        let measured = self.measured.as_ref().map(|row| &row.work);
        measured.or_else(|| self.declared.as_ref().map(|row| &row.work))
    }

    /// Whether the inventory marks it cold.
    #[must_use]
    pub fn is_cold(&self) -> bool {
        self.declared.as_ref().is_some_and(|row| row.cold)
    }

    /// Whether a run without it fails.
    #[must_use]
    pub fn is_required(&self) -> bool {
        self.declared.as_ref().is_none_or(|row| row.required)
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
    pub fn fingerprint(&self) -> Option<&Print> {
        let seen = self.observed.as_ref().map(|row| &row.fingerprint);
        seen.or_else(|| self.measured.as_ref()?.fingerprint.as_ref())
    }
}

/// One run of one side, by row id.
pub type SideRun = BTreeMap<String, Arm>;

fn read<T: DeserializeOwned>(row: &str) -> Result<T, String> {
    serde_json::from_str(row).map_err(|why| format!("{why} in the BENCH_ROW {row}"))
}

/// Why an inventory record can't be counted.
fn miscounted(row: &Declared) -> Option<String> {
    let (work, threads) = (&row.work, &row.threads);
    if row.interference_sensitive == Some(false) && !threads.is_empty() {
        Some(format!(
            "declares worker threads {threads:?} and interference_sensitive false"
        ))
    } else if row.cold && work.n.get() != 1 {
        Some(format!("is cold with n {}: a cold arm runs n 1", work.n))
    } else if work.operations().is_none() {
        let unit = &*work.unit;
        Some(format!(
            "has the unit {unit:?}, not record, batch or prepare"
        ))
    } else {
        None
    }
}

/// Why what teardown saw is no measured run of the arm.
fn unchecked(row: &Observed) -> Option<String> {
    let (n, b, count) = (row.work.n, row.work.b, row.count);
    let halved = |cpu: &Cpu| cpu.sibling_cpu.is_some() != cpu.sibling_busy_ticks.is_some();
    if row.cpus.iter().any(halved) {
        Some("has a sibling CPU or its ticks, not both".to_owned())
    } else if n.checked_mul(b).is_none_or(|want| want.get() != count) {
        Some(format!("completed {count} records, not N x B, {n} x {b}"))
    } else if row.digest_checked != row.expect.is_some() {
        let checked = row.digest_checked;
        let expect = row.expect.as_ref().map(Print::to_string);
        Some(format!(
            "has digest_checked {checked} with the digest {expect:?} to check"
        ))
    } else {
        None
    }
}

/// `run`'s arm `id`, of a record that a `BENCH_N` run didn't write.
fn arm<'a>(
    run: &'a mut SideRun,
    source: &str,
    id: &str,
    diagnosis_n: bool,
) -> Result<&'a mut Arm, String> {
    if diagnosis_n {
        return Err(format!(
            "{id} is from a diagnosis run (BENCH_N), not a gate reading"
        ));
    }
    let arm = run.entry(id.to_owned()).or_default();
    source.clone_into(&mut arm.source);
    Ok(arm)
}

/// Puts `row` in its arm's `slot`, which one record alone may fill.
fn fill<T>(slot: &mut Option<T>, row: T, id: &str, kind: &str) -> Result<(), String> {
    match slot.replace(row) {
        None => Ok(()),
        Some(_) => Err(format!("{id} has two {kind} rows in one run")),
    }
}

/// The arms `source`'s `BENCH_ROW` lines name, in each of `texts` apart, so a file with no last
/// newline never hides the next one's first row. Every other line is skipped.
///
/// # Errors
///
/// A record doesn't parse, repeats another of its kind, is from a run whose `BENCH_N` replaced the
/// declared N, is an inventory row whose arm can't be counted, or is an observed row of a run that
/// completed other than N x B records or left its digest unchecked.
pub fn collect(source: &str, texts: &[String]) -> Result<SideRun, String> {
    let mut run = SideRun::new();
    let lines = texts.iter().flat_map(|text| text.lines());
    for text in lines.filter_map(|line| line.strip_prefix(ROW_PREFIX)) {
        match read::<Tag>(text)?.record {
            Kind::Inventory => {
                let row: Declared = read(text)?;
                let id = row.id.to_string();
                if let Some(why) = miscounted(&row) {
                    return Err(format!("{id} {why}"));
                }
                let arm = arm(&mut run, source, &id, row.diagnosis_n)?;
                fill(&mut arm.declared, row, &id, "inventory")?;
            }
            Kind::Observed => {
                let row: Observed = read(text)?;
                let id = row.id.to_string();
                if let Some(why) = unchecked(&row) {
                    return Err(format!("{id} {why}"));
                }
                let arm = arm(&mut run, source, &id, row.diagnosis_n)?;
                fill(&mut arm.observed, row, &id, "observed")?;
            }
            Kind::Result => {
                let row: Measured = read(text)?;
                let id = row.id.to_string();
                let arm = arm(&mut run, source, &id, row.diagnosis_n)?;
                arm.value = Some(row.value);
                fill(&mut arm.measured, row, &id, "result")?;
            }
        }
    }
    Ok(run)
}

/// The arms a command source printed in `text`, each with a value.
///
/// # Errors
///
/// As [`collect`], or there's no row, or an arm has no result, or one that isn't a number over 0.
pub fn measured(source: &str, text: String) -> Result<SideRun, String> {
    let run = collect(source, &[text])?;
    if run.is_empty() {
        return Err(format!("it printed no {ROW_PREFIX}line"));
    }
    for (id, arm) in &run {
        match arm.value {
            None => return Err(format!("{id} is in the inventory and has no result")),
            Some(value) if !(value.is_finite() && value > 0.0) => {
                return Err(format!("{id} measured {value}, which is no reading"));
            }
            Some(_) => {}
        }
    }
    Ok(run)
}

/// Adds the arms another invocation read to a side's `run`.
///
/// # Errors
///
/// An arm is in two sources, was counted already, or its inventory row changed.
pub fn absorb(run: &mut SideRun, more: SideRun) -> Result<(), String> {
    for (id, arm) in more {
        let mut known = match run.entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(arm);
                continue;
            }
            Entry::Occupied(known) => known,
        };
        let (id, old) = (known.key(), known.get());
        if old.source != arm.source {
            let (one, other) = (&old.source, &arm.source);
            return Err(format!("{id} is in two sources, {one} and {other}"));
        }
        if old.declared != arm.declared {
            return Err(format!("{id}'s inventory row changes between invocations"));
        }
        if arm.value.is_some() {
            if old.value.is_some() {
                return Err(format!("{id} was counted twice in one read"));
            }
            known.insert(arm);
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
            json!({"record": "observed", "id": "W1/a", "tool": "gungraun", "build_class": "bench",
                   "n": 1000, "b": 2, "unit": "record", "fingerprint": 7, "count": 2000, "expect": 9,
                   "digest_checked": true, "warm_count": 10, "state_digest": 0,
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

    fn printed(rows: &[Value]) -> String {
        let mut text = "gungraun prints this\n".to_owned();
        for row in rows {
            writeln!(text, "{ROW_PREFIX}{row}").unwrap();
        }
        text
    }

    #[test]
    fn an_arm_is_its_records_and_a_command_sources_arm_its_result() {
        // A text a file, and no newline ends one.
        let files = [
            inventory_row(&json!({"cold": true, "n": 1, "note": "a newer harness's field"})),
            observed_row(&json!({"fingerprint": "text"})),
            inventory_row(&json!({"id": "vs/crate"})),
            result_row(&json!({"id": "vs/crate", "metric": "cycles", "fingerprint": 3})),
        ]
        .map(|row| format!("{ROW_PREFIX}{row}"));
        let run = collect("app", &files).expect("good rows");
        let arm = &run["W1/a"];
        assert_eq!(
            (arm.source.as_str(), arm.is_cold(), arm.metric()),
            ("app", true, "instructions")
        );
        assert_eq!(arm.fingerprint(), Some(&Print::Text("text".to_owned())));
        let observed = arm.observed.as_ref().expect("an observed row");
        assert_eq!(observed.cpus[0].sibling_busy_ticks, Some(2));
        let host = observed.host.as_ref().expect("a host");
        assert!(!host.is_readable(), "{host:?}");
        let command = &run["vs/crate"];
        assert_eq!(
            (command.metric(), command.value, command.fingerprint()),
            ("cycles", Some(123.5), Some(&Print::Number(3)))
        );
        let ran = command.work().expect("its work");
        assert_eq!((&*ran.tool, ran.b.get()), ("perf", 64));
        assert!(arm.is_required() && command.is_required());
    }

    /// One operation is one record of N times B, one batch or one prepare.
    #[test]
    fn the_divisor_is_what_the_unit_counts() {
        for (unit, operations) in [("record", 2000), ("batch", 1000), ("prepare", 1000)] {
            let text = printed(&[inventory_row(&json!({ "unit": unit }))]);
            let run = collect("app", &[text]).expect("a row");
            let work = run["W1/a"].work().expect("its work");
            assert_eq!(work.operations(), Some(operations), "{unit}");
        }
    }

    #[test]
    fn a_bad_row_is_refused_and_named() {
        let half = json!({"cpus": [{"cpu": 0, "interval_ticks": 1, "sibling_cpu": null,
                                    "sibling_busy_ticks": 3}]});
        let none = json!({});
        let cases = [
            (
                vec![inventory_row(&json!({"n": 0}))],
                "invalid value: integer `0`, expected a nonzero u64",
            ),
            (
                vec![inventory_row(&json!({"b": 1.5}))],
                "invalid type: floating point `1.5`",
            ),
            (vec![inventory_row(&json!({"id": ""}))], "is empty"),
            (
                vec![inventory_row(&json!({"unit": "gone"}))],
                "missing field `unit`",
            ),
            (
                vec![inventory_row(&json!({"unit": "byte"}))],
                "W1/a has the unit \"byte\"",
            ),
            (
                vec![inventory_row(&json!({"cold": 1}))],
                "invalid type: integer `1`, expected a boolean",
            ),
            (
                vec![inventory_row(&json!({"cold": true}))],
                "W1/a is cold with n 1000: a cold arm runs n 1",
            ),
            (
                vec![inventory_row(
                    &json!({"threads": ["w"], "interference_sensitive": false}),
                )],
                "W1/a declares worker threads [\"w\"]",
            ),
            (
                vec![inventory_row(&json!({"diagnosis_n": true}))],
                "W1/a is from a diagnosis run",
            ),
            (
                vec![inventory_row(&none), inventory_row(&none)],
                "W1/a has two inventory rows in one run",
            ),
            (
                vec![observed_row(&none), observed_row(&none)],
                "W1/a has two observed rows in one run",
            ),
            (
                vec![result_row(&none), result_row(&json!({"value": 99.0}))],
                "W1/a has two result rows in one run",
            ),
            (
                vec![observed_row(&json!({"fingerprint": "gone"}))],
                "missing field `fingerprint`",
            ),
            (
                vec![observed_row(
                    &json!({"cpus": [{"cpu": 0, "interval_ticks": 1}]}),
                )],
                "missing field `sibling_cpu`",
            ),
            (vec![observed_row(&half)], "a sibling CPU or its ticks, not"),
            (
                vec![observed_row(&json!({"count": 1999}))],
                "W1/a completed 1999 records, not N x B, 1000 x 2",
            ),
            (
                vec![observed_row(&json!({"count": "gone"}))],
                "missing field `count`",
            ),
            (
                vec![observed_row(&json!({"digest_checked": false}))],
                "W1/a has digest_checked false with the digest Some(\"9\") to check",
            ),
            (
                vec![observed_row(&json!({"expect": null}))],
                "W1/a has digest_checked true with the digest None to check",
            ),
            (
                vec![observed_row(
                    &json!({"host": {"hostname": "h", "cpu_model": "m"}}),
                )],
                "missing field `kernel`",
            ),
            (
                vec![result_row(&json!({"value": true}))],
                "invalid type: boolean `true`, expected f64",
            ),
            (
                vec![result_row(&json!({"record": "teardown"}))],
                "unknown variant `teardown`",
            ),
        ];
        for (rows, want) in cases {
            let why = collect("app", &[printed(&rows)]).expect_err("a bad row");
            assert!(why.contains(want), "{rows:?}: {why}");
        }
        let torn = "BENCH_ROW {not json".to_owned();
        let why = collect("app", &[torn]).expect_err("not JSON");
        assert!(why.ends_with("in the BENCH_ROW {not json"), "{why}");
    }

    #[test]
    fn a_command_source_gives_every_arm_a_value_over_0() {
        let result = |value: &str| {
            let row = result_row(&json!({ "value": "VALUE" })).to_string();
            format!("{ROW_PREFIX}{}\n", row.replace("\"VALUE\"", value))
        };
        let run = measured("rows", result("0.5")).expect("a value");
        assert_eq!(run["W1/a"].value, Some(0.5));
        for (text, want) in [
            (result("0"), "W1/a measured 0, which is no reading"),
            (result("-3.5"), "W1/a measured -3.5, which is no reading"),
            (result("1e999"), "number out of range"),
            (
                printed(&[inventory_row(&json!({}))]),
                "W1/a is in the inventory and has no result",
            ),
            (printed(&[]), "it printed no BENCH_ROW line"),
        ] {
            let why = measured("rows", text).expect_err("no reading");
            assert!(why.contains(want), "{want}: {why}");
        }
    }

    #[test]
    fn an_arm_is_counted_once_a_read_by_one_source() {
        let arm = |source: &str, extra: &Value, value: Option<f64>| {
            let mut run = collect(source, &[printed(&[inventory_row(extra)])]).expect("a row");
            run.get_mut("W1/a").expect("the arm").value = value;
            run
        };
        let none = json!({});
        let listed = || arm("app", &none, None);
        let counted = || arm("app", &none, Some(5.0));
        for (first, second) in [(listed(), counted()), (counted(), listed())] {
            let mut run = first;
            absorb(&mut run, second).expect("one count");
            assert_eq!(run["W1/a"].value, Some(5.0));
        }
        for (more, want) in [
            (counted(), "W1/a was counted twice in one read"),
            (
                arm("app", &json!({"n": 5}), None),
                "W1/a's inventory row changes between invocations",
            ),
            (
                arm("other", &none, None),
                "W1/a is in two sources, app and other",
            ),
        ] {
            assert_eq!(absorb(&mut counted(), more), Err(want.to_owned()));
        }
    }
}
