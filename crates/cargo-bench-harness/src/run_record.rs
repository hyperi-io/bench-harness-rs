// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run_record.rs
// Purpose:   One run of one side: each arm's records merged as hyperi-ci merges them
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! One run of one side, its arms' records merged in the order they were read.
//!
//! A later record's field replaces an earlier one's and unknown fields stay. An inventory's `view_id`
//! and `cold` are kept apart as `static_view_id` and `static_cold`, because teardown reports its own.
//! An observed row's `cpus` go to [`SideRun::ticks`]: an arm with no observed row has no entry, and
//! one whose observed row recorded no CPU has an empty list.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use bench_harness::row::ROW_PREFIX;
use serde_json::{Map, Value};

use crate::parse::{self, Kind, Problems};

/// Where an inventory's `view_id` is kept.
pub const STATIC_VIEW: &str = "static_view_id";
/// Where an inventory's `cold` is kept.
pub const STATIC_COLD: &str = "static_cold";
/// The field a diagnosis run (`BENCH_N`) marks its rows with.
pub const DIAGNOSIS: &str = "diagnosis_n";

/// Why a side's records can't be merged.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CollectError {
    /// A record isn't one this reader takes.
    Problems(Problems),
    /// A well-formed record says the run can't be compared.
    Refused(String),
}

impl fmt::Display for CollectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Problems(problems) => problems.fmt(f),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for CollectError {}

impl From<Problems> for CollectError {
    fn from(problems: Problems) -> Self {
        Self::Problems(problems)
    }
}

/// What one run of one side reported, by row id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SideRun {
    /// Each result row's value an operation.
    pub values: BTreeMap<String, f64>,
    /// Each observed or result row's input fingerprint, as text.
    pub fingerprints: BTreeMap<String, String>,
    /// Every field each arm's records carried, and the source that ran it.
    pub meta: BTreeMap<String, Map<String, Value>>,
    /// The arms the static inventory lists.
    pub inventory: BTreeSet<String>,
    /// The arms an observed or result row reported.
    pub observed: BTreeSet<String>,
    /// Each observed arm's pinned CPUs as its row wrote them.
    pub ticks: BTreeMap<String, Vec<Value>>,
    /// Each observed arm's host, `None` where its row wrote none.
    pub hosts: BTreeMap<String, Option<Map<String, Value>>>,
}

impl SideRun {
    /// Merge the `BENCH_ROW` lines among `lines`, from the source named `source`. Other lines are
    /// skipped.
    ///
    /// # Errors
    ///
    /// A record fails its checks, a row is from a diagnosis run, an insensitive arm declares worker
    /// threads, or an inventory's `cold` isn't a boolean or names a cold arm whose `n` isn't 1.
    pub fn collect<'a>(
        &mut self,
        source: &str,
        lines: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), CollectError> {
        for line in lines
            .into_iter()
            .filter(|line| line.starts_with(ROW_PREFIX))
        {
            let record = parse::record(line)?;
            let id = record.id().to_owned();
            let fields = &record.fields;
            gate_reading(&id, fields)?;
            let inventory = record.kind == Kind::Inventory;
            if inventory {
                insensitive(&id, fields)?;
            }
            let meta = self.meta.entry(id.clone()).or_insert_with(|| {
                let mut meta = Map::new();
                meta.insert("source".to_owned(), Value::from(source));
                meta
            });
            let skip: &[&str] = if inventory {
                &["record", "value", "view_id", "cold"]
            } else {
                &["record", "value", "cpus"]
            };
            for (key, value) in fields {
                if !skip.contains(&key.as_str()) {
                    meta.insert(key.clone(), value.clone());
                }
            }
            if inventory {
                if let Some(view) = fields.get("view_id") {
                    meta.insert(STATIC_VIEW.to_owned(), view.clone());
                }
                if fields.contains_key("cold") {
                    meta.insert(STATIC_COLD.to_owned(), Value::Bool(cold(&id, fields)?));
                }
                self.inventory.insert(id);
                continue;
            }
            self.observed.insert(id.clone());
            if record.kind == Kind::Observed {
                let cpus = fields.get("cpus").and_then(Value::as_array);
                self.ticks
                    .insert(id.clone(), cpus.cloned().unwrap_or_default());
                let host = fields.get("host").and_then(Value::as_object);
                self.hosts.insert(id.clone(), host.cloned());
            } else if let Some(value) = fields.get("value").and_then(Value::as_f64) {
                self.values.insert(id.clone(), value);
            }
            if let Some(fingerprint) = fields.get("fingerprint").filter(|v| !v.is_null()) {
                self.fingerprints.insert(id, python_str(fingerprint));
            }
        }
        Ok(())
    }
}

