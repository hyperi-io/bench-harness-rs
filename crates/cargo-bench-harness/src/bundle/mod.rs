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
//! build at one path and differ only in their source. A side's lockfile and `bench:` block are
//! saved first, and every build runs `--locked`. A side holds what a run needs on a host with no
//! checkout: executables, the gungraun-runner its lockfile resolves, the fixtures, a manifest and
//! MD5SUMS, and [`open`] reads it back.
//!
//! Where the two lockfiles resolve different gungraun versions, the older side builds with an
//! overlay that moves only the gungraun crates to the newer version. A build floor rebuilds the
//! BEFORE revision twice more, in two other paths, and a recheck builds both revisions once more,
//! in turn in one fresh path.

pub mod extract;
pub mod open;
pub mod sums;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::cargo::{self, Cargo, LOCK};
use crate::git::{Git, Snapshot};
use crate::group::{Interrupt, output_group};
use crate::parse::{self, Block, Source};
use crate::runner::{BAKED, Install, RUNNER, installed_version};
use sums::{copy_tree, fingerprint, hex, write_sums};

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
/// The committed baseline, one row an arm a revision.
pub const BASELINE_TSV: &str = "docs/performance.tsv";
/// Beside the baseline, one reads file a run id, holding its cold calibration.
pub const READS_DIR: &str = "performance-reads";
/// The harness's bench that reads the instruction counter's floor.
pub const PROOF: &str = "proof";
/// The revision that names the working tree.
pub const WORKTREE: &str = "worktree";
/// The files a `bench:` block is read from.
const CONFIGS: [&str; 2] = [".hyperi-ci.yaml", "bench-harness.yaml"];

/// A side that couldn't be built into the bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleError(pub String);

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BundleError {}

impl From<String> for BundleError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

fn io_error(path: &Path) -> impl Fn(std::io::Error) -> BundleError + '_ {
    move |why| BundleError(format!("{}: {why}", path.display()))
}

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

    fn install(&self) -> Install<'_> {
        Install {
            cargo: self.cargo.as_path(),
            cargo_home: self.cargo_home.as_path(),
            home: self.home.as_path(),
            interrupt: &self.interrupt,
        }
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
    /// The gungraun version the overlay moves it to, empty for none.
    pub overlay_to: String,
    /// The lockfile generated for a revision that commits none, empty otherwise.
    pub generated_lock: String,
    /// Its benches build with line tables in the profile, for Callgrind's source lines.
    pub line_tables: bool,
}

/// The last part of `path`, empty for none.
#[must_use]
pub fn name_of(path: &Path) -> String {
    path.file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned())
}

/// The `bench:` block a tree declares.
fn side_block(tree: &Path) -> Result<Block, BundleError> {
    let name = name_of(tree);
    parse::load_block(tree)
        .map_err(|problems| BundleError(format!("{name}: {problems}")))?
        .ok_or_else(|| BundleError("the revision has no bench: block".to_owned()))
}

/// Replaces `dest` with the tree at `commit`.
pub(crate) fn extract(git: &Git<'_>, commit: &str, dest: &Path) -> Result<(), BundleError> {
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(io_error(dest))?;
    }
    fs::create_dir_all(dest).map_err(io_error(dest))?;
    git.archive(commit, |stream| extract::extract(stream, dest))
        .map_err(BundleError)
}

