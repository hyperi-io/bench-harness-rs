// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/callgrind.rs
// Purpose:   Where an arm's cost sits: Callgrind's out files read by function and by source line
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Where an arm's cost sits: each side's bench run under Gungraun's Callgrind, its out file read
//! into self cost by function and by source line, the base against the head.
//!
//! Callgrind runs under Valgrind's CPUID, so a runtime-dispatched kernel takes another branch than
//! under perf. Its counts attribute cost and never enter a table beside perf counts. The tables
//! are grippo's `w_ab.py callgrind` tables, with a tie in the function ranking broken by name.

use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::hash::{BuildHasher, Hash};
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bench_harness::row::ROW_PREFIX;
use serde_json::{Map, Value, json};

use crate::ab::{AbError, prebuilt_fixtures, prebuilt_runner};
use crate::bundle::open::{OpenSide, Tool, gungraun_command};
use crate::bundle::{self, Request, SIDES, Tools, WORKTREE};
use crate::group::Interrupt;
use crate::host::HostError;
use crate::lock::{HostLock, lock_path};
use crate::parse::Source;
use crate::run::{FILTER_ENV, INVENTORY_SUFFIX, Invocations, ROWS_ENV, bench_key};
use crate::run_record::python_str;

/// The note a report opens with.
pub const NOTE: &str = "Callgrind runs under Valgrind's CPUID, so a runtime-dispatched kernel \
                        takes another branch than under perf. These counts attribute cost, and \
                        never enter a table beside perf counts.";
/// The baselines a run saves, the base's first.
pub const TAGS: [&str; 2] = ["base", "head"];
/// The share of Gungraun's `Ir` an out file's total may differ by before it's warned.
pub const TOTAL_TOLERANCE: f64 = 0.005;
/// The characters of a function's name a table shows.
const NAME_CHARS: usize = 140;
/// The bench target a prebuilt pair runs when none is named.
const DEFAULT_SOURCE: &str = "instr";

/// Values summed by key, each key in the order it first appears.
#[derive(Clone, Debug)]
pub struct Tally<K, V> {
    index: HashMap<K, usize>,
    entries: Vec<(K, V)>,
}

impl<K: PartialEq, V: PartialEq> PartialEq for Tally<K, V> {
    /// Equal when the keys, their sums and their order are, which the index follows from.
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl<K, V> Default for Tally<K, V> {
    fn default() -> Self {
        Self {
            index: HashMap::new(),
            entries: Vec::new(),
        }
    }
}

impl<K: Hash + Eq + Clone, V: Copy + AddAssign> Tally<K, V> {
    /// Adds `value` to `key`'s sum.
    pub fn add(&mut self, key: &K, value: V) {
        if let Some(&at) = self.index.get(key) {
            self.entries[at].1 += value;
        } else {
            self.index.insert(key.clone(), self.entries.len());
            self.entries.push((key.clone(), value));
        }
    }

    /// `key`'s sum, `None` when it has none.
    #[must_use]
    pub fn get(&self, key: &K) -> Option<V> {
        self.index.get(key).map(|&at| self.entries[at].1)
    }

    /// Each key and its sum, first seen first.
    #[must_use]
    pub fn entries(&self) -> &[(K, V)] {
        &self.entries
    }
}

/// Self cost by function, and by source file and line, from one Callgrind out file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Costs {
    /// Each function's self cost.
    pub functions: Tally<String, i64>,
    /// Each source line's self cost, by file and line.
    pub lines: Tally<(String, i64), i64>,
}

