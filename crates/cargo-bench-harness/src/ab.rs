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

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bench_harness::verdict::{ABBA, NEAR_FLOOR};
use serde_json::{Value, json};

use crate::block::{self, Block, Source};
use crate::bundle::open::{self, Target};
use crate::bundle::sums::copy_tree;
use crate::bundle::{FLOOR_SIDES, RECHECK_SIDES, SIDES};
use crate::error::{Error, at};
use crate::group::Interrupt;
use crate::host::{Plan, Session};
use crate::record::Name;
use crate::run::compare::{self, Context, Outcome};
use crate::run::output::{self, run_id};
use crate::run::proof::{Proof, proof};
use crate::run::{ColdPlan, Invocations, Reads, read_all, read_log, select};
use crate::runner::RUNNER;

/// The longest side name, which every side's directory in a run is padded to.
const SIDE_WIDTH: usize = RECHECK_SIDES[0].len();

/// One run's directory a side, their paths all of one length, removed when the run ends.
///
/// The counted process puts the paths of its fixtures and its rows file on the heap, so a path one
/// byte longer moves its later allocations. One build read up to 2.2% apart as `before` and as
/// `after`, and the same under two names of one length.
#[derive(Debug)]
struct SideDirs(PathBuf);

impl SideDirs {
    fn of(&self, side: &str) -> PathBuf {
        self.0.join(format!("{side:-<SIDE_WIDTH$}"))
    }

    /// Homes `target` in its own directory, a bundle side's fixtures copied there. A prebuilt pair
    /// reads one fixtures directory, so both its sides already see one path.
    fn move_in(&self, target: &mut Target) -> Result<(), Error> {
        let dir = self.of(&target.side);
        target.home = dir.join("home");
        if target.manifest.is_some() {
            let copy = dir.join("fixtures");
            copy_tree(&target.fixtures, &copy).map_err(at(&target.fixtures))?;
            target.fixtures = copy;
        }
        Ok(())
    }
}