/// The lockfile cargo generates for `commit`, empty when it commits one or has no `Cargo.toml`.
fn generate_lock(
    tools: &Tools,
    repo: &Path,
    rev: &str,
    commit: &str,
) -> Result<String, BundleError> {
    let git = Git::new(&tools.git, repo);
    if git.show(commit, LOCK).is_some() || git.show(commit, "Cargo.toml").is_none() {
        return Ok(String::new());
    }
    let tree = repo.join(".bench-src-lock");
    let generated = extract(&git, commit, &tree).and_then(|()| {
        tools.cargo_in(&tree).generate_lockfile().map_err(|why| {
            BundleError(format!(
                "{rev} commits no {LOCK} and cargo can't generate one\n{why}"
            ))
        })?;
        fs::read_to_string(tree.join(LOCK)).map_err(io_error(&tree))
    });
    fs::remove_dir_all(&tree).ok();
    generated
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
        && inside
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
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
pub fn plan(tools: &Tools, request: &Request<'_>) -> Result<Vec<Side>, BundleError> {
    let git = Git::new(&tools.git, request.repo);
    let mut resolved: BTreeMap<&str, (String, Option<Snapshot>)> = BTreeMap::new();
    for rev in [request.before, request.after] {
        if resolved.contains_key(rev) {
            continue;
        }
        let found = if rev == WORKTREE {
            let snapshot = git
                .snapshot(&snapshot_excludes(&git, request.repo, request.out))
                .map_err(BundleError)?;
            (snapshot.commit.clone(), Some(snapshot))
        } else {
            let commit = git.commit(rev).ok_or_else(|| {
                BundleError(format!(
                    "{rev} is not a commit in {}",
                    request.repo.display()
                ))
            })?;
            (commit, None)
        };
        resolved.insert(rev, found);
    }
    let mut generated: BTreeMap<String, String> = BTreeMap::new();
    for (rev, (commit, _)) in &resolved {
        if !generated.contains_key(commit) {
            let lock = generate_lock(tools, request.repo, rev, commit)?;
            generated.insert(commit.clone(), lock);
        }
    }
    let side = |name: &'static str, rev: &str, src_dir: &'static str| -> Side {
        let (commit, snapshot) = resolved[rev].clone();
        let generated_lock = generated[&commit].clone();
        Side {
            name,
            rev: rev.to_owned(),
            commit,
            snapshot,
            src_dir,
            overlay_to: String::new(),
            generated_lock,
            line_tables: false,
        }
    };
    let mut sides = vec![
        side(SIDES[0], request.before, SRC_DIR),
        side(SIDES[1], request.after, SRC_DIR),
    ];
    let lock_of = |side: &Side| {
        Some(side.generated_lock.clone())
            .filter(|lock| !lock.is_empty())
            .or_else(|| git.show(&side.commit, LOCK))
            .unwrap_or_default()
    };
    let versions = (
        cargo::gungraun_version(&lock_of(&sides[0]))?,
        cargo::gungraun_version(&lock_of(&sides[1]))?,
    );
    if let Some((needs, version)) = cargo::overlay_target(&versions.0, &versions.1) {
        for side in &mut sides {
            if side.name == needs {
                side.overlay_to.clone_from(&version);
            }
        }
    }
    if request.build_floor {
        for (name, dir) in FLOOR_SIDES.into_iter().zip([SRC_DIRS[2], SRC_DIRS[3]]) {
            sides.push(Side {
                name,
                src_dir: dir,
                ..sides[0].clone()
            });
        }
    }
    if request.recheck {
        for (index, name) in RECHECK_SIDES.into_iter().enumerate() {
            sides.push(Side {
                name,
                src_dir: SRC_DIRS[4],
                ..sides[index].clone()
            });
        }
    }
    Ok(sides)
}

/// The reads files `side`'s baseline TSV names, relative to `side`, one a `run_id` whether or not
/// it exists. Empty without a TSV.
///
/// # Errors
///
/// The TSV isn't readable as tab-separated values.
pub fn baseline_reads(side: &Path) -> Result<Vec<String>, BundleError> {
    let path = side.join(BASELINE_TSV);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let shown = |why: csv::Error| BundleError(format!("{BASELINE_TSV}: {why}"));
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b'\t')
        .flexible(true)
        .from_path(&path)
        .map_err(shown)?;
    let Some(column) = reader
        .headers()
        .map_err(shown)?
        .iter()
        .position(|name| name == "run_id")
    else {
        return Ok(Vec::new());
    };
    let mut run_ids = BTreeSet::new();
    for row in reader.records() {
        if let Some(run_id) = row.map_err(shown)?.get(column).filter(|id| !id.is_empty()) {
            run_ids.insert(run_id.to_owned());
        }
    }
    Ok(run_ids
        .into_iter()
        .map(|run_id| format!("docs/{READS_DIR}/{run_id}.json"))
        .collect())
}

