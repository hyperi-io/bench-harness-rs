// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/mod.rs
// Purpose:   Reading a comparison's sides: benches in ABBA order, cold arms, the proof, the read log
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Reading a comparison's sides: each source's benches in ABBA order, each cold arm from processes
//! of its own, the harness's proof, and every read in run order.
//!
//! A filter sets what is shown. Every shown arm's sink-only arm and its workload's control are
//! read too, in the same read slot, under their own escaped keys.

pub mod compare;
pub mod output;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value, json};
use simplematch::{DoWild, Options};

use crate::bundle::open::{FIXTURES_ENV, OpenSide, Tool, gungraun_command};
use crate::bundle::{PROOF, name_of};
use crate::cargo::{self, LOCK, tail};
use crate::group::{Ended, Interrupt, run_group};
use crate::parse::{Block, Source, inventory_lines};
use crate::run_record::{STATIC_COLD, STATIC_VIEW, SideRun, python_json, python_str};

/// gungraun-runner's own filter options, so "would this arm run" is gungraun's answer.
const FILTER_OPTIONS: Options<u8> = Options::new().enable_escape(true).enable_classes(true);
/// The file in a bench's home its harness appends observed rows to.
pub const ROWS: &str = "bench-rows.jsonl";
/// Where the harness appends its rows.
pub const ROWS_ENV: &str = "BENCH_ROWS_FILE";
/// The arms gungraun runs.
pub const FILTER_ENV: &str = "GUNGRAUN_FILTER";
/// Each bench target's static inventory in its home.
pub const INVENTORY_SUFFIX: &str = "-inventory.jsonl";
/// ABBA blocks a comparison reads.
pub const BLOCKS: usize = 3;
/// The summed ticks a cold arm's processes span.
pub const COLD_TICKS: u64 = 400;
/// The most processes a cold read takes.
pub const MAX_PROCESSES: usize = 200;
/// The side a cold read grows on.
const CANDIDATE: &str = "after";
/// The proof's arms.
pub const PROOF_FILTER: &str = "*::setup_only::*";
/// The proof's two arms: the counter's floor, and setup work that must not reach the count.
pub const PROOF_ARMS: [&str; 2] = ["bare", "burnt"];
/// Instructions `burnt` may read off `bare` before a host has no proof reading.
pub const PROOF_TOLERANCE: u64 = 256;
/// How long one bench run may take before its process group is killed.
const RUN_LIMIT: Duration = Duration::from_hours(24);

/// Why reading a side stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    /// A run or a record failed.
    Failed(String),
    /// A stopping signal arrived, its number.
    Interrupted(i32),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(why) => f.write_str(why),
            Self::Interrupted(signal) => write!(f, "stopped by signal {signal}"),
        }
    }
}

impl std::error::Error for RunError {}

