// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/ab.rs
// Purpose:   The exploratory A/B: a bundle or a prebuilt pair measured under the host lock and judged
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The exploratory A/B: two revisions built into a bundle, a bundle built before, or a prebuilt
//! pair, measured in ABBA blocks under the host lock and judged arm by arm.
//!
//! Exploratory mode never writes `performance.tsv` and never reads a committed baseline. Each run
//! writes its own directory, `runs/<run_id>/`, beside the bundle.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bench_harness::verdict::{ABBA, NEAR_FLOOR};
use serde_json::{Map, Value, json};

use crate::bundle::open::{self, OpenSide, SideDirs};
use crate::bundle::{FLOOR_SIDES, MANIFEST, RECHECK_SIDES, SIDES};
use crate::group::Interrupt;
use crate::host::{self, CpuChoice, HostError, Plan, Session};
use crate::lock::{FileLock, lock_path};
use crate::parse::{self, Block, Source};
use crate::run::compare::{self, Context, Outcome};
use crate::run::output::{self, run_id};
use crate::run::{
    ColdPlan, Invocations, Proof, Reads, RunError, Target, bundle_proof, prebuilt_proof, read_all,
    read_log, select,
};
use crate::run_record::python_str;

/// Why an A/B stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbError {
    /// The run failed.
    Failed(String),
    /// The bundle doesn't exist.
    NotFound(String),
    /// Another run held the host lock past the wait, or `--out` holds something else.
    Conflict(String),
    /// perf may not count here.
    Permission(String),
    /// A stopping signal arrived, its number.
    Interrupted(i32),
}

impl std::fmt::Display for AbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(why)
            | Self::NotFound(why)
            | Self::Conflict(why)
            | Self::Permission(why) => f.write_str(why),
            Self::Interrupted(signal) => write!(f, "stopped by signal {signal}"),
        }
    }
}

impl From<RunError> for AbError {
    fn from(why: RunError) -> Self {
        match why {
            RunError::Failed(why) => Self::Failed(why),
            RunError::Interrupted(signal) => Self::Interrupted(signal),
        }
    }
}

impl From<HostError> for AbError {
    fn from(why: HostError) -> Self {
        match why {
            HostError::Held(why) => Self::Conflict(why),
            HostError::Failed(why) => Self::Failed(why),
            HostError::Interrupted(signal) => Self::Interrupted(signal),
        }
    }
}

/// How a run measures.
#[derive(Clone, Debug, PartialEq)]
pub struct Measure {
    /// The arms shown, a `GUNGRAUN_FILTER` pattern.
    pub filter: Option<String>,
    /// ABBA blocks.
    pub blocks: usize,
    /// The host check, `None` for `--no-host-check`, which exploratory mode alone allows.
    pub host: Option<Plan>,
    /// The CPUs, which a run with no host check pins to only when they're named.
    pub cpus: CpuChoice,
    /// How long to wait for the host lock.
    pub lock_wait: Duration,
}

/// A finished run: its directory, its rows and its record.
#[derive(Clone, Debug)]
pub struct Report {
    /// The run's directory.
    pub dir: PathBuf,
    /// The rows.
    pub outcome: Outcome,
    /// `run.json`.
    pub record: Value,
}

/// The lock, and the host check unless it was skipped.
enum Held {
    Session(Session),
    /// The lock alone, with the CPUs pinned to, empty when none were named.
    Lock(FileLock, Vec<usize>),
}

impl Held {
    fn take(measure: &Measure, interrupt: &Interrupt, say: &dyn Fn(&str)) -> Result<Self, AbError> {
        let path = lock_path();
        if let Some(plan) = &measure.host {
            let session = Session::open(&path, measure.lock_wait, plan, interrupt, say)?;
            return Ok(Self::Session(session));
        }
        let lock = host::take_lock(&path, measure.lock_wait, interrupt, say)?;
        let mut cpus = Vec::new();
        if measure.cpus != CpuChoice::Auto {
            (cpus, _) = host::select(&measure.cpus).map_err(AbError::Failed)?;
            host::pin(&cpus).map_err(AbError::Failed)?;
        }
        Ok(Self::Lock(lock, cpus))
    }

