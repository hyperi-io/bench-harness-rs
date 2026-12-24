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
//! writes a new directory of its own, `runs/<run_id>/`, in `--out` or the bundle.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::block::{self, Block, FileName, Source};
use crate::bundle::open::{self, Target, place};
use crate::bundle::{FLOOR_SIDES, Manifest, RECHECK_SIDES, SIDES, name_of};
use crate::error::Error;
use crate::group::Interrupt;
use crate::host::{Plan, Session};
use crate::record::Name;
use crate::run::compare::{self, Context, Outcome, Row};
use crate::run::output::{self, run_dir};
use crate::run::proof::{Proof, proof};
use crate::run::{ColdPlan, Invocations, Reads, is_control, read_all, read_log, select};
use crate::runner::RUNNER;
use crate::verdict::ABBA;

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

/// What each source's two builds differ in besides their source, and a line for each with what one
/// side has and the other lacks. A prebuilt pair has no manifest to read them from.
fn build_differences(
    sides: &BTreeMap<String, Target>,
) -> (BTreeMap<String, Vec<&'static str>>, Vec<String>) {
    let (mut shared, mut builds, mut lines) = (Vec::new(), BTreeMap::new(), Vec::new());
    let [Some(before), Some(after)] = SIDES.map(|side| sides.get(side)?.manifest.as_ref()) else {
        return (builds, lines);
    };
    // Each side's lines the other side lacks.
    let mut differ = |name: &str, [old, new]: [BTreeSet<&str>; 2]| {
        let only = |one: &BTreeSet<&str>, other| {
            let only: Vec<&str> = one.difference(other).copied().collect();
            only.join("; ")
        };
        if old != new {
            let (old, new) = (only(&old, &new), only(&new, &old));
            lines.push(format!("{name}: before {old:?}, after {new:?}"));
        }
        old != new
    };
    let version = |side: &Manifest| side.gungraun.as_ref().map_or_default(ToString::to_string);
    let facts: [(&str, fn(&Manifest) -> String); 4] = [
        ("rustc", |side| side.rustc.clone()),
        ("RUSTFLAGS", |side| side.rustflags.clone()),
        ("profile", |side| side.profile.clone()),
        ("gungraun", version),
    ];
    for (name, fact) in facts {
        let texts = [before, after].map(fact);
        if differ(name, texts.each_ref().map(|text| text.lines().collect())) {
            shared.push(name);
        }
    }
    for source in &sides[SIDES[1]].block.sources {
        let (name, mut facts) = (source.name(), shared.clone());
        let resolved = [before, after].map(|side| {
            let found = side.features.get(name).into_iter().flatten();
            found.map(String::as_str).collect()
        });
        if differ(&format!("{name} features"), resolved) {
            facts.push("features");
        }
        builds.insert(name.to_owned(), facts);
    }
    (builds, lines)
}