/// `text` split as Python's `str.splitlines` splits it.
fn python_lines(text: &str) -> impl Iterator<Item = &str> {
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

/// `token` as Python's `int(token, base)` reads it, for base 10 and base 0, where a `0x`, `0o` or
/// `0b` prefix sets the base and a decimal has no leading zero. `None` where Python would raise.
fn python_int(token: &str, base: u32) -> Option<i64> {
    let (negative, body) = token.strip_prefix('-').map_or_else(
        || (false, token.strip_prefix('+').unwrap_or(token)),
        |rest| (true, rest),
    );
    let prefix = body.get(..2).map(str::to_ascii_lowercase);
    let (radix, digits) = match (base, prefix.as_deref()) {
        (0, Some("0x")) => (16, &body[2..]),
        (0, Some("0o")) => (8, &body[2..]),
        (0, Some("0b")) => (2, &body[2..]),
        _ => (10, body),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    if base == 0 && radix == 10 && digits.starts_with('0') && digits.bytes().any(|b| b != b'0') {
        return None;
    }
    let magnitude = i64::from_str_radix(digits, radix).ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

/// A name from a Callgrind file, which may give it once as `(id) name` and then as `(id)` alone.
fn resolve(table: &mut HashMap<String, String>, text: &str) -> String {
    let Some(rest) = text.strip_prefix('(') else {
        return text.to_owned();
    };
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let Some(after) = rest[digits..].strip_prefix(')').filter(|_| digits > 0) else {
        return text.to_owned();
    };
    let id = &rest[..digits];
    if let Some(name) = after.strip_prefix(' ') {
        table.insert(id.to_owned(), name.to_owned());
    }
    table.get(id).cloned().unwrap_or_else(|| text.to_owned())
}

/// Each distinct file name once, by number, so a cost line keys its file without a copy.
#[derive(Default)]
struct Files {
    names: Vec<String>,
    ids: HashMap<String, usize>,
}

impl Files {
    fn id(&mut self, name: String) -> usize {
        if let Some(&id) = self.ids.get(&name) {
            return id;
        }
        let id = self.names.len();
        self.names.push(name.clone());
        self.ids.insert(name, id);
        id
    }
}

/// Self cost by function and by source line from a Callgrind out file's text, as `w_ab.py` reads
/// it.
///
/// A cost is the line's first event. The cost line after `calls=` costs the call, which the
/// callee's own lines count, so it's skipped. A cost line with no event costs 0, as Callgrind's
/// format has it.
///
/// # Errors
///
/// `positions:` names no `line`, or a cost line is short of its positions or holds a number that
/// doesn't parse.
pub fn parse(text: &str) -> Result<Costs, String> {
    let mut file_names: HashMap<String, String> = HashMap::new();
    let mut function_names: HashMap<String, String> = HashMap::new();
    let mut files = Files::default();
    let mut functions: Tally<String, i64> = Tally::default();
    let mut lines: Tally<(usize, i64), i64> = Tally::default();
    let (mut line_column, mut last) = (0, vec![0_i64]);
    let mut unit_file = files.id(String::new());
    let mut current_file = unit_file;
    let mut current_function = String::new();
    let mut skip = false;
    for (at, raw) in python_lines(text).enumerate() {
        let error = |why: &str| format!("line {}: {why}: {raw}", at + 1);
        if raw.starts_with("positions:") {
            let names: Vec<&str> = raw.split_whitespace().skip(1).collect();
            line_column = names
                .iter()
                .position(|name| *name == "line")
                .ok_or_else(|| error("positions: names no line"))?;
            last = vec![0; names.len()];
        } else if let Some(name) = raw.strip_prefix("fl=") {
            unit_file = files.id(resolve(&mut file_names, name));
            current_file = unit_file;
        } else if let Some(name) = raw.strip_prefix("fi=").or_else(|| raw.strip_prefix("fe=")) {
            current_file = files.id(resolve(&mut file_names, name));
        } else if let Some(name) = raw.strip_prefix("fn=") {
            current_function = resolve(&mut function_names, name);
            current_file = unit_file;
        } else if let Some(name) = raw
            .strip_prefix("cfi=")
            .or_else(|| raw.strip_prefix("cfl="))
        {
            resolve(&mut file_names, name);
        } else if let Some(name) = raw.strip_prefix("cfn=") {
            resolve(&mut function_names, name);
        } else if raw.starts_with("calls=") {
            skip = true;
        } else if raw.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | '*')) {
            let mut cells = raw.split_whitespace();
            for slot in &mut last {
                let token = cells
                    .next()
                    .ok_or_else(|| error("a cost line short of its positions"))?;
                let bad = || error("a position isn't a number");
                if token.starts_with(['+', '-']) {
                    *slot = slot
                        .checked_add(python_int(token, 10).ok_or_else(bad)?)
                        .ok_or_else(bad)?;
                } else if token != "*" {
                    *slot = python_int(token, 0).ok_or_else(bad)?;
                }
            }
            if skip {
                skip = false;
                continue;
            }
            let cost = match cells.next() {
                Some(cell) => python_int(cell, 10).ok_or_else(|| error("a cost isn't a number"))?,
                None => 0,
            };
            functions.add(&current_function, cost);
            lines.add(&(current_file, last[line_column]), cost);
        }
    }
    let mut named = Tally::default();
    for ((file, line), cost) in lines.entries() {
        named.add(&(files.names[*file].clone(), *line), *cost);
    }
    Ok(Costs {
        functions,
        lines: named,
    })
}

/// `name` without the `::h` and 16 hex digits Rust appends to a symbol, which differ between two
/// builds.
#[must_use]
pub fn cut_hash(name: &str) -> &str {
    let Some(at) = name.len().checked_sub(19) else {
        return name;
    };
    match name.get(at..) {
        Some(tail)
            if tail.starts_with("::h")
                && tail[3..]
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            &name[..at]
        }
        _ => name,
    }
}

/// Where the source root a build writes ends, when the path names from `at` open one: a bundle's
/// or `w_ab.py`'s build directory, a registry crate or the standard library.
fn source_root_end(parts: &[&str], at: usize) -> Option<usize> {
    let next = |ahead: usize| parts.get(at + ahead).copied();
    let end = match parts[at] {
        name if name.starts_with(".bench-src") => at + 1,
        name if name.len() > ".w-ab-".len()
            && name.starts_with(".w-ab-")
            && next(1) == Some("src") =>
        {
            at + 2
        }
        "registry" if next(1) == Some("src") && next(2).is_some_and(|name| !name.is_empty()) => {
            at + 3
        }
        "rustc"
            if next(1).is_some_and(|hash| {
                !hash.is_empty() && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }) =>
        {
            at + 2
        }
        _ => return None,
    };
    (end < parts.len()).then_some(end)
}