impl From<String> for RunError {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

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

/// The key a gungraun summary names: `module_path::id`, the module path alone with no id.
#[must_use]
pub fn bench_key(summary: &Value) -> String {
    let path = summary["module_path"].as_str().unwrap_or_default();
    match &summary["id"] {
        Value::Null => path.to_owned(),
        id if path.is_empty() => python_str(id),
        id => format!("{path}::{}", python_str(id)),
    }
}

/// The row id each gungraun key gives its count, from the inventory's `bench_key`.
///
/// # Errors
///
/// Two rows name one key.
pub fn key_ids(
    meta: &BTreeMap<String, Map<String, Value>>,
) -> Result<BTreeMap<String, String>, String> {
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    for (row_id, fields) in meta {
        let Some(key) = fields.get("bench_key").filter(|key| !key.is_null()) else {
            continue;
        };
        let key = python_str(key);
        if let Some(other) = ids.get(&key).filter(|other| *other != row_id) {
            return Err(format!(
                "rows {other} and {row_id} both name bench_key {key}"
            ));
        }
        ids.insert(key, row_id.clone());
    }
    Ok(ids)
}

/// Instructions an operation per row id from gungraun's perf summaries: every `instructions`
/// metric of every perf part summed, over the arm's `n`.
///
/// # Errors
///
/// A summary line isn't JSON or lacks a metric's value.
pub fn gungraun_counts(
    output: &str,
    n_of: &BTreeMap<String, f64>,
    ids: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, f64>, String> {
    let mut counts = BTreeMap::new();
    for line in output.lines().filter(|line| line.starts_with('{')) {
        let summary: Value =
            serde_json::from_str(line).map_err(|why| format!("a gungraun summary: {why}"))?;
        let mut total = 0.0;
        let profiles = summary["profiles"].as_array().into_iter().flatten();
        for profile in profiles.filter(|profile| profile["tool"] == "Perf") {
            let parts = profile["data"]["parts"]
                .as_array()
                .ok_or_else(|| format!("{}: a perf profile with no parts", bench_key(&summary)))?;
            for part in parts {
                let metrics = part["metrics"].as_object().into_iter().flatten();
                for (event, got) in metrics.filter(|(event, _)| event.contains("instructions")) {
                    total += got["values"]["new"]["value"].as_f64().ok_or_else(|| {
                        format!("{}: {event} has no new value", bench_key(&summary))
                    })?;
                }
            }
        }
        let key = bench_key(&summary);
        let row_id = ids.get(&key).cloned().unwrap_or(key);
        let n = n_of.get(&row_id).copied().unwrap_or(1.0);
        counts.insert(row_id, total / n);
    }
    Ok(counts)
}

/// What a filter shows, and what showing it reads: each shown arm's sink-only arm and its
/// workload's control.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// The arms shown.
    pub shown: BTreeSet<String>,
    /// The arms read: the shown ones and what they need.
    pub measured: BTreeSet<String>,
    /// The workloads of shown arms with no control read.
    pub uncontrolled: BTreeSet<String>,
}

/// The arm's gungraun key: its inventory `bench_key`, else its id.
#[must_use]
pub fn key_of(id: &str, meta: &Map<String, Value>) -> String {
    meta.get("bench_key")
        .filter(|key| !key.is_null())
        .map_or_else(|| id.to_owned(), python_str)
}

/// Whether the arm is a control: its inventory says so, or it's the block's `control_arm`.
#[must_use]
pub fn is_control(id: &str, meta: &Map<String, Value>, control_arm: &str) -> bool {
    meta.get("control") == Some(&Value::Bool(true))
        || (!control_arm.is_empty() && id == control_arm)
}

/// What `pattern` shows of `arms` (each id with its record) and what that reads. No pattern shows
/// every arm.
#[must_use]
pub fn select(
    arms: &BTreeMap<String, Map<String, Value>>,
    pattern: Option<&str>,
    control_arm: &str,
) -> Selection {
    let shown: BTreeSet<String> = arms
        .iter()
        .filter(|(id, meta)| {
            pattern.is_none_or(|pattern| filter_matches(pattern, &key_of(id, meta)))
        })
        .map(|(id, _)| id.clone())
        .collect();
    let mut measured = shown.clone();
    let mut uncontrolled = BTreeSet::new();
    for id in &shown {
        let meta = &arms[id];
        if let Some(sink) = meta.get("sink_arm").and_then(Value::as_str) {
            measured.insert(sink.to_owned());
        }
        let workload = meta.get("workload").map_or_default(python_str);
        let controls: Vec<&String> = arms
            .iter()
            .filter(|(other, fields)| {
                is_control(other, fields, control_arm)
                    && fields.get("workload").map_or_default(python_str) == workload
            })
            .map(|(other, _)| other)
            .collect();
        if controls.is_empty() {
            uncontrolled.insert(workload);
        }
        measured.extend(controls.into_iter().cloned());
    }
    Selection {
        shown,
        measured,
        uncontrolled,
    }
}

/// Every bench invocation of a run: its stdout and stderr kept, one line each in `invocations.jsonl`.
#[derive(Debug)]
pub struct Invocations {
    dir: PathBuf,
    count: usize,
    /// One record an invocation.
    pub entries: Vec<Value>,
}

impl Invocations {
    /// Invocations kept under `dir`.
    #[must_use]
    pub const fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            count: 0,
            entries: Vec::new(),
        }
    }

    /// Runs `command` in its own process group with its output in files here, and returns its
    /// stdout.
    pub(crate) fn run(
        &mut self,
        side: &str,
        source: &str,
        filter: Option<&str>,
        command: &mut Command,
        interrupt: &Interrupt,
    ) -> Result<String, RunError> {
        self.count += 1;
        fs::create_dir_all(&self.dir).map_err(|why| format!("{}: {why}", self.dir.display()))?;
        let stem = self.dir.join(format!("{:05}-{side}-{source}", self.count));
        let (out, err) = (stem.with_extension("out"), stem.with_extension("err"));
        let open =
            |path: &Path| File::create(path).map_err(|why| format!("{}: {why}", path.display()));
        command.stdout(open(&out)?).stderr(open(&err)?);
        let argv: Vec<String> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let ended = run_group(command, RUN_LIMIT, interrupt)
            .map_err(|why| format!("{side}/{source}: {} can't start: {why}", argv[0]))?;
        let code = match ended {
            Ended::Exited(status) => status.code(),
            Ended::TimedOut | Ended::Interrupted(_) => None,
        };
        self.entries.push(json!({
            "n": self.count, "side": side, "source": source, "argv": argv, "filter": filter,
            "exit": code, "stdout": out, "stderr": err,
        }));
        let stderr = || tail(&fs::read_to_string(&err).unwrap_or_default(), 2000).to_owned();
        match ended {
            Ended::Exited(status) if status.success() => fs::read_to_string(&out)
                .map_err(|why| RunError::Failed(format!("{}: {why}", out.display()))),
            Ended::Exited(status) => Err(RunError::Failed(format!(
                "{side}/{source}: exited {}\n{}",
                status.code().unwrap_or(-1),
                stderr()
            ))),
            Ended::TimedOut => Err(RunError::Failed(format!(
                "{side}/{source}: ran past {}h",
                RUN_LIMIT.as_secs() / 3600
            ))),
            Ended::Interrupted(signal) => Err(RunError::Interrupted(signal)),
        }
    }
}