/// Measures `targets` under the host lock and writes the run under `out/runs/`, telling `progress`
/// of each wait.
///
/// # Errors
///
/// The host lock is held, a run fails, the sides have no shown arm in common, a block's
/// `control_arm` names no arm and no inventory has a control, or a signal arrives.
pub fn measure(
    targets: Vec<Target>,
    out: &Path,
    how: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, Error> {
    let session = Session::open(how.lock_wait, &how.plan, interrupt, progress)?;
    let started = jiff::Timestamp::now();
    let dir = run_dir(out, started)?;
    let sides: BTreeMap<String, Target> = targets
        .into_iter()
        .map(|target| (target.side.clone(), target))
        .collect();
    let after = sides
        .get(SIDES[1])
        .cloned()
        .ok_or_else(|| "no after side to measure".to_owned())?;
    let floors: Vec<String> = FLOOR_SIDES
        .iter()
        .filter(|side| sides.contains_key(**side))
        .map(|side| (*side).to_owned())
        .collect();
    let mut order: Vec<String> = ABBA.map(|side| SIDES[side].to_owned()).to_vec();
    order.extend(floors.iter().cloned());
    let mut plan = ColdPlan::default();
    let mut log = Invocations::new(dir.join("invocations"), interrupt);
    let pattern = how.filter.as_deref();
    progress(&format!("measuring {} ABBA blocks", how.blocks));
    let turns = (how.blocks, 0);
    let reads = read_all(&sides, &order, turns, &mut plan, pattern, &mut log)?;
    let proof = proof(&after, &mut log)?;
    let arms = compare::arms(&reads);
    let control_arms = SIDES.map(|side| sides[side].block.control_arm.clone());
    let unlisted = |id: &&String| !id.is_empty() && !arms.contains_key(*id);
    let unlisted = control_arms
        .iter()
        .find(unlisted)
        .map(|id| format!("the bench: block's control_arm {id:?} names no arm of either side"));
    // The inventory's own controls check for drift without it, and nothing does where it has none.
    if let Some(why) = &unlisted
        && !arms.iter().any(|(id, arm)| is_control(id, arm, ""))
    {
        return Err(Error::Failed(why.clone()));
    }
    let selection = select(&arms, pattern, &control_arms[1]);
    let mut shown = selection.shown.iter();
    if !shown.any(|id| compare::in_common(&reads, id)) {
        return Err(Error::Failed(pattern.map_or_else(
            || "the two sides list no arm in common".to_owned(),
            |pattern| format!("--filter {pattern:?} matches no arm both sides list"),
        )));
    }
    let (builds, differences) = build_differences(&sides);
    let ctx = Context {
        floors,
        blocks: how.blocks,
        control_arms,
        builds,
    };
    let judge = |recheck: Option<&Reads>, plan: &ColdPlan| {
        compare::compare(&reads, recheck, &ctx, &selection, (plan, &proof))
    };
    let mut outcome = judge(None, &plan);
    let near = outcome.rows.iter().any(Row::needs_recheck);
    let mut recheck = Reads::new();
    if near && RECHECK_SIDES.iter().all(|side| sides.contains_key(*side)) {
        progress("a row is near its build floor: reading the recheck rebuilds");
        let turns = (how.blocks, order.len() * how.blocks);
        let order: Vec<String> = ABBA.map(|side| RECHECK_SIDES[side].to_owned()).to_vec();
        recheck = read_all(&sides, &order, turns, &mut plan, pattern, &mut log)?;
        outcome = judge(Some(&recheck), &plan);
    }
    outcome
        .warnings
        .extend(unlisted.into_iter().chain(differences));
    let host = session.close();
    let revisions: BTreeMap<String, String> = sides
        .iter()
        .map(|(side, target)| (side.clone(), target.revision.clone()))
        .collect();
    let mut log_reads = read_log(&reads, &revisions);
    log_reads.extend(read_log(&recheck, &revisions));
    let of_manifests = |of: fn(&Manifest) -> Value| -> Vec<Value> {
        let manifests = SIDES.iter().filter_map(|side| sides.get(*side));
        manifests
            .map(|target| target.manifest.as_ref().map_or(Value::Null, of))
            .collect()
    };
    let record = json!({
        "run_id": name_of(&dir),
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
        "failed": outcome.failed(),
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

/// Measures the bundle at `bundle`, in the run's own directory `work`, and writes the run under
/// `out/runs/`.
///
/// # Errors
///
/// The bundle is missing or fails its checks, or as [`measure`].
pub fn run_bundle(
    (bundle, work, out): (&Path, &Path, &Path),
    how: &Measure,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<Report, Error> {
    measure(open::open(bundle, work)?, out, how, progress, interrupt)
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
    /// The fixtures, else the `bench:` block's.
    pub fixtures: Option<PathBuf>,
    /// The harness's proof bench, else the run is unconfirmed.
    pub proof: Option<PathBuf>,
    /// The bench target's name, the source its rows come from.
    pub source: FileName,
    /// The repo the pair was built from.
    pub repo: PathBuf,
    /// The root of the cargo project in it, whose `bench:` block it reads.
    pub project: PathBuf,
}

impl Prebuilt {
    /// The pair's two sides, for a run in its own directory `work`.
    ///
    /// # Errors
    ///
    /// No runner, a `bench:` block that doesn't parse, or a file that can't be copied.
    pub fn targets(&self, work: &Path) -> Result<Vec<Target>, Error> {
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
        let own = block::load(&[&self.project, &self.repo])?;
        let fixtures = self.fixtures.clone().or_else(|| {
            own.as_ref()
                .filter(|(_, own)| !own.fixtures.is_empty())
                .map(|(root, own)| root.join(&own.fixtures))
        });
        let block = Block {
            version: 1,
            profile: String::new(),
            fixtures: String::new(),
            control_arm: own.map_or_default(|(_, own)| own.control_arm),
            sources: vec![Source::Gungraun {
                name: None,
                package: Name::try_from(self.source.to_string()).map_err(str::to_owned)?,
                target: self.source.clone(),
                features: Vec::new(),
                default_features: true,
            }],
        };
        let bin = format!("bin/{}", &*self.source);
        SIDES
            .into_iter()
            .zip([&self.exe, &self.against])
            .map(|(side, exe)| {
                // As a bundle side has them.
                let mut files = vec![(&**exe, &*bin), (&runner, "runner/gungraun-runner")];
                files.extend(self.proof.as_deref().map(|proof| (proof, "proof/proof")));
                files.extend(fixtures.as_deref().map(|dir| (dir, "fixtures")));
                Ok(Target {
                    side: side.to_owned(),
                    block: block.clone(),
                    manifest: None,
                    revision: exe.display().to_string(),
                    root: place(work, side, &files)?,
                })
            })
            .collect()
    }
}