impl Drop for SideDirs {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// How a run measures.
#[derive(Clone, Debug, PartialEq)]
pub struct Measure {
    /// The arms shown, a `GUNGRAUN_FILTER` pattern.
    pub filter: Option<String>,
    /// ABBA blocks.
    pub blocks: usize,
    /// The host check.
    pub plan: Plan,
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

/// Measures `targets` under the host lock and writes the run under `out/runs/`, telling `progress`
/// of each wait.
///
/// # Errors
///
/// The host lock is held, a run fails, the sides list no arm in common, or a signal arrives.
pub fn measure(
    targets: Vec<Target>,
    out: &Path,
    how: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, Error> {
    let started = jiff::Timestamp::now();
    let id = run_id(started);
    let dir = out.join("runs").join(&id);
    let session = Session::open(how.lock_wait, &how.plan, interrupt, progress)?;
    let dirs = SideDirs(dir.join("sides"));
    let mut sides: BTreeMap<String, Target> = BTreeMap::new();
    for mut target in targets {
        dirs.move_in(&mut target)?;
        sides.insert(target.side.clone(), target);
    }
    let after = sides
        .get(SIDES[1])
        .cloned()
        .ok_or_else(|| "no after side to measure".to_owned())?;
    let floors: Vec<String> = FLOOR_SIDES
        .iter()
        .filter(|side| sides.contains_key(**side))
        .map(|side| (*side).to_owned())
        .collect();
    let mut order: Vec<String> = ABBA.iter().map(ToString::to_string).collect();
    order.extend(floors.iter().cloned());
    let mut plan = ColdPlan::default();
    let mut log = Invocations::new(dir.join("invocations"), interrupt);
    let pattern = how.filter.as_deref();
    progress(&format!("measuring {} ABBA blocks", how.blocks));
    let turns = (how.blocks, 0);
    let reads = read_all(&sides, &order, turns, &mut plan, pattern, &mut log)?;
    let proof = proof(&after, &mut log)?;
    let arms = compare::arms(&reads);
    let selection = select(&arms, pattern, &after.block.control_arm);
    let ctx = Context {
        floors,
        blocks: how.blocks,
        controls: compare::controls(&arms, &after.block.control_arm),
        gungraun: after.bins.keys().cloned().collect(),
    };
    let judge = |recheck: Option<&Reads>, plan: &ColdPlan| {
        compare::compare(&reads, recheck, &ctx, &selection, (plan, &proof))
    };
    let mut outcome = judge(None, &plan);
    if !outcome.rows.iter().any(|row| {
        selection.shown.contains(&row.line.id) && !row.line.status.starts_with("only in ")
    }) {
        return Err(Error::Failed(pattern.map_or_else(
            || "the two sides list no arm in common".to_owned(),
            |pattern| format!("--filter {pattern:?} matches no arm both sides list"),
        )));
    }
    let near = outcome
        .rows
        .iter()
        .any(|row| row.line.verdict.starts_with(NEAR_FLOOR));
    let mut recheck = Reads::new();
    if near && RECHECK_SIDES.iter().all(|side| sides.contains_key(*side)) {
        progress("a row is near its build floor: reading the recheck rebuilds");
        let turns = (how.blocks, order.len() * how.blocks);
        let order: Vec<String> = ABBA.iter().map(|side| format!("recheck-{side}")).collect();
        recheck = read_all(&sides, &order, turns, &mut plan, pattern, &mut log)?;
        outcome = judge(Some(&recheck), &plan);
    }
    let host = session.close();
    let revisions: BTreeMap<String, String> = sides
        .iter()
        .map(|(side, target)| (side.clone(), target.revision()))
        .collect();
    let mut log_reads = read_log(&reads, &revisions);
    log_reads.extend(read_log(&recheck, &revisions));
    let of_manifests = |of: fn(&crate::bundle::Manifest) -> Value| -> Vec<Value> {
        let manifests = SIDES.iter().filter_map(|side| sides.get(*side));
        manifests
            .map(|target| target.manifest.as_ref().map_or(Value::Null, of))
            .collect()
    };
    let record = json!({
        "run_id": id,
        "job_id": std::env::var("HYPERI_JOB_ID").ok(),
        "started_at": started.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "mode": "exploratory",
        "filter": how.filter,
        "blocks": how.blocks,
        "revisions": revisions,
        "runners": of_manifests(|manifest| json!(manifest.gungraun)),
        "overlays": of_manifests(|manifest| json!(manifest.overlay)),
        "processes": plan.processes,
        "below_floor": plan.below_floor,
        "failed": outcome.failed,
        "warnings": outcome.warnings,
        "proof": proof,
        "host_check": host["host_check"],
        "lock": host["lock"],
    });
    if let Proof::Inapplicable { note } = &proof {
        progress(note);
    }
    output::write_run(&dir, &record, log_reads, &log.entries, &outcome.rows)?;
    Ok(Report {
        dir,
        outcome,
        record,
    })
}

/// Measures the bundle at `bundle` and writes the run under `bundle/runs/`.
///
/// # Errors
///
/// The bundle is missing or fails its checks, or as [`measure`].
pub fn run_bundle(
    bundle: &Path,
    how: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, Error> {
    measure(open::open(bundle)?, bundle, how, progress, interrupt)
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

impl Prebuilt {
    /// The pair's two sides, an empty corpus made under `out` for a repo with no fixtures.
    ///
    /// # Errors
    ///
    /// No runner, an empty source name, a `bench:` block that doesn't parse, or a fixtures directory
    /// that can't be made.
    pub fn targets(&self, out: &Path) -> Result<Vec<Target>, Error> {
        let on_path = || {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join(RUNNER))
                .find(|path| path.is_file())
        };
        let runner = self
            .runner
            .clone()
            .or_else(on_path)
            .ok_or_else(|| format!("no {RUNNER}: pass --runner or put one on PATH"))?;
        let own = block::load(&self.repo)?;
        let fixtures = match (&self.fixtures, &own) {
            (Some(fixtures), _) => fixtures.clone(),
            (None, Some(own)) if !own.fixtures.is_empty() => self.repo.join(&own.fixtures),
            _ => out.join("corpus"),
        };
        fs::create_dir_all(&fixtures).map_err(at(&fixtures))?;
        let target = Name::try_from(self.source.clone())
            .map_err(|why| Error::Usage(format!("--bench {why}")))?;
        let block = Block {
            version: 1,
            profile: String::new(),
            fixtures: String::new(),
            control_arm: own.map_or_default(|own| own.control_arm),
            sources: vec![Source::Gungraun {
                name: None,
                package: target.clone(),
                target,
                features: Vec::new(),
                default_features: true,
            }],
        };
        let side = |(side, exe): (&str, &PathBuf)| Target {
            side: side.to_owned(),
            block: block.clone(),
            manifest: None,
            bins: BTreeMap::from([(self.source.clone(), exe.clone())]),
            proof: self.proof.clone(),
            runner: runner.clone(),
            fixtures: fixtures.clone(),
            root: self.repo.clone(),
            home: out.to_path_buf(),
        };
        let exes = [&self.exe, &self.against];
        Ok(SIDES.into_iter().zip(exes).map(side).collect())
    }
}