/// Whether `path` is Rust the build compiled, so has line tables only when the build gives them:
/// a `.rs` file outside the standard library, which ships with its own. The library's paths are
/// `/rustc/<commit>/`, or the toolchain's `lib/rustlib/src/rust/` where its source is installed.
fn built_rust(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let std = parts
        .windows(3)
        .any(|three| three == ["rustlib", "src", "rust"])
        || (1..parts.len()).any(|at| parts[at] == "rustc" && source_root_end(&parts, at).is_some());
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rs"))
        && !std
}

/// A source path without the directory its build ran in: cut after the last source root in it,
/// then without `root/`, as `w_ab.py` cuts it.
#[must_use]
pub fn shorten(path: &str, root: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    let cut = (1..parts.len())
        .filter_map(|at| source_root_end(&parts, at))
        .next_back();
    let rest = cut.map_or_else(|| path.to_owned(), |end| parts[end..].join("/"));
    rest.strip_prefix(&format!("{root}/"))
        .map_or_else(|| rest.clone(), str::to_owned)
}

/// NaN as Python formats it: signed when its sign bit is set or `signed` asks for a sign.
const fn python_nan(value: f64, signed: bool) -> &'static str {
    match (value.is_sign_negative(), signed) {
        (true, _) => "-nan",
        (false, true) => "+nan",
        (false, false) => "nan",
    }
}

/// `text`, a formatted number, with a comma between each three digits of its whole part.
fn commas(text: &str) -> String {
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'-' | b'+') => text.split_at(1),
        _ => ("", text),
    };
    let (whole, fraction) = rest.find('.').map_or((rest, ""), |at| rest.split_at(at));
    if !whole.bytes().all(|b| b.is_ascii_digit()) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + whole.len() / 3);
    out.push_str(sign);
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && (whole.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push_str(fraction);
    out
}

/// `value` to one place with thousands grouped, as Python's `{:,.1f}`.
#[must_use]
pub fn one_place(value: f64) -> String {
    if value.is_nan() {
        return python_nan(value, false).to_owned();
    }
    commas(&format!("{value:.1}"))
}

/// `value` signed, to one place with thousands grouped, as Python's `{:+,.1f}`.
#[must_use]
pub fn signed_one_place(value: f64) -> String {
    if value.is_nan() {
        return python_nan(value, true).to_owned();
    }
    commas(&format!("{value:+.1}"))
}

/// `value` rounded to one place, as Python's `round(value, 1)`.
fn round_one(value: f64) -> f64 {
    format!("{value:.1}").parse().unwrap_or(value)
}

/// A percent change to four places, signed, with no minus on a zero.
fn pct(value: f64) -> String {
    if value.is_nan() {
        return format!("{}%", python_nan(value, true));
    }
    let shown = format!("{value:+.4}");
    if shown == "-0.0000" {
        "+0.0000%".to_owned()
    } else {
        format!("{shown}%")
    }
}

/// Each function's cost an operation, its name's hash cut so two builds' names meet, summed in the
/// order the names first appear.
#[allow(
    clippy::cast_precision_loss,
    reason = "Python's int over float, which the tables match"
)]
fn per_operation(costs: &Tally<String, i64>, scale: f64) -> Tally<String, f64> {
    let mut merged = Tally::default();
    for (name, cost) in costs.entries() {
        merged.add(&cut_hash(name).to_owned(), *cost as f64 / scale);
    }
    merged
}

fn order(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

/// The `top` functions of `sides`, base first and head last.
///
/// They rank by the change rounded to one place, largest first, then by the largest cost on any
/// side, then by name, so a tie at the cut is the same on every run.
#[must_use]
pub fn ranked(sides: &[Tally<String, f64>], top: usize) -> Vec<String> {
    let (Some(first), Some(last)) = (sides.first(), sides.last()) else {
        return Vec::new();
    };
    let cost = |side: &Tally<String, f64>, name: &String| side.get(name).unwrap_or(0.0);
    let mut seen: HashSet<&String> = HashSet::new();
    let mut keyed: Vec<(f64, f64, &String)> = Vec::new();
    for name in sides
        .iter()
        .flat_map(|side| side.entries().iter().map(|(name, _)| name))
    {
        if seen.insert(name) {
            let change = round_one((cost(last, name) - cost(first, name)).abs());
            let most = sides
                .iter()
                .map(|side| cost(side, name))
                .fold(f64::NEG_INFINITY, f64::max);
            keyed.push((change, most, name));
        }
    }
    keyed.sort_by(|a, b| {
        order(b.0, a.0)
            .then(order(b.1, a.1))
            .then_with(|| a.2.cmp(b.2))
    });
    keyed
        .into_iter()
        .take(top)
        .map(|(_, _, name)| name.clone())
        .collect()
}

/// Appends a markdown table to `text`.
fn table(text: &mut String, headers: &[String], rows: &[Vec<String>]) {
    let _ = writeln!(text, "| {} |", headers.join(" | "));
    let _ = writeln!(text, "|{}", " --- |".repeat(headers.len()));
    for row in rows {
        let _ = writeln!(text, "| {} |", row.join(" | "));
    }
}

/// One side's Callgrind run of an arm: Gungraun's summary and its out file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmRun {
    /// Gungraun's JSON summary.
    pub summary: Value,
    /// The Callgrind out file it saved.
    pub file: PathBuf,
}