/// Refuse a row from a diagnosis run: `diagnosis_n` present and not `false`.
fn gate_reading(id: &str, fields: &Map<String, Value>) -> Result<(), CollectError> {
    match fields.get(DIAGNOSIS) {
        Some(Value::Bool(false)) | None => Ok(()),
        Some(seen) => Err(CollectError::Refused(format!(
            "{id} has {DIAGNOSIS} {}: a diagnosis run (BENCH_N), not a gate reading",
            python_json(seen)
        ))),
    }
}

/// Refuse an arm marked insensitive that declares a worker thread. Its spin, park and poll loops
/// let sibling-core load move its count, so it can't skip the sibling check.
fn insensitive(id: &str, fields: &Map<String, Value>) -> Result<(), CollectError> {
    let threads = fields
        .get("threads")
        .and_then(Value::as_array)
        .filter(|threads| !threads.is_empty());
    match (fields.get("interference_sensitive"), threads) {
        (Some(Value::Bool(false)), Some(threads)) => Err(CollectError::Refused(format!(
            "{id} declares worker threads {} and interference_sensitive false",
            python_repr(&Value::Array(threads.clone()))
        ))),
        _ => Ok(()),
    }
}

/// An inventory's `cold` flag, after checking that a cold arm's `n` is the integer 1.
fn cold(id: &str, fields: &Map<String, Value>) -> Result<bool, CollectError> {
    let flag = fields.get("cold").unwrap_or(&Value::Null);
    let Value::Bool(cold) = *flag else {
        return Err(CollectError::Refused(format!(
            "{id}'s inventory cold is {}, not a boolean",
            python_json(flag)
        )));
    };
    let n = fields.get("n").unwrap_or(&Value::Null);
    let one = n.as_u64() == Some(1);
    if cold && !one {
        return Err(CollectError::Refused(format!(
            "{id} is cold with n {}: a cold arm runs n 1",
            python_json(n)
        )));
    }
    Ok(cold)
}

/// A float as Python's `repr` writes it: the shortest digits that round-trip, `.0` on a whole number,
/// and at or past 1e16 or under 1e-4 an exponent of at least two digits with its sign.
fn python_float(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude >= 1e16 || (magnitude != 0.0 && magnitude < 1e-4) {
        let shortest = format!("{value:e}");
        let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
        let (sign, digits) = exponent
            .strip_prefix('-')
            .map_or(("+", exponent), |digits| ("-", digits));
        return format!("{mantissa}e{sign}{digits:0>2}");
    }
    let plain = value.to_string();
    if plain.contains('.') {
        plain
    } else {
        format!("{plain}.0")
    }
}

fn python_number(number: &serde_json::Number) -> String {
    match number.as_f64() {
        Some(float) if number.is_f64() => python_float(float),
        _ => number.to_string(),
    }
}

/// A value as Python's `str` writes it, for a fingerprint: a string as is, anything else as its
/// `repr`.
pub(crate) fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => python_repr(other),
    }
}

/// A value as Python's `repr` writes it, for a list in a message.
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => python_number(number),
        Value::String(text) => {
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for c in text.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    _ => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(items) => {
            let shown: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", shown.join(", "))
        }
        Value::Object(fields) => {
            let shown: Vec<String> = fields
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        python_repr(&Value::from(k.as_str())),
                        python_repr(v)
                    )
                })
                .collect();
            format!("{{{}}}", shown.join(", "))
        }
    }
}

/// A value as Python's `json.dumps` writes it by default: `", "` and `": "` between items, and
/// anything past ASCII escaped.
pub(crate) fn python_json(value: &Value) -> String {
    match value {
        Value::Number(number) => python_number(number),
        Value::String(text) => {
            let mut out = String::from('"');
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ if c.is_ascii() && !c.is_ascii_control() => out.push(c),
                    _ => {
                        let mut units = [0_u16; 2];
                        let escaped = c.encode_utf16(&mut units).iter();
                        out.extend(escaped.map(|unit| format!("\\u{unit:04x}")));
                    }
                }
            }
            out.push('"');
            out
        }
        Value::Array(items) => {
            let shown: Vec<String> = items.iter().map(python_json).collect();
            format!("[{}]", shown.join(", "))
        }
        Value::Object(fields) => {
            let shown: Vec<String> = fields
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        python_json(&Value::from(k.as_str())),
                        python_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", shown.join(", "))
        }
        other => other.to_string(),
    }
}

