// Project:   bench-harness
// File:      crates/bench-harness/src/report.rs
// Purpose:   Markdown and HTML tables from BENCH_ROW result lines
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Markdown and HTML tables from `BENCH_ROW` result lines. The `bench-report` binary prints them.
//!
//! The report reads `result` rows, and a row with no `record` field is one. Each has `id`, `metric`,
//! `unit` and `value`, the metric for one operation. An id has one unit, and an id and metric pair
//! appears once. Lines without the prefix, and `inventory` and `observed` rows, are skipped.
//!
//! - [`Table::Values`]: a line an arm, with each metric's value and noise floor.
//! - [`Table::Ab`]: each row with `before` against that base: before, after, the median change and
//!   its range, the floor, the workload's control and the regression and win verdicts.
//! - [`Table::Versus`]: each row with `versus` is what a developer would otherwise use, set against
//!   the row it names. A line a job and alternative: the geometric mean of alternative over subject,
//!   the rows and the slowest row. Notes list the pairs left out and the ones the subject loses.
//!
//! Optional fields:
//!
//! - `noise_floor`: percent, `100 x (max - min) / median` of same-binary reads, not negative.
//! - `build_floor`: percent, the spread of medians across rebuilds of identical source, not
//!   negative. A row without one claims no win.
//! - `workload` and `control`: the A/B table shows each workload's control change beside its rows.
//! - `before`: the base's value an operation.
//! - `changes`: each read pair's percent change, after against before, in ABBA read order. Without
//!   it the row has one change, `value` against `before`.
//! - `regression` and `win`: verdicts the caller made, both or neither, shown in place of the
//!   report's own.
//! - `versus`: the id of the row this one is the alternative to, in the same unit, with `job`,
//!   `alternative`, `label` (the pair's name, else `<subject id> vs <id>`), `counted` (`false` leaves
//!   the pair out) and `note` (why).
//!
//! The A/B and versus tables take one metric, so a file of several needs [`Options::metric`], and a
//! row of another metric is skipped before its other fields are read. The verdicts are
//! [`verdict`]'s, in the report's words: a max change under +2% passes, a min at or
//! over +5% is reworked or goes opt-in, and a min at or over +2% is the owner's call. A win is a
//! whole range below minus the larger of the noise and build floors, and a row with no build floor
//! claims none. First and second pairs of each ABBA whose medians differ by more than the floor are
//! drift, and a row with no floor is inconclusive. An instruction count is judged on a floor of at
//! least [`verdict::COUNT_FLOOR`], and the table prints the floor as measured. A control past its
//! floor and a missing build floor are notes under the table, not verdicts.

#![deny(clippy::panic, clippy::expect_used)]

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;

use serde_json::{Map, Value};

use crate::row::ROW_PREFIX;
use crate::verdict::{self, Band, Floor, Judgement};

/// The page's style: collapsed borders, numbers to the right.
const STYLE: &str = "table{border-collapse:collapse}th,td{border:1px solid #ccc;padding:.25em .5em}\
                     td.num{text-align:right;font-variant-numeric:tabular-nums}";

/// The table a report renders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Table {
    /// A line an arm, with each metric's value and noise floor.
    #[default]
    Values,
    /// Each row with `before`, against that base.
    Ab,
    /// Each job against what a developer would otherwise use.
    Versus,
}

/// How a report is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// A GitHub-flavoured markdown table, then its notes as a list.
    #[default]
    Markdown,
    /// An HTML `<table>`, then its notes as a `<ul>`, to embed in a page.
    HtmlFragment,
    /// A whole HTML document around the fragment.
    HtmlPage,
}

/// What [`render`] writes. Set the fields on [`Options::default`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// The table.
    pub table: Table,
    /// The output format.
    pub format: Format,
    /// Only rows of this metric.
    pub metric: Option<String>,
    /// What the versus table sets against the alternatives, named in its header and notes.
    pub subject: Option<String>,
    /// A line above the table, written raw so a caller can pass markdown, and the page's title.
    pub title: Option<String>,
}

/// Why a report couldn't be rendered.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReportError {
    /// A result line, numbered from 1, that isn't a row the report reads.
    Row {
        /// The line number.
        line: usize,
        /// What is wrong with it.
        problem: String,
    },
    /// Two result rows with one id and metric.
    Repeated {
        /// The row id.
        id: String,
        /// The metric.
        metric: String,
    },
    /// An A/B or versus table over more than one metric.
    Metrics(Vec<String>),
    /// A versus row whose unit differs from its subject's.
    Units {
        /// The alternative's row id.
        id: String,
        /// The alternative's unit.
        unit: String,
        /// The subject's row id.
        subject: String,
        /// The subject's unit.
        subject_unit: String,
    },
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Row { line, problem } => write!(f, "line {line}: {problem}"),
            Self::Repeated { id, metric } => write!(f, "{id} has two {metric} rows"),
            Self::Units {
                id,
                unit,
                subject,
                subject_unit,
            } => write!(
                f,
                "{id} is per {unit} and its subject {subject} is per {subject_unit}, so they can't be \
                 compared"
            ),
            Self::Metrics(metrics) => {
                write!(
                    f,
                    "the rows hold {}, so name one metric",
                    metrics.join(", ")
                )
            }
        }
    }
}

impl std::error::Error for ReportError {}

/// The table `options` names, from the `BENCH_ROW` lines in `input`, in `options.format`.
///
/// # Errors
///
/// A result line that isn't a row the report reads, an id and metric pair that repeats, an id with
/// two units, an A/B or versus table over more than one metric, or a versus pair in two units.
pub fn render(input: &str, options: &Options) -> Result<String, ReportError> {
    let rows = parse(input, options.metric.as_deref())?;
    let report = match options.table {
        Table::Values => values_table(&rows),
        Table::Ab => ab_table(&rows)?,
        Table::Versus => versus_table(&rows, options)?,
    };
    let title = options.title.as_deref();
    Ok(match options.format {
        Format::Markdown => markdown(&report, title),
        Format::HtmlFragment => fragment(&report, title),
        Format::HtmlPage => page(&report, title),
    })
}

/// One result row.
struct Row {
    id: String,
    metric: String,
    unit: String,
    value: f64,
    floor: Option<f64>,
    build: Option<f64>,
    workload: Option<String>,
    control: bool,
    base: Option<Base>,
    pairing: Option<Pairing>,
}

/// A row's base, which puts it in the A/B table.
struct Base {
    before: f64,
    changes: Vec<f64>,
    median: f64,
    low: f64,
    high: f64,
    verdict: Option<(String, String)>,
}