/// Whether a side built from a cargo tree lacks its effective lockfile, so can't be reproduced.
#[must_use]
pub fn missing_lock(manifest: &Value, side: &Path) -> bool {
    let from_cargo = manifest["lockfile"]
        .as_str()
        .is_some_and(|origin| !origin.is_empty())
        || manifest["feature_digests"]
            .as_object()
            .is_some_and(|digests| !digests.is_empty());
    from_cargo && !side.join(LOCK).is_file()
}

/// Builds a gungraun bench in `tree` under `profile`, its `debug` set when given, and copies its
/// executable to `dest/<name>`.
fn build_gungraun(
    tools: &Tools,
    tree: &Path,
    source: &BenchTarget<'_>,
    profile: (&str, Option<&str>),
    dest: &Path,
) -> Result<(), BundleError> {
    let exe = tools
        .cargo_in(tree)
        .bench_build(source.package, source.target, &source.features, profile)
        .map_err(|why| {
            BundleError(format!(
                "{}: cargo bench --no-run failed\n{why}",
                source.name
            ))
        })?;
    fs::create_dir_all(dest).map_err(io_error(dest))?;
    fs::copy(&exe, dest.join(source.name)).map_err(io_error(&exe))?;
    Ok(())
}

/// A gungraun bench target to build.
struct BenchTarget<'a> {
    name: &'a str,
    package: &'a str,
    target: &'a str,
    features: Vec<String>,
}

/// Builds the harness's `proof` bench into `dest/proof` when the tree's lockfile has the harness,
/// with its own runner when the side built none. A failed proof never fails the bundle.
///
/// Returns the harness version, empty when the tree isn't on the harness, and why the proof didn't
/// build, empty when it did.
#[must_use]
pub fn build_proof(tools: &Tools, tree: &Path, profile: &str, dest: &Path) -> (String, String) {
    let Ok(lock) = fs::read_to_string(tree.join(LOCK)) else {
        return (String::new(), String::new());
    };
    let mut version = String::new();
    let built = (|| -> Result<(), BundleError> {
        let Some((package, found)) = cargo::harness(&lock)? else {
            return Ok(());
        };
        version = found;
        let proof = BenchTarget {
            name: PROOF,
            package: &package,
            target: PROOF,
            features: Vec::new(),
        };
        build_gungraun(tools, tree, &proof, (profile, None), &dest.join(PROOF))?;
        if !dest.join("runner").join(RUNNER).is_file() {
            tools
                .install()
                .runner(tree, &[], Some(&dest.join(PROOF)))
                .map_err(|why| {
                    BundleError(format!("no {RUNNER} for {package}'s proof bench: {why}"))
                })?;
        }
        Ok(())
    })();
    match built {
        Ok(()) => (version, String::new()),
        Err(why) => {
            fs::remove_dir_all(dest.join(PROOF)).ok();
            let version = if version.is_empty() {
                cargo::HARNESSES[0].to_owned()
            } else {
                version
            };
            (version, format!("the proof didn't build: {why}"))
        }
    }
}

/// Runs a command source's build in `tree` with `BENCH_OUT` set to `dest`.
fn build_command(
    tools: &Tools,
    tree: &Path,
    name: &str,
    build: &[String],
    dest: &Path,
) -> Result<(), BundleError> {
    fs::create_dir_all(dest).map_err(io_error(dest))?;
    let Some((program, args)) = build.split_first() else {
        return Err(BundleError(format!("{name}: build has no command")));
    };
    let mut command = Command::new(program);
    command.args(args).current_dir(tree).env("BENCH_OUT", dest);
    for baked in BAKED {
        command.env_remove(baked);
    }
    let out = output_group(&mut command, &tools.interrupt)
        .map_err(|why| BundleError(format!("{name}: build failed\n{program}: {why}")))?;
    if !out.status.success() {
        return Err(BundleError(format!(
            "{name}: build failed\n{}",
            cargo::tail(&String::from_utf8_lossy(&out.stderr), 2000)
        )));
    }
    if fs::read_dir(dest).map_err(io_error(dest))?.next().is_none() {
        return Err(BundleError(format!(
            "{name}: build put nothing in BENCH_OUT"
        )));
    }
    Ok(())
}

