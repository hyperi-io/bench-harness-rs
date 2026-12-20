// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/parse.rs
// Purpose:   The BENCH_ROW records a bench prints and the bench: block, checked and kept whole
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The `BENCH_ROW` records a bench prints and the `bench:` block that says where they come from.
//!
//! Each is checked the way hyperi-ci's JSON Schemas check it, every problem listed at once, and a
//! record keeps every field its line carried, unknown ones included. An integer is a JSON number with
//! no fraction, `1.0` included, and never `true`.

use std::fmt;
use std::path::Path;

use bench_harness::row::ROW_PREFIX;
use serde_json::{Map, Value};

/// Every problem found in one record, file or block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problems(pub Vec<String>);

impl fmt::Display for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("; "))
    }
}

impl std::error::Error for Problems {}

/// What a `BENCH_ROW` record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The harness's static arm list.
    Inventory,
    /// What teardown saw.
    Observed,
    /// A measurement, the record a line with no `record` field is.
    Result,
}

impl Kind {
    /// The record's name, as `record` writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Inventory => "inventory",
            Self::Observed => "observed",
            Self::Result => "result",
        }
    }
}

/// One `BENCH_ROW` record: its kind and every field the line carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// What the record is.
    pub kind: Kind,
    /// Every field, `record` included when the line wrote it.
    pub fields: Map<String, Value>,
}

impl Record {
    /// The row id, a non-empty string on every checked record.
    #[must_use]
    pub fn id(&self) -> &str {
        self.fields
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// One `BENCH_ROW` line of any record kind, with or without the prefix.
///
/// # Errors
///
/// The line isn't JSON, isn't an object, names an unknown record, or fails its record's checks.
pub fn record(line: &str) -> Result<Record, Problems> {
    let text = line.strip_prefix(ROW_PREFIX).unwrap_or(line);
    let parsed: Value = serde_json::from_str(text)
        .map_err(|why| Problems(vec![format!("BENCH_ROW is not JSON: {why}")]))?;
    let Value::Object(fields) = parsed else {
        return Err(Problems(vec!["BENCH_ROW is not a JSON object".to_owned()]));
    };
    let kind = match fields.get("record") {
        None => Kind::Result,
        Some(Value::String(name)) if name == "inventory" => Kind::Inventory,
        Some(Value::String(name)) if name == "observed" => Kind::Observed,
        Some(Value::String(name)) if name == "result" => Kind::Result,
        Some(other) => {
            return Err(Problems(vec![format!(
                "BENCH_ROW record {other} is not one of inventory, observed, result"
            )]));
        }
    };
    let mut check = Check::new(&fields, format!("BENCH_ROW {}", kind.name()));
    match kind {
        Kind::Inventory => inventory(&mut check),
        Kind::Observed => observed(&mut check),
        Kind::Result => result(&mut check),
    }
    check.finish()?;
    Ok(Record { kind, fields })
}

fn inventory(check: &mut Check<'_>) {
    for key in ["id", "kind", "tool", "build_class", "unit", "workload"] {
        check.text(key, true);
    }
    check.string("path_label");
    check.integer("n", 1, true);
    check.integer("b", 1, true);
    check.boolean("required");
    check.boolean("control");
    check.text("sink_arm", false);
    check.text("bench_key", false);
}

fn observed(check: &mut Check<'_>) {
    check.text("id", true);
    check.string_or_integer("fingerprint", true);
    check.integer("count", 0, false);
    check.integer("n", 1, false);
    check.string_or_integer("digest", false);
    check.integer_or_null("expect");
    check.string("allocator");
    check.cpus();
    check.host();
}

fn result(check: &mut Check<'_>) {
    for key in [
        "id",
        "kind",
        "tool",
        "build_class",
        "unit",
        "path_label",
        "metric",
    ] {
        check.text(key, true);
    }
    check.integer("n", 1, true);
    check.integer("b", 1, true);
    check.number("value");
    check.text("sink_arm", false);
}

/// An inventory file's lines as `BENCH_ROW` lines. A line may leave out the prefix and the
/// `record` field, which defaults to `inventory`. Blank lines are skipped. `name` is the file's
/// name, for the problem.
///
/// # Errors
///
/// A line isn't a JSON object.
pub fn inventory_lines(name: &str, text: &str) -> Result<Vec<String>, Problems> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(raw.strip_prefix(ROW_PREFIX).unwrap_or(raw))
            .map_err(|why| Problems(vec![format!("{name}: not JSON: {why}")]))?;
        let Value::Object(mut fields) = parsed else {
            return Err(Problems(vec![format!(
                "{name}: a line is not a JSON object"
            )]));
        };
        fields
            .entry("record")
            .or_insert_with(|| Value::from("inventory"));
        lines.push(format!("{ROW_PREFIX}{}", Value::Object(fields)));
    }
    Ok(lines)
}