    fn release(self) -> Value {
        match self {
            Self::Session(session) => session.close(),
            Self::Lock(lock, cpus) => json!({
                "host_check": {
                    "skipped": "--no-host-check, allowed in exploratory mode only", "cpus": cpus,
                },
                "lock": lock.release(),
            }),
        }
    }
}

/// What two sides are, beside their targets: each side's revision, runner and manifest.
struct Sides {
    targets: BTreeMap<String, Target>,
    revisions: BTreeMap<String, String>,
    manifests: [Value; 2],
}

/// The arms either side's inventory lists, by id, with their records.
fn inventory_arms(reads: &Reads) -> BTreeMap<String, Map<String, Value>> {
    let (_, _, meta) = compare::inventories(reads);
    let listed: BTreeSet<&String> = reads.values().flat_map(|taken| &taken.inventory).collect();
    meta.into_iter()
        .filter(|(id, _)| listed.contains(id))
        .collect()
}

/// Measures `sides` under the host lock and writes the run under `out/runs/`.
fn measure(
    sides: &Sides,
    proof: impl FnOnce(
        &BTreeMap<String, Target>,
        &mut Invocations,
        &Interrupt,
    ) -> Result<Proof, RunError>,
    out: &Path,
    measure: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, AbError> {
    let started = jiff::Timestamp::now();
    let id = run_id(started);
    let dir = out.join("runs").join(&id);
    let mut log = Invocations::new(dir.join("invocations"));
    let held = Held::take(measure, interrupt, progress)?;
    let dirs = SideDirs::new(dir.join("sides"));
    let mut targets = sides.targets.clone();
    for (side, target) in &mut targets {
        target.dir = dirs.of(side);
        // A prebuilt pair reads one fixtures directory, so both its sides see one path.
        if target.open.is_some() {
            target.fixtures = dirs
                .fixtures(side, &target.fixtures)
                .map_err(|why| AbError::Failed(format!("{side}: copying its fixtures: {why}")))?;
        }
    }
    progress(&format!("measuring {} ABBA blocks", measure.blocks));
    let floors: Vec<String> = FLOOR_SIDES
        .iter()
        .filter(|side| targets.contains_key(**side))
        .map(|side| (*side).to_owned())
        .collect();
    let main: BTreeMap<String, Target> = targets
        .iter()
        .filter(|(side, _)| !side.starts_with("recheck-"))
        .map(|(side, target)| (side.clone(), target.clone()))
        .collect();
    let mut order: Vec<String> = ABBA.iter().map(|side| side.as_str().to_owned()).collect();
    order.extend(floors.iter().cloned());
    let mut plan = ColdPlan::default();
    let pattern = measure.filter.as_deref();
    let reads = read_all(
        &main,
        &order,
        (measure.blocks, 0),
        &mut plan,
        pattern,
        (&mut log, interrupt),
    )?;
    let proof = proof(&targets, &mut log, interrupt)?;
    let control_arm = targets["after"].block.control_arm.clone();
    let arms = inventory_arms(&reads);
    let selection = select(&arms, pattern, &control_arm);
    let (common, _, meta) = compare::inventories(&reads);
    if selection.shown.intersection(&common).next().is_none() {
        return Err(AbError::Failed(pattern.map_or_else(
            || "the two sides list no arm in common".to_owned(),
            |pattern| format!("--filter {pattern:?} matches no arm both sides list"),
        )));
    }
    let ctx = Context {
        floors,
        blocks: measure.blocks,
        controls: compare::controls(&meta, &control_arm),
        steady: compare::steady_sources(&sides.manifests[0], &sides.manifests[1]),
        gungraun: targets["after"]
            .block
            .sources
            .iter()
            .filter(|source| matches!(source, Source::Gungraun { .. }))
            .map(|source| source.name().to_owned())
            .collect(),
    };
    let mut outcome = compare::compare(&reads, None, &ctx, &selection, (&plan, &proof));
    let near = outcome
        .lines
        .iter()
        .any(|line| line.verdict.starts_with(NEAR_FLOOR));
    let rechecks: BTreeMap<String, Target> = targets
        .iter()
        .filter(|(side, _)| side.starts_with("recheck-"))
        .map(|(side, target)| (side.clone(), target.clone()))
        .collect();
    let recheck_reads = if near && rechecks.len() == RECHECK_SIDES.len() {
        let order: Vec<String> = ABBA.iter().map(|side| format!("recheck-{side}")).collect();
        let last = reads
            .values()
            .flat_map(|taken| taken.seq.values().flatten())
            .max()
            .copied()
            .unwrap_or(0);
        let more = read_all(
            &rechecks,
            &order,
            (measure.blocks, last),
            &mut plan,
            pattern,
            (&mut log, interrupt),
        )?;
        outcome = compare::compare(&reads, Some(&more), &ctx, &selection, (&plan, &proof));
        Some(more)
    } else {
        None
    };
    let host = held.release();
    let sink_ids: BTreeSet<String> = meta
        .values()
        .filter_map(|fields| fields.get("sink_arm").map(python_str))
        .collect();
    let mut log_reads = read_log(&reads, &sides.revisions, &sink_ids);
    if let Some(more) = &recheck_reads {
        log_reads.extend(read_log(more, &sides.revisions, &sink_ids));
    }
    let overlay: Vec<String> = SIDES
        .iter()
        .zip(&sides.manifests)
        .filter_map(|(side, manifest)| {
            let overlay = manifest["overlay"]
                .as_str()
                .filter(|overlay| !overlay.is_empty())?;
            Some(format!("{side}: {overlay}"))
        })
        .collect();
    let mut record = json!({
        "run_id": id,
        "job_id": std::env::var("HYPERI_JOB_ID").unwrap_or_default(),
        "started_at": started.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "mode": "exploratory",
        "filter": measure.filter,
        "blocks": measure.blocks,
        "revisions": sides.revisions,
        "runners": [sides.manifests[0]["runner"].clone(), sides.manifests[1]["runner"].clone()],
        "overlay": overlay.join(" / "),
        "processes": plan.processes,
        "below_floor": plan.below_floor,
        "failed": outcome.failed,
        "warnings": outcome.warnings,
        "host_check": host["host_check"],
        "lock": host["lock"],
    });
    if let (Some(fields), Value::Object(record)) = (proof.json().as_object(), &mut record) {
        record.extend(fields.clone());
    }
    output::write_run(&dir, &record, log_reads, &log.entries, &outcome).map_err(AbError::Failed)?;
    Ok(Report {
        dir,
        outcome,
        record,
    })
}

/// Measures the bundle at `bundle` and writes the run under `bundle/runs/`, telling `progress` of
/// each wait.
///
/// # Errors
///
/// The bundle is missing or fails its checks, the host lock is held, a run fails, or a signal
/// arrives.
pub fn run_bundle(
    bundle: &Path,
    how: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, AbError> {
    if !bundle.join(SIDES[0]).join(MANIFEST).is_file() {
        return Err(AbError::NotFound(format!(
            "{} holds no bundle: build one with `ab build`",
            bundle.display()
        )));
    }
    let opened = open::open(bundle).map_err(|why| AbError::Failed(why.0))?;
    let mut targets = BTreeMap::new();
    let mut revisions = BTreeMap::new();
    for side in &opened {
        targets.insert(
            side.name.clone(),
            Target::bundle(side).map_err(AbError::Failed)?,
        );
        let commit = side.manifest["commit"].as_str().unwrap_or_default();
        revisions.insert(
            side.name.clone(),
            commit.get(..12).unwrap_or(commit).to_owned(),
        );
    }
    let manifest = |name: &str| -> Value {
        opened
            .iter()
            .find(|side| side.name == name)
            .map_or_default(|side| side.manifest.clone())
    };
    let after: OpenSide = opened
        .iter()
        .find(|side| side.name == SIDES[1])
        .cloned()
        .ok_or_else(|| AbError::Failed("the bundle has no after side".to_owned()))?;
    let sides = Sides {
        targets,
        revisions,
        manifests: [manifest(SIDES[0]), manifest(SIDES[1])],
    };
    measure(
        &sides,
        |_, log, interrupt| bundle_proof(&after, (log, interrupt)),
        bundle,
        how,
        progress,
        interrupt,
    )
}

/// A prebuilt pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prebuilt {
    /// The base's bench executable, `--exe` as `w_ab.py` and `bench_optimised.py` take it.
    pub exe: PathBuf,
    /// The head's, measured against the base.
    pub against: PathBuf,
    /// The gungraun-runner both run under, else one on PATH.
    pub runner: Option<PathBuf>,
    /// The fixtures, else the repo's `bench:` block's.
    pub fixtures: Option<PathBuf>,
    /// The harness's proof bench, else the run is unconfirmed.
    pub proof: Option<PathBuf>,
    /// The bench target's name, the source its rows come from.
    pub source: String,
    /// The repo the pair was built from, its workspace root.
    pub repo: PathBuf,
}

/// A prebuilt pair's runner: `runner` when given, else the first `gungraun-runner` on PATH.
///
/// # Errors
///
/// Neither is there.
pub(crate) fn prebuilt_runner(runner: Option<&Path>) -> Result<PathBuf, AbError> {
    runner
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join(crate::runner::RUNNER))
                .find(|path| path.is_file())
        })
        .ok_or_else(|| {
            AbError::Failed("no gungraun-runner: pass --runner or put one on PATH".to_owned())
        })
}