/// What built `tree`: `rustc -vV`, `RUSTFLAGS`, the profile, its `debug` when set, and the
/// effective lock's sha256.
fn provenance(tools: &Tools, tree: &Path, (profile, debug): (&str, Option<&str>)) -> Value {
    let rustc = Command::new(&tools.rustc)
        .arg("-vV")
        .current_dir(tree)
        .output()
        .map_or_default(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    let lock = fs::read(tree.join(LOCK)).map_or_default(|bytes| hex(&Sha256::digest(bytes)));
    let mut provenance = json!({
        "rustc": rustc,
        "rustflags": std::env::var("RUSTFLAGS").unwrap_or_default(),
        "profile": profile,
        "cargo_lock": lock,
    });
    if let Some(debug) = debug {
        provenance["debug"] = Value::from(debug);
    }
    provenance
}

/// Each source's git tree id of its bench target's directory, so a reader can tell whether the
/// code that selects the fixture records changed. A command source, or one cargo or git can't
/// resolve, gets null.
fn selection_trees(tools: &Tools, repo: &Path, commit: &str, tree: &Path, block: &Block) -> Value {
    let mut trees: Map<String, Value> = block
        .sources
        .iter()
        .map(|source| (source.name().to_owned(), Value::Null))
        .collect();
    if !block
        .sources
        .iter()
        .any(|source| matches!(source, Source::Gungraun { .. }))
    {
        return Value::Object(trees);
    }
    let Some(metadata) = tools.cargo_in(tree).metadata(&["--no-deps".to_owned()]) else {
        return Value::Object(trees);
    };
    let packages = metadata["packages"].as_array().cloned().unwrap_or_default();
    let root = tree.canonicalize().unwrap_or_else(|_| tree.to_path_buf());
    let git = Git::new(&tools.git, repo);
    for source in &block.sources {
        let Source::Gungraun {
            name,
            package,
            target,
            ..
        } = source
        else {
            continue;
        };
        let Some(dir) = cargo::selection_dir(&packages, &root, package, target) else {
            continue;
        };
        if let Some(id) = git.tree_id(commit, &dir.to_string_lossy()) {
            trees.insert(name.clone(), Value::from(id));
        }
    }
    Value::Object(trees)
}

/// Builds every bench source of one side into `out/<side>`.
///
/// # Errors
///
/// The tree can't be extracted, has no valid `bench:` block, the overlay or a build fails, or the
/// bundle can't be written.
pub fn build_side(
    tools: &Tools,
    repo: &Path,
    side: &Side,
    out: &Path,
    progress: &dyn Fn(&str),
) -> Result<(), BundleError> {
    let git = Git::new(&tools.git, repo);
    let tree = repo.join(side.src_dir);
    extract(&git, &side.commit, &tree)?;
    let block = side_block(&tree)?;
    let dest = out.join(side.name);
    if dest.exists() {
        fs::remove_dir_all(&dest).map_err(io_error(&dest))?;
    }
    fs::create_dir_all(&dest).map_err(io_error(&dest))?;
    let mut saved: Vec<String> = CONFIGS.iter().map(|name| (*name).to_owned()).collect();
    saved.push(BASELINE_TSV.to_owned());
    saved.extend(baseline_reads(&tree)?);
    for name in saved {
        let from = tree.join(&name);
        if from.is_file() {
            let to = dest.join(&name);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).map_err(io_error(parent))?;
            }
            fs::copy(&from, &to).map_err(io_error(&from))?;
        }
    }
    let lock = tree.join(LOCK);
    if !side.generated_lock.is_empty() {
        fs::write(&lock, &side.generated_lock).map_err(io_error(&lock))?;
    }
    let origin = match (lock.is_file(), side.generated_lock.is_empty()) {
        (false, _) => "",
        (true, true) => "committed",
        (true, false) => "generated",
    };
    let mut overlay = String::new();
    if lock.is_file() {
        fs::copy(&lock, dest.join(ORIGINAL_LOCK)).map_err(io_error(&lock))?;
        if !side.overlay_to.is_empty() {
            let original = fs::read_to_string(&lock).map_err(io_error(&lock))?;
            let old = cargo::gungraun_version(&original)?;
            apply_overlay(tools, &tree, &original, &side.overlay_to)?;
            overlay = format!("gungraun {old} -> {}", side.overlay_to);
            progress(&format!("{} builds with the overlay {overlay}", side.name));
        }
        // Written after generation and the overlay: what every build below locks to.
        fs::copy(&lock, dest.join(LOCK)).map_err(io_error(&lock))?;
    }
    let resolved = match fs::read_to_string(&lock) {
        Ok(text) => cargo::gungraun_version(&text)?,
        Err(_) => String::new(),
    };
    let profile = (
        block.profile.as_str(),
        side.line_tables.then_some(cargo::LINE_TABLES),
    );
    let mut feature_digests = Map::new();
    let mut runner = String::new();
    for source in &block.sources {
        progress(&format!("building {} {}", side.name, source.name()));
        match source {
            Source::Gungraun {
                name,
                package,
                target,
                features,
                default_features,
            } => {
                let features = cargo::feature_args(features, *default_features);
                let bench = BenchTarget {
                    name,
                    package,
                    target,
                    features: features.clone(),
                };
                build_gungraun(tools, &tree, &bench, profile, &dest.join("bin"))?;
                let digest = tools
                    .cargo_in(&tree)
                    .feature_tree(package, &features)
                    .map_or_default(|text| cargo::feature_set_digest(&text));
                feature_digests.insert(name.clone(), Value::from(digest));
                if runner.is_empty() {
                    let runner_dir = dest.join("runner");
                    tools
                        .install()
                        .runner(&tree, &features, Some(&runner_dir))
                        .map_err(|why| {
                            BundleError(format!(
                                "{}: no {RUNNER} for its lockfile: {why}",
                                side.name
                            ))
                        })?;
                    runner = installed_version(&runner_dir.join(RUNNER)).unwrap_or_default();
                }
            }
            Source::Command { name, build, .. } => {
                build_command(tools, &tree, name, build, &dest.join("cmd").join(name))?;
            }
        }
    }
    let (proof, proof_error) = if side.name == SIDES[1] {
        build_proof(tools, &tree, &block.profile, &dest)
    } else {
        (String::new(), String::new())
    };
    if let Some(signal) = tools.interrupt.signal() {
        return Err(BundleError(format!("stopped by signal {signal}")));
    }
    let fixtures = if !block.fixtures.is_empty() && tree.join(&block.fixtures).is_dir() {
        let to = dest.join("fixtures");
        copy_tree(&tree.join(&block.fixtures), &to).map_err(io_error(&to))?;
        fingerprint(&to).map_err(io_error(&to))?
    } else {
        String::new()
    };
    let mut manifest = json!({
        "side": side.name,
        "repo": name_of(repo),
        "proof": proof,
        "proof_error": proof_error,
        "rev": side.rev,
        "commit": side.commit,
        "runner": runner,
        "gungraun": resolved,
        "lockfile": origin,
        "overlay": overlay,
        "feature_digests": feature_digests,
        "fixtures": fixtures,
        "selection_trees": selection_trees(tools, repo, &side.commit, &tree, &block),
        "sources": block.sources.iter().map(Source::name).collect::<Vec<_>>(),
        "provenance": provenance(tools, &tree, profile),
    });
    if let Some(snapshot) = &side.snapshot {
        manifest["parent"] = Value::from(snapshot.parent.clone());
        manifest["tree"] = Value::from(snapshot.tree.clone());
        manifest["dirty"] = Value::from(snapshot.dirty);
    }
    let text =
        serde_json::to_string_pretty(&manifest).map_err(|why| BundleError(why.to_string()))?;
    let path = dest.join(MANIFEST);
    fs::write(&path, text + "\n").map_err(io_error(&path))?;
    write_sums(&dest).map_err(io_error(&dest))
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
    version: &str,
) -> Result<(), BundleError> {
    let lock = tree.join(LOCK);
    let crates = [
        cargo::GUNGRAUN.to_owned(),
        format!("{}-runner", cargo::GUNGRAUN),
    ];
    for krate in &crates {
        let text = fs::read_to_string(&lock).map_err(io_error(&lock))?;
        let found: BTreeSet<String> = cargo::lock_packages(&text)?
            .into_iter()
            .filter(|(name, _, _)| name == krate)
            .map(|(_, found, _)| found)
            .collect();
        if found.is_empty() || (found.len() == 1 && found.contains(version)) {
            continue;
        }
        tools
            .cargo_in(tree)
            .update_precise(krate, version)
            .map_err(|why| {
                BundleError(format!(
                    "incomparable: cargo can't move {krate} to {version}\n{why}"
                ))
            })?;
    }
    let overlaid = fs::read_to_string(&lock).map_err(io_error(&lock))?;
    let moved = cargo::moved_outside_family(original, &overlaid)?;
    if !moved.is_empty() {
        return Err(BundleError(format!(
            "incomparable: moving gungraun to {version} moves {}",
            moved.join(", ")
        )));
    }
    Ok(())
}