/// What a row is the alternative to, which puts it in the versus table.
struct Pairing {
    subject: String,
    job: String,
    alternative: String,
    label: Option<String>,
    counted: bool,
    note: Option<String>,
}

/// The result rows of `input`, only those of `metric` when it is given.
fn parse(input: &str, metric: Option<&str>) -> Result<Vec<Row>, ReportError> {
    let mut rows: Vec<Row> = Vec::new();
    let mut units: HashMap<String, String> = HashMap::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (index, line) in input.lines().enumerate() {
        let Some(json) = line.strip_prefix(ROW_PREFIX) else {
            continue;
        };
        let bad = |problem: String| ReportError::Row {
            line: index + 1,
            problem,
        };
        let Some(row) = result_row(json, metric).map_err(bad)? else {
            continue;
        };
        let unit = units
            .entry(row.id.clone())
            .or_insert_with(|| row.unit.clone());
        if *unit != row.unit {
            let (id, other) = (&row.id, &row.unit);
            return Err(bad(format!(
                "unit {other} differs from {unit} on an earlier row of {id}"
            )));
        }
        if !seen.insert((row.id.clone(), row.metric.clone())) {
            return Err(ReportError::Repeated {
                id: row.id,
                metric: row.metric,
            });
        }
        rows.push(row);
    }
    Ok(rows)
}

/// The row on one line after the prefix, `None` for a record other than `result` or a metric other
/// than `wanted`.
fn result_row(json: &str, wanted: Option<&str>) -> Result<Option<Row>, String> {
    let parsed: Value = serde_json::from_str(json).map_err(|err| format!("not JSON: {err}"))?;
    let Value::Object(row) = parsed else {
        return Err("not a JSON object".to_owned());
    };
    if text(&row, "record")?.is_some_and(|record| record != "result") {
        return Ok(None);
    }
    let metric = must(&row, "metric", text)?;
    if wanted.is_some_and(|wanted| wanted != metric) {
        return Ok(None);
    }
    let id = must(&row, "id", text)?;
    let unit = must(&row, "unit", text)?;
    let value = must(&row, "value", number)?;
    let floor = percent(&row, "noise_floor")?;
    let build = percent(&row, "build_floor")?;
    Ok(Some(Row {
        id,
        metric,
        unit,
        value,
        floor,
        build,
        workload: text(&row, "workload")?,
        control: flag(&row, "control")?.unwrap_or(false),
        base: base_of(&row, value)?,
        pairing: pairing_of(&row)?,
    }))
}

fn base_of(row: &Map<String, Value>, value: f64) -> Result<Option<Base>, String> {
    let Some(before) = number(row, "before")? else {
        return Ok(None);
    };
    let changes = match numbers(row, "changes")? {
        Some(changes) => changes,
        None if before == 0.0 => return Err("before is 0 and no changes are given".to_owned()),
        None => vec![100.0 * (value - before) / before],
    };
    let verdict = match (text(row, "regression")?, text(row, "win")?) {
        (Some(regression), Some(win)) => Some((regression, win)),
        (None, None) => None,
        _ => return Err("regression and win come as a pair".to_owned()),
    };
    Ok(Some(Base {
        before,
        median: verdict::median(&changes).ok_or("changes is empty")?,
        low: changes.iter().copied().fold(f64::INFINITY, f64::min),
        high: changes.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        changes,
        verdict,
    }))
}

fn pairing_of(row: &Map<String, Value>) -> Result<Option<Pairing>, String> {
    let Some(subject) = text(row, "versus")? else {
        return Ok(None);
    };
    Ok(Some(Pairing {
        subject,
        job: must(row, "job", text)?,
        alternative: must(row, "alternative", text)?,
        label: text(row, "label")?,
        counted: flag(row, "counted")?.unwrap_or(true),
        note: text(row, "note")?,
    }))
}

/// A field, `None` when it is absent or null.
fn field<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    row.get(key).filter(|value| !value.is_null())
}

/// A field `read` turns into `T`, else an error that names it as `what`.
fn typed<T>(
    row: &Map<String, Value>,
    key: &str,
    what: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Result<Option<T>, String> {
    field(row, key)
        .map(|value| read(value).ok_or_else(|| format!("{key} is not {what}")))
        .transpose()
}

fn text(row: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    typed(row, key, "a string", |value| {
        value.as_str().map(str::to_owned)
    })
}

fn number(row: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    typed(row, key, "a number", Value::as_f64)
}

/// A floor in percent, which can't be negative.
fn percent(row: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    let floor = number(row, key)?;
    if floor.is_some_and(|floor| floor.is_nan() || floor < 0.0) {
        return Err(format!("{key} is negative or not a number"));
    }
    Ok(floor)
}

fn flag(row: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    typed(row, key, "true or false", Value::as_bool)
}

fn numbers(row: &Map<String, Value>, key: &str) -> Result<Option<Vec<f64>>, String> {
    typed(row, key, "a list of numbers", |value| {
        value.as_array()?.iter().map(Value::as_f64).collect()
    })
}

/// A field `read` takes, which the row must have.
fn must<T>(
    row: &Map<String, Value>,
    key: &str,
    read: fn(&Map<String, Value>, &str) -> Result<Option<T>, String>,
) -> Result<T, String> {
    read(row, key)?.ok_or_else(|| format!("no {key}"))
}

/// The one metric `rows` hold, `None` when there are no rows.
fn one_metric<'a>(rows: impl Iterator<Item = &'a Row>) -> Result<Option<&'a str>, ReportError> {
    let metrics: Vec<&str> = grouped(rows.map(|row| (row.metric.as_str(), ())))
        .into_iter()
        .map(|(metric, _)| metric)
        .collect();
    match metrics.as_slice() {
        [] => Ok(None),
        [metric] => Ok(Some(metric)),
        _ => Err(ReportError::Metrics(
            metrics.iter().map(|&m| m.to_owned()).collect(),
        )),
    }
}