/// `text` split as Python's `str.splitlines` splits it.
pub(crate) fn python_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.char_indices().find(|(_, c)| {
            matches!(
                c,
                '\n' | '\r'
                    | '\u{b}'
                    | '\u{c}'
                    | '\u{1c}'
                    | '\u{1d}'
                    | '\u{1e}'
                    | '\u{85}'
                    | '\u{2028}'
                    | '\u{2029}'
            )
        });
        let (line, next) = match end {
            None => (rest, ""),
            Some((at, c)) => {
                let after = &rest[at + c.len_utf8()..];
                let after = if c == '\r' {
                    after.strip_prefix('\n').unwrap_or(after)
                } else {
                    after
                };
                (&rest[..at], after)
            }
        };
        rest = next;
        Some(line)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_text_splits_into_lines_where_python_splits_it() {
        let cases: [(&str, &[&str]); 6] = [
            ("", &[]),
            ("a", &["a"]),
            ("a\n", &["a"]),
            ("a\r\nb\rc\n\nd", &["a", "b", "c", "", "d"]),
            (
                "a\u{b}b\u{c}c\u{1c}d\u{85}e\u{2028}f",
                &["a", "b", "c", "d", "e", "f"],
            ),
            ("\n", &[""]),
        ];
        for (text, want) in cases {
            assert_eq!(python_lines(text).collect::<Vec<_>>(), want, "{text:?}");
        }
    }

    /// The run as hyperi-ci's tests dump it: maps, sets as sorted lists.
    fn dumped(run: &SideRun) -> Value {
        let set = |ids: &BTreeSet<String>| json!(ids.iter().collect::<Vec<_>>());
        json!({
            "values": run.values, "fingerprints": run.fingerprints, "meta": run.meta,
            "inventory": set(&run.inventory), "observed": set(&run.observed),
            "ticks": run.ticks, "hosts": run.hosts,
        })
    }

    /// Raw `BENCH_ROW` text, fed to hyperi-ci's own `inventory_lines` and `_collect` and to these,
    /// merges to the same run or fails the same way. Each refusal's message is hyperi-ci's to the
    /// byte. The vectors and their source revision are in `tests/data/collect.json`.
    #[test]
    fn raw_rows_merge_as_hyperi_ci_merges_them() {
        let data: Value = serde_json::from_str(include_str!("../tests/data/collect.json"))
            .expect("the vectors are JSON");
        let cases = data["cases"].as_array().expect("a case list");
        assert!(cases.len() >= 60, "{} cases", cases.len());
        for case in cases {
            let name = case["name"].as_str().expect("a name");
            let lines: Result<Vec<String>, Problems> = match &case["inventory_file"] {
                Value::String(text) => parse::inventory_lines("instr-inventory.jsonl", text),
                _ => Ok(case["lines"]
                    .as_array()
                    .expect("lines")
                    .iter()
                    .map(|line| line.as_str().expect("a line").to_owned())
                    .collect()),
            };
            let mut run = SideRun::default();
            let got = lines
                .map_err(CollectError::from)
                .and_then(|lines| run.collect("app", lines.iter().map(String::as_str)));
            let want = &case["want"];
            match (want["error"].as_str(), got) {
                (None, Ok(())) => assert_eq!(dumped(&run), *want, "{name}"),
                (Some("config"), Err(CollectError::Problems(_))) => {}
                (Some("refused"), Err(CollectError::Refused(why))) => {
                    assert_eq!(why, want["message"].as_str().expect("a message"), "{name}");
                }
                (expected, got) => panic!("{name}: hyperi-ci gave {expected:?}, this gave {got:?}"),
            }
        }
    }

    #[test]
    fn values_print_as_python_prints_them() {
        for (value, repr, dumps) in [
            (json!(1.0), "1.0", "1.0"),
            (json!(1e16), "1e+16", "1e+16"),
            (json!(1e15), "1000000000000000.0", "1000000000000000.0"),
            (json!(1.5e-5), "1.5e-05", "1.5e-05"),
            (json!(0.0001), "0.0001", "0.0001"),
            (json!(-0.0), "-0.0", "-0.0"),
            (json!(123_456_789.25), "123456789.25", "123456789.25"),
            (
                json!(18_446_744_073_709_551_615_u64),
                "18446744073709551615",
                "18446744073709551615",
            ),
            (json!(-3), "-3", "-3"),
            (json!(true), "True", "true"),
            (json!(null), "None", "null"),
            (json!("it's"), "\"it's\"", "\"it's\""),
            (json!("say \"hi\""), "'say \"hi\"'", "\"say \\\"hi\\\"\""),
            (json!("both ' \""), "'both \\' \"'", "\"both ' \\\"\""),
            (json!("caf\u{e9}"), "'caf\u{e9}'", "\"caf\\u00e9\""),
            (json!(["w-a", 2]), "['w-a', 2]", "[\"w-a\", 2]"),
            (json!({"a": 1}), "{'a': 1}", "{\"a\": 1}"),
        ] {
            assert_eq!(
                (python_repr(&value), python_json(&value)),
                (repr.to_owned(), dumps.to_owned()),
                "{value}"
            );
        }
        assert_eq!(python_str(&json!("fp")), "fp");
    }
}