/// What a report reads: each side's tag and its arms by bench key, in the order Gungraun reported
/// them, the base's side first.
pub type Runs = Vec<(String, Vec<(String, ArmRun)>)>;

/// How much a report shows.
#[derive(Clone, Copy, Debug)]
pub struct Shown<'a> {
    /// The checkout a source path is shown relative to.
    pub root: &'a str,
    /// Functions an arm.
    pub top: usize,
    /// Source lines an arm.
    pub lines: usize,
}

/// A report: the tables as text, the same as JSON, and what it warns of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The markdown tables.
    pub text: String,
    /// The same as JSON.
    pub json: Value,
    /// Each warning.
    pub warnings: Vec<String>,
}

/// Gungraun's Callgrind `Ir` result in a summary: its first part's.
fn ir_result<'a>(key: &str, summary: &'a Value) -> Result<&'a Value, String> {
    let profile = summary["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|profile| profile["tool"] == "Callgrind")
        .ok_or_else(|| format!("{key} has no Callgrind profile"))?;
    let metrics = &profile["data"]["parts"][0]["metrics"];
    metrics.get("Ir").ok_or_else(|| {
        let mut names: Vec<&String> = metrics
            .as_object()
            .map_or_default(|metrics| metrics.keys().collect());
        names.sort();
        format!("{key} has no Ir: it has {names:?}")
    })
}

/// A metric value: a bare number, or an object holding it in `value`. A string reads as a number,
/// as Gungraun writes a change.
fn number(cell: &Value) -> Option<f64> {
    let cell = cell.get("value").unwrap_or(cell);
    cell.as_f64().or_else(|| cell.as_str()?.parse().ok())
}

/// What an arm's count divides by: N x B for a record arm, N otherwise, 1 with no inventory row.
fn divisor(row: Option<&Map<String, Value>>) -> f64 {
    let Some(row) = row else {
        return 1.0;
    };
    let field = |name: &str| row.get(name).and_then(Value::as_f64).unwrap_or(0.0);
    if row.get("unit").and_then(Value::as_str) == Some("record") {
        field("n") * field("b")
    } else {
        field("n")
    }
}

/// The arms the head's build runs that another build lacks, such as one the head adds.
fn missing_arms(runs: &Runs) -> HashSet<&str> {
    let Some((_, head)) = runs.last() else {
        return HashSet::new();
    };
    head.iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| {
            runs.iter()
                .any(|(_, arms)| !arms.iter().any(|(other, _)| other == key))
        })
        .collect()
}

/// The function table of one arm, its functions ranked: each side's cost an operation, and the
/// head's change from the base when there are two sides. Returns the rows as JSON.
fn function_table(
    text: &mut String,
    tags: &[String],
    by_name: &[Tally<String, f64>],
    top: usize,
) -> Vec<Value> {
    let cost = |side: &Tally<String, f64>, name: &String| side.get(name).unwrap_or(0.0);
    let (Some(first), Some(last)) = (by_name.first(), by_name.last()) else {
        return Vec::new();
    };
    let mut headers = vec!["Function".to_owned()];
    headers.extend(tags.iter().cloned());
    if tags.len() > 1 {
        headers.push("Change".to_owned());
    }
    let mut rows = Vec::new();
    let mut functions = Vec::new();
    for name in &ranked(by_name, top) {
        let mut cells = vec![name.chars().take(NAME_CHARS).collect::<String>()];
        let mut costs = Map::new();
        for (tag, side) in tags.iter().zip(by_name) {
            cells.push(one_place(cost(side, name)));
            costs.insert(tag.clone(), Value::from(cost(side, name)));
        }
        let moved = cost(last, name) - cost(first, name);
        if tags.len() > 1 {
            cells.push(signed_one_place(moved));
        }
        rows.push(cells);
        functions.push(json!({ "name": name, "costs": costs, "change": moved }));
    }
    text.push('\n');
    table(text, &headers, &rows);
    functions
}

/// The table of the head's heaviest source lines, an operation each. Returns the rows as JSON.
#[allow(
    clippy::cast_precision_loss,
    reason = "Python's int over float, which the tables match"
)]
fn line_table(
    text: &mut String,
    (tag, lines): (&str, &Tally<(String, i64), i64>),
    scale: f64,
    shown: &Shown<'_>,
) -> Vec<Value> {
    let mut heaviest: Vec<&((String, i64), i64)> = lines.entries().iter().collect();
    heaviest.sort_by_key(|entry| Reverse(entry.1));
    heaviest.truncate(shown.lines);
    let mut rows = Vec::new();
    let mut shown_lines = Vec::new();
    for ((file, line), cost) in heaviest {
        let file = shorten(file, shown.root);
        rows.push(vec![
            format!("{file}:{line}"),
            one_place(*cost as f64 / scale),
        ]);
        shown_lines.push(json!({ "file": file, "line": line, "cost": *cost as f64 / scale }));
    }
    text.push('\n');
    table(
        text,
        &[format!("Line, {tag}"), "Instructions".to_owned()],
        &rows,
    );
    shown_lines
}

