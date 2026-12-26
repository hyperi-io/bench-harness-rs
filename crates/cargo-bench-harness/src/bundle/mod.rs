// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/mod.rs
// Purpose:   Two revisions' benches built the same way, into one portable, checksummed bundle
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Two revisions' benches built the same way, into one portable, checksummed bundle.
//!
//! Each revision is extracted in turn into one directory of the run's own, so both build at one path
//! and differ only in their source, and every build runs `--locked`. A side holds what a run needs
//! on a host with no checkout: executables, the gungraun-runner its lockfile resolves, the fixtures,
//! a manifest and MD5SUMS. Every manifest names the one [`Bundle`] its side is from, and [`open`]
//! reads back that bundle whole.
//!
//! Where the two lockfiles resolve different gungraun versions, the older side builds with an
//! overlay that moves only the gungraun crates to the newer version. A build floor rebuilds the
//! BEFORE revision twice more, in two other paths, and a recheck builds both revisions once more,
//! in turn in one fresh path.

pub mod open;
pub mod out;
pub mod sums;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::block::{self, Source};
use crate::cargo::{self, Bench, Cargo, GUNGRAUN, HARNESSES, LOCK, Version, tail};
use crate::error::{Error, at};
use crate::git::{Git, Snapshot};
use crate::group::{Interrupt, output_group};
use crate::runner::{self, BAKED};
use crate::work::{self, TARGET};
use sums::{copy, write_sums};

/// The two revisions compared.
pub const SIDES: [&str; 2] = ["before", "after"];
/// Rebuilds of the BEFORE revision in other paths, for the build floor.
pub const FLOOR_SIDES: [&str; 2] = ["floor-2", "floor-3"];
/// Both revisions rebuilt in one fresh path, to settle a row near its build floor.
pub const RECHECK_SIDES: [&str; 2] = ["recheck-before", "recheck-after"];
/// Where both revisions are extracted and built, in turn, inside the run's own directory.
pub const SRC: &str = "src";
/// The committed or generated lockfile before the overlay, kept for audit.
pub const ORIGINAL_LOCK: &str = "Cargo.original.lock";
/// Each side's record of what it built.
pub const MANIFEST: &str = "manifest.json";
/// The harness's bench that reads the instruction counter's floor.
pub const PROOF: &str = "proof";
/// The revision that names the working tree.
pub const WORKTREE: &str = "worktree";

/// The programs a build runs and where cargo keeps its state.
#[derive(Clone, Debug)]
pub struct Tools {
    /// `cargo`.
    pub cargo: PathBuf,
    /// `git`.
    pub git: PathBuf,
    /// `rustc`, for the build provenance.
    pub rustc: PathBuf,
    /// `$CARGO_HOME`, where each runner version installs.
    pub cargo_home: PathBuf,
    /// The directory `cargo install` runs from.
    pub home: PathBuf,
    /// The signal that stops a build.
    pub interrupt: Interrupt,
}

impl Tools {
    /// The programs on PATH, and `$CARGO_HOME` else `~/.cargo`, stopped by `interrupt`.
    #[must_use]
    pub fn from_env(interrupt: &Interrupt) -> Self {
        let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let cargo_home = std::env::var_os("CARGO_HOME")
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join(".cargo"), PathBuf::from);
        Self {
            cargo: "cargo".into(),
            git: "git".into(),
            rustc: "rustc".into(),
            cargo_home,
            home,
            interrupt: interrupt.clone(),
        }
    }

    /// `cargo` working in `dir`, building in `target` when given.
    #[must_use]
    pub fn cargo_in<'a>(&'a self, dir: &'a Path, target: Option<&'a Path>) -> Cargo<'a> {
        Cargo {
            program: &self.cargo,
            dir,
            target,
            interrupt: &self.interrupt,
        }
    }
}

/// Every side a bundle may hold, in build order.
pub fn all_sides() -> impl Iterator<Item = &'static str> {
    SIDES.into_iter().chain(FLOOR_SIDES).chain(RECHECK_SIDES)
}

/// What to build.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// The repository's top directory.
    pub repo: &'a Path,
    /// The root of the cargo project in it.
    pub project: &'a Path,
    /// The BEFORE revision.
    pub before: &'a str,
    /// The AFTER revision, or [`WORKTREE`].
    pub after: &'a str,
    /// The directory the command writes to, absolute, which a working-tree snapshot leaves out.
    pub out: &'a Path,
    /// Two more rebuilds of BEFORE, for the build floor.
    pub build_floor: bool,
    /// One more rebuild of each side, for a recheck. Needs `build_floor`.
    pub recheck: bool,
}

