// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/open.rs
// Purpose:   A whole bundle read back for a run, and each side's benches started from its own copy
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A bundle read back for a run, wherever it now sits: every side one build made, each checked
//! against its MD5SUMS, or none of it.
//!
//! A side runs from a copy of its files in the run's own directory, with its own runner first on
//! PATH and its own fixtures as `BENCH_FIXTURES`, so nothing from the host that built it is needed
//! and nothing is written into the bundle.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use bench_harness::internal::CLASS_VAR;

use super::sums::{check_sums, copy};
use super::{MANIFEST, Manifest, PROOF, RECHECK_SIDES, SIDES, all_sides, manifest};
use crate::block::{self, Block};
use crate::error::{Error, at};
use crate::runner::{RUNNER, RUNNER_ENV};

/// Where a bench reads its fixtures from.
pub const FIXTURES_ENV: &str = "BENCH_FIXTURES";
/// The longest side name, which every side's directory in a run is padded to.
const SIDE_WIDTH: usize = RECHECK_SIDES[0].len();

/// Copies each of `files` to its place in the directory `side` runs from, in the run's own directory
/// `work`, and returns that directory. Every side's has a path of one length.
///
/// The counted process has the paths it runs from on its stack and its heap, so a path one byte
/// longer moves its later allocations. One build read up to 2.2% apart as `before` and as `after`,
/// and the same under two names of one length.
pub(crate) fn place(work: &Path, side: &str, files: &[(&Path, &str)]) -> Result<PathBuf, Error> {
    let root = work.join("sides").join(format!("{side:-<SIDE_WIDTH$}"));
    let fixtures = root.join("fixtures");
    fs::create_dir_all(&fixtures).map_err(at(&fixtures))?;
    for (from, to) in files {
        copy(from, &root.join(to))?;
    }
    Ok(root)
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
    /// The revision its rows came from: a bundle side's commit, else the executable given.
    pub revision: String,
    /// Its own copy of its files, laid out as a bundle side, which every path it runs with is in.
    pub root: PathBuf,
}

impl Target {
    /// The harness's proof bench, `None` where none was built.
    #[must_use]
    pub fn proof(&self) -> Option<PathBuf> {
        Some(self.root.join(PROOF).join(PROOF)).filter(|proof| proof.is_file())
    }

    /// [`Target::gungraun`] on the gungraun source `name`.
    ///
    /// # Errors
    ///
    /// As [`Target::gungraun`].
    pub fn bench(&self, name: &str) -> Result<(Command, PathBuf), Error> {
        self.gungraun(&self.root.join("bin").join(name), name)
    }

    /// The command that runs the saved gungraun bench `exe` under perf, reporting JSON, and its
    /// home, made here and named `name`.
    ///
    /// # Errors
    ///
    /// The home can't be made, or PATH can't take the runner's directory.
    pub fn gungraun(&self, exe: &Path, name: &str) -> Result<(Command, PathBuf), Error> {
        let (home, runner) = (self.root.join("home").join(name), self.root.join("runner"));
        fs::create_dir_all(&home).map_err(at(&home))?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::iter::once(runner.clone()).chain(std::env::split_paths(&path));
        let path = std::env::join_paths(path).map_err(|why| Error::Failed(why.to_string()))?;
        let mut command = Command::new(exe);
        command
            .args(["--bench", "--default-tool=perf", "--output-format=json"])
            .arg("--home")
            .arg(&home)
            .arg("--workspace-root")
            .arg(&self.root)
            .env(FIXTURES_ENV, self.root.join("fixtures"))
            .env("PATH", path)
            .env(RUNNER_ENV, runner.join(RUNNER));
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
            .env(FIXTURES_ENV, self.root.join("fixtures"));
        Ok(command)
    }
}

/// The manifest of the bundle side at `dir`, once its files are as its MD5SUMS has them.
fn checked(dir: &Path) -> Result<Manifest, String> {
    let bad = check_sums(dir);
    if !bad.is_empty() {
        return Err(format!("fails its MD5SUMS: {}", bad.join(", ")));
    }
    manifest(dir).ok_or_else(|| format!("no readable {MANIFEST}"))
}

/// Refuses sides that aren't every one a single build made, each under its own name and from the
/// commit it rebuilds.
fn whole(dir: &Path, held: &[(&str, Manifest)]) -> Result<(), Error> {
    let of = |name: &str| {
        let found = held.iter().find(|(side, _)| *side == name);
        found.map(|(_, manifest)| manifest).ok_or_else(|| {
            let dir = dir.display();
            Error::NotFound(format!(
                "{dir} has no {name} side: build it with `ab build`"
            ))
        })
    };
    let before = of(SIDES[0])?;
    of(SIDES[1])?;
    for planned in &before.bundle.sides {
        of(planned)?;
    }
    for (side, manifest) in held {
        let rebuilds = SIDES[usize::from(side.ends_with(SIDES[1]))];
        let why = if manifest.side != *side {
            format!("holds the {} side", manifest.side)
        } else if manifest.bundle != before.bundle || !before.bundle.sides.contains(&manifest.side)
        {
            "is no part of the bundle before is from".to_owned()
        } else if manifest.commit != of(rebuilds)?.commit {
            format!("isn't built from {rebuilds}'s commit")
        } else {
            continue;
        };
        let dir = dir.display();
        return Err(Error::Failed(format!(
            "{dir} isn't one whole bundle: {side} {why}"
        )));
    }
    Ok(())
}

/// Every side of the bundle at `dir`, in build order, each copied into the run's own directory
/// `work`.
///
/// # Errors
///
/// A side fails its MD5SUMS or has no manifest or `bench:` block, or the sides there aren't every
/// one a single build made.
pub fn open(dir: &Path, work: &Path) -> Result<Vec<Target>, Error> {
    let mut held = Vec::new();
    for side in all_sides().filter(|side| dir.join(side).is_dir()) {
        let manifest = checked(&dir.join(side)).map_err(|why| Error::Failed(why).context(side))?;
        held.push((side, manifest));
    }
    whole(dir, &held)?;
    held.into_iter()
        .map(|(side, manifest)| {
            let root = place(work, side, &[(&dir.join(side), "")])?;
            let (_, block) = block::load(&[&root])
                .and_then(|found| found.ok_or_else(|| "no bench: block".to_owned()))
                .map_err(|why| Error::Failed(why).context(side))?;
            Ok(Target {
                side: side.to_owned(),
                block,
                revision: manifest.commit.chars().take(12).collect(),
                manifest: Some(manifest),
                root,
            })
        })
        .collect()
}