/// One compared arm's section of a report: each side's total, Gungraun's change, the function
/// table and the line table. Returns the section as JSON.
#[allow(
    clippy::cast_precision_loss,
    reason = "Python's int over float, which the tables match"
)]
fn arm_section(
    (key, head_run): (&str, &ArmRun),
    (runs, row): (&Runs, Option<&Map<String, Value>>),
    shown: &Shown<'_>,
    (text, warnings): (&mut String, &mut Vec<String>),
) -> Result<Value, String> {
    let scale = divisor(row);
    if !scale.is_normal() {
        return Err(format!("{key}: its inventory row divides by {scale}"));
    }
    let field = |name: &str, default: &str| {
        row.and_then(|row| row.get(name))
            .map_or_else(|| default.to_owned(), python_str)
    };
    let (id, unit) = (field("id", key), field("unit", "run"));
    let _ = writeln!(text, "\n### {id}, instructions a {unit}");
    let tags: Vec<String> = runs.iter().map(|(tag, _)| tag.clone()).collect();
    let mut parsed = Vec::new();
    let (mut totals, mut counts) = (Map::new(), Map::new());
    for (tag, side) in runs {
        let run = side
            .iter()
            .find(|(other, _)| other == key)
            .map(|(_, run)| run)
            .ok_or_else(|| format!("{key} has no {tag} run"))?;
        let bytes = fs::read(&run.file).map_err(|why| format!("{}: {why}", run.file.display()))?;
        let costs = parse(&String::from_utf8_lossy(&bytes))
            .map_err(|why| format!("{}: {why}", run.file.display()))?;
        let counted = number(&ir_result(key, &run.summary)?["values"]["new"])
            .ok_or_else(|| format!("{key}: {tag}'s Ir has no new value"))?;
        let total: i64 = costs.functions.entries().iter().map(|(_, cost)| cost).sum();
        if (total as f64 - counted).abs() > TOTAL_TOLERANCE * counted {
            warnings.push(format!(
                "{key} {tag}: out file {} against Gungraun's {}",
                commas(&total.to_string()),
                commas(&format!("{counted:.0}"))
            ));
        }
        let _ = writeln!(text, "- {tag}: {}", one_place(total as f64 / scale));
        totals.insert(tag.clone(), Value::from(total as f64 / scale));
        counts.insert(
            tag.clone(),
            json!({ "out_file": total, "gungraun_ir": counted }),
        );
        parsed.push(costs);
    }
    let change = ir_result(key, &head_run.summary)?
        .get("change")
        .filter(|change| change.as_object().is_some_and(|fields| !fields.is_empty()))
        .and_then(|change| number(&change["diff_pct"]));
    if let Some(change) = change {
        let _ = writeln!(text, "- Gungraun's change in Ir: {}", pct(change));
    }
    let by_name: Vec<Tally<String, f64>> = parsed
        .iter()
        .map(|costs| per_operation(&costs.functions, scale))
        .collect();
    let functions = function_table(text, &tags, &by_name, shown.top);
    let (Some(last), Some(head)) = (tags.last(), parsed.last()) else {
        return Err(format!("{key} has no run"));
    };
    if !head.lines.entries().is_empty()
        && !head
            .lines
            .entries()
            .iter()
            .any(|((file, line), _)| *line != 0 && built_rust(file))
    {
        warnings.push(format!(
            "{key}: {last}'s out file has no line of Rust the build compiled, so it has no line \
             tables"
        ));
    }
    let lines = line_table(text, (last, &head.lines), scale, shown);
    Ok(json!({
        "key": key, "id": id, "unit": unit, "scale": scale, "compared": true,
        "totals": totals, "counts": counts, "change_pct": change,
        "functions": functions, "lines": lines,
    }))
}

/// Each arm's cost by function, base against head, and its heaviest source lines, as text and as
/// JSON. An arm the head runs and another side doesn't has no comparison.
///
/// # Errors
///
/// An out file can't be read or parsed, a summary has no Callgrind `Ir`, or an arm divides by 0.
pub fn report<S: BuildHasher>(
    runs: &Runs,
    rows: &HashMap<String, Map<String, Value>, S>,
    shown: &Shown<'_>,
) -> Result<Report, String> {
    let Some((_, head)) = runs.last() else {
        return Err("no Callgrind run to report".to_owned());
    };
    let mut text = format!("{NOTE}\n");
    let mut warnings = Vec::new();
    let mut arms = Vec::new();
    let missing = missing_arms(runs);
    for (key, head_run) in head {
        if missing.contains(key.as_str()) {
            let _ = writeln!(
                text,
                "\n### {key}: not in every build, so it has no comparison"
            );
            arms.push(json!({ "key": key, "compared": false }));
            continue;
        }
        arms.push(arm_section(
            (key, head_run),
            (runs, rows.get(key)),
            shown,
            (&mut text, &mut warnings),
        )?);
    }
    let tags: Vec<&String> = runs.iter().map(|(tag, _)| tag).collect();
    Ok(Report {
        text,
        json: json!({ "note": NOTE, "tags": tags, "arms": arms, "warnings": warnings }),
        warnings,
    })
}

