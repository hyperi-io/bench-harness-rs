// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/gungraun.rs
// Purpose:   One run of a gungraun bench: its filter, its counts and its harness's records
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! One run of a gungraun bench: its filter, its counts and its harness's records.
//!
//! A count stands only beside the inventory row that declares its arm and the observed row its
//! teardown wrote, so a bench that measured something else fails here.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use bench_harness::internal::ROWS_VAR;
use serde::Deserialize;
use simplematch::{DoWild, Options};

use super::Invocations;
use crate::bundle::name_of;
use crate::error::{Error, at};
use crate::micro::perf_stat::{INSTRUCTIONS, counts_event, may_be_missing};
use crate::record::{Arm, SideRun, collect};

/// gungraun-runner's own filter options, so "would this arm run" is gungraun's answer.
const FILTER_OPTIONS: Options<u8> = Options::new().enable_escape(true).enable_classes(true);
/// The file in a bench's home its harness appends observed rows to.
pub const ROWS: &str = "bench-rows.jsonl";
/// The arms gungraun runs.
pub const FILTER_ENV: &str = "GUNGRAUN_FILTER";
/// How each bench target's static inventory in its home ends.
pub const INVENTORY_SUFFIX: &str = "-inventory.jsonl";

/// Whether a `GUNGRAUN_FILTER` pattern matches a gungraun key, as gungraun-runner matches it.
#[must_use]
pub fn filter_matches(pattern: &str, key: &str) -> bool {
    pattern.dowild_with(key, FILTER_OPTIONS)
}