/// Removes every directory a build extracts into under `repo`.
fn clean(repo: &Path) {
    for dir in SRC_DIRS {
        fs::remove_dir_all(repo.join(dir)).ok();
    }
}

/// Builds each of `sides` into `out`, in order, then removes the extract directories.
///
/// # Errors
///
/// Any [`build_side`] failure, the directories and what that side had built removed all the same.
pub fn build_sides(
    tools: &Tools,
    repo: &Path,
    sides: &[Side],
    out: &Path,
    progress: &dyn Fn(&str),
) -> Result<(), BundleError> {
    let built = sides.iter().try_for_each(|side| {
        build_side(tools, repo, side, out, progress).inspect_err(|_| {
            // The manifest is written last, so a side with one is an earlier build's.
            let dest = out.join(side.name);
            if !dest.join(MANIFEST).is_file() {
                fs::remove_dir_all(dest).ok();
            }
        })
    });
    clean(repo);
    built
}

/// Builds both revisions, and the floor and recheck rebuilds asked for, into `request.out`.
///
/// Returns the sides built. The extract directories go once it ends, and rebuilds an earlier
/// build left that this one didn't make are removed.
///
/// # Errors
///
/// A recheck without a build floor, or any [`plan`] or [`build_side`] failure.
pub fn build(
    tools: &Tools,
    request: &Request<'_>,
    progress: &dyn Fn(&str),
) -> Result<Vec<Side>, BundleError> {
    if request.recheck && !request.build_floor {
        return Err(BundleError(
            "--recheck needs --build-floor, its label reads that floor".to_owned(),
        ));
    }
    let sides = plan(tools, request).inspect_err(|_| clean(request.repo))?;
    build_sides(tools, request.repo, &sides, request.out, progress)?;
    let stale = [
        (request.build_floor, FLOOR_SIDES),
        (request.recheck, RECHECK_SIDES),
    ];
    for name in stale
        .into_iter()
        .filter(|(asked, _)| !asked)
        .flat_map(|(_, names)| names)
    {
        fs::remove_dir_all(request.out.join(name)).ok();
    }
    progress(&format!(
        "{} side(s) built into {}",
        sides.len(),
        request.out.display()
    ));
    Ok(sides)
}

/// Whether `out` holds files and neither side of a bundle.
#[must_use]
pub fn foreign(out: &Path) -> bool {
    fs::read_dir(out).is_ok_and(|mut entries| entries.next().is_some())
        && SIDES
            .iter()
            .all(|side| !out.join(side).join(MANIFEST).is_file())
}

/// Why `out` can't take this build without `--force`: it's a file, or holds something other than
/// a bundle of the same repo and revisions.
///
/// `None` when it's absent, empty, that bundle, or the side of it a failed build left.
#[must_use]
pub fn holds_another(out: &Path, repo: &str, before: &str, after: &str) -> Option<String> {
    if out.exists() && !out.is_dir() {
        return Some(format!("{} is a file", out.display()));
    }
    let another = |side: &str, rev: &str| {
        fs::read(out.join(side).join(MANIFEST)).is_ok_and(|bytes| {
            let manifest: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            manifest["repo"] != repo || manifest["rev"] != rev
        })
    };
    (foreign(out) || another(SIDES[0], before) || another(SIDES[1], after)).then(|| {
        format!(
            "{} holds something other than a bundle of {repo} {before} against {after}",
            out.display()
        )
    })
}