/// What a Callgrind run reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// The working tree alone.
    Tree,
    /// A revision built as the base and the working tree as the head, in one path.
    Base(String),
    /// A prebuilt pair.
    Prebuilt {
        /// The base's bench executable.
        base: PathBuf,
        /// The head's.
        head: PathBuf,
        /// The gungraun-runner both run under, else one on PATH.
        runner: Option<PathBuf>,
        /// The fixtures, else the repo's `bench:` block's.
        fixtures: Option<PathBuf>,
    },
}

/// A Callgrind run.
#[derive(Clone, Debug)]
pub struct Run {
    /// What it reads.
    pub input: Input,
    /// The repo's top directory: the working tree, its `bench:` block, and what a source path is
    /// shown relative to.
    pub repo: PathBuf,
    /// Where its builds, Gungraun home and invocations go.
    pub out: PathBuf,
    /// The gungraun source run, else the block's one.
    pub bench: Option<String>,
    /// The arms run, a `GUNGRAUN_FILTER` pattern.
    pub filter: Option<String>,
    /// Functions an arm.
    pub top: usize,
    /// Source lines an arm.
    pub lines: usize,
    /// How long to wait for the host lock.
    pub lock_wait: Duration,
}

/// One side as Callgrind runs it.
#[derive(Clone, Debug)]
struct Side {
    tag: &'static str,
    exe: PathBuf,
    runner: PathBuf,
    fixtures: PathBuf,
    workspace_root: PathBuf,
}

/// The gungraun source a run reads: `bench` when the block has it, else the block's one.
fn pick_source(sources: &[Source], bench: Option<&str>) -> Result<String, AbError> {
    let names: Vec<&str> = sources
        .iter()
        .filter(|source| matches!(source, Source::Gungraun { .. }))
        .map(Source::name)
        .collect();
    match (bench, names.as_slice()) {
        (Some(bench), _) if names.contains(&bench) => Ok(bench.to_owned()),
        (Some(bench), _) => Err(AbError::Failed(format!(
            "the bench: block has no gungraun source {bench}: it has {}",
            names.join(", ")
        ))),
        (None, [one]) => Ok((*one).to_owned()),
        (None, []) => Err(AbError::Failed(
            "the bench: block has no gungraun source".to_owned(),
        )),
        (None, _) => Err(AbError::Failed(format!(
            "the bench: block has {} gungraun sources: name one with --bench",
            names.len()
        ))),
    }
}

/// Builds the working tree, and the base when given, with line tables in one path under the repo,
/// into `out`. Returns the sides built.
///
/// # Errors
///
/// A revision doesn't resolve or a build fails.
pub fn build(
    tools: &Tools,
    asked: &Run,
    progress: &dyn Fn(&str),
) -> Result<Vec<bundle::Side>, AbError> {
    let before = match &asked.input {
        Input::Base(rev) => rev.as_str(),
        Input::Tree | Input::Prebuilt { .. } => WORKTREE,
    };
    let request = Request {
        repo: &asked.repo,
        before,
        after: WORKTREE,
        out: &asked.out,
        build_floor: false,
        recheck: false,
    };
    let mut sides = bundle::plan(tools, &request).map_err(|why| AbError::Failed(why.0))?;
    if asked.input == Input::Tree {
        sides.retain(|side| side.name == SIDES[1]);
        fs::remove_dir_all(asked.out.join(SIDES[0])).ok();
    }
    for side in &mut sides {
        side.line_tables = true;
    }
    bundle::build_sides(tools, &asked.repo, &sides, &asked.out, progress)
        .map_err(|why| AbError::Failed(why.0))?;
    Ok(sides)
}

/// The sides a built run reads, and the source they run.
fn built_sides(asked: &Run, sides: &[bundle::Side]) -> Result<(Vec<Side>, String), AbError> {
    let mut opened = Vec::new();
    for side in sides {
        opened.push(
            OpenSide::open(&asked.out.join(side.name)).map_err(|why| AbError::Failed(why.0))?,
        );
    }
    let head = opened
        .last()
        .ok_or_else(|| AbError::Failed("nothing was built".to_owned()))?;
    let source = pick_source(&head.block.sources, asked.bench.as_deref())?;
    let mut read = Vec::new();
    for side in &opened {
        let tag = if side.name == SIDES[0] {
            TAGS[0]
        } else {
            TAGS[1]
        };
        read.push(Side {
            tag,
            exe: side.dir.join("bin").join(&source),
            runner: side.dir.join("runner").join(crate::runner::RUNNER),
            fixtures: side
                .fixtures()
                .map_err(|why| AbError::Failed(format!("{}: {why}", side.dir.display())))?,
            workspace_root: side.dir.clone(),
        });
    }
    Ok((read, source))
}

