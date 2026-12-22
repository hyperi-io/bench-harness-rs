// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/mod.rs
// Purpose:   Two revisions' benches built the same way, into one portable, checksummed bundle
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Two revisions' benches built the same way, into one portable, checksummed bundle.
//!
//! Each revision is extracted in turn into one directory, `.bench-src` under the repo, so both
//! build at one path and differ only in their source, and every build runs `--locked`. A side holds
//! what a run needs on a host with no checkout: executables, the gungraun-runner its lockfile
//! resolves, the fixtures, a manifest and MD5SUMS, and [`open`] reads it back.
//!
//! Where the two lockfiles resolve different gungraun versions, the older side builds with an
//! overlay that moves only the gungraun crates to the newer version. A build floor rebuilds the
//! BEFORE revision twice more, in two other paths, and a recheck builds both revisions once more,
//! in turn in one fresh path.

pub mod open;
pub mod sums;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::block::{self, Source};
use crate::cargo::{self, Bench, Cargo, GUNGRAUN, HARNESSES, LOCK, Version, tail};
use crate::error::{Error, at};
use crate::git::{Git, Snapshot};
use crate::group::{Interrupt, output_group};
use crate::runner::{BAKED, Install};
use sums::{copy_tree, write_sums};

/// The two revisions compared.
pub const SIDES: [&str; 2] = ["before", "after"];
/// Rebuilds of the BEFORE revision in other paths, for the build floor.
pub const FLOOR_SIDES: [&str; 2] = ["floor-2", "floor-3"];
/// Both revisions rebuilt in one fresh path, to settle a row near its build floor.
pub const RECHECK_SIDES: [&str; 2] = ["recheck-before", "recheck-after"];
/// Where each revision is extracted and built, under the repo.
pub const SRC_DIR: &str = ".bench-src";
/// Every directory a build extracts into, removed when it ends.
const SRC_DIRS: [&str; 5] = [
    SRC_DIR,
    ".bench-src-lock",
    ".bench-src-floor-2",
    ".bench-src-floor-3",
    ".bench-src-recheck",
];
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

    /// `cargo` working in `dir`.
    #[must_use]
    pub fn cargo_in<'a>(&'a self, dir: &'a Path) -> Cargo<'a> {
        Cargo::new(&self.cargo, dir, &self.interrupt)
    }
}

/// What to build.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// The repository's top directory.
    pub repo: &'a Path,
    /// The BEFORE revision.
    pub before: &'a str,
    /// The AFTER revision, or [`WORKTREE`].
    pub after: &'a str,
    /// The bundle directory, absolute.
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
    /// Where it's extracted and built, under the repo.
    pub src_dir: &'static str,
    /// The lockfile it builds from, before any overlay, `None` with no `Cargo.toml`.
    pub lock: Option<(String, Origin)>,
    /// The gungraun version that lockfile resolves.
    pub gungraun: Option<Version>,
    /// The gungraun version the overlay moves it to.
    pub overlay_to: Option<Version>,
}

/// What a side was built from, and by what.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Manifest {
    /// The side.
    pub side: String,
    /// The repo's directory name.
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
}

/// The last part of `path`, empty for none.
#[must_use]
pub fn name_of(path: &Path) -> String {
    path.file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned())
}

/// Replaces `dest` with the tree at `commit`.
pub(crate) fn extract(git: &Git<'_>, commit: &str, dest: &Path) -> Result<(), Error> {
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(at(dest))?;
    }
    Ok(git.extract(commit, dest)?)
}

/// The lockfile cargo generates for the revision at `commit`, which commits none.
fn generate_lock(tools: &Tools, repo: &Path, commit: &str) -> Result<String, Error> {
    let tree = repo.join(SRC_DIRS[1]);
    let generated = extract(&Git::new(&tools.git, repo), commit, &tree).and_then(|()| {
        tools.cargo_in(&tree).run(&["generate-lockfile"])?;
        fs::read_to_string(tree.join(LOCK)).map_err(at(&tree))
    });
    fs::remove_dir_all(&tree).ok();
    generated.map_err(|why| why.context(&format!("{commit} commits no {LOCK}")))
}

/// The pathspecs a working-tree snapshot leaves out: the build's own directories, and the bundle
/// when it sits in the repo and git doesn't ignore it already. `git add` refuses a pathspec that
/// names an ignored path, an exclude included.
pub(crate) fn snapshot_excludes(git: &Git<'_>, repo: &Path, out: &Path) -> Vec<String> {
    let mut excludes = vec![
        ":(exclude,glob).bench-src*".to_owned(),
        ":(exclude,glob).bench-src*/**".to_owned(),
    ];
    if let Ok(inside) = out.strip_prefix(repo)
        && !inside.as_os_str().is_empty()
        && !git.ignored(&inside.to_string_lossy())
    {
        excludes.push(format!(":(exclude,literal){}", inside.display()));
    }
    excludes
}