/// One side a comparison reads: a bundle side, or a prebuilt bench.
#[derive(Clone, Debug)]
pub struct Target {
    /// The side's name.
    pub side: String,
    /// Where its sources' rows come from.
    pub block: Block,
    /// What built it, empty for a prebuilt bench.
    pub manifest: Value,
    /// Where its gungraun homes go.
    pub dir: PathBuf,
    /// Each gungraun source's executable.
    pub bins: BTreeMap<String, PathBuf>,
    /// The gungraun-runner it runs under.
    pub runner: PathBuf,
    /// Its fixtures.
    pub fixtures: PathBuf,
    /// The workspace root gungraun is told.
    pub workspace_root: PathBuf,
    /// The bundle side, for its command sources.
    pub open: Option<OpenSide>,
}

impl Target {
    /// A bundle side.
    ///
    /// # Errors
    ///
    /// Its `corpus/` can't be made.
    pub fn bundle(side: &OpenSide) -> Result<Self, String> {
        let bins = side
            .block
            .sources
            .iter()
            .filter(|source| matches!(source, Source::Gungraun { .. }))
            .map(|source| {
                (
                    source.name().to_owned(),
                    side.dir.join("bin").join(source.name()),
                )
            })
            .collect();
        Ok(Self {
            side: side.name.clone(),
            block: side.block.clone(),
            manifest: side.manifest.clone(),
            dir: side.dir.clone(),
            bins,
            runner: side.dir.join("runner").join(crate::runner::RUNNER),
            fixtures: side
                .fixtures()
                .map_err(|why| format!("{}: {why}", side.dir.display()))?,
            workspace_root: side.dir.clone(),
            open: Some(side.clone()),
        })
    }

    fn bench(&self, source: &str) -> Result<(Command, PathBuf), RunError> {
        let exe = self
            .bins
            .get(source)
            .ok_or_else(|| format!("{}: no executable for {source}", self.side))?;
        let home = self.dir.join("gungraun-home").join(source);
        let command = gungraun_command(
            exe,
            Tool::Perf,
            &home,
            &self.workspace_root,
            &self.runner,
            &self.fixtures,
        )
        .map_err(|why| format!("{}/{source}: {why}", self.side))?;
        Ok((command, home))
    }
}

/// Runs one gungraun bench once into `run`, filtered by `pattern` if given, and returns the ids it
/// counted.
fn run_gungraun(
    run: &mut SideRun,
    (side, source): (&str, &str),
    (mut command, home): (Command, PathBuf),
    pattern: Option<&str>,
    log: &mut Invocations,
    interrupt: &Interrupt,
) -> Result<Vec<String>, RunError> {
    let rows = home.join(ROWS);
    fs::remove_file(&rows).ok();
    if let Ok(entries) = fs::read_dir(&home) {
        for entry in entries.filter_map(Result::ok) {
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(INVENTORY_SUFFIX)
            {
                fs::remove_file(entry.path()).ok();
            }
        }
    }
    command.env(ROWS_ENV, &rows);
    match pattern {
        Some(pattern) => command.env(FILTER_ENV, pattern),
        None => command.env_remove(FILTER_ENV),
    };
    let stdout = log.run(side, source, pattern, &mut command, interrupt)?;
    let failed = |why: String| RunError::Failed(format!("{side}/{source}: {why}"));
    let mut inventories: Vec<PathBuf> = fs::read_dir(&home)
        .map_err(|why| failed(why.to_string()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(INVENTORY_SUFFIX))
        .collect();
    inventories.sort();
    for path in inventories {
        let text = fs::read_to_string(&path).map_err(|why| failed(why.to_string()))?;
        let lines =
            inventory_lines(&name_of(&path), &text).map_err(|why| failed(why.to_string()))?;
        run.collect(source, lines.iter().map(String::as_str))
            .map_err(|why| failed(why.to_string()))?;
    }
    if let Ok(text) = fs::read_to_string(&rows) {
        run.collect(source, text.lines())
            .map_err(|why| failed(why.to_string()))?;
    }
    run.collect(source, stdout.lines())
        .map_err(|why| failed(why.to_string()))?;
    let n_of: BTreeMap<String, f64> = run
        .meta
        .iter()
        .filter_map(|(id, meta)| Some((id.clone(), meta.get("n")?.as_f64()?.trunc())))
        .collect();
    let counts = gungraun_counts(&stdout, &n_of, &key_ids(&run.meta)?)?;
    if counts.is_empty() && pattern.is_none() {
        return Err(failed("gungraun reported no benchmark".to_owned()));
    }
    let mut counted = Vec::new();
    for (id, value) in counts {
        run.values.insert(id.clone(), value);
        run.observed.insert(id.clone());
        run.meta
            .entry(id.clone())
            .or_insert_with(|| Map::from_iter([("source".to_owned(), Value::from(source))]));
        counted.push(id);
    }
    Ok(counted)
}

/// Whether the arm's inventory marks it cold.
#[must_use]
pub fn is_cold(meta: &Map<String, Value>) -> bool {
    meta.get(STATIC_COLD) == Some(&Value::Bool(true))
}

/// Fails an arm whose observed `cold` isn't its inventory's.
fn check_cold_flag(id: &str, meta: &Map<String, Value>) -> Result<(), RunError> {
    let Some(seen) = meta.get("cold").filter(|seen| !seen.is_null()) else {
        return Ok(());
    };
    let inventory = is_cold(meta);
    if seen != &Value::Bool(inventory) {
        return Err(RunError::Failed(format!(
            "{id} observed cold {}, its static inventory says {}",
            python_json(seen),
            python_json(&Value::Bool(inventory))
        )));
    }
    Ok(())
}

/// How many processes each cold arm's read sums, calibrated in this run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColdPlan {
    /// P per arm.
    pub processes: BTreeMap<String, usize>,
    /// The arms below the floor, which read nothing.
    pub below_floor: BTreeSet<String>,
    /// P changed, so every side reads again.
    pub restart: bool,
}