/// Runs `side` under Callgrind into `home`, saved as its tag's baseline and compared with
/// `against`'s when given, and finds each arm's out file.
fn run_side(
    side: &Side,
    (source, home): (&str, &Path),
    filter: Option<&str>,
    against: Option<&str>,
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<Vec<(String, ArmRun)>, AbError> {
    let failed = |why: String| AbError::Failed(format!("{}/{source}: {why}", side.tag));
    let mut command = gungraun_command(
        &side.exe,
        Tool::Callgrind,
        home,
        &side.workspace_root,
        &side.runner,
        &side.fixtures,
    )
    .map_err(|why| failed(why.to_string()))?;
    command.arg(format!("--save-baseline={}", side.tag));
    if let Some(against) = against {
        command.arg(format!("--baseline={against}"));
    }
    command.env_remove(ROWS_ENV);
    match filter {
        Some(filter) => command.env(FILTER_ENV, filter),
        None => command.env_remove(FILTER_ENV),
    };
    let stdout = log.run(side.tag, source, filter, &mut command, interrupt)?;
    let mut found: Vec<(String, ArmRun)> = Vec::new();
    for line in python_lines(&stdout).filter(|line| line.starts_with('{')) {
        let summary: Value = serde_json::from_str(line)
            .map_err(|why| failed(format!("a gungraun summary: {why}")))?;
        let field = |name: &str| summary[name].as_str().unwrap_or_default().to_owned();
        let dir = Path::new(&field("project_root")).join(field("output_dir"));
        let name = format!(
            "callgrind.{}.{}.out.base@{}",
            python_str(&summary["function_name"]),
            python_str(&summary["id"]),
            side.tag
        );
        let file = dir.join(&name);
        if !file.is_file() {
            return Err(failed(format!(
                "no Callgrind file {name} under {}",
                dir.display()
            )));
        }
        let key = bench_key(&summary);
        let run = ArmRun { summary, file };
        match found.iter_mut().find(|(other, _)| *other == key) {
            Some(slot) => slot.1 = run,
            None => found.push((key, run)),
        }
    }
    Ok(found)
}

/// The bench's inventory rows by gungraun key, none when it wrote no inventory.
///
/// # Errors
///
/// A line of it isn't a JSON object.
pub fn inventory(home: &Path, source: &str) -> Result<HashMap<String, Map<String, Value>>, String> {
    let path = home.join(format!("{source}{INVENTORY_SUFFIX}"));
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(HashMap::new());
    };
    let mut rows = HashMap::new();
    for line in python_lines(&text).filter(|line| !line.trim().is_empty()) {
        let Ok(Value::Object(row)) =
            serde_json::from_str(line.strip_prefix(ROW_PREFIX).unwrap_or(line))
        else {
            return Err(format!("{}: a line isn't a JSON object", path.display()));
        };
        if let Some(key) = row.get("bench_key") {
            rows.insert(python_str(key), row);
        }
    }
    Ok(rows)
}