/// A `GUNGRAUN_FILTER` pattern that matches `key` alone. simplematch escapes only its special
/// characters, `\`, `*`, `?` and `[`, and an escape before any other matches the backslash.
#[must_use]
pub fn escape_key(key: &str) -> String {
    let mut escaped = String::with_capacity(key.len());
    for c in key.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The arm's gungraun key: its inventory `bench_key`, else its id.
#[must_use]
pub fn key_of<'a>(id: &'a str, arm: &'a Arm) -> &'a str {
    arm.declared
        .as_ref()
        .and_then(|row| row.bench_key.as_deref())
        .unwrap_or(id)
}

/// The part of a gungraun benchmark summary a count is read from.
#[derive(Deserialize)]
struct Summary {
    module_path: String,
    id: Option<String>,
    profiles: Vec<Profile>,
}

#[derive(Deserialize)]
#[serde(tag = "tool")]
enum Profile {
    Perf {
        data: Data,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Data {
    parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    metrics: BTreeMap<String, Metric>,
}

#[derive(Deserialize)]
struct Metric {
    values: Values,
}

#[derive(Deserialize)]
struct Values {
    new: Count,
}

/// A count, and the share of the run perf counted it over, all of it where gungraun gives none.
#[derive(Clone, Copy, Deserialize)]
struct Count {
    value: f64,
    #[serde(default = "whole")]
    pcnt_running: f64,
}

const fn whole() -> f64 {
    100.0
}

impl Summary {
    /// The benchmark's key: `module_path::id`, the module path alone with no id.
    fn key(&self) -> String {
        let path = &self.module_path;
        self.id
            .as_ref()
            .map_or_else(|| path.clone(), |id| format!("{path}::{id}"))
    }

    /// Every perf part's instructions summed, and there's at least one part.
    fn instructions(&self) -> Result<f64, String> {
        let parts = self.profiles.iter().filter_map(|profile| match profile {
            Profile::Perf { data } => Some(&data.parts),
            Profile::Other => None,
        });
        let mut total = None;
        for part in parts.flatten() {
            total = Some(total.unwrap_or(0.0) + part.instructions()?);
        }
        total.ok_or_else(uncounted)
    }
}

fn uncounted() -> String {
    format!("perf gave no {INSTRUCTIONS} count")
}

impl Part {
    /// Its instructions, a hybrid CPU's core types summed. The type a run is pinned to must have a
    /// count.
    fn instructions(&self) -> Result<f64, String> {
        let metrics = self.metrics.iter();
        let (mut total, mut counted) = (0.0, false);
        for (event, metric) in metrics.filter(|(event, _)| counts_event(event, INSTRUCTIONS)) {
            let Count {
                value,
                pcnt_running: share,
            } = metric.values.new;
            if value == 0.0 && may_be_missing(event) {
                continue;
            }
            if value <= 0.0 {
                return Err(uncounted());
            }
            if share < 100.0 {
                return Err(format!(
                    "perf counted over {share}% of the run and scaled it up"
                ));
            }
            total += value;
            // gungraun leaves out what perf didn't count, so `cpu_atom` alone has no `cpu_core`.
            counted |= !event.starts_with("cpu_atom/");
        }
        counted.then_some(total).ok_or_else(uncounted)
    }
}

/// Each benchmark's instructions over a whole run in gungraun's JSON summaries, by its key.
///
/// # Errors
///
/// A summary doesn't parse, a perf part has no whole count of instructions, or a key repeats.
pub fn counts(output: &str) -> Result<BTreeMap<String, f64>, String> {
    let mut counts = BTreeMap::new();
    for line in output.lines().filter(|line| line.starts_with('{')) {
        let summary: Summary =
            serde_json::from_str(line).map_err(|why| format!("a gungraun summary: {why}"))?;
        let key = summary.key();
        let count = summary
            .instructions()
            .map_err(|why| format!("{key}: {why}"))?;
        if counts.insert(key.clone(), count).is_some() {
            return Err(format!("gungraun reported {key} twice"));
        }
    }
    Ok(counts)
}

/// `run`'s arms with one operation's count from `counts`, for the arms `pattern` matches.
///
/// # Errors
///
/// A matching arm the run must have wasn't counted, a count has no inventory row or no observed
/// row, two rows name one key, or an arm did other work than its inventory row declares.
fn joined(
    mut run: SideRun,
    mut counts: BTreeMap<String, f64>,
    pattern: Option<&str>,
) -> Result<SideRun, String> {
    if counts.is_empty() && pattern.is_none() {
        return Err("gungraun reported no benchmark".to_owned());
    }
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for (id, arm) in &mut run {
        let Some(declared) = &arm.declared else {
            return Err(format!("{id} has a row and is in no inventory"));
        };
        let key = declared.bench_key.as_deref().unwrap_or(id);
        if !keys.insert(key.to_owned()) {
            return Err(format!("two inventory rows name bench_key {key}"));
        }
        let wanted = pattern.is_none_or(|pattern| filter_matches(pattern, key));
        let (count, seen) = match (counts.remove(key), &arm.observed) {
            (Some(count), Some(seen)) => (count, seen),
            (None, None) if !wanted || !declared.required => continue,
            (None, _) => return Err(format!("{id} has no count")),
            (Some(_), None) => {
                return Err(format!("{id} was counted and its teardown wrote no row"));
            }
        };
        if seen.work != declared.work || seen.cold.is_some_and(|cold| cold != declared.cold) {
            return Err(format!(
                "{id} ran {:?}, cold {:?}, and its inventory row says {:?}, cold {}",
                seen.work, seen.cold, declared.work, declared.cold
            ));
        }
        #[allow(clippy::cast_precision_loss, reason = "a count is under 2^53")]
        let operations = declared.work.operations().map(|count| count as f64);
        arm.value = operations.map(|operations| count / operations);
    }
    counts.keys().next().map_or(Ok(run), |key| {
        Err(format!("gungraun counted {key}, in no inventory row"))
    })
}

/// The inventory files a bench wrote in `home`, by name.
fn inventories(home: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut found = Vec::new();
    for entry in fs::read_dir(home).map_err(at(home))? {
        let path = entry.map_err(at(home))?.path();
        if name_of(&path).ends_with(INVENTORY_SUFFIX) {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

/// Runs one gungraun bench once, filtered by `pattern` if given: every arm it lists, and a value for
/// each it counted.
///
/// # Errors
///
/// The bench fails, a record or a summary doesn't parse, an arm fails [`joined`]'s checks, or a
/// signal arrived.
pub(super) fn read(
    (side, source): (&str, &str),
    (mut command, home): (Command, PathBuf),
    pattern: Option<&str>,
    log: &mut Invocations<'_>,
) -> Result<SideRun, Error> {
    let rows = home.join(ROWS);
    fs::remove_file(&rows).ok();
    for old in inventories(&home)? {
        fs::remove_file(&old).map_err(at(&old))?;
    }
    command.env(ROWS_VAR, &rows);
    match pattern {
        Some(pattern) => command.env(FILTER_ENV, pattern),
        None => command.env_remove(FILTER_ENV),
    };
    let stdout = log.run(side, source, pattern, &mut command)?;
    let mut texts = vec![fs::read_to_string(&rows).unwrap_or_default()];
    for path in inventories(&home)? {
        texts.push(fs::read_to_string(&path).map_err(at(&path))?);
    }
    collect(source, &texts)
        .and_then(|run| joined(run, counts(&stdout)?, pattern))
        .map_err(|why| Error::Failed(why).context(&format!("{side}/{source}")))
}

#[cfg(test)]
mod tests {
    use bench_harness::internal::ROW_PREFIX;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_filter_matches_as_gungraun_runner_and_a_key_escapes_to_itself() {
        let cases = [
            (
                "instr::app::receiver::*",
                "instr::app::receiver::frame",
                true,
            ),
            (
                "instr::app::receiver::*",
                "instr::app::loader::flat15",
                false,
            ),
            ("*::setup_only::*", "proof::proof::setup_only::bare", true),
            ("w?", "w1", true),
            ("w[12]", "w3", false),
            ("w\\*", "w*", true),
            ("w\\*", "wx", false),
        ];
        for (pattern, key, want) in cases {
            assert_eq!(filter_matches(pattern, key), want, "{pattern} {key}");
        }
        for key in ["a::b[1]*?!\\", "plain::key"] {
            assert!(filter_matches(&escape_key(key), key), "{key}");
            assert!(
                !filter_matches(&escape_key(key), &format!("{key}x")),
                "{key}"
            );
        }
    }

    /// A summary of `instr::w1::<id>` with a perf part for each of `parts`' metrics.
    fn summary(id: &str, parts: &[&Value]) -> String {
        let parts: Vec<Value> = parts
            .iter()
            .map(|metrics| json!({ "metrics": metrics }))
            .collect();
        json!({
            "module_path": "instr::w1", "id": id, "version": "9",
            "profiles": [
                {"tool": "Callgrind", "data": {"parts": "another tool's"}},
                {"tool": "Perf", "data": {"parts": parts}},
            ],
        })
        .to_string()
    }

    fn count(value: f64, share: f64) -> Value {
        json!({"values": {"new": {"value": value, "pcnt_running": share}}})
    }

    #[test]
    fn a_summary_counts_every_core_types_instructions_and_no_other_event() {
        let hybrid = json!({
            "cpu_core/instructions/u": count(600.0, 100.0),
            "cpu_atom/instructions/u": count(400.0, 100.0),
            "cpu_core/instructions/k": count(30.0, 100.0),
            "cpu_core/branch-instructions/u": count(50.0, 100.0),
            "cycles:u": count(9.0, 100.0),
        });
        let one_type = json!({
            "cpu_core/instructions/u": count(600.0, 100.0),
            "cpu_atom/instructions/u": count(0.0, 0.0),
        });
        let plain = json!({"instructions:u": {"values": {"new": {"value": 7}}}});
        let text = [
            "text".to_owned(),
            summary("a", &[&hybrid]),
            summary("b", &[&one_type]),
            summary("c", &[&plain]),
            summary("d", &[&plain, &one_type]),
        ];
        let want = [
            ("instr::w1::a", 1000.0),
            ("instr::w1::b", 600.0),
            ("instr::w1::c", 7.0),
            ("instr::w1::d", 607.0),
        ];
        let want: BTreeMap<String, f64> = want.map(|(key, count)| (key.to_owned(), count)).into();
        assert_eq!(counts(&text.join("\n")), Ok(want));
    }

    /// A count that's missing from any part, not over 0, scaled or repeated is an error, and never a 0
    /// a later rule divides. On a hybrid CPU so is one of the efficiency cores alone.
    #[test]
    fn a_summary_without_one_whole_count_is_refused() {
        let of = |event: &str, value, share| summary("a", &[&json!({event: count(value, share)})]);
        let good = of("instructions:u", 5.0, 100.0);
        let none = "instr::w1::a: perf gave no instructions:u count";
        let (whole, nothing) = (json!({"instructions:u": count(5.0, 100.0)}), json!({}));
        let one_core_type = json!({
            "cpu_core/instructions/u": count(0.0, 0.0),
            "cpu_atom/instructions/u": count(5.0, 100.0),
        });
        for (text, want) in [
            (summary("a", &[]), none),
            (summary("a", &[&nothing]), none),
            (summary("a", &[&whole, &nothing]), none),
            (summary("a", &[&one_core_type]), none),
            (of("cpu_atom/instructions/u", 5.0, 100.0), none),
            (of("cpu_atom/instructions/u", -5.0, 100.0), none),
            (of("instructions:k", 5.0, 100.0), none),
            (of("instructions:u", 0.0, 100.0), none),
            (of("instructions:u", -5.0, 100.0), none),
            (
                good.replace("100.0", "null"),
                "a gungraun summary: invalid type: null, expected f64",
            ),
            (
                of("instructions:u", 5.0, 60.0),
                "instr::w1::a: perf counted over 60% of the run",
            ),
            (
                format!("{good}\n{good}"),
                "gungraun reported instr::w1::a twice",
            ),
            (
                good.replace("5.0", "1e999"),
                "a gungraun summary: number out of range",
            ),
            ("{not json".to_owned(), "a gungraun summary: key must be"),
            ("{\"id\": \"a\"}".to_owned(), "missing field `module_path`"),
        ] {
            let why = counts(&text).expect_err("no count");
            assert!(why.contains(want), "{text}: {why}");
        }
    }

    /// An arm's row of `record` with `extra` fields, keyed `k::<id>` in the inventory.
    fn row(record: &str, id: &str, extra: &Value) -> String {
        let mut row = json!({
            "record": record, "id": id, "tool": "gungraun", "build_class": "bench", "n": 100,
            "b": 4, "unit": "record", "workload": "W", "bench_key": format!("k::{id}"),
            "fingerprint": 1, "cold": false, "count": 400, "digest_checked": false,
        });
        for (key, value) in extra.as_object().expect("an object") {
            row[key.as_str()] = value.clone();
        }
        format!("{ROW_PREFIX}{row}\n")
    }

    #[test]
    fn a_count_stands_only_beside_its_inventory_and_observed_rows() {
        let none = json!({});
        let [listed, seen] = ["inventory", "observed"].map(|record| row(record, "a", &none));
        let optional = row("inventory", "b", &json!({"required": false}));
        let read = |rows: &[&str], keys: &[&str], pattern: Option<&str>| {
            let counts = keys.iter().map(|key| ((*key).to_owned(), 800.0)).collect();
            joined(collect("app", &[rows.concat()])?, counts, pattern)
        };
        let run = read(&[&listed, &optional, &seen], &["k::a"], None).expect("one count");
        assert_eq!((run["a"].value, run["b"].value), (Some(2.0), None));
        let run = read(&[&listed], &[], Some("other::*")).expect("a listing");
        assert_eq!(run["a"].value, None);
        let fewer = row("observed", "a", &json!({"n": 50, "count": 200}));
        let colder = row("observed", "a", &json!({"cold": true}));
        let twin = row("inventory", "c", &json!({"bench_key": "k::a"}));
        let one = &["k::a"][..];
        for (rows, keys, want) in [
            (vec![&listed], &[][..], "gungraun reported no benchmark"),
            (vec![&listed, &seen], &["k::z"], "a has no count"),
            (
                vec![&listed],
                one,
                "a was counted and its teardown wrote no",
            ),
            (vec![&seen], one, "a has a row and is in no inventory"),
            (
                vec![&listed, &seen],
                &["k::a", "k::z"],
                "gungraun counted k::z, in no inventory row",
            ),
            (
                vec![&listed, &seen, &twin],
                one,
                "two inventory rows name bench_key k::a",
            ),
            (vec![&listed, &fewer], one, "a ran Work { n: 50,"),
            (vec![&listed, &colder], one, "cold Some(true), and its"),
        ] {
            let rows: Vec<&str> = rows.into_iter().map(String::as_str).collect();
            let why = read(&rows, keys, None).expect_err("no reading");
            assert!(why.contains(want), "{want}: {why}");
        }
    }
}