/// Where a revision's lockfile came from.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// The revision commits it.
    Committed,
    /// cargo generated it, because the revision commits none.
    Generated,
}

/// One side of the comparison as planned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
    /// `before`, `after`, a floor rebuild or a recheck rebuild.
    pub name: &'static str,
    /// The revision as given.
    pub rev: String,
    /// The full commit id it resolved to once, for every side built from it.
    pub commit: String,
    /// The working tree it was made from, when `rev` is [`WORKTREE`].
    pub snapshot: Option<Snapshot>,
    /// Where it's extracted and built, inside the run's own directory.
    pub src_dir: &'static str,
    /// The lockfile it builds from, before any overlay, `None` with no `Cargo.toml`.
    pub lock: Option<(String, Origin)>,
    /// The gungraun version that lockfile resolves.
    pub gungraun: Option<Version>,
    /// The gungraun version the overlay moves it to.
    pub overlay_to: Option<Version>,
}

/// The bundle a side belongs to, the same in every side's manifest.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Bundle {
    /// The one build that made it.
    pub id: String,
    /// Every side that build made.
    pub sides: Vec<String>,
}

/// What a side was built from, and by what.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Manifest {
    /// Its bundle.
    pub bundle: Bundle,
    /// The side.
    pub side: String,
    /// The repository's directory name, and below the top the project's path in it.
    pub repo: String,
    /// The revision as given.
    pub rev: String,
    /// The commit it resolved to.
    pub commit: String,
    /// The working tree it was made from.
    pub snapshot: Option<Snapshot>,
    /// Where its lockfile came from.
    pub lockfile: Option<Origin>,
    /// The gungraun and gungraun-runner version it runs.
    pub gungraun: Option<Version>,
    /// The gungraun versions an overlay moved between.
    pub overlay: Option<String>,
    /// The harness version its lockfile resolves.
    pub harness: Option<Version>,
    /// Why the harness's proof bench didn't build.
    pub proof_error: Option<String>,
    /// `rustc -vV`.
    pub rustc: String,
    /// `RUSTFLAGS`.
    pub rustflags: String,
    /// The cargo profile.
    pub profile: String,
    /// What each gungraun source [resolves](Cargo::features).
    pub features: BTreeMap<String, BTreeSet<String>>,
}

/// The last part of `path`, empty for none.
#[must_use]
pub fn name_of(path: &Path) -> String {
    path.file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned())
}

/// What a [`Manifest`] records as its project: two of one folder name in a repo stay apart.
fn identity(repo: &Path, project: &Path) -> String {
    let named = repo
        .parent()
        .and_then(|above| project.strip_prefix(above).ok());
    named.unwrap_or(project).display().to_string()
}

/// [`Git::extract`], where the project must be the root of its own workspace, as it is where the run
/// was asked for: a member builds with the workspace's profile and lockfile.
///
/// # Errors
///
/// As [`Git::extract`], or the project was a member of a workspace above its folder at `commit`.
pub fn checkout(tools: &Tools, git: &Git<'_>, commit: &str, dest: &Path) -> Result<PathBuf, Error> {
    let project = git.extract(commit, dest)?;
    let real = fs::canonicalize(&project).map_err(at(&project))?;
    match tools.cargo_in(&project, None).root(dest)? {
        Some(root) if root != real => Err(Error::Failed(format!(
            "at {commit} the project was a member of a workspace above its folder"
        ))),
        _ => Ok(project),
    }
}

/// The lockfile cargo generates for the revision at `commit`, which commits none, from its tree in
/// a new directory `tree`.
fn generate_lock(tools: &Tools, git: &Git<'_>, commit: &str, tree: &Path) -> Result<String, Error> {
    let generate = || -> Result<String, Error> {
        let project = checkout(tools, git, commit, tree)?;
        tools.cargo_in(&project, None).run(&["generate-lockfile"])?;
        fs::read_to_string(project.join(LOCK)).map_err(at(&project))
    };
    generate().map_err(|why| why.context(&format!("{commit} commits no {LOCK}")))
}