/// The distinct keys of `items` in the order each is first seen, each with its items.
fn grouped<K: Eq + Hash + Copy, T>(items: impl Iterator<Item = (K, T)>) -> Vec<(K, Vec<T>)> {
    let mut slots: HashMap<K, usize> = HashMap::new();
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for (key, item) in items {
        match slots.entry(key) {
            Entry::Occupied(slot) => {
                if let Some((_, found)) = groups.get_mut(*slot.get()) {
                    found.push(item);
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(groups.len());
                groups.push((key, vec![item]));
            }
        }
    }
    groups
}

/// How HTML aligns a column: text left, numbers right.
#[derive(Clone, Copy)]
enum Kind {
    Text,
    Number,
}

/// A table ready to write, and the lines under it.
struct Report {
    columns: Vec<(String, Kind)>,
    lines: Vec<Vec<String>>,
    notes: Vec<String>,
}

fn columns(names: &[(&str, Kind)]) -> Vec<(String, Kind)> {
    names
        .iter()
        .map(|&(name, kind)| (name.to_owned(), kind))
        .collect()
}

fn values_table(rows: &[Row]) -> Report {
    let cells: HashMap<(&str, &str), &Row> = rows
        .iter()
        .map(|row| ((row.id.as_str(), row.metric.as_str()), row))
        .collect();
    let metrics: Vec<(&str, bool)> = grouped(
        rows.iter()
            .map(|row| (row.metric.as_str(), row.floor.is_some())),
    )
    .into_iter()
    .map(|(metric, floors)| (metric, floors.contains(&true)))
    .collect();
    let mut header = columns(&[("Arm", Kind::Text), ("Per", Kind::Text)]);
    for &(metric, floored) in &metrics {
        header.push((metric.to_owned(), Kind::Number));
        if floored {
            header.push(("Floor".to_owned(), Kind::Number));
        }
    }
    let lines = grouped(rows.iter().map(|row| (row.id.as_str(), row.unit.as_str())))
        .into_iter()
        .map(|(id, units)| {
            let mut line = Vec::with_capacity(header.len());
            line.push(id.to_owned());
            line.push(units.first().copied().unwrap_or_default().to_owned());
            for &(metric, floored) in &metrics {
                let row = cells.get(&(id, metric));
                line.push(row.map_or_else(String::new, |row| thousands(row.value)));
                if floored {
                    let floor = row.and_then(|row| row.floor);
                    line.push(floor.map_or_else(String::new, |floor| format!("{floor:.2}%")));
                }
            }
            line
        })
        .collect();
    Report {
        columns: header,
        lines,
        notes: Vec::new(),
    }
}

fn ab_table(rows: &[Row]) -> Result<Report, ReportError> {
    let based: Vec<(&Row, &Base)> = rows
        .iter()
        .filter_map(|row| row.base.as_ref().map(|base| (row, base)))
        .collect();
    one_metric(based.iter().map(|&(row, _)| row))?;
    let controls: Vec<(&str, &Row, &Base)> = grouped(based.iter().filter_map(|&(row, base)| {
        let workload = row.workload.as_deref().filter(|_| row.control)?;
        Some((workload, (row, base)))
    }))
    .into_iter()
    .filter_map(|(workload, found)| found.first().map(|&(row, base)| (workload, row, base)))
    .collect();
    let control_of: HashMap<&str, &Base> = controls
        .iter()
        .map(|&(workload, _, base)| (workload, base))
        .collect();
    let lines = based
        .iter()
        .map(|&(row, base)| {
            let (regression, win) = base.verdict.clone().unwrap_or_else(|| {
                let counts = verdict::counts_instructions(Some(&row.metric));
                let floor = row.floor.map(|floor| verdict::judged_noise(floor, counts));
                let (regression, win) = verdicts(&base.changes, floor, row.build);
                (regression.to_owned(), win.to_owned())
            });
            let control = row.workload.as_deref().and_then(|w| control_of.get(w));
            vec![
                row.id.clone(),
                row.unit.clone(),
                thousands(base.before),
                thousands(row.value),
                pct(base.median),
                format!("{} to {}", pct(base.low), pct(base.high)),
                row.floor.map_or_else(String::new, |floor| {
                    let gated = verdict::gate(Some(floor), row.build, None).is_gated();
                    let ungated = if gated { "" } else { " (ungated)" };
                    format!("{floor:.4}%{ungated}")
                }),
                control.map_or_else(String::new, |base| pct(base.median)),
                regression,
                win,
            ]
        })
        .collect();
    let mut notes: Vec<String> = controls
        .iter()
        .filter_map(|&(workload, row, base)| {
            let counts = verdict::counts_instructions(Some(&row.metric));
            let floor = verdict::judged_noise(row.floor?, counts);
            let drifted = verdict::control_drifted(
                &verdict::pct(Some(base.median)),
                &verdict::pct(Some(floor)),
                counts,
            );
            drifted.then(|| {
                let moved = pct(base.median);
                format!(
                    "{workload}'s control moved {moved}, past its floor of {floor:.4}%: layout drift, \
                     so its rows are inconclusive."
                )
            })
        })
        .collect();
    if based.iter().any(|(row, _)| row.build.is_none()) {
        notes.push("No build floor was read, so no win is claimed.".to_owned());
    }
    let header = columns(&[
        ("Arm", Kind::Text),
        ("Per", Kind::Text),
        ("Before", Kind::Number),
        ("After", Kind::Number),
        ("Change", Kind::Number),
        ("Range", Kind::Number),
        ("Floor", Kind::Number),
        ("Control", Kind::Number),
        ("Regression", Kind::Text),
        ("Win", Kind::Text),
    ]);
    Ok(Report {
        columns: header,
        lines,
        notes,
    })
}

/// The regression and win verdicts of the pair changes, in ABBA read order, in the report's words.
fn verdicts(
    changes: &[f64],
    floor: Option<f64>,
    build: Option<f64>,
) -> (&'static str, &'static str) {
    match verdict::judge(changes, floor, build, Floor::Noise) {
        Judgement::Band(Band::Win) => ("pass", "win"),
        Judgement::Band(Band::WinUnproven) => ("pass", "unproven: no build floor"),
        Judgement::Band(Band::Pass) => ("pass", "no win"),
        Judgement::Band(Band::Rework) => ("rework or opt-in", "no win"),
        Judgement::Band(Band::OwnersCall) => ("owner's call", "no win"),
        Judgement::Band(Band::Inconclusive) => ("inconclusive", "no win"),
        Judgement::Split => ("inconclusive: drift", "inconclusive: drift"),
        Judgement::FloorMissing(_) => ("inconclusive: no floor", "inconclusive: no floor"),
    }
}

/// One alternative against its subject: the ratio, or why the pair is left out.
struct Pair<'a> {
    job: &'a str,
    alternative: &'a str,
    name: String,
    outcome: Result<f64, String>,
}