fn ticks_field(cpu: &Value, key: &str) -> Option<u64> {
    cpu.get(key).and_then(Value::as_u64)
}

/// A cold read's pinned CPUs with each process's ticks summed. Empty when a process recorded no
/// CPU. A CPU with no SMT sibling keeps a null busy count.
///
/// # Errors
///
/// The processes ran on different CPUs, or disagree on whether one has an SMT sibling.
pub fn sum_cpus(id: &str, reads: &[Vec<Value>]) -> Result<Vec<Value>, String> {
    if reads.iter().any(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let cpus_of = |read: &[Value]| -> Vec<u64> {
        let mut cpus: Vec<u64> = read
            .iter()
            .filter_map(|cpu| ticks_field(cpu, "cpu"))
            .collect();
        cpus.sort_unstable();
        cpus
    };
    let first = cpus_of(&reads[0]);
    let mut summed: Vec<Value> = reads[0].clone();
    for read in &reads[1..] {
        if cpus_of(read) != first {
            return Err(format!("{id}'s processes ran on different CPUs"));
        }
        for cpu in read {
            let Some(total) = summed
                .iter_mut()
                .find(|total| total.get("cpu") == cpu.get("cpu"))
            else {
                continue;
            };
            let interval = ticks_field(total, "interval_ticks").unwrap_or(0)
                + ticks_field(cpu, "interval_ticks").unwrap_or(0);
            total["interval_ticks"] = Value::from(interval);
            let busy = (
                ticks_field(total, "sibling_busy_ticks"),
                ticks_field(cpu, "sibling_busy_ticks"),
            );
            total["sibling_busy_ticks"] = match busy {
                (Some(a), Some(b)) => Value::from(a + b),
                (None, None) => Value::Null,
                _ => return Err(format!("{id}'s processes disagree on an SMT sibling")),
            };
        }
    }
    Ok(summed)
}

/// Whether the processes' summed ticks span under [`COLD_TICKS`], `None` when one recorded no CPU.
fn short(id: &str, parts: &[SideRun]) -> Result<Option<bool>, String> {
    let ticks: Option<Vec<Vec<Value>>> = parts
        .iter()
        .map(|part| part.ticks.get(id).filter(|cpus| !cpus.is_empty()).cloned())
        .collect();
    let Some(ticks) = ticks else {
        return Ok(None);
    };
    let summed = sum_cpus(id, &ticks)?;
    Ok(Some(
        summed
            .iter()
            .filter_map(|cpu| ticks_field(cpu, "interval_ticks"))
            .min()
            .is_some_and(|least| least < COLD_TICKS),
    ))
}

/// Replaces a cold arm's read with the mean of P processes that each run it alone. An arm with no
/// P calibrates it, and the candidate grows a P whose summed ticks are short. A candidate still
/// short at [`MAX_PROCESSES`] is below the floor and reads nothing.
fn cold_read(
    run: &mut SideRun,
    target: &Target,
    source: &str,
    id: &str,
    plan: &mut ColdPlan,
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<(), RunError> {
    let count = plan.processes.get(id).copied();
    let meta = run.meta.get(id).cloned().unwrap_or_default();
    let pattern = escape_key(&key_of(id, &meta));
    let mut parts: Vec<SideRun> = Vec::new();
    let mut wanted = count.unwrap_or(1);
    while parts.len() < wanted {
        let mut part = SideRun::default();
        run_gungraun(
            &mut part,
            (&target.side, source),
            target.bench(source)?,
            Some(&pattern),
            log,
            interrupt,
        )?;
        if !part.values.contains_key(id) {
            return Err(RunError::Failed(format!(
                "{}/{source}: {id} ran alone reads none",
                target.side
            )));
        }
        check_cold_flag(id, &part.meta[id])?;
        parts.push(part);
        if parts.len() == wanted {
            let grows = if count.is_some() && target.side != CANDIDATE {
                false
            } else {
                match short(id, &parts)? {
                    None if count.is_none() => {
                        return Err(RunError::Failed(format!(
                            "{id} is cold and records no pinned CPU to calibrate on"
                        )));
                    }
                    shortfall => shortfall == Some(true) && parts.len() < MAX_PROCESSES,
                }
            };
            if grows {
                wanted += 1;
            }
        }
    }
    let prints: BTreeSet<&String> = parts
        .iter()
        .filter_map(|part| part.fingerprints.get(id))
        .collect();
    if prints.len() > 1 {
        return Err(RunError::Failed(format!(
            "{}: {id}'s fingerprint changed by process",
            target.side
        )));
    }
    let shortfall = short(id, &parts)?;
    plan.processes.insert(id.to_owned(), parts.len());
    if target.side == CANDIDATE {
        if shortfall == Some(true) && parts.len() >= MAX_PROCESSES {
            plan.below_floor.insert(id.to_owned());
        } else if count.is_some_and(|count| count != parts.len()) {
            plan.restart = true;
        }
    }
    if let Some(first) = parts[0].meta.get(id) {
        run.meta
            .entry(id.to_owned())
            .or_default()
            .extend(first.clone());
    }
    run.fingerprints.remove(id);
    if let Some(print) = prints.into_iter().next() {
        run.fingerprints.insert(id.to_owned(), print.clone());
    }
    run.ticks.remove(id);
    run.hosts
        .insert(id.to_owned(), parts[0].hosts.get(id).cloned().flatten());
    if plan.below_floor.contains(id) {
        run.values.remove(id);
        return Ok(());
    }
    #[allow(clippy::cast_precision_loss, reason = "P is at most 200")]
    let mean = parts.iter().map(|part| part.values[id]).sum::<f64>() / parts.len() as f64;
    run.values.insert(id.to_owned(), mean);
    let ticks: Option<Vec<Vec<Value>>> = parts
        .iter()
        .map(|part| part.ticks.get(id).cloned())
        .collect();
    if let Some(ticks) = ticks {
        run.ticks.insert(id.to_owned(), sum_cpus(id, &ticks)?);
    }
    Ok(())
}

/// Reads every source of one side once.
///
/// A filtered gungraun source runs again for each arm the shown arms need that the filter left
/// out, under that arm's escaped key. A cold arm is read again from processes of its own, and one
/// below the floor reads nothing.
///
/// # Errors
///
/// A run or record failed, an observed cold flag or view id differs from the inventory's, or a
/// signal arrived.
pub fn run_side(
    target: &Target,
    plan: &mut ColdPlan,
    pattern: Option<&str>,
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<SideRun, RunError> {
    let mut run = SideRun::default();
    for source in &target.block.sources {
        let name = source.name();
        let Source::Gungraun { .. } = source else {
            let open = target
                .open
                .as_ref()
                .ok_or_else(|| format!("{}: no command source {name}", target.side))?;
            let mut command = open
                .command(name)
                .map_err(|why| format!("{}/{name}: {why}", target.side))?;
            command.env(FIXTURES_ENV, &target.fixtures);
            let stdout = log.run(&target.side, name, None, &mut command, interrupt)?;
            run.collect(name, stdout.lines())
                .map_err(|why| format!("{}/{name}: {why}", target.side))?;
            continue;
        };
        let mut counted = run_gungraun(
            &mut run,
            (&target.side, name),
            target.bench(name)?,
            pattern,
            log,
            interrupt,
        )?;
        if pattern.is_some() {
            let arms: BTreeMap<String, Map<String, Value>> = run
                .meta
                .iter()
                .filter(|(id, meta)| {
                    run.inventory.contains(*id) && meta.get("source") == Some(&Value::from(name))
                })
                .map(|(id, meta)| (id.clone(), meta.clone()))
                .collect();
            let selection = select(&arms, pattern, &target.block.control_arm);
            for id in selection.measured.difference(&selection.shown) {
                if run.values.contains_key(id) {
                    continue;
                }
                let key = escape_key(&key_of(id, &arms[id]));
                counted.extend(run_gungraun(
                    &mut run,
                    (&target.side, name),
                    target.bench(name)?,
                    Some(&key),
                    log,
                    interrupt,
                )?);
            }
        }
        for id in counted {
            let meta = run.meta.get(&id).cloned().unwrap_or_default();
            check_cold_flag(&id, &meta)?;
            if !is_cold(&meta) {
                continue;
            }
            if plan.below_floor.contains(&id) {
                run.values.remove(&id);
                run.ticks.remove(&id);
                continue;
            }
            cold_read(&mut run, target, name, &id, plan, (log, interrupt))?;
        }
    }
    for (id, meta) in &run.meta {
        if let (Some(static_view), Some(seen)) = (meta.get(STATIC_VIEW), meta.get("view_id"))
            && python_str(static_view) != python_str(seen)
        {
            return Err(RunError::Failed(format!(
                "{}: {id} observed view id {}, its static inventory says {}",
                target.side,
                python_str(seen),
                python_str(static_view)
            )));
        }
    }
    Ok(run)
}

/// Each arm's reads of one side across a run, in run order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Taken {
    /// Each read's value.
    pub values: BTreeMap<String, Vec<f64>>,
    /// The fingerprints the reads reported.
    pub prints: BTreeMap<String, BTreeSet<String>>,
    /// Every record's fields, merged across the reads.
    pub meta: BTreeMap<String, Map<String, Value>>,
    /// The arms the static inventory lists.
    pub inventory: BTreeSet<String>,
    /// The arms a read observed.
    pub observed: BTreeSet<String>,
    /// Each read's pinned CPUs, `None` with no observed row.
    pub ticks: BTreeMap<String, Vec<Option<Vec<Value>>>>,
    /// Each read's host.
    pub hosts: BTreeMap<String, Vec<Option<Map<String, Value>>>>,
    /// Each read's warm count.
    pub warm: BTreeMap<String, Vec<Option<f64>>>,
    /// Each read's place in the run order, counted across every side.
    pub seq: BTreeMap<String, Vec<usize>>,
}

impl Taken {
    fn add(&mut self, run: SideRun, seq: usize) {
        for (id, value) in &run.values {
            self.values.entry(id.clone()).or_default().push(*value);
            self.ticks
                .entry(id.clone())
                .or_default()
                .push(run.ticks.get(id).cloned());
            self.hosts
                .entry(id.clone())
                .or_default()
                .push(run.hosts.get(id).cloned().flatten());
            let warm = run
                .meta
                .get(id)
                .and_then(|meta| meta.get("warm_count")?.as_f64());
            self.warm.entry(id.clone()).or_default().push(warm);
            self.seq.entry(id.clone()).or_default().push(seq);
        }
        for (id, print) in run.fingerprints {
            self.prints.entry(id).or_default().insert(print);
        }
        for (id, meta) in run.meta {
            self.meta.entry(id).or_default().extend(meta);
        }
        self.inventory.extend(run.inventory);
        self.observed.extend(run.observed);
    }
}

/// Every side's reads, by side name.
pub type Reads = BTreeMap<String, Taken>;

/// Reads each side `blocks` times in `order`, numbering reads from `start`.
///
/// A candidate read that raises a P drops every read and starts again, so both sides read at one
/// P, and each restart raises a P, so the restarts end.
///
/// # Errors
///
/// As [`run_side`].
pub fn read_all(
    targets: &BTreeMap<String, Target>,
    order: &[String],
    (blocks, start): (usize, usize),
    plan: &mut ColdPlan,
    pattern: Option<&str>,
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<Reads, RunError> {
    'restart: loop {
        plan.restart = false;
        let mut reads: Reads = targets
            .keys()
            .map(|side| (side.clone(), Taken::default()))
            .collect();
        let mut seq = start;
        for _ in 0..blocks {
            for side in order {
                let target = targets
                    .get(side)
                    .ok_or_else(|| format!("no {side} side to read"))?;
                let run = run_side(target, plan, pattern, (log, interrupt))?;
                if plan.restart {
                    continue 'restart;
                }
                seq += 1;
                reads.entry(side.clone()).or_default().add(run, seq);
            }
        }
        return Ok(reads);
    }
}

/// What the harness's proof bench says of this run's host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof {
    /// The counter's floor and burnt's count on the host, within [`PROOF_TOLERANCE`].
    Confirmed {
        /// The host the proof ran on.
        host: String,
        /// `bare`'s count, the counter's floor.
        counter_floor: u64,
        /// `burnt`'s count.
        burnt_floor: u64,
    },
    /// The repo isn't on the harness, so the rows stand: the warning.
    Inapplicable(String),
    /// No proof reading, so every verdict is inconclusive: why.
    Unconfirmed(String),
}

impl Proof {
    /// The reads file's proof fields.
    #[must_use]
    pub fn json(&self) -> Value {
        match self {
            Self::Confirmed {
                host,
                counter_floor,
                burnt_floor,
            } => json!({
                "proof": "confirmed",
                "counter_floor": { host.as_str(): counter_floor },
                "burnt_floor": { host.as_str(): burnt_floor },
            }),
            Self::Inapplicable(why) => json!({ "proof": "inapplicable", "proof_note": why }),
            Self::Unconfirmed(why) => json!({ "proof": "unconfirmed", "proof_note": why }),
        }
    }

    /// Why there's no proof reading, `None` when there is one or the repo isn't on the harness.
    #[must_use]
    pub fn unconfirmed(&self) -> Option<&str> {
        match self {
            Self::Unconfirmed(why) => Some(why),
            Self::Confirmed { .. } | Self::Inapplicable(_) => None,
        }
    }
}

/// Runs the proof `command` (homed at `home`) under its filter and reads its two arms.
fn read_proof(
    (command, home): (Command, PathBuf),
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<Proof, RunError> {
    let mut run = SideRun::default();
    let read = run_gungraun(
        &mut run,
        ("after", PROOF),
        (command, home),
        Some(PROOF_FILTER),
        log,
        interrupt,
    );
    match read {
        Err(RunError::Interrupted(signal)) => return Err(RunError::Interrupted(signal)),
        Err(RunError::Failed(why)) => {
            return Ok(Proof::Unconfirmed(format!("no setup proof reading: {why}")));
        }
        Ok(_) => {}
    }
    let mut counts = BTreeMap::new();
    let mut host = String::new();
    for arm in PROOF_ARMS {
        let suffix = format!("::setup_only::{arm}");
        let found: Vec<&String> = run
            .values
            .keys()
            .filter(|id| {
                run.meta
                    .get(*id)
                    .is_some_and(|meta| key_of(id, meta).ends_with(&suffix))
            })
            .collect();
        let [id] = found.as_slice() else {
            return Ok(Proof::Unconfirmed(format!(
                "no setup proof reading: {} setup_only {arm} rows",
                found.len()
            )));
        };
        let n = run
            .meta
            .get(*id)
            .and_then(|meta| meta.get("n").cloned())
            .unwrap_or(Value::Null);
        if n.as_f64() != Some(1.0) {
            return Ok(Proof::Unconfirmed(format!(
                "no setup proof reading: setup_only {arm} has n {}, needs 1",
                python_str(&n)
            )));
        }
        let value = run.values[*id];
        if !value.is_finite() || value <= 0.0 {
            return Ok(Proof::Unconfirmed(format!(
                "no setup proof reading: setup_only {arm} counted {value}"
            )));
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a finite count over 0, rounded as Python's round does to an integer"
        )]
        counts.insert(arm, value.round_ties_even() as u64);
        if arm == "bare" {
            host = run
                .hosts
                .get(*id)
                .and_then(Option::as_ref)
                .and_then(|host| host.get("hostname")?.as_str().map(str::to_owned))
                .unwrap_or_default();
        }
    }
    if host.is_empty() {
        host = fs::read_to_string("/proc/sys/kernel/hostname")
            .map_or_default(|name| name.trim().to_owned());
    }
    let (bare, burnt) = (counts["bare"], counts["burnt"]);
    if bare.abs_diff(burnt) > PROOF_TOLERANCE {
        return Ok(Proof::Unconfirmed(format!(
            "no setup proof reading: burnt {burnt}, bare {bare} on {host}, {} apart, over {PROOF_TOLERANCE}",
            bare.abs_diff(burnt)
        )));
    }
    Ok(Proof::Confirmed {
        host,
        counter_floor: bare,
        burnt_floor: burnt,
    })
}

/// The proof outcome of a bundle's after side.
///
/// # Errors
///
/// A signal arrived while the proof ran.
pub fn bundle_proof(
    after: &OpenSide,
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<Proof, RunError> {
    let manifest = &after.manifest;
    if let Some(why) = manifest["proof_error"]
        .as_str()
        .filter(|why| !why.is_empty())
    {
        return Ok(Proof::Unconfirmed(format!("no setup proof reading: {why}")));
    }
    if !after.proof_bad.is_empty() {
        return Ok(Proof::Unconfirmed(format!(
            "no setup proof reading: the proof fails MD5SUMS: {}",
            after.proof_bad.join(", ")
        )));
    }
    let on_harness = if manifest["proof"]
        .as_str()
        .is_some_and(|proof| !proof.is_empty())
    {
        true
    } else {
        match fs::read_to_string(after.dir.join(LOCK)) {
            Err(_) => false,
            Ok(text) => match cargo::harness(&text) {
                Ok(found) => found.is_some(),
                Err(why) => {
                    return Ok(Proof::Unconfirmed(format!("no setup proof reading: {why}")));
                }
            },
        }
    };
    if !on_harness {
        let repo = manifest["repo"].as_str().unwrap_or("this repo");
        return Ok(Proof::Inapplicable(format!(
            "{repo} is not on {}: no setup proof",
            cargo::HARNESSES.join(" or ")
        )));
    }
    let command = match after.proof() {
        Ok(command) => command,
        Err(why) => return Ok(Proof::Unconfirmed(why)),
    };
    read_proof(
        (command, after.dir.join(PROOF).join("gungraun-home")),
        (log, interrupt),
    )
}

/// The proof outcome of a prebuilt pair: `proof`'s reading when given, else unconfirmed.
///
/// # Errors
///
/// A signal arrived while the proof ran.
pub fn prebuilt_proof(
    proof: Option<&Path>,
    target: &Target,
    (log, interrupt): (&mut Invocations, &Interrupt),
) -> Result<Proof, RunError> {
    let Some(proof) = proof else {
        return Ok(Proof::Unconfirmed(
            "no setup proof reading: a prebuilt pair reads the proof only from --proof".to_owned(),
        ));
    };
    let home = target.dir.join("proof-home");
    let command = gungraun_command(
        proof,
        Tool::Perf,
        &home,
        &target.workspace_root,
        &target.runner,
        &target.fixtures,
    )
    .map_err(|why| format!("proof: {why}"))?;
    read_proof((command, home), (log, interrupt))
}

/// Every read of `reads` in run order, keyed by revision, arm, metric and row kind. A net read is
/// its arm's read less its sink-only arm's from the same run.
#[must_use]
pub fn read_log(
    reads: &Reads,
    revisions: &BTreeMap<String, String>,
    sink_ids: &BTreeSet<String>,
) -> Vec<Value> {
    let mut log: Vec<Value> = Vec::new();
    for (side, taken) in reads {
        let revision = revisions.get(side).cloned().unwrap_or_default();
        for (id, values) in &taken.values {
            let meta = taken.meta.get(id).cloned().unwrap_or_default();
            let metric = meta
                .get("metric")
                .map(python_str)
                .filter(|metric| !metric.is_empty())
                .unwrap_or_else(|| "instructions".to_owned());
            let kind = if sink_ids.contains(id) {
                "sink"
            } else {
                "whole"
            };
            let sink = meta.get("sink_arm").map_or_default(python_str);
            let taken_off: &[f64] = if metric.contains("instructions") {
                taken.values.get(&sink).map_or(&[], Vec::as_slice)
            } else {
                &[]
            };
            for (index, value) in values.iter().enumerate() {
                let read = json!({
                    "seq": taken.seq[id][index], "side": side, "revision": revision, "id": id,
                    "metric": metric, "row_kind": kind, "value": value,
                    "warm_count": taken.warm[id][index], "cpus": taken.ticks[id][index],
                    "host": taken.hosts[id][index],
                });
                if !sink.is_empty() && taken_off.len() == values.len() {
                    let mut net = read.clone();
                    net["row_kind"] = Value::from("net");
                    net["net_sink"] = Value::from(sink.clone());
                    net["value"] = Value::from(value - taken_off[index]);
                    log.push(read);
                    log.push(net);
                } else {
                    log.push(read);
                }
            }
        }
    }
    log.sort_by(|a, b| {
        let key = |read: &Value| {
            (
                read["seq"].as_u64(),
                python_str(&read["id"]),
                python_str(&read["row_kind"]),
            )
        };
        key(a).cmp(&key(b))
    });
    log
}

#[cfg(test)]
mod tests {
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
    fn a_summary_counts_every_instructions_metric_over_n_under_its_inventory_key() {
        let summary = json!({
            "module_path": "instr::w1", "id": "a",
            "profiles": [{"tool": "Perf", "data": {"parts": [
                {"metrics": {"cpu_core/instructions:u/": {"values": {"new": {"value": 600.0}}},
                              "cycles": {"values": {"new": {"value": 9.0}}}}},
                {"metrics": {"cpu_atom/instructions:u/": {"values": {"new": {"value": 400.0}}}}},
            ]}}],
        });
        let n_of = BTreeMap::from([("W1/a".to_owned(), 10.0)]);
        let ids = BTreeMap::from([("instr::w1::a".to_owned(), "W1/a".to_owned())]);
        let got = gungraun_counts(&summary.to_string(), &n_of, &ids).unwrap();
        assert_eq!(got, BTreeMap::from([("W1/a".to_owned(), 100.0)]));
        let bare = json!({"module_path": "m", "id": null, "profiles": []});
        assert_eq!(bench_key(&bare), "m");
        assert!(gungraun_counts("{not json", &n_of, &ids).is_err());
    }

    #[test]
    fn a_filter_shows_some_arms_and_reads_their_sinks_and_controls_too() {
        let arm = |workload: &str, extra: Value| {
            let mut meta = json!({"workload": workload, "bench_key": ""});
            meta.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            meta.as_object().unwrap().clone()
        };
        let mut arms = BTreeMap::new();
        arms.insert(
            "W3/frame".to_owned(),
            arm(
                "W3",
                json!({"bench_key": "instr::receiver::frame", "sink_arm": "W3/frame_sink"}),
            ),
        );
        arms.insert(
            "W3/frame_sink".to_owned(),
            arm("W3", json!({"bench_key": "instr::sinks::frame_sink"})),
        );
        arms.insert(
            "W3/control".to_owned(),
            arm(
                "W3",
                json!({"bench_key": "instr::control::w3", "control": true}),
            ),
        );
        arms.insert(
            "W1/flat".to_owned(),
            arm("W1", json!({"bench_key": "instr::loader::flat"})),
        );
        let got = select(&arms, Some("instr::receiver::*"), "");
        assert_eq!(got.shown, BTreeSet::from(["W3/frame".to_owned()]));
        let measured: BTreeSet<String> = ["W3/frame", "W3/frame_sink", "W3/control"]
            .map(str::to_owned)
            .into();
        assert_eq!(got.measured, measured);
        assert!(got.uncontrolled.is_empty());
        let loader = select(&arms, Some("instr::loader::*"), "");
        assert_eq!(loader.uncontrolled, BTreeSet::from(["W1".to_owned()]));
        assert_eq!(select(&arms, None, "").shown.len(), 4);
    }

    #[test]
    fn a_cold_reads_cpus_sum_and_must_agree() {
        let cpu = |cpu: u64, ticks: u64, busy: Option<u64>| json!({"cpu": cpu, "interval_ticks": ticks, "sibling_busy_ticks": busy});
        let summed = sum_cpus(
            "a",
            &[vec![cpu(0, 150, Some(1))], vec![cpu(0, 260, Some(2))]],
        )
        .unwrap();
        assert_eq!(summed, vec![cpu(0, 410, Some(3))]);
        let alone = sum_cpus("a", &[vec![cpu(0, 1, None)], vec![cpu(0, 2, None)]]).unwrap();
        assert_eq!(alone, vec![cpu(0, 3, None)]);
        assert_eq!(
            sum_cpus("a", &[vec![cpu(0, 1, None)], vec![]]),
            Ok(Vec::new())
        );
        let moved = sum_cpus("a", &[vec![cpu(0, 1, None)], vec![cpu(2, 1, None)]]);
        assert_eq!(moved, Err("a's processes ran on different CPUs".to_owned()));
        let mixed = sum_cpus("a", &[vec![cpu(0, 1, None)], vec![cpu(0, 1, Some(0))]]);
        assert_eq!(
            mixed,
            Err("a's processes disagree on an SMT sibling".to_owned())
        );
    }
}