/// The sides to build, the overlay on the older gungraun side, planned in the run's own directory
/// `work`.
///
/// Each revision resolves to a commit once, the working tree through a snapshot, and one that
/// commits no lockfile gets one generated here, so every side built from it resolves the same
/// versions.
///
/// # Errors
///
/// A revision names no commit, the working tree can't be snapshotted, or a lockfile doesn't parse,
/// is ambiguous or can't be generated.
pub fn plan(tools: &Tools, request: &Request<'_>, work: &Path) -> Result<Vec<Side>, Error> {
    let repo = request.repo;
    let git = Git::new(&tools.git, repo, request.project);
    let mut sides: Vec<Side> = Vec::new();
    for (name, rev) in SIDES.into_iter().zip([request.before, request.after]) {
        let (commit, snapshot) = if rev == WORKTREE {
            let snapshot = git.snapshot(&work.join("index"), Some(request.out))?;
            (snapshot.commit.clone(), Some(snapshot))
        } else {
            let commit = git.commit(rev).ok_or_else(|| {
                Error::NotFound(format!("{rev} is not a commit in {}", repo.display()))
            })?;
            (commit, None)
        };
        let lock = if let Some(same) = sides.iter().find(|side| side.commit == commit) {
            same.lock.clone()
        } else if let Some(text) = git.show(&commit, LOCK) {
            Some((text, Origin::Committed))
        } else if git.show(&commit, "Cargo.toml").is_some() {
            let tree = work.join(format!("lock-{name}"));
            Some((
                generate_lock(tools, &git, &commit, &tree)?,
                Origin::Generated,
            ))
        } else {
            None
        };
        let gungraun = match &lock {
            Some((text, _)) => cargo::resolved(text, &[GUNGRAUN])?.map(|found| found.version),
            None => None,
        };
        sides.push(Side {
            name,
            rev: rev.to_owned(),
            commit,
            snapshot,
            src_dir: SRC,
            lock,
            gungraun,
            overlay_to: None,
        });
    }
    let moved = cargo::overlay_target(sides[0].gungraun.as_ref(), sides[1].gungraun.as_ref());
    if let Some((older, version)) = moved {
        for side in sides.iter_mut().filter(|side| side.name == older) {
            side.overlay_to = Some(version.clone());
        }
    }
    let [before, after] = [sides[0].clone(), sides[1].clone()];
    let rebuilt = |of: &Side, name, src_dir| Side {
        name,
        src_dir,
        ..of.clone()
    };
    if request.build_floor {
        sides.push(rebuilt(&before, FLOOR_SIDES[0], "src-floor-2"));
        sides.push(rebuilt(&before, FLOOR_SIDES[1], "src-floor-3"));
    }
    if request.recheck {
        sides.push(rebuilt(&before, RECHECK_SIDES[0], "src-recheck"));
        sides.push(rebuilt(&after, RECHECK_SIDES[1], "src-recheck"));
    }
    Ok(sides)
}

/// Runs a command source's build in `tree` with `BENCH_OUT` set to `dest`.
fn build_command(tools: &Tools, tree: &Path, build: &[String], dest: &Path) -> Result<(), Error> {
    fs::create_dir_all(dest).map_err(at(dest))?;
    let (program, args) = build
        .split_first()
        .ok_or_else(|| "its build has no command".to_owned())?;
    let mut command = Command::new(program);
    command.args(args).current_dir(tree).env("BENCH_OUT", dest);
    for baked in BAKED {
        command.env_remove(baked);
    }
    let out = output_group(&mut command, &tools.interrupt)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Failed(format!(
            "build failed\n{}",
            tail(&stderr, 2000)
        )));
    }
    if fs::read_dir(dest).map_err(at(dest))?.next().is_none() {
        return Err(Error::Failed("build put nothing in BENCH_OUT".to_owned()));
    }
    Ok(())
}