fn versus_table(rows: &[Row], options: &Options) -> Result<Report, ReportError> {
    let linked: Vec<(&Row, &Pairing)> = rows
        .iter()
        .filter_map(|row| row.pairing.as_ref().map(|pairing| (row, pairing)))
        .collect();
    let metric = one_metric(linked.iter().map(|&(row, _)| row))?.or(options.metric.as_deref());
    let subjects: HashMap<&str, &Row> = rows
        .iter()
        .filter(|row| Some(row.metric.as_str()) == metric)
        .map(|row| (row.id.as_str(), row))
        .collect();
    let pairs = linked
        .iter()
        .map(|&(row, pairing)| {
            let outcome = match subjects.get(pairing.subject.as_str()) {
                _ if !pairing.counted => Err(pairing
                    .note
                    .clone()
                    .unwrap_or_else(|| "left out".to_owned())),
                None => Err(format!("no row {}", pairing.subject)),
                Some(subject) if subject.unit != row.unit => {
                    return Err(ReportError::Units {
                        id: row.id.clone(),
                        unit: row.unit.clone(),
                        subject: subject.id.clone(),
                        subject_unit: subject.unit.clone(),
                    });
                }
                Some(subject) if subject.value > 0.0 && row.value > 0.0 => {
                    Ok(row.value / subject.value)
                }
                Some(_) => Err("a value is not positive".to_owned()),
            };
            let name = pairing
                .label
                .clone()
                .unwrap_or_else(|| format!("{} vs {}", pairing.subject, row.id));
            Ok(Pair {
                job: &pairing.job,
                alternative: &pairing.alternative,
                name,
                outcome,
            })
        })
        .collect::<Result<Vec<Pair<'_>>, ReportError>>()?;
    let who = options.subject.as_deref().unwrap_or("the subject");
    let counted: Vec<(&Pair<'_>, f64)> = pairs
        .iter()
        .filter_map(|pair| pair.outcome.as_ref().ok().map(|&ratio| (pair, ratio)))
        .collect();
    let lines = grouped(
        counted
            .iter()
            .map(|&(pair, ratio)| ((pair.job, pair.alternative), (pair, ratio))),
    )
    .into_iter()
    .filter_map(|((job, alternative), found)| {
        let &(slowest, lowest) = found.iter().min_by(|a, b| a.1.total_cmp(&b.1))?;
        let mean = geometric_mean(found.iter().map(|&(_, ratio)| ratio));
        Some(vec![
            job.to_owned(),
            alternative.to_owned(),
            times(mean, who),
            found.len().to_string(),
            format!("{} ({lowest:.2})", slowest.name),
        ])
    })
    .collect();
    let mut notes = vec![format!(
        "Pairs counted: {} of {}",
        counted.len(),
        pairs.len()
    )];
    notes.extend(pairs.iter().filter_map(|pair| {
        let why = pair.outcome.as_ref().err()?;
        Some(format!("not counted: {} / {}: {why}", pair.job, pair.name))
    }));
    notes.extend(
        counted
            .iter()
            .filter(|&&(_, ratio)| ratio < 1.0)
            .map(|(pair, ratio)| {
                format!(
                    "{who} loses: {} / {} / {}: {ratio:.3}",
                    pair.job, pair.alternative, pair.name
                )
            }),
    );
    let lead = options
        .subject
        .as_deref()
        .map_or_else(String::new, |subject| format!("{subject}, "));
    let what = metric.map_or_else(String::new, |metric| format!(" {metric}"));
    let mut header = columns(&[("Job", Kind::Text), ("What you'd use", Kind::Text)]);
    header.push((
        format!("{lead}N times fewer{what} on average"),
        Kind::Number,
    ));
    header.extend(columns(&[
        ("Rows", Kind::Number),
        ("Slowest row", Kind::Text),
    ]));
    Ok(Report {
        columns: header,
        lines,
        notes,
    })
}

fn geometric_mean(ratios: impl Iterator<Item = f64>) -> f64 {
    let (sum, count) = ratios.fold((0.0, 0.0), |(sum, count), ratio: f64| {
        (sum + ratio.ln(), count + 1.0)
    });
    (sum / count).exp()
}

/// A ratio to three figures or so, marked where the subject does more.
fn times(ratio: f64, who: &str) -> String {
    let shown = if ratio >= 100.0 {
        format!("{ratio:.0}")
    } else if ratio >= 10.0 {
        format!("{ratio:.1}")
    } else {
        format!("{ratio:.2}")
    };
    if ratio >= 1.0 {
        shown
    } else {
        format!("{shown} ({who} does more)")
    }
}

/// A percent change to four places, signed, with no minus on a zero.
fn pct(value: f64) -> String {
    let shown = format!("{value:+.4}%");
    if shown == "-0.0000%" {
        "+0.0000%".to_owned()
    } else {
        shown
    }
}

/// `value` to one place with thousands separators: `1,234.5`.
fn thousands(value: f64) -> String {
    let shown = format!("{value:.1}");
    let (sign, digits) = shown
        .strip_prefix('-')
        .map_or(("", shown.as_str()), |rest| ("-", rest));
    let Some((whole, fraction)) = digits.split_once('.') else {
        return shown;
    };
    let mut out = String::with_capacity(shown.len() + whole.len() / 3);
    out.push_str(sign);
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push('.');
    out.push_str(fraction);
    out
}

fn markdown(report: &Report, title: Option<&str>) -> String {
    let mut out = title.map_or_else(String::new, |title| format!("{title}\n\n"));
    markdown_row(
        &mut out,
        report.columns.iter().map(|(name, _)| name.as_str()),
    );
    out.push('|');
    out.push_str(&" --- |".repeat(report.columns.len()));
    out.push('\n');
    for line in &report.lines {
        markdown_row(&mut out, line.iter().map(String::as_str));
    }
    if !report.notes.is_empty() {
        out.push('\n');
        for note in &report.notes {
            out.push_str("- ");
            markdown_text(&mut out, note);
            out.push('\n');
        }
    }
    out
}

fn markdown_row<'a>(out: &mut String, cells: impl Iterator<Item = &'a str>) {
    out.push('|');
    for cell in cells {
        out.push(' ');
        markdown_text(out, cell);
        out.push_str(" |");
    }
    out.push('\n');
}

/// `text` with the punctuation that starts a column break, tag, link, image or code span escaped,
/// line breaks and tabs as spaces and other control characters dropped, so a row can't add markup.
fn markdown_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '\\' | '|' | '<' | '[' | ']' | '(' | ')' | '!' | '`' => {
                out.push('\\');
                out.push(c);
            }
            '\n' | '\r' | '\t' => out.push(' '),
            _ if c.is_control() => {}
            _ => out.push(c),
        }
    }
}

fn fragment(report: &Report, title: Option<&str>) -> String {
    let mut out = String::from("<table>\n");
    if let Some(title) = title {
        element(&mut out, "<caption>", title, "</caption>\n");
    }
    out.push_str("<thead><tr>");
    for (name, _) in &report.columns {
        element(&mut out, "<th>", name, "</th>");
    }
    out.push_str("</tr></thead>\n<tbody>\n");
    for line in &report.lines {
        out.push_str("<tr>");
        for (cell, &(_, kind)) in line.iter().zip(&report.columns) {
            let open = match kind {
                Kind::Text => "<td>",
                Kind::Number => "<td class=\"num\">",
            };
            element(&mut out, open, cell, "</td>");
        }
        out.push_str("</tr>\n");
    }
    out.push_str("</tbody>\n</table>\n");
    if !report.notes.is_empty() {
        out.push_str("<ul>\n");
        for note in &report.notes {
            element(&mut out, "<li>", note, "</li>\n");
        }
        out.push_str("</ul>\n");
    }
    out
}