/// Where a source's rows come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A Gungraun bench target, built and read here.
    Gungraun {
        /// The row group, unique in the block, the target when the block names none.
        name: String,
        /// The bench's package.
        package: String,
        /// The bench target.
        target: String,
        /// Features to enable.
        features: Vec<String>,
        /// Whether the default features stay on.
        default_features: bool,
    },
    /// A command that builds its own binaries and prints a `BENCH_ROW` line a row.
    Command {
        /// The row group, unique in the block.
        name: String,
        /// The build argv.
        build: Vec<String>,
        /// The argv that prints the rows.
        run: Vec<String>,
    },
}

impl Source {
    /// The row group.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Gungraun { name, .. } | Self::Command { name, .. } => name,
        }
    }
}

/// The `bench:` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Where the rows come from, in order.
    pub sources: Vec<Source>,
    /// The cargo profile every bench builds with.
    pub profile: String,
    /// The fixture directory, relative to the repo root.
    pub fixtures: String,
    /// The row id whose change checks for drift.
    pub control_arm: String,
}

/// The `bench:` block in `raw`, version 1, every problem listed at once.
///
/// # Errors
///
/// The block fails its checks, or two sources share a name.
pub fn block(raw: &Value) -> Result<Block, Problems> {
    let Value::Object(fields) = raw else {
        return Err(Problems(vec!["bench: is not a mapping".to_owned()]));
    };
    let mut check = Check::new(fields, "bench".to_owned());
    check.keys(&["version", "profile", "fixtures", "control_arm", "sources"]);
    match fields.get("version") {
        None => check.problem("version", "is required"),
        Some(version) if integral(version) != Some(1.0) => {
            check.problem("version", &format!("is {version}, and only 1 is known"));
        }
        Some(_) => {}
    }
    for key in ["profile", "fixtures", "control_arm"] {
        check.text(key, false);
    }
    let mut sources = Vec::new();
    match fields.get("sources") {
        None => check.problem("sources", "is required"),
        Some(Value::Array(items)) if items.is_empty() => {
            check.problem("sources", "is empty, and needs one source");
        }
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let at = format!("bench.sources[{index}]");
                sources.extend(source(item, &at, &mut check.problems));
            }
        }
        Some(_) => check.problem("sources", "is not a list"),
    }
    check.finish()?;
    let mut twice: Vec<&str> = sources
        .iter()
        .map(Source::name)
        .filter(|&name| sources.iter().filter(|s| s.name() == name).count() > 1)
        .collect();
    twice.sort_unstable();
    twice.dedup();
    if !twice.is_empty() {
        return Err(Problems(
            twice
                .iter()
                .map(|name| format!("bench.sources: name '{name}' appears twice"))
                .collect(),
        ));
    }
    let text = |key: &str| fields.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(Block {
        profile: text("profile").unwrap_or_else(|| "release".to_owned()),
        fixtures: text("fixtures").unwrap_or_default(),
        control_arm: text("control_arm").unwrap_or_default(),
        sources,
    })
}

