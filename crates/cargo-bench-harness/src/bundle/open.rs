// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/open.rs
// Purpose:   A bundle read back for a run, each side checked and its benches started from its own files
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A bundle read back for a run, wherever it now sits, each side checked against its MD5SUMS.
//!
//! A side's benches start with its own runner first on PATH and a copy of its own fixtures as
//! `BENCH_FIXTURES`, so nothing from the host that built it is needed and nothing is written into
//! the bundle.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use bench_harness::internal::CLASS_VAR;

use super::sums::{check_sums, copy_tree};
use super::{MANIFEST, Manifest, PROOF, RECHECK_SIDES, SIDES, all_sides, manifest};
use crate::block::{self, Block, Source};
use crate::error::{Error, at};
use crate::runner::{RUNNER, RUNNER_ENV};

/// Where a bench reads its fixtures from.
pub const FIXTURES_ENV: &str = "BENCH_FIXTURES";
/// The longest side name, which every side's directory in a run is padded to.
const SIDE_WIDTH: usize = RECHECK_SIDES[0].len();

/// A side's gungraun homes and its copy of `fixtures`, empty for none, in the run's own directory
/// `work`. Every side's paths are of one length.
///
/// The counted process puts the paths of its fixtures and its rows file on the heap, so a path one
/// byte longer moves its later allocations. One build read up to 2.2% apart as `before` and as
/// `after`, and the same under two names of one length.
pub(crate) fn place(
    work: &Path,
    side: &str,
    fixtures: Option<&Path>,
) -> Result<(PathBuf, PathBuf), Error> {
    let dir = work.join("sides").join(format!("{side:-<SIDE_WIDTH$}"));
    let (home, copy) = (dir.join("home"), dir.join("fixtures"));
    fs::create_dir_all(&copy).map_err(at(&copy))?;
    if let Some(fixtures) = fixtures {
        copy_tree(fixtures, &copy).map_err(at(fixtures))?;
    }
    Ok((home, copy))
}

/// One side a comparison reads: a bundle side, or a prebuilt bench.
#[derive(Clone, Debug)]
pub struct Target {
    /// The side's name.
    pub side: String,
    /// Where its rows come from.
    pub block: Block,
    /// What built it, `None` for a prebuilt bench.
    pub manifest: Option<Manifest>,
    /// Each gungraun source's executable.
    pub bins: BTreeMap<String, PathBuf>,
    /// The harness's proof bench.
    pub proof: Option<PathBuf>,
    /// The gungraun-runner its benches run under.
    pub runner: PathBuf,
    /// Its copy of its fixtures.
    pub fixtures: PathBuf,
    /// The workspace root gungraun is told, a bundle side's own directory.
    pub root: PathBuf,
    /// Where its gungraun homes go.
    pub home: PathBuf,
}

impl Target {
    /// Opens the bundle side at `dir` for a run in `work`.
    fn open(side: &str, dir: &Path, work: &Path) -> Result<Self, Error> {
        let bad = check_sums(dir);
        if !bad.is_empty() {
            return Err(Error::Failed(format!(
                "fails its MD5SUMS: {}",
                bad.join(", ")
            )));
        }
        let manifest = manifest(dir).ok_or_else(|| format!("no readable {MANIFEST}"))?;
        let block = block::load(dir)?.ok_or_else(|| "no bench: block".to_owned())?;
        let bins = block
            .sources
            .iter()
            .filter(|source| matches!(source, Source::Gungraun { .. }))
            .map(|source| {
                (
                    source.name().to_owned(),
                    dir.join("bin").join(source.name()),
                )
            })
            .collect();
        let own = Some(dir.join("fixtures")).filter(|own| own.is_dir());
        let (home, fixtures) = place(work, side, own.as_deref())?;
        Ok(Self {
            side: side.to_owned(),
            block,
            manifest: Some(manifest),
            bins,
            proof: Some(dir.join(PROOF).join(PROOF)).filter(|proof| proof.is_file()),
            runner: dir.join("runner").join(RUNNER),
            fixtures,
            root: dir.to_path_buf(),
            home,
        })
    }

    /// The revision its rows came from: a bundle side's commit, else its executable.
    #[must_use]
    pub fn revision(&self) -> String {
        let Some(manifest) = &self.manifest else {
            let exe = self.bins.values().next();
            return exe.map_or_default(|exe| exe.display().to_string());
        };
        manifest.commit.chars().take(12).collect()
    }

    /// [`Target::gungraun`] on the gungraun source `name`.
    ///
    /// # Errors
    ///
    /// As [`Target::gungraun`], or the side has no such source.
    pub fn bench(&self, name: &str) -> Result<(Command, PathBuf), Error> {
        let exe = self
            .bins
            .get(name)
            .ok_or_else(|| format!("{}: no executable for {name}", self.side))?;
        self.gungraun(exe, name)
    }

    /// The command that runs the saved gungraun bench `exe` under perf, reporting JSON, and its
    /// home, made here and named `name`.
    ///
    /// # Errors
    ///
    /// The home can't be made, or PATH can't take the runner's directory.
    pub fn gungraun(&self, exe: &Path, name: &str) -> Result<(Command, PathBuf), Error> {
        let home = self.home.join(name);
        fs::create_dir_all(&home).map_err(at(&home))?;
        let mut path = vec![self.runner.parent().unwrap_or(&self.root).to_path_buf()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path = std::env::join_paths(path).map_err(|why| Error::Failed(why.to_string()))?;
        let mut command = Command::new(exe);
        command
            .args(["--bench", "--default-tool=perf", "--output-format=json"])
            .arg("--home")
            .arg(&home)
            .arg("--workspace-root")
            .arg(&self.root)
            .env(FIXTURES_ENV, &self.fixtures)
            .env("PATH", path)
            .env(RUNNER_ENV, &self.runner);
        // A prebuilt pair's profile isn't known, so its rows say what the caller's environment does.
        if !self.block.profile.is_empty() {
            command.env(CLASS_VAR, &self.block.profile);
        }
        Ok((command, home))
    }

    /// The command that prints the command source `name`'s rows, run in its build output.
    ///
    /// # Errors
    ///
    /// Its argv is empty.
    pub fn command(&self, name: &str, run: &[String]) -> Result<Command, Error> {
        let (program, args) = run
            .split_first()
            .ok_or_else(|| "its run has no command".to_owned())?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(self.root.join("cmd").join(name))
            .env(FIXTURES_ENV, &self.fixtures);
        Ok(command)
    }
}

/// Every side of the bundle at `dir`, in build order, for a run in its own directory `work`:
/// `before` and `after`, then whichever floor and recheck rebuilds it holds.
///
/// # Errors
///
/// `before` or `after` is missing, or a side fails its MD5SUMS or has no manifest or `bench:` block.
pub fn open(dir: &Path, work: &Path) -> Result<Vec<Target>, Error> {
    if let Some(missing) = SIDES.iter().find(|side| !dir.join(side).is_dir()) {
        return Err(Error::NotFound(format!(
            "{} has no {missing} side: build one with `ab build`",
            dir.display()
        )));
    }
    all_sides()
        .map(|side| (side, dir.join(side)))
        .filter(|(_, path)| path.is_dir())
        .map(|(side, path)| Target::open(side, &path, work).map_err(|why| why.context(side)))
        .collect()
}