fn page(report: &Report, title: Option<&str>) -> String {
    let mut out =
        String::from("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    element(
        &mut out,
        "<title>",
        title.unwrap_or("Bench report"),
        "</title>\n",
    );
    out.push_str("<style>");
    out.push_str(STYLE);
    out.push_str("</style>\n</head>\n<body>\n");
    out.push_str(&fragment(report, title));
    out.push_str("</body>\n</html>\n");
    out
}

/// `text` between `open` and `close`, escaped so it is safe in element content and in a quoted
/// attribute.
fn element(out: &mut String, open: &str, text: &str, close: &str) {
    out.push_str(open);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out.push_str(close);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Instructions an iteration from a real comparison run, its arm names made neutral: a rule
    /// and input set, the subject, then the regex crate.
    const GROK: [(&str, f64, f64); 12] = [
        ("syslog hit", 9628.61, 22894.71),
        ("syslog late miss", 4051.01, 4306.05),
        ("syslog early miss", 3340.03, 3595.35),
        ("access hit", 9436.40, 27773.27),
        ("access late miss", 884.28, 3226.70),
        ("access early miss", 284.55, 527.67),
        ("firewall hit", 9265.09, 29865.05),
        ("firewall late miss", 299.09, 1078.57),
        ("firewall early miss", 330.66, 1833.38),
        ("kv hit", 5440.24, 17890.29),
        ("kv late miss", 381.97, 1107.83),
        ("kv early miss", 328.55, 669.63),
    ];

    /// A result row of `metric` for `id`, with `extra` merged in.
    fn row(id: &str, metric: &str, value: f64, extra: &Value) -> String {
        let mut row = json!({"id": id, "metric": metric, "unit": "record", "value": value});
        if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
            row.extend(extra.clone());
        }
        format!("{ROW_PREFIX}{row}")
    }

    fn values_rows() -> String {
        [
            "Running instr".to_owned(),
            format!(
                "{ROW_PREFIX}{}",
                json!({"record": "inventory", "id": "W1/parse", "n": 10})
            ),
            row(
                "W1/parse",
                "instructions",
                1_234_567.89,
                &json!({"noise_floor": 0.0123}),
            ),
            row("W1/parse", "cycles", 456.0, &json!({"record": "result"})),
            row(
                "W1/a|b\\c<d>&\"e'",
                "instructions",
                12.0,
                &json!({"unit": "batch", "noise_floor": 1.5}),
            ),
        ]
        .join("\n")
    }

    /// Lines of a real A/B table, each pair list rebuilt from the median, range and floor it shows.
    fn ab_rows() -> String {
        let ab = |id: &str, before: f64, after: f64, changes: &[f64], floor: Option<f64>| {
            let workload = id.split('/').next().unwrap_or_default();
            let extra = json!({
                "before": before, "changes": changes, "noise_floor": floor,
                "workload": workload, "control": id.ends_with("/control"),
            });
            row(id, "instructions:u", after, &extra)
        };
        let control = |workload: &str| {
            ab(
                &format!("{workload}/control"),
                649.0,
                649.0,
                &[0.0; 6],
                Some(0.0),
            )
        };
        [
            ab("W1/flat15_count", 13_262.7, 12_914.5, &[-2.6254; 6], Some(0.0)),
            control("W1"),
            ab("W2/gsub", 6356.1, 6390.0, &[0.5332, 0.5333, 0.5332, 0.5332, 0.5332, 0.5333], Some(0.0)),
            control("W2"),
            ab("W3/scrub", 73_775.1, 75_891.2, &[2.7316, 2.8642, 2.8642, 2.8642, 2.8642, 2.9268], Some(0.1419)),
            control("W3"),
            ab("W5/wide_fields", 175_182.6, 190_444.8, &[8.7121; 6], Some(0.0)),
            control("W5"),
            ab("W9/control", 100.0, 100.5, &[0.5; 6], Some(0.1)),
            ab("W9/no_floor", 1000.0, 1010.0, &[1.0; 6], None),
            row("W9/one_read", "instructions:u", 990.0, &json!({"before": 1000.0, "noise_floor": 2.5})),
            row(
                "W9/judged",
                "instructions:u",
                10.0,
                &json!({"before": 10.0, "noise_floor": 0.1, "regression": "owner: kept", "win": "no win"}),
            ),
            row("W9/plain", "instructions:u", 10.0, &json!({})),
        ]
        .join("\n")
    }

    fn versus_rows() -> String {
        let pair =
            |id: &str, value: f64, subject: &str, job: &str, alternative: &str, more: &Value| {
                let mut extra = json!({"versus": subject, "job": job, "alternative": alternative});
                if let (Some(extra), Some(more)) = (extra.as_object_mut(), more.as_object()) {
                    extra.extend(more.clone());
                }
                row(id, "instructions", value, &extra)
            };
        let less = json!({"counted": false, "note": "no check: the alternative does less work"});
        let mut rows = vec!["Running pairs".to_owned()];
        for (label, ours, regex) in GROK {
            let subject = format!("{label}/ours");
            rows.push(row(&subject, "instructions", ours, &json!({})));
            let named = json!({"label": label});
            let alternative = "regex 1.13.2, captures";
            rows.push(pair(
                &format!("{label}/regex"),
                regex,
                &subject,
                "Run a grok pattern",
                alternative,
                &named,
            ));
        }
        let csv = json!({"label": "ours vs csv"});
        rows.extend([
            row("csv/ours", "instructions", 1_184_110.78, &json!({})),
            pair(
                "csv/csv",
                6_056_065.13,
                "csv/ours",
                "Read CSV",
                "csv 1.4.0",
                &csv,
            ),
            row("logfmt/ours", "instructions", 3989.36, &json!({})),
            pair(
                "logfmt/split-sink",
                3006.89,
                "logfmt/ours",
                "Read logfmt",
                "a hand-written byte loop, same fields",
                &json!({"label": "ours vs split-sink"}),
            ),
            pair(
                "logfmt/split",
                2051.0,
                "logfmt/ours",
                "Read logfmt",
                "a hand-written split, less work",
                &less,
            ),
            pair(
                "logfmt/regex",
                35237.0,
                "logfmt/ours",
                "Read logfmt",
                "regex 1.13.2 captures_iter, less work",
                &less,
            ),
            row("w3c/ours", "instructions", 39749.52, &json!({})),
            pair(
                "w3c/split",
                41508.91,
                "w3c/ours",
                "Read W3C log lines",
                "a hand-written split loop",
                &json!({"label": "ours vs split"}),
            ),
            pair(
                "w3c/csv",
                571_073.36,
                "w3c/ours",
                "Read W3C log lines",
                "csv 1.4.0",
                &csv,
            ),
            pair(
                "w3c/gone",
                10.0,
                "w3c/missing",
                "Read W3C log lines",
                "csv 1.4.0",
                &json!({}),
            ),
            pair(
                "w3c/zero",
                0.0,
                "w3c/ours",
                "Read W3C log lines",
                "csv 1.4.0",
                &json!({}),
            ),
        ]);
        rows.join("\n")
    }

    fn options(table: Table, format: Format) -> Options {
        Options {
            table,
            format,
            ..Options::default()
        }
    }

    #[test]
    fn markdown_tables_match_the_rows() {
        let values = "\
| Arm | Per | instructions | Floor | cycles |
| --- | --- | --- | --- | --- |
| W1/parse | record | 1,234,567.9 | 0.01% | 456.0 |
| W1/a\\|b\\\\c\\<d>&\"e' | batch | 12.0 | 1.50% |  |
";
        // The header and the first eight rows are the real table's own.
        let ab = "\
instr instr::app::*, instructions:u, 3 ABBA blocks

| Arm | Per | Before | After | Change | Range | Floor | Control | Regression | Win |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| W1/flat15_count | record | 13,262.7 | 12,914.5 | -2.6254% | -2.6254% to -2.6254% | 0.0000% | +0.0000% | pass | unproven: no build floor |
| W1/control | record | 649.0 | 649.0 | +0.0000% | +0.0000% to +0.0000% | 0.0000% | +0.0000% | pass | no win |
| W2/gsub | record | 6,356.1 | 6,390.0 | +0.5332% | +0.5332% to +0.5333% | 0.0000% | +0.0000% | pass | no win |
| W2/control | record | 649.0 | 649.0 | +0.0000% | +0.0000% to +0.0000% | 0.0000% | +0.0000% | pass | no win |
| W3/scrub | record | 73,775.1 | 75,891.2 | +2.8642% | +2.7316% to +2.9268% | 0.1419% | +0.0000% | owner's call | no win |
| W3/control | record | 649.0 | 649.0 | +0.0000% | +0.0000% to +0.0000% | 0.0000% | +0.0000% | pass | no win |
| W5/wide_fields | record | 175,182.6 | 190,444.8 | +8.7121% | +8.7121% to +8.7121% | 0.0000% | +0.0000% | rework or opt-in | no win |
| W5/control | record | 649.0 | 649.0 | +0.0000% | +0.0000% to +0.0000% | 0.0000% | +0.0000% | pass | no win |
| W9/control | record | 100.0 | 100.5 | +0.5000% | +0.5000% to +0.5000% | 0.1000% | +0.5000% | pass | no win |
| W9/no_floor | record | 1,000.0 | 1,010.0 | +1.0000% | +1.0000% to +1.0000% |  | +0.5000% | inconclusive: no floor | inconclusive: no floor |
| W9/one_read | record | 1,000.0 | 990.0 | -1.0000% | -1.0000% to -1.0000% | 2.5000% \\(ungated\\) |  | pass | no win |
| W9/judged | record | 10.0 | 10.0 | +0.0000% | +0.0000% to +0.0000% | 0.1000% |  | owner: kept | no win |

- W9's control moved +0.5000%, past its floor of 0.1000%: layout drift, so its rows are inconclusive.
- No build floor was read, so no win is claimed.
";
        // The five rows are the real run's figures, its names made neutral.
        let versus = "\
| Job | What you'd use | the parser, N times fewer instructions on average | Rows | Slowest row |
| --- | --- | --- | --- | --- |
| Run a grok pattern | regex 1.13.2, captures | 2.53 | 12 | syslog late miss \\(1.06\\) |
| Read CSV | csv 1.4.0 | 5.11 | 1 | ours vs csv \\(5.11\\) |
| Read logfmt | a hand-written byte loop, same fields | 0.75 \\(the parser does more\\) | 1 | ours vs split-sink \\(0.75\\) |
| Read W3C log lines | a hand-written split loop | 1.04 | 1 | ours vs split \\(1.04\\) |
| Read W3C log lines | csv 1.4.0 | 14.4 | 1 | ours vs csv \\(14.37\\) |

- Pairs counted: 16 of 20
- not counted: Read logfmt / logfmt/ours vs logfmt/split: no check: the alternative does less work
- not counted: Read logfmt / logfmt/ours vs logfmt/regex: no check: the alternative does less work
- not counted: Read W3C log lines / w3c/missing vs w3c/gone: no row w3c/missing
- not counted: Read W3C log lines / w3c/ours vs w3c/zero: a value is not positive
- the parser loses: Read logfmt / a hand-written byte loop, same fields / ours vs split-sink: 0.754
";
        let mut ab_options = options(Table::Ab, Format::Markdown);
        ab_options.title = Some("instr instr::app::*, instructions:u, 3 ABBA blocks".to_owned());
        let mut versus_options = options(Table::Versus, Format::Markdown);
        versus_options.subject = Some("the parser".to_owned());
        let mut named_empty = options(Table::Versus, Format::Markdown);
        named_empty.metric = Some("instructions".to_owned());
        let cases = [
            ("values", values_rows(), options(Table::Values, Format::Markdown), values.to_owned()),
            ("ab", ab_rows(), ab_options, ab.to_owned()),
            ("versus", versus_rows(), versus_options, versus.to_owned()),
            (
                "values, empty",
                String::new(),
                options(Table::Values, Format::Markdown),
                "| Arm | Per |\n| --- | --- |\n".to_owned(),
            ),
            (
                "ab, no row has a base",
                values_rows(),
                options(Table::Ab, Format::Markdown),
                "| Arm | Per | Before | After | Change | Range | Floor | Control | Regression | Win |\n\
                 | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n"
                    .to_owned(),
            ),
            (
                "ab, a build floor claims the win and one over 1% ungates",
                [
                    row("W1/a", "m", 90.0, &json!({"before": 100.0, "noise_floor": 0.1, "build_floor": 0.5})),
                    row("W1/b", "m", 90.0, &json!({"before": 100.0, "noise_floor": 0.1, "build_floor": 1.5})),
                ]
                .join("\n"),
                options(Table::Ab, Format::Markdown),
                "| Arm | Per | Before | After | Change | Range | Floor | Control | Regression | Win |\n\
                 | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n\
                 | W1/a | record | 100.0 | 90.0 | -10.0000% | -10.0000% to -10.0000% | 0.1000% |  | pass | win |\n\
                 | W1/b | record | 100.0 | 90.0 | -10.0000% | -10.0000% to -10.0000% | 0.1000% \\(ungated\\) |  | pass | win |\n"
                    .to_owned(),
            ),
            (
                "versus, empty, metric named",
                String::new(),
                named_empty,
                "| Job | What you'd use | N times fewer instructions on average | Rows | Slowest row |\n\
                 | --- | --- | --- | --- | --- |\n\n- Pairs counted: 0 of 0\n"
                    .to_owned(),
            ),
            (
                "versus, markup in cells and notes escaped",
                [
                    row("s", "instructions", 2.0, &json!({})),
                    row(
                        "x1",
                        "instructions",
                        4.0,
                        &json!({"versus": "s", "job": "[J](u)", "alternative": "A`b`"}),
                    ),
                    row(
                        "x2",
                        "instructions",
                        1.0,
                        &json!({"versus": "s", "job": "[J](u)", "alternative": "A`b`",
                                "counted": false, "note": "a|b <c> ![i](u) \u{7}x\ty"}),
                    ),
                ]
                .join("\n"),
                options(Table::Versus, Format::Markdown),
                "| Job | What you'd use | N times fewer instructions on average | Rows | Slowest row |\n\
                 | --- | --- | --- | --- | --- |\n\
                 | \\[J\\]\\(u\\) | A\\`b\\` | 2.00 | 1 | s vs x1 \\(2.00\\) |\n\n\
                 - Pairs counted: 1 of 2\n\
                 - not counted: \\[J\\]\\(u\\) / s vs x2: a\\|b \\<c> \\!\\[i\\]\\(u\\) x y\n"
                    .to_owned(),
            ),
        ];
        for (name, input, options, want) in cases {
            assert_eq!(render(&input, &options), Ok(want), "{name}");
        }
    }

    #[test]
    fn html_tables_escape_their_text_and_embed_or_stand_alone() {
        let values = "\
<table>
<thead><tr><th>Arm</th><th>Per</th><th>instructions</th><th>Floor</th><th>cycles</th></tr></thead>
<tbody>
<tr><td>W1/parse</td><td>record</td><td class=\"num\">1,234,567.9</td><td class=\"num\">0.01%</td><td class=\"num\">456.0</td></tr>
<tr><td>W1/a|b\\c&lt;d&gt;&amp;&quot;e&#39;</td><td>batch</td><td class=\"num\">12.0</td><td class=\"num\">1.50%</td><td class=\"num\"></td></tr>
</tbody>
</table>
";
        let empty = "\
<table>
<caption>Before &amp; after &lt;W1&gt;</caption>
<thead><tr><th>Arm</th><th>Per</th></tr></thead>
<tbody>
</tbody>
</table>
";
        let page = format!(
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
             <title>Before &amp; after &lt;W1&gt;</title>\n<style>{STYLE}</style>\n</head>\n<body>\n{empty}</body>\n</html>\n"
        );
        let versus = "\
<table>
<thead><tr><th>Job</th><th>What you&#39;d use</th><th>N times fewer instructions on average</th><th>Rows</th><th>Slowest row</th></tr></thead>
<tbody>
<tr><td>Read CSV</td><td>csv 1.4.0</td><td class=\"num\">5.11</td><td class=\"num\">1</td><td>ours vs csv (5.11)</td></tr>
</tbody>
</table>
<ul>
<li>Pairs counted: 1 of 2</li>
<li>not counted: Read CSV / csv/ours vs csv/fast: checksums &lt;differ&gt; &amp; &quot;stop&quot;</li>
</ul>
";
        let csv = [
            row("csv/ours", "instructions", 1_184_110.78, &json!({})),
            row(
                "csv/csv",
                "instructions",
                6_056_065.13,
                &json!({"versus": "csv/ours", "job": "Read CSV", "alternative": "csv 1.4.0", "label": "ours vs csv"}),
            ),
            row(
                "csv/fast",
                "instructions",
                1.0,
                &json!({"versus": "csv/ours", "job": "Read CSV", "alternative": "csv 1.4.0",
                        "counted": false, "note": "checksums <differ> & \"stop\""}),
            ),
        ]
        .join("\n");
        let titled = |format| {
            let mut options = options(Table::Values, format);
            options.title = Some("Before & after <W1>".to_owned());
            options
        };
        let cases = [
            (
                "values",
                values_rows(),
                options(Table::Values, Format::HtmlFragment),
                values.to_owned(),
            ),
            (
                "empty fragment",
                String::new(),
                titled(Format::HtmlFragment),
                empty.to_owned(),
            ),
            ("empty page", String::new(), titled(Format::HtmlPage), page),
            (
                "versus",
                csv,
                options(Table::Versus, Format::HtmlFragment),
                versus.to_owned(),
            ),
        ];
        for (name, input, options, want) in cases {
            assert_eq!(render(&input, &options), Ok(want), "{name}");
        }
    }

    #[test]
    fn rows_the_report_cant_read_stop_it_and_say_where() {
        let mixed = [
            row("a", "m", 1.0, &json!({"before": 1.0})),
            row("b", "n", 1.0, &json!({"before": 1.0})),
        ];
        let linked = |id: &str, metric: &str| {
            row(
                id,
                metric,
                1.0,
                &json!({"versus": "s", "job": "j", "alternative": "x"}),
            )
        };
        let cases = [
            (
                "not JSON",
                format!("{ROW_PREFIX}{{"),
                Table::Values,
                "line 1: not JSON: ",
            ),
            (
                "not an object",
                format!("{ROW_PREFIX}[]"),
                Table::Values,
                "line 1: not a JSON object",
            ),
            (
                "no value",
                format!(
                    "{ROW_PREFIX}{}",
                    json!({"id": "a", "metric": "m", "unit": "record"})
                ),
                Table::Values,
                "line 1: no value",
            ),
            (
                "value as text",
                format!(
                    "{ROW_PREFIX}{}",
                    json!({"id": "a", "metric": "m", "unit": "record", "value": "1"})
                ),
                Table::Values,
                "line 1: value is not a number",
            ),
            (
                "id as a number",
                row("a", "m", 1.0, &json!({"id": 7})),
                Table::Values,
                "line 1: id is not a string",
            ),
            (
                "repeated",
                [
                    row("a", "m", 1.0, &json!({})),
                    row("a", "m", 2.0, &json!({})),
                ]
                .join("\n"),
                Table::Values,
                "a has two m rows",
            ),
            (
                "two units",
                [
                    row("a", "m", 1.0, &json!({})),
                    row("a", "n", 2.0, &json!({"unit": "batch"})),
                ]
                .join("\n"),
                Table::Values,
                "line 2: unit batch differs from record on an earlier row of a",
            ),
            (
                "control as text",
                row("a", "m", 1.0, &json!({"control": "yes"})),
                Table::Values,
                "line 1: control is not true or false",
            ),
            (
                "empty changes",
                row("a", "m", 1.0, &json!({"before": 1.0, "changes": []})),
                Table::Ab,
                "line 1: changes is empty",
            ),
            (
                "changes with text",
                row(
                    "a",
                    "m",
                    1.0,
                    &json!({"before": 1.0, "changes": [1.0, "x"]}),
                ),
                Table::Ab,
                "line 1: changes is not a list of numbers",
            ),
            (
                "zero base, no changes",
                row("a", "m", 1.0, &json!({"before": 0})),
                Table::Ab,
                "line 1: before is 0 and no changes are given",
            ),
            (
                "versus with no job",
                row("a", "m", 1.0, &json!({"versus": "s", "alternative": "x"})),
                Table::Versus,
                "line 1: no job",
            ),
            (
                "A/B over two metrics",
                mixed.join("\n"),
                Table::Ab,
                "the rows hold m, n, so name one metric",
            ),
            (
                "versus over two metrics",
                [linked("a", "m"), linked("b", "n")].join("\n"),
                Table::Versus,
                "the rows hold m, n, so name one metric",
            ),
        ];
        for (name, input, table, want) in cases {
            assert_fails(name, &input, table, want);
        }
        let broken = row("c", "m", 1.0, &json!({"before": 1.0, "changes": "x"}));
        let mut one = options(Table::Ab, Format::Markdown);
        one.metric = Some("n".to_owned());
        let picked = render(&[mixed.join("\n"), broken].join("\n"), &one);
        assert!(
            picked.is_ok_and(|text| text.contains("| b |") && !text.contains("| a |")),
            "the metric option picks n and skips the m rows unread"
        );
    }

    /// `input` as `table` fails with an error that starts with `want`.
    fn assert_fails(name: &str, input: &str, table: Table, want: &str) {
        let got = render(input, &options(table, Format::Markdown)).map_err(|err| err.to_string());
        assert!(
            got.as_ref().is_err_and(|err| err.starts_with(want)),
            "{name}: {got:?}"
        );
    }

    #[test]
    fn floors_verdicts_and_units_that_dont_fit_stop_the_report() {
        let cases = [
            (
                "negative floor",
                row("a", "m", 1.0, &json!({"noise_floor": -0.1})),
                Table::Values,
                "line 1: noise_floor is negative or not a number",
            ),
            (
                "negative build floor",
                row("a", "m", 1.0, &json!({"before": 1.0, "build_floor": -0.1})),
                Table::Ab,
                "line 1: build_floor is negative or not a number",
            ),
            (
                "regression without win",
                row("a", "m", 1.0, &json!({"before": 1.0, "regression": "kept"})),
                Table::Ab,
                "line 1: regression and win come as a pair",
            ),
            (
                "win without regression",
                row("a", "m", 1.0, &json!({"before": 1.0, "win": "win"})),
                Table::Ab,
                "line 1: regression and win come as a pair",
            ),
            (
                "versus in two units",
                [
                    row("s", "m", 1.0, &json!({})),
                    row(
                        "x",
                        "m",
                        2.0,
                        &json!({"unit": "batch", "versus": "s", "job": "j", "alternative": "a"}),
                    ),
                ]
                .join("\n"),
                Table::Versus,
                "x is per batch and its subject s is per record, so they can't be compared",
            ),
        ];
        for (name, input, table, want) in cases {
            assert_fails(name, &input, table, want);
        }
    }

    /// The pair changes, the noise and build floors, and the regression and win labels.
    type BandCase<'a> = (&'a [f64], Option<f64>, Option<f64>, (&'a str, &'a str));

    #[test]
    fn verdicts_follow_the_bands() {
        let cases: [BandCase<'_>; 13] = [
            (&[1.9], Some(0.1), None, ("pass", "no win")),
            (&[2.0, 2.1], Some(0.5), None, ("owner's call", "no win")),
            (&[4.0, 6.0], Some(5.0), None, ("owner's call", "no win")),
            (&[5.0, 5.0], Some(0.0), None, ("rework or opt-in", "no win")),
            (&[1.0, 3.0], Some(5.0), None, ("inconclusive", "no win")),
            (
                &[-1.0, -1.2, -1.1],
                Some(0.5),
                None,
                ("pass", "unproven: no build floor"),
            ),
            (&[-1.0, -1.2, -1.1], Some(0.5), Some(0.5), ("pass", "win")),
            (
                &[-1.0, -1.2, -1.1],
                Some(0.5),
                Some(1.0),
                ("pass", "no win"),
            ),
            (&[-0.4], Some(0.5), None, ("pass", "no win")),
            (&[-0.4, -0.6], Some(0.5), None, ("pass", "no win")),
            (
                &[1.0, 3.0],
                Some(0.5),
                None,
                ("inconclusive: drift", "inconclusive: drift"),
            ),
            (
                &[1.0],
                None,
                Some(0.5),
                ("inconclusive: no floor", "inconclusive: no floor"),
            ),
            (
                &[f64::MAX, 1.0],
                Some(0.0),
                None,
                ("inconclusive: drift", "inconclusive: drift"),
            ),
        ];
        for (changes, floor, build, want) in cases {
            let got = verdicts(changes, floor, build);
            assert_eq!(got, want, "{changes:?} at {floor:?} and {build:?}");
        }
    }

    #[test]
    fn numbers_print_as_the_tables_show_them() {
        for (value, want) in [
            (0.0, "0.0"),
            (12.0, "12.0"),
            (999.96, "1,000.0"),
            (-1234.5, "-1,234.5"),
            (1_234_567.89, "1,234,567.9"),
            (f64::INFINITY, "inf"),
        ] {
            assert_eq!(thousands(value), want, "{value}");
        }
        for (value, want) in [
            (0.0, "+0.0000%"),
            (-0.000_01, "+0.0000%"),
            (-2.6254, "-2.6254%"),
            (8.71212, "+8.7121%"),
        ] {
            assert_eq!(pct(value), want, "{value}");
        }
        for (ratio, want) in [
            (150.4, "150"),
            (19.74, "19.7"),
            (2.534, "2.53"),
            (1.0, "1.00"),
            (0.7537, "0.75 (x does more)"),
        ] {
            assert_eq!(times(ratio, "x"), want, "{ratio}");
        }
    }
}