/// One source of the block, its problems added to `problems`.
fn source(item: &Value, at: &str, problems: &mut Vec<String>) -> Option<Source> {
    let Value::Object(fields) = item else {
        problems.push(format!("{at}: is not a mapping"));
        return None;
    };
    let mut check = Check::new(fields, at.to_owned());
    let text = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let strings = |key: &str| -> Vec<String> {
        fields
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let built = match fields.get("kind").and_then(Value::as_str) {
        Some("gungraun") => {
            check.keys(&[
                "kind",
                "name",
                "package",
                "target",
                "features",
                "default_features",
            ]);
            check.text("name", false);
            check.text("package", true);
            check.text("target", true);
            check.texts("features");
            check.boolean("default_features");
            let target = text("target");
            Source::Gungraun {
                name: Some(text("name"))
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| target.clone()),
                package: text("package"),
                target,
                features: strings("features"),
                default_features: fields
                    .get("default_features")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            }
        }
        Some("command") => {
            check.keys(&["kind", "name", "build", "run"]);
            check.text("name", true);
            check.argv("build");
            check.argv("run");
            Source::Command {
                name: text("name"),
                build: strings("build"),
                run: strings("run"),
            }
        }
        _ => {
            problems.push(format!("{at}.kind: is neither gungraun nor command"));
            return None;
        }
    };
    let clean = check.problems.is_empty();
    problems.append(&mut check.problems);
    clean.then_some(built)
}

/// The `bench:` block of the repo at `root`: `.hyperi-ci.yaml`'s, else `bench-harness.yaml`'s, else
/// none.
///
/// # Errors
///
/// A file that exists isn't YAML, or its block fails [`block`].
pub fn load_block(root: &Path) -> Result<Option<Block>, Problems> {
    for name in [".hyperi-ci.yaml", "bench-harness.yaml"] {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else {
            continue;
        };
        let parsed: Value = serde_saphyr::from_str(&text)
            .map_err(|why| Problems(vec![format!("{name}: not YAML: {why}")]))?;
        // A `bench:` key with no value is no block, as hyperi-ci reads it.
        if let Some(raw) = parsed.get("bench").filter(|raw| !raw.is_null()) {
            return block(raw).map(Some);
        }
    }
    Ok(None)
}

/// A JSON number with no fraction, as an `f64`. `None` for anything else.
fn integral(value: &Value) -> Option<f64> {
    let number = value.as_number()?;
    #[allow(
        clippy::cast_precision_loss,
        reason = "only compared with minimums of 0 and 1, where the loss can't flip the answer"
    )]
    let float = number
        .as_u64()
        .map(|n| n as f64)
        .or_else(|| number.as_i64().map(|n| n as f64))
        .or_else(|| number.as_f64())?;
    (float.is_finite() && float.fract() == 0.0).then_some(float)
}

/// The checks on one object's fields, each problem named by where it sits.
struct Check<'a> {
    fields: &'a Map<String, Value>,
    at: String,
    problems: Vec<String>,
}

impl<'a> Check<'a> {
    const fn new(fields: &'a Map<String, Value>, at: String) -> Self {
        Self {
            fields,
            at,
            problems: Vec::new(),
        }
    }

    fn problem(&mut self, key: &str, what: &str) {
        self.problems.push(format!("{}.{key}: {what}", self.at));
    }

    fn finish(self) -> Result<(), Problems> {
        if self.problems.is_empty() {
            Ok(())
        } else {
            Err(Problems(self.problems))
        }
    }