/// The sides to build, the overlay on the older gungraun side.
///
/// Each revision resolves to a commit once, the working tree through a snapshot, and one that
/// commits no lockfile gets one generated here, so every side built from it resolves the same
/// versions.
///
/// # Errors
///
/// A revision names no commit, the working tree can't be snapshotted, or a lockfile doesn't parse,
/// is ambiguous or can't be generated.
pub fn plan(tools: &Tools, request: &Request<'_>) -> Result<Vec<Side>, Error> {
    let repo = request.repo;
    let git = Git::new(&tools.git, repo);
    let mut sides: Vec<Side> = Vec::new();
    for (name, rev) in SIDES.into_iter().zip([request.before, request.after]) {
        let (commit, snapshot) = if rev == WORKTREE {
            let snapshot = git.snapshot(&snapshot_excludes(&git, repo, request.out))?;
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
            Some((generate_lock(tools, repo, &commit)?, Origin::Generated))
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
            src_dir: SRC_DIR,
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
        sides.push(rebuilt(&before, FLOOR_SIDES[0], SRC_DIRS[2]));
        sides.push(rebuilt(&before, FLOOR_SIDES[1], SRC_DIRS[3]));
    }
    if request.recheck {
        sides.push(rebuilt(&before, RECHECK_SIDES[0], SRC_DIRS[4]));
        sides.push(rebuilt(&after, RECHECK_SIDES[1], SRC_DIRS[4]));
    }
    Ok(sides)
}

/// Builds a bench in `tree` and copies its executable to `exe`.
fn build_bench(tools: &Tools, tree: &Path, bench: Bench<'_>, exe: &Path) -> Result<(), Error> {
    let built = tools.cargo_in(tree).bench_build(bench)?;
    if let Some(dir) = exe.parent() {
        fs::create_dir_all(dir).map_err(at(dir))?;
    }
    fs::copy(&built, exe).map_err(at(&built))?;
    Ok(())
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

/// Builds every bench source of one side into `out/<side>`.
fn build_side(
    tools: &Tools,
    repo: &Path,
    side: &Side,
    out: &Path,
    progress: &dyn Fn(&str),
) -> Result<(), Error> {
    let tree = repo.join(side.src_dir);
    extract(&Git::new(&tools.git, repo), &side.commit, &tree)?;
    let block = block::load(&tree)?
        .ok_or_else(|| "the revision has no bench: block".to_owned())
        .map_err(|why| Error::from(why).context(&side.rev))?;
    let dest = out.join(side.name);
    if dest.exists() {
        fs::remove_dir_all(&dest).map_err(at(&dest))?;
    }
    fs::create_dir_all(&dest).map_err(at(&dest))?;
    for config in block::CONFIGS {
        let from = tree.join(config);
        if from.is_file() {
            fs::copy(&from, dest.join(config)).map_err(at(&from))?;
        }
    }
    let mut manifest = Manifest {
        side: side.name.to_owned(),
        repo: name_of(repo),
        rev: side.rev.clone(),
        commit: side.commit.clone(),
        snapshot: side.snapshot.clone(),
        gungraun: side.overlay_to.clone().or_else(|| side.gungraun.clone()),
        profile: block.profile.clone(),
        rustflags: std::env::var("RUSTFLAGS").unwrap_or_default(),
        ..Manifest::default()
    };
    if let Some((text, origin)) = &side.lock {
        let lock = tree.join(LOCK);
        fs::write(&lock, text).map_err(at(&lock))?;
        fs::write(dest.join(ORIGINAL_LOCK), text).map_err(at(&dest))?;
        if let (Some(from), Some(to)) = (&side.gungraun, &side.overlay_to) {
            apply_overlay(tools, &tree, text, to)?;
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
                build_bench(tools, &tree, bench, &dest.join("bin").join(source.name()))
            }
            Source::Command { name, build, .. } => {
                build_command(tools, &tree, build, &dest.join("cmd").join(&**name))
            }
        }
        .map_err(|why| why.context(source.name()))?;
    }
    if manifest.harness.is_some() {
        // A proof that doesn't build leaves the run unconfirmed, and never fails the bundle.
        let lock = side.lock.as_ref().map_or("", |(text, _)| text);
        manifest.proof_error = build_proof(tools, &tree, lock, &block.profile, &dest)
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
        let install = Install {
            cargo: &tools.cargo,
            cargo_home: &tools.cargo_home,
            home: &tools.home,
            interrupt: &tools.interrupt,
        };
        install.runner(version, &dest.join("runner"))?;
    }
    let fixtures = tree.join(&block.fixtures);
    if !block.fixtures.is_empty() && fixtures.is_dir() {
        copy_tree(&fixtures, &dest.join("fixtures")).map_err(at(&fixtures))?;
    }
    manifest.rustc = Command::new(&tools.rustc)
        .arg("-vV")
        .current_dir(&tree)
        .output()
        .map_or_default(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    let text =
        serde_json::to_string_pretty(&manifest).map_err(|why| Error::Failed(why.to_string()))?;
    fs::write(dest.join(MANIFEST), text + "\n").map_err(at(&dest))?;
    write_sums(&dest).map_err(at(&dest))
}

/// Builds the harness's proof bench into `dest/proof/`.
fn build_proof(
    tools: &Tools,
    tree: &Path,
    lock: &str,
    profile: &str,
    dest: &Path,
) -> Result<(), Error> {
    let harness = cargo::resolved(lock, &HARNESSES)?.ok_or_else(|| "no harness".to_owned())?;
    let bench = Bench {
        package: &harness.name,
        target: PROOF,
        profile,
        features: &[],
    };
    build_bench(tools, tree, bench, &dest.join(PROOF).join(PROOF))
}

/// Moves `tree`'s gungraun crates to `version`.
///
/// # Errors
///
/// Cargo can't move them, or moving them moves anything else, which makes the pair incomparable.
fn apply_overlay(
    tools: &Tools,
    tree: &Path,
    original: &str,
    version: &Version,
) -> Result<(), Error> {
    let lock = tree.join(LOCK);
    let to = version.to_string();
    for name in [GUNGRAUN, "gungraun-runner"] {
        let text = fs::read_to_string(&lock).map_err(at(&lock))?;
        if cargo::resolved(&text, &[name])?.is_some_and(|found| found.version != *version) {
            tools
                .cargo_in(tree)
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

/// Removes every directory a build extracts into under `repo`.
fn clean(repo: &Path) {
    for dir in SRC_DIRS {
        fs::remove_dir_all(repo.join(dir)).ok();
    }
}

/// Builds both revisions, and the floor and recheck rebuilds asked for, into `request.out`.
///
/// Returns the sides built. The extract directories go once it ends, and rebuilds an earlier
/// build left that this one didn't make are removed.
///
/// # Errors
///
/// A recheck without a build floor, any [`plan`] failure, or a side whose tree has no `bench:`
/// block or whose build fails.
pub fn build(
    tools: &Tools,
    request: &Request<'_>,
    progress: &dyn Fn(&str),
) -> Result<Vec<Side>, Error> {
    if request.recheck && !request.build_floor {
        return Err(Error::Usage(
            "--recheck needs --build-floor, its label reads that floor".to_owned(),
        ));
    }
    let built = plan(tools, request).and_then(|sides| {
        for side in &sides {
            build_side(tools, request.repo, side, request.out, progress).inspect_err(|_| {
                // The manifest is written last, so a side with one is an earlier build's.
                let dest = request.out.join(side.name);
                if !dest.join(MANIFEST).is_file() {
                    fs::remove_dir_all(dest).ok();
                }
            })?;
        }
        Ok(sides)
    });
    clean(request.repo);
    let sides = built?;
    for name in FLOOR_SIDES.into_iter().chain(RECHECK_SIDES) {
        if !sides.iter().any(|side| side.name == name) {
            fs::remove_dir_all(request.out.join(name)).ok();
        }
    }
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

/// Whether `out` holds files and neither side of a bundle.
#[must_use]
pub fn foreign(out: &Path) -> bool {
    fs::read_dir(out).is_ok_and(|mut entries| entries.next().is_some())
        && SIDES.iter().all(|side| manifest(&out.join(side)).is_none())
}

/// Why `out` can't take this build without `--force`: it's a file, or holds something other than
/// a bundle of the same repo and revisions.
///
/// `None` when it's absent, empty, that bundle, or the side of it a failed build left.
#[must_use]
pub fn holds_another(out: &Path, request: &Request<'_>) -> Option<String> {
    let another = |(side, rev): (&&str, &str)| {
        manifest(&out.join(side))
            .is_some_and(|found| found.repo != name_of(request.repo) || found.rev != rev)
    };
    let revs = [request.before, request.after];
    let held = out.is_file() || foreign(out) || SIDES.iter().zip(revs).any(another);
    held.then(|| {
        format!(
            "{} holds something other than a bundle of {} {} against {}",
            out.display(),
            name_of(request.repo),
            request.before,
            request.after
        )
    })
}
