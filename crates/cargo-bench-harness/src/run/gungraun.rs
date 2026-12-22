// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/gungraun.rs
// Purpose:   One run of a gungraun bench: its filter, its counts and its harness's records
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! One run of a gungraun bench: its filter, its counts and its harness's records.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use simplematch::{DoWild, Options};

use super::Invocations;
use crate::bundle::name_of;
use crate::error::{Error, at};
use crate::micro::perf_stat::{INSTRUCTIONS, counts_event};
use crate::record::{Arm, SideRun, collect, inventory};

/// gungraun-runner's own filter options, so "would this arm run" is gungraun's answer.
const FILTER_OPTIONS: Options<u8> = Options::new().enable_escape(true).enable_classes(true);
/// The file in a bench's home its harness appends observed rows to.
pub const ROWS: &str = "bench-rows.jsonl";
/// Where the harness appends its rows.
pub const ROWS_ENV: &str = "BENCH_ROWS_FILE";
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

#[derive(Deserialize)]
struct Count {
    value: f64,
}

impl Summary {
    /// The benchmark's key: `module_path::id`, the module path alone with no id.
    fn key(&self) -> String {
        let path = &self.module_path;
        self.id
            .as_ref()
            .map_or_else(|| path.clone(), |id| format!("{path}::{id}"))
    }

    /// Every instructions metric of every perf part summed. A hybrid CPU gives one a core type.
    fn instructions(&self) -> f64 {
        self.profiles
            .iter()
            .filter_map(|profile| match profile {
                Profile::Perf { data } => Some(&data.parts),
                Profile::Other => None,
            })
            .flatten()
            .flat_map(|part| &part.metrics)
            .filter(|(event, _)| counts_event(event, INSTRUCTIONS))
            .map(|(_, metric)| metric.values.new.value)
            .sum()
    }
}

/// Each benchmark's instructions over a whole run in gungraun's JSON summaries, by its key.
///
/// # Errors
///
/// A summary line doesn't parse.
pub fn counts(output: &str) -> Result<BTreeMap<String, f64>, String> {
    output
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| {
            let summary: Summary =
                serde_json::from_str(line).map_err(|why| format!("a gungraun summary: {why}"))?;
            Ok((summary.key(), summary.instructions()))
        })
        .collect()
}

/// The row id each gungraun key gives its count, from the inventory's `bench_key`.
///
/// # Errors
///
/// Two rows name one key.
pub fn key_ids(run: &SideRun) -> Result<BTreeMap<String, String>, String> {
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    for (id, arm) in run {
        let Some(key) = arm.declared.as_ref().and_then(|row| row.bench_key.as_ref()) else {
            continue;
        };
        if let Some(other) = ids.insert(key.to_string(), id.clone()) {
            return Err(format!(
                "rows {other} and {id} both name bench_key {}",
                &**key
            ));
        }
    }
    Ok(ids)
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

/// Runs one gungraun bench once into `run`, filtered by `pattern` if given, and returns the ids it
/// counted.
///
/// # Errors
///
/// The bench fails, a record or a summary doesn't parse, an unfiltered bench counts nothing, or a
/// signal arrived.
pub(super) fn read(
    run: &mut SideRun,
    (side, source): (&str, &str),
    (mut command, home): (Command, PathBuf),
    pattern: Option<&str>,
    log: &mut Invocations<'_>,
) -> Result<Vec<String>, Error> {
    let rows = home.join(ROWS);
    fs::remove_file(&rows).ok();
    for old in inventories(&home)? {
        fs::remove_file(&old).map_err(at(&old))?;
    }
    command.env(ROWS_ENV, &rows);
    match pattern {
        Some(pattern) => command.env(FILTER_ENV, pattern),
        None => command.env_remove(FILTER_ENV),
    };
    let stdout = log.run(side, source, pattern, &mut command)?;
    let context = format!("{side}/{source}");
    let failed = |why: String| Error::Failed(why).context(&context);
    for path in inventories(&home)? {
        let text = fs::read_to_string(&path).map_err(at(&path))?;
        inventory(run, source, &text).map_err(failed)?;
    }
    if let Ok(text) = fs::read_to_string(&rows) {
        collect(run, source, &text).map_err(failed)?;
    }
    collect(run, source, &stdout).map_err(failed)?;
    let counted = counts(&stdout).map_err(failed)?;
    if counted.is_empty() && pattern.is_none() {
        return Err(failed("gungraun reported no benchmark".to_owned()));
    }
    let mut ids = key_ids(run).map_err(failed)?;
    Ok(counted
        .into_iter()
        .map(|(key, total)| {
            let id = ids.remove(&key).unwrap_or(key);
            let arm = run.entry(id.clone()).or_default();
            source.clone_into(&mut arm.source);
            #[allow(clippy::cast_precision_loss, reason = "N is far below 2^53")]
            let n = arm.n().map_or(1.0, |n| n.get() as f64);
            arm.value = Some(total / n);
            id
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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

    #[test]
    fn a_summary_counts_every_core_types_instructions_and_no_other_event() {
        let count =
            |value: f64| json!({"values": {"new": {"value": value, "pcnt_running": 100.0}}});
        let summary = json!({
            "module_path": "instr::w1", "id": "a", "version": "9",
            "profiles": [
                {"tool": "Callgrind", "data": {"parts": "another tool's"}},
                {"tool": "Perf", "data": {"parts": [
                    {"metrics": {"cpu_core/instructions/u": count(600.0),
                                 "cpu_core/branch-instructions/u": count(50.0),
                                 "cycles:u": count(9.0)}},
                    {"metrics": {"cpu_atom/instructions:u/": count(400.0)}},
                ]}},
            ],
        });
        let bare = json!({"module_path": "m", "profiles": []});
        let got = counts(&format!("text\n{summary}\n{bare}\n")).expect("two summaries");
        let want = BTreeMap::from([("instr::w1::a".to_owned(), 1000.0), ("m".to_owned(), 0.0)]);
        assert_eq!(got, want);
        for bad in ["{not json", "{\"id\": \"a\"}"] {
            assert!(counts(bad).is_err(), "{bad}");
        }
    }
}