/// Builds every bench source of one side of `bundle` into a new directory, `into/<side>`, from its
/// tree in the scratch directory `work`.
fn build_side(
    tools: &Tools,
    request: &Request<'_>,
    (bundle, side): (&Bundle, &Side),
    (work, into): (&Path, &Path),
    progress: &dyn Fn(&str),
) -> Result<(), Error> {
    let (tree, target, out) = (work.join(side.src_dir), work.join(TARGET), work.join("out"));
    for old in [&tree, &out].into_iter().filter(|old| old.exists()) {
        fs::remove_dir_all(old).map_err(at(old))?;
    }
    let git = Git::new(&tools.git, request.repo, request.project);
    let project = checkout(tools, &git, &side.commit, &tree)?;
    let cargo = tools.cargo_in(&project, Some(&target));
    let (root, block) = block::load(&[&project, &tree])?
        .ok_or_else(|| "the revision has no bench: block".to_owned())
        .map_err(|why| Error::from(why).context(&side.rev))?;
    let dest = into.join(side.name);
    fs::create_dir_all(&dest).map_err(at(&dest))?;
    for config in block::CONFIGS {
        let from = root.join(config);
        if from.is_file() {
            fs::copy(&from, dest.join(config)).map_err(at(&from))?;
        }
    }
    let mut manifest = Manifest {
        bundle: bundle.clone(),
        side: side.name.to_owned(),
        repo: identity(request.repo, request.project),
        rev: side.rev.clone(),
        commit: side.commit.clone(),
        snapshot: side.snapshot.clone(),
        gungraun: side.overlay_to.clone().or_else(|| side.gungraun.clone()),
        profile: block.profile.clone(),
        rustflags: std::env::var("RUSTFLAGS").unwrap_or_default(),
        ..Manifest::default()
    };
    if let Some((text, origin)) = &side.lock {
        let lock = project.join(LOCK);
        fs::write(&lock, text).map_err(at(&lock))?;
        fs::write(dest.join(ORIGINAL_LOCK), text).map_err(at(&dest))?;
        if let (Some(from), Some(to)) = (&side.gungraun, &side.overlay_to) {
            apply_overlay(cargo, text, to)?;
            let overlay = format!("gungraun {from} -> {to}");
            progress(&format!("{} builds with the overlay {overlay}", side.name));
            manifest.overlay = Some(overlay);
        }
        // What every build below locks to.
        fs::copy(&lock, dest.join(LOCK)).map_err(at(&lock))?;
        manifest.lockfile = Some(*origin);
        if side.name == SIDES[1] {
            manifest.harness = cargo::resolved(text, &HARNESSES)?.map(|found| found.version);
        }
    }
    let mut gungraun = false;
    for source in &block.sources {
        progress(&format!("building {} {}", side.name, source.name()));
        match source {
            Source::Gungraun {
                package,
                target,
                features,
                default_features,
                ..
            } => {
                gungraun = true;
                let mut flags = Vec::new();
                for feature in features {
                    flags.extend(["--features".to_owned(), feature.to_string()]);
                }
                if !default_features {
                    flags.push("--no-default-features".to_owned());
                }
                let bench = Bench {
                    package,
                    target,
                    profile: &block.profile,
                    features: &flags,
                };
                let exe = dest.join("bin").join(source.name());
                let built = cargo.bench_build(bench);
                built.and_then(|built| copy(&built, &exe)).and_then(|()| {
                    let features = cargo.features(bench)?;
                    manifest.features.insert(source.name().to_owned(), features);
                    Ok(())
                })
            }
            Source::Command { name, build, .. } => {
                let out = out.join(&**name);
                build_command(tools, root, build, &out)
                    .and_then(|()| copy(&out, &dest.join("cmd").join(&**name)))
            }
        }
        .map_err(|why| why.context(source.name()))?;
    }
    if manifest.harness.is_some() {
        // A proof that doesn't build leaves the run unconfirmed, and never fails the bundle.
        let lock = side.lock.as_ref().map_or("", |(text, _)| text);
        manifest.proof_error = build_proof(cargo, lock, &block.profile, &dest)
            .err()
            .map(|why| format!("the proof didn't build: {why}"));
        gungraun |= manifest.proof_error.is_none();
    }
    tools.interrupt.check()?;
    if gungraun {
        let version = manifest
            .gungraun
            .as_ref()
            .ok_or_else(|| format!("{}: its {LOCK} resolves no {GUNGRAUN}", side.rev))?;
        runner::install(tools, version, &target, &dest.join("runner"))?;
    }
    let fixtures = root.join(&block.fixtures);
    if !block.fixtures.is_empty() && fixtures.is_dir() {
        copy(&fixtures, &dest.join("fixtures"))?;
    }
    manifest.rustc = Command::new(&tools.rustc)
        .arg("-vV")
        .current_dir(&project)
        .output()
        .map_or_default(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    let text =
        serde_json::to_string_pretty(&manifest).map_err(|why| Error::Failed(why.to_string()))?;
    fs::write(dest.join(MANIFEST), text + "\n").map_err(at(&dest))?;
    write_sums(&dest).map_err(at(&dest))
}

/// Builds the harness's proof bench into `dest/proof/`.
fn build_proof(cargo: Cargo<'_>, lock: &str, profile: &str, dest: &Path) -> Result<(), Error> {
    let harness = cargo::resolved(lock, &HARNESSES)?.ok_or_else(|| "no harness".to_owned())?;
    let bench = Bench {
        package: &harness.name,
        target: PROOF,
        profile,
        features: &[],
    };
    copy(&cargo.bench_build(bench)?, &dest.join(PROOF).join(PROOF))
}

/// Moves the gungraun crates of the tree `cargo` works in to `version`.
///
/// # Errors
///
/// Cargo can't move them, or moving them moves anything else, which makes the pair incomparable.
fn apply_overlay(cargo: Cargo<'_>, original: &str, version: &Version) -> Result<(), Error> {
    let lock = cargo.dir.join(LOCK);
    let to = version.to_string();
    for name in [GUNGRAUN, "gungraun-runner"] {
        let text = fs::read_to_string(&lock).map_err(at(&lock))?;
        if cargo::resolved(&text, &[name])?.is_some_and(|found| found.version != *version) {
            cargo
                .run(&["update", "-p", name, "--precise", &to])
                .map_err(|why| why.context("incomparable"))?;
        }
    }
    let overlaid = fs::read_to_string(&lock).map_err(at(&lock))?;
    let moved = cargo::moved_outside_family(original, &overlaid)?;
    if moved.is_empty() {
        Ok(())
    } else {
        Err(Error::Failed(format!(
            "incomparable: moving gungraun to {version} moves {}",
            moved.join(", ")
        )))
    }
}

/// Builds both revisions, and the floor and recheck rebuilds asked for, into a new directory
/// `into`, their trees and cargo's output in a scratch directory made here and removed. Returns the
/// sides.
///
/// # Errors
///
/// A recheck without a build floor, any [`plan`] failure, or a side whose tree has no `bench:`
/// block or whose build fails.
pub fn build_into(
    tools: &Tools,
    request: &Request<'_>,
    into: &Path,
    progress: &dyn Fn(&str),
) -> Result<Vec<Side>, Error> {
    if request.recheck && !request.build_floor {
        return Err(Error::Usage(
            "--recheck needs --build-floor, its label reads that floor".to_owned(),
        ));
    }
    let scratch = work::fresh()?;
    let work = scratch.path();
    let sides = plan(tools, request, work)?;
    let bundle = Bundle {
        id: format!("{}-{}", jiff::Timestamp::now(), name_of(work)),
        sides: sides.iter().map(|side| side.name.to_owned()).collect(),
    };
    for side in &sides {
        build_side(tools, request, (&bundle, side), (work, into), progress)?;
    }
    Ok(sides)
}

/// [`build_into`] a directory staged beside `request.out`, then swapped into its place.
///
/// # Errors
///
/// As [`build_into`] or [`out::swap`], with `request.out` as it was.
pub fn build(
    tools: &Tools,
    request: &Request<'_>,
    progress: &dyn Fn(&str),
) -> Result<Vec<Side>, Error> {
    let stage = work::beside(request.out)?;
    let whole = stage.path().join("bundle");
    let sides = build_into(tools, request, &whole, progress)?;
    out::swap(&whole, request.out)?;
    progress(&format!(
        "{} side(s) built into {}",
        sides.len(),
        request.out.display()
    ));
    Ok(sides)
}

/// The manifest of the side at `dir`, `None` when it has none that parses.
fn manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_slice(&fs::read(dir.join(MANIFEST)).ok()?).ok()
}

/// Whether `out` holds a bundle of another project or other revisions than `request`'s.
#[must_use]
pub fn holds_another(out: &Path, request: &Request<'_>) -> bool {
    let revs = [request.before, request.after];
    let project = identity(request.repo, request.project);
    SIDES.iter().zip(revs).any(|(side, rev)| {
        manifest(&out.join(side)).is_some_and(|found| found.repo != project || found.rev != rev)
    })
}