/// Builds what `asked` names, runs each side under Callgrind under the host lock, and reports.
/// Returns the report and the lock's record.
///
/// # Errors
///
/// A build or a run fails, the host lock is held past the wait, or a signal arrives.
pub fn run(
    tools: &Tools,
    asked: &Run,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<(Report, Value), AbError> {
    let (sides, source) = match &asked.input {
        Input::Prebuilt {
            base,
            head,
            runner,
            fixtures,
        } => {
            let runner = prebuilt_runner(runner.as_deref())?;
            let (fixtures, _) = prebuilt_fixtures(fixtures.as_deref(), &asked.repo, &asked.out)?;
            let sides = [(TAGS[0], base), (TAGS[1], head)].map(|(tag, exe)| Side {
                tag,
                exe: exe.clone(),
                runner: runner.clone(),
                fixtures: fixtures.clone(),
                workspace_root: asked.repo.clone(),
            });
            let source = asked
                .bench
                .clone()
                .unwrap_or_else(|| DEFAULT_SOURCE.to_owned());
            (sides.to_vec(), source)
        }
        Input::Tree | Input::Base(_) => {
            let built = build(tools, asked, progress);
            if let Some(signal) = interrupt.signal() {
                return Err(AbError::Interrupted(signal));
            }
            built_sides(asked, &built?)?
        }
    };
    let lock = HostLock::acquire(&lock_path(), asked.lock_wait).map_err(HostError::from)?;
    let home = asked.out.join("home");
    let logs = asked.out.join("invocations");
    for dir in [&home, &logs] {
        fs::remove_dir_all(dir).ok();
    }
    let mut log = Invocations::new(logs);
    let mut runs: Runs = Vec::new();
    for side in &sides {
        let against = (side.tag == TAGS[1] && sides.len() > 1).then_some(TAGS[0]);
        let found = run_side(
            side,
            (&source, &home),
            asked.filter.as_deref(),
            against,
            (&mut log, interrupt),
        )?;
        runs.push((side.tag.to_owned(), found));
    }
    let lock = lock.release();
    let rows = inventory(&home, &source).map_err(AbError::Failed)?;
    let root = asked.repo.to_string_lossy();
    let shown = Shown {
        root: &root,
        top: asked.top,
        lines: asked.lines,
    };
    let report = report(&runs, &rows, &shown).map_err(AbError::Failed)?;
    Ok((report, lock))
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn a_number_reads_as_python_int_reads_it() {
        for (token, base, want) in [
            ("12", 0, Some(12)),
            ("0x1F", 0, Some(31)),
            ("0o17", 0, Some(15)),
            ("0b101", 0, Some(5)),
            ("-3", 10, Some(-3)),
            ("+3", 10, Some(3)),
            ("007", 10, Some(7)),
            ("007", 0, None),
            ("000", 0, Some(0)),
            ("+0x5", 10, None),
            ("+-5", 10, None),
            ("", 0, None),
            ("0x", 0, None),
            ("1_000", 0, None),
            ("99999999999999999999", 10, None),
        ] {
            assert_eq!(python_int(token, base), want, "{token} base {base}");
        }
    }

    #[test]
    fn a_compressed_name_resolves_by_its_id() {
        let mut table = HashMap::new();
        let seen: Vec<String> = [
            "(1) main",
            "(1)",
            "(2)",
            "(12)x",
            "plain",
            "(1)  two spaces",
            "(1)",
            "()",
        ]
        .iter()
        .map(|text| resolve(&mut table, text))
        .collect();
        assert_eq!(
            seen,
            [
                "main",
                "main",
                "(2)",
                "(12)x",
                "plain",
                " two spaces",
                " two spaces",
                "()"
            ]
        );
    }

    #[test]
    fn a_symbol_hash_is_cut_only_where_rust_puts_it() {
        for (name, want) in [
            ("grippo::f::h0123456789abcdef", "grippo::f"),
            (
                "grippo::f::h0123456789ABCDEF",
                "grippo::f::h0123456789ABCDEF",
            ),
            ("grippo::f::h0123456789abcde", "grippo::f::h0123456789abcde"),
            ("::h0123456789abcdef", ""),
            (
                "grippo::f::h0123456789abcdef::g",
                "grippo::f::h0123456789abcdef::g",
            ),
            ("é", "é"),
        ] {
            assert_eq!(cut_hash(name), want, "{name}");
        }
    }

    #[test]
    fn a_source_path_loses_its_build_directory() {
        let root = "/work/grippo-rs";
        for (path, want) in [
            (
                "/work/grippo-rs/.bench-src/crates/a/src/lib.rs",
                "crates/a/src/lib.rs",
            ),
            (
                "/tmp/.w-ab-x1/src/crates/a/src/lib.rs",
                "crates/a/src/lib.rs",
            ),
            (
                "/home/u/.cargo/registry/src/index.crates.io-1/memchr-2.7.4/src/lib.rs",
                "memchr-2.7.4/src/lib.rs",
            ),
            (
                "/rustc/0123abcd/library/core/src/slice/mod.rs",
                "library/core/src/slice/mod.rs",
            ),
            ("/work/grippo-rs/crates/a/src/lib.rs", "crates/a/src/lib.rs"),
            ("./elf/./elf/dl-catch.c", "./elf/./elf/dl-catch.c"),
            (
                "/rustc/0123ABCD/library/core.rs",
                "/rustc/0123ABCD/library/core.rs",
            ),
            ("/a/.w-ab-/src/lib.rs", "/a/.w-ab-/src/lib.rs"),
            ("/x/registry/src/a/registry/src/b/lib.rs", "lib.rs"),
            ("/x/rustc/ab/.bench-src/y/z.rs", "y/z.rs"),
            ("registry/src/a/lib.rs", "registry/src/a/lib.rs"),
            ("/x/rustc/abc", "/x/rustc/abc"),
            ("???", "???"),
        ] {
            assert_eq!(shorten(path, root), want, "{path}");
        }
        for (path, want) in [
            ("/work/grippo-rs/.bench-src/crates/a/src/lib.rs", true),
            (
                "/home/u/.cargo/registry/src/i/memchr-2.7.4/src/lib.rs",
                true,
            ),
            ("/rustc/0123abcd/library/core/src/slice/mod.rs", false),
            (
                "/home/u/.rustup/toolchains/stable/lib/rustlib/src/rust/library/core/src/ptr/mod.rs",
                false,
            ),
            ("/x/rustc/notahash/lib.rs", true),
            ("./elf/./elf/dl-catch.c", false),
            ("???", false),
        ] {
            assert_eq!(built_rust(path), want, "{path}");
        }
    }

    #[test]
    fn a_count_prints_as_python_formats_it() {
        for (value, plain, signed) in [
            (0.0, "0.0", "+0.0"),
            (1234.56, "1,234.6", "+1,234.6"),
            (-1234.56, "-1,234.6", "-1,234.6"),
            (0.25, "0.2", "+0.2"),
            (0.35, "0.3", "+0.3"),
            (2.5, "2.5", "+2.5"),
            (-0.04, "-0.0", "-0.0"),
            (999_999.96, "1,000,000.0", "+1,000,000.0"),
            (123.0, "123.0", "+123.0"),
            (
                1e21,
                "1,000,000,000,000,000,000,000.0",
                "+1,000,000,000,000,000,000,000.0",
            ),
            (f64::INFINITY, "inf", "+inf"),
            (f64::NAN, "nan", "+nan"),
        ] {
            assert_eq!(
                (one_place(value), signed_one_place(value)),
                (plain.to_owned(), signed.to_owned()),
                "{value}"
            );
        }
        assert_eq!(
            [pct(-0.00001), pct(2.5), pct(-12.345_67)],
            ["+0.0000%", "+2.5000%", "-12.3457%"]
        );
    }
}