    /// The field, else a problem when `required`.
    fn get(&mut self, key: &str, required: bool) -> Option<&'a Value> {
        let value = self.fields.get(key);
        if value.is_none() && required {
            self.problem(key, "is required");
        }
        value
    }

    /// No key outside `known`.
    fn keys(&mut self, known: &[&str]) {
        let fields = self.fields;
        for key in fields.keys().filter(|key| !known.contains(&key.as_str())) {
            self.problem(key, "is not a known key");
        }
    }

    /// A non-empty string.
    fn text(&mut self, key: &str, required: bool) {
        if let Some(value) = self.get(key, required)
            && value.as_str().is_none_or(str::is_empty)
        {
            self.problem(key, "is not a non-empty string");
        }
    }

    /// Any string.
    fn string(&mut self, key: &str) {
        if let Some(value) = self.get(key, false)
            && !value.is_string()
        {
            self.problem(key, "is not a string");
        }
    }

    /// A list of non-empty strings.
    fn texts(&mut self, key: &str) {
        let Some(value) = self.get(key, false) else {
            return;
        };
        let text = |item: &Value| item.as_str().is_some_and(|text| !text.is_empty());
        if !value.as_array().is_some_and(|items| items.iter().all(text)) {
            self.problem(key, "is not a list of non-empty strings");
        }
    }

    /// An argv: a list of at least one string.
    fn argv(&mut self, key: &str) {
        let Some(value) = self.get(key, true) else {
            return;
        };
        let good = value
            .as_array()
            .is_some_and(|items| !items.is_empty() && items.iter().all(Value::is_string));
        if !good {
            self.problem(key, "is not a list of at least one string");
        }
    }

    fn boolean(&mut self, key: &str) {
        if let Some(value) = self.get(key, false)
            && !value.is_boolean()
        {
            self.problem(key, "is not true or false");
        }
    }

    /// An integer at or over `min`.
    fn integer(&mut self, key: &str, min: u8, required: bool) {
        if let Some(value) = self.get(key, required) {
            self.integer_value(key, value, min);
        }
    }

    fn integer_value(&mut self, key: &str, value: &Value, min: u8) {
        match integral(value) {
            None => self.problem(key, "is not an integer"),
            Some(number) if number < f64::from(min) => {
                self.problem(key, &format!("is under the minimum of {min}"));
            }
            Some(_) => {}
        }
    }

    /// An integer at or over 0, or null.
    fn integer_or_null(&mut self, key: &str) {
        if let Some(value) = self.get(key, false)
            && !value.is_null()
        {
            self.integer_value(key, value, 0);
        }
    }

    fn number(&mut self, key: &str) {
        if let Some(value) = self.get(key, true)
            && !value.is_number()
        {
            self.problem(key, "is not a number");
        }
    }

    fn string_or_integer(&mut self, key: &str, required: bool) {
        if let Some(value) = self.get(key, required)
            && !value.is_string()
            && integral(value).is_none()
        {
            self.problem(key, "is not a string or an integer");
        }
    }

    /// At least one pinned CPU, each with its ticks, and its sibling and the sibling's busy ticks
    /// both null or both integers.
    fn cpus(&mut self) {
        let Some(value) = self.get("cpus", false) else {
            return;
        };
        let Some(cpus) = value.as_array().filter(|cpus| !cpus.is_empty()) else {
            self.problem("cpus", "is not a list of at least one pinned CPU");
            return;
        };
        for (index, cpu) in cpus.iter().enumerate() {
            let at = format!("{}.cpus[{index}]", self.at);
            let Value::Object(fields) = cpu else {
                self.problems.push(format!("{at}: is not an object"));
                continue;
            };
            let mut check = Check::new(fields, at);
            check.integer("cpu", 0, true);
            check.integer("interval_ticks", 0, true);
            let sibling = check.get("sibling_cpu", true);
            let busy = check.get("sibling_busy_ticks", true);
            match (sibling, busy) {
                (Some(Value::Null), Some(busy)) if !busy.is_null() => {
                    check.problem("sibling_busy_ticks", "is not null with a null sibling_cpu");
                }
                (Some(sibling), busy) if !sibling.is_null() => {
                    check.integer_value("sibling_cpu", sibling, 0);
                    if let Some(busy) = busy {
                        check.integer_value("sibling_busy_ticks", busy, 0);
                    }
                }
                _ => {}
            }
            self.problems.append(&mut check.problems);
        }
    }

    /// The host: string `hostname`, `cpu_model` and `kernel`, each possibly empty.
    fn host(&mut self) {
        let Some(value) = self.get("host", false) else {
            return;
        };
        let Value::Object(fields) = value else {
            self.problem("host", "is not an object");
            return;
        };
        let mut check = Check::new(fields, format!("{}.host", self.at));
        for key in ["hostname", "cpu_model", "kernel"] {
            if check.get(key, true).is_some_and(|part| !part.is_string()) {
                check.problem(key, "is not a string");
            }
        }
        self.problems.append(&mut check.problems);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row() -> Value {
        json!({
            "id": "W1/loader/parse", "kind": "instructions", "tool": "gungraun",
            "build_class": "release", "n": 1000, "b": 64, "unit": "record",
            "path_label": "loader", "metric": "instructions", "value": 123_456,
        })
    }

    fn with(mut base: Value, key: &str, value: Value) -> String {
        base[key] = value;
        format!("{ROW_PREFIX}{base}")
    }

    /// hyperi-ci's own row cases, each problem naming the field it is in.
    #[test]
    fn an_invalid_row_names_its_problem() {
        let mut short = row();
        if let Some(fields) = short.as_object_mut() {
            fields.remove("metric");
        }
        let cases = [
            (format!("{ROW_PREFIX}{{not json"), "not JSON"),
            (format!("{ROW_PREFIX}{short}"), "result.metric: is required"),
            (
                with(row(), "n", json!(0)),
                "result.n: is under the minimum of 1",
            ),
            (with(row(), "b", json!(1.5)), "result.b: is not an integer"),
            (
                with(row(), "value", json!(true)),
                "result.value: is not a number",
            ),
            (
                with(row(), "id", json!("")),
                "result.id: is not a non-empty string",
            ),
            (
                with(row(), "record", json!("teardown")),
                "record \"teardown\" is not one of",
            ),
            (with(row(), "record", json!(5)), "record 5 is not one of"),
            (format!("{ROW_PREFIX}[1, 2]"), "not a JSON object"),
        ];
        for (line, want) in cases {
            let got = record(&line).expect_err("an invalid row").to_string();
            assert!(got.contains(want), "{line}: {got}");
        }
        let parsed = record(&with(row(), "note", json!("hi"))).expect("a row");
        assert_eq!(
            (parsed.kind, parsed.id(), &parsed.fields["note"]),
            (Kind::Result, "W1/loader/parse", &json!("hi"))
        );
        let bare = record(r#"{"record": "observed", "id": "a", "fingerprint": 1}"#);
        assert_eq!(bare.map(|r| r.kind), Ok(Kind::Observed));
    }

    /// Every problem in a record is listed, so one run reports them all.
    #[test]
    fn every_problem_in_a_record_is_listed() {
        let bad = json!({"record": "observed", "id": "", "count": -1,
                         "cpus": [{"cpu": 0}, 3], "host": {"hostname": 1}});
        let Problems(problems) = record(&format!("{ROW_PREFIX}{bad}")).expect_err("a bad row");
        for want in [
            "observed.id: is not a non-empty string",
            "observed.fingerprint: is required",
            "observed.count: is under the minimum of 0",
            "observed.cpus[0].interval_ticks: is required",
            "observed.cpus[1]: is not an object",
            "observed.host.hostname: is not a string",
            "observed.host.kernel: is required",
        ] {
            assert!(
                problems.iter().any(|p| p.contains(want)),
                "{want} in {problems:?}"
            );
        }
    }

    fn gungraun() -> Value {
        json!({"kind": "gungraun", "package": "grippo-bench", "target": "app"})
    }

    fn gungraun_with(key: &str, value: Value) -> Value {
        let mut source = gungraun();
        source[key] = value;
        source
    }

    fn command() -> Value {
        json!({"kind": "command", "name": "vs_crates",
               "build": ["cargo", "bench", "--no-run"], "run": ["scripts/vs_crates_rows.py"]})
    }

    #[test]
    fn a_full_block_loads_with_its_defaults() {
        let fast = gungraun_with("features", json!(["fast"]));
        let mut fast = fast;
        fast["default_features"] = json!(false);
        let raw = json!({"version": 1, "profile": "bench", "fixtures": "bench/fixtures",
                         "control_arm": "W0/noop", "sources": [fast, command()]});
        let loaded = block(&raw).expect("a valid block");
        assert_eq!(
            (loaded.profile.as_str(), loaded.control_arm.as_str()),
            ("bench", "W0/noop")
        );
        let strings = |items: &[&str]| items.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
        assert_eq!(
            loaded.sources,
            [
                Source::Gungraun {
                    name: "app".to_owned(),
                    package: "grippo-bench".to_owned(),
                    target: "app".to_owned(),
                    features: strings(&["fast"]),
                    default_features: false,
                },
                Source::Command {
                    name: "vs_crates".to_owned(),
                    build: strings(&["cargo", "bench", "--no-run"]),
                    run: strings(&["scripts/vs_crates_rows.py"]),
                },
            ]
        );
        let plain = block(&json!({"version": 1, "sources": [gungraun()]})).expect("defaults");
        assert_eq!(
            (
                plain.profile.as_str(),
                plain.fixtures.as_str(),
                plain.control_arm.as_str()
            ),
            ("release", "", "")
        );
        assert!(matches!(
            &plain.sources[0],
            Source::Gungraun {
                default_features: true,
                ..
            }
        ));
    }

    /// hyperi-ci's block cases, plus problems it lists together.
    #[test]
    fn an_invalid_block_names_its_problem() {
        let mut no_target = gungraun();
        if let Some(fields) = no_target.as_object_mut() {
            fields.remove("target");
        }
        let mut empty_run = command();
        empty_run["run"] = json!([]);
        let cases = [
            (
                json!({"version": 2, "sources": [gungraun()]}),
                "bench.version",
            ),
            (json!({"version": 1}), "bench.sources: is required"),
            (
                json!({"version": 1, "sources": []}),
                "bench.sources: is empty",
            ),
            (
                json!({"version": 1, "sources": [no_target]}),
                "bench.sources[0].target: is required",
            ),
            (
                json!({"version": 1, "sources": [empty_run]}),
                "bench.sources[0].run",
            ),
            (
                json!({"version": 1, "sources": [{"kind": "criterion", "name": "x"}]}),
                "bench.sources[0].kind",
            ),
            (
                json!({"version": 1, "sources": [gungraun()], "profle": "x"}),
                "bench.profle: is not a known key",
            ),
            (
                json!({"version": 1, "sources": [gungraun(), gungraun()]}),
                "name 'app' appears twice",
            ),
            (json!(["not", "a", "mapping"]), "bench: is not a mapping"),
            (
                json!({"version": true, "sources": [gungraun()]}),
                "bench.version",
            ),
            (
                json!({"version": 1, "sources": [gungraun_with("features", json!([""]))]}),
                "bench.sources[0].features",
            ),
        ];
        for (raw, want) in cases {
            let got = block(&raw).expect_err("an invalid block").to_string();
            assert!(got.contains(want), "{raw}: {got}");
        }
        let both = json!({"version": 3, "sources": [{"kind": "command"}]});
        let Problems(problems) = block(&both).expect_err("several problems");
        assert_eq!(problems.len(), 4, "every problem at once: {problems:?}");
    }

    #[test]
    fn the_block_comes_from_the_ci_file_else_the_harness_file() {
        let dir =
            std::env::temp_dir().join(format!("cargo-bench-harness-block-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp dir");
        assert_eq!(load_block(&dir), Ok(None));
        let source = |target: &str| {
            format!(
                "bench:\n  version: 1\n  sources:\n    - kind: gungraun\n      package: p\n      target: {target}\n"
            )
        };
        std::fs::write(dir.join("bench-harness.yaml"), source("own")).expect("the harness file");
        std::fs::write(dir.join(".hyperi-ci.yaml"), "language: rust\nbench:\n").expect("no block");
        let found = load_block(&dir)
            .expect("a block")
            .expect("the harness file's");
        assert_eq!(found.sources[0].name(), "own");
        std::fs::write(dir.join(".hyperi-ci.yaml"), source("ci")).expect("a block");
        let found = load_block(&dir).expect("a block").expect("the CI file's");
        assert_eq!(found.sources[0].name(), "ci");
        std::fs::write(dir.join(".hyperi-ci.yaml"), "bench: [1, 2\n").expect("broken YAML");
        assert!(load_block(&dir).is_err_and(|why| why.to_string().contains("not YAML")));
        std::fs::remove_dir_all(&dir).expect("the temp dir goes");
    }
}