/// A prebuilt pair's fixtures and its repo's control arm: `fixtures` when given, else the repo's
/// `bench:` block's, else an empty `corpus/` made under `out`.
///
/// # Errors
///
/// The repo's `bench:` block doesn't parse, or the fixtures directory can't be made.
pub(crate) fn prebuilt_fixtures(
    fixtures: Option<&Path>,
    repo: &Path,
    out: &Path,
) -> Result<(PathBuf, String), AbError> {
    let block = parse::load_block(repo).map_err(|why| AbError::Failed(why.to_string()))?;
    let control_arm = block
        .as_ref()
        .map_or_default(|block| block.control_arm.clone());
    let fixtures = match (fixtures, &block) {
        (Some(fixtures), _) => fixtures.to_path_buf(),
        (None, Some(block)) if !block.fixtures.is_empty() => repo.join(&block.fixtures),
        _ => out.join("corpus"),
    };
    fs::create_dir_all(&fixtures)
        .map_err(|why| AbError::Failed(format!("{}: {why}", fixtures.display())))?;
    Ok((fixtures, control_arm))
}

/// Measures a prebuilt pair and writes the run under `out/runs/`, telling `progress` of each wait.
///
/// # Errors
///
/// No runner, the host lock is held, a run fails, or a signal arrives.
pub fn run_prebuilt(
    pair: &Prebuilt,
    out: &Path,
    how: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, AbError> {
    let runner = prebuilt_runner(pair.runner.as_deref())?;
    let (fixtures, control_arm) = prebuilt_fixtures(pair.fixtures.as_deref(), &pair.repo, out)?;
    let block = Block {
        sources: vec![Source::Gungraun {
            name: pair.source.clone(),
            package: String::new(),
            target: pair.source.clone(),
            features: Vec::new(),
            default_features: true,
        }],
        profile: String::new(),
        fixtures: String::new(),
        control_arm,
    };
    let mut targets = BTreeMap::new();
    let mut revisions = BTreeMap::new();
    for (side, exe) in [(SIDES[0], &pair.exe), (SIDES[1], &pair.against)] {
        let target = Target {
            side: side.to_owned(),
            block: block.clone(),
            manifest: Value::Null,
            dir: out.to_path_buf(),
            bins: BTreeMap::from([(pair.source.clone(), exe.clone())]),
            runner: runner.clone(),
            fixtures: fixtures.clone(),
            workspace_root: pair.repo.clone(),
            open: None,
        };
        targets.insert(side.to_owned(), target);
        revisions.insert(side.to_owned(), exe.display().to_string());
    }
    let sides = Sides {
        targets,
        revisions,
        manifests: [Value::Null, Value::Null],
    };
    let proof = pair.proof.clone();
    measure(
        &sides,
        move |targets, log, interrupt| {
            prebuilt_proof(proof.as_deref(), &targets["after"], (log, interrupt))
        },
        out,
        how,
        progress,
        interrupt,
    )
}
