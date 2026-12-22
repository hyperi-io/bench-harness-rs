// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/open.rs
// Purpose:   A bundle read back for a run, each side checked and its benches started from its own files
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A bundle read back for a run, wherever it now sits.
//!
//! Each side is checked against its MD5SUMS and must hold its effective lockfile. Its benches start
//! with that side's own runner first on PATH and its own fixtures as `BENCH_FIXTURES`, so nothing
//! from the host that built it is needed. A proof file failing its sums leaves the side open and
//! the proof unreadable, so a run is unconfirmed rather than refused.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::sums::{check_sums, copy_tree};
use super::{
    BundleError, FLOOR_SIDES, MANIFEST, PROOF, RECHECK_SIDES, SIDES, missing_lock, name_of,
};
use crate::parse::{self, Block, Source};
use crate::runner::{RUNNER, RUNNER_ENV};

/// Where a bench reads its fixtures from.
pub const FIXTURES_ENV: &str = "BENCH_FIXTURES";

/// The longest side name, which every side's directory in a run is padded to.
const SIDE_WIDTH: usize = RECHECK_SIDES[0].len();

/// One run's directory a side, their paths all of one length, removed when the run ends.
///
/// The counted process puts the paths of its fixtures and its rows file on the heap, so a path one
/// byte longer moves its later allocations. One build read up to 2.2% apart as `before` and as
/// `after`, and the same under two names of one length.
#[derive(Debug)]
pub struct SideDirs(PathBuf);

impl SideDirs {
    /// Directories under `root`, emptied of what a killed run left.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        fs::remove_dir_all(&root).ok();
        Self(root)
    }

    /// `side`'s directory.
    #[must_use]
    pub fn of(&self, side: &str) -> PathBuf {
        self.0.join(format!("{side:-<SIDE_WIDTH$}"))
    }

    /// Copies `side`'s fixtures at `from` into its directory, and returns where.
    ///
    /// # Errors
    ///
    /// A file can't be copied.
    pub fn fixtures(&self, side: &str, from: &Path) -> io::Result<PathBuf> {
        let to = self.of(side).join("fixtures");
        copy_tree(from, &to)?;
        Ok(to)
    }
}

impl Drop for SideDirs {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// The tool gungraun runs a bench under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// perf, the counts a comparison reads.
    Perf,
    /// Callgrind, for where the cost sits.
    Callgrind,
}

impl Tool {
    /// gungraun's `--default-tool` argument.
    #[must_use]
    pub const fn argument(self) -> &'static str {
        match self {
            Self::Perf => "--default-tool=perf",
            Self::Callgrind => "--default-tool=callgrind",
        }
    }
}

/// The command that runs a saved gungraun bench as a bench under `tool`, reporting JSON: homed at
/// `home`, under `workspace_root`, with `runner` first on PATH and `fixtures` as `BENCH_FIXTURES`.
///
/// # Errors
///
/// `home` can't be made, or PATH can't take the runner's directory.
pub fn gungraun_command(
    binary: &Path,
    tool: Tool,
    home: &Path,
    workspace_root: &Path,
    runner: &Path,
    fixtures: &Path,
) -> io::Result<Command> {
    fs::create_dir_all(home)?;
    let mut path = vec![runner.parent().unwrap_or(workspace_root).to_path_buf()];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path: OsString =
        std::env::join_paths(path).map_err(|why| io::Error::other(why.to_string()))?;
    let mut command = Command::new(binary);
    command
        .args(["--bench", tool.argument(), "--output-format=json"])
        .arg("--home")
        .arg(home)
        .arg("--workspace-root")
        .arg(workspace_root)
        .env(FIXTURES_ENV, fixtures)
        .env("PATH", path)
        .env(RUNNER_ENV, runner);
    Ok(command)
}

/// One side of a bundle, checked.
#[derive(Clone, Debug)]
pub struct OpenSide {
    /// `before`, `after`, a floor rebuild or a recheck rebuild.
    pub name: String,
    /// Its directory.
    pub dir: PathBuf,
    /// What it built.
    pub manifest: Value,
    /// Its `bench:` block.
    pub block: Block,
    /// Each proof file that is missing or fails its sums.
    pub proof_bad: Vec<String>,
}

impl OpenSide {
    /// Opens the side at `dir`.
    ///
    /// # Errors
    ///
    /// A file other than a proof file fails its sums, the manifest doesn't parse, the side was
    /// built from a cargo tree and lacks its lockfile, or it has no `bench:` block.
    pub fn open(dir: &Path) -> Result<Self, BundleError> {
        let name = name_of(dir);
        let proof_prefix = format!("{name}/{PROOF}/");
        let (proof_bad, bad): (Vec<String>, Vec<String>) = check_sums(dir)
            .into_iter()
            .partition(|path| path.starts_with(&proof_prefix));
        if !bad.is_empty() {
            return Err(BundleError(format!(
                "the bundle fails its MD5SUMS: {}",
                bad.join(", ")
            )));
        }
        let manifest: Value = fs::read(dir.join(MANIFEST))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| BundleError(format!("{name}: no readable {MANIFEST}")))?;
        if missing_lock(&manifest, dir) {
            return Err(BundleError(format!(
                "the bundle is incomplete, no effective Cargo.lock in {name}, so the build can't \
                 be reproduced"
            )));
        }
        let block = parse::load_block(dir)
            .map_err(|problems| BundleError(format!("{name}: {problems}")))?
            .ok_or_else(|| BundleError(format!("{name}: no bench: block")))?;
        Ok(Self {
            name,
            dir: dir.to_path_buf(),
            manifest,
            block,
            proof_bad,
        })
    }

    /// The side's fixtures, else an empty `corpus/` made beside them, because the harness stops
    /// when it finds no corpus and a bundle has none beside its executables.
    ///
    /// # Errors
    ///
    /// `corpus/` can't be made.
    pub fn fixtures(&self) -> io::Result<PathBuf> {
        let fixtures = self.dir.join("fixtures");
        if fixtures.is_dir() {
            return Ok(fixtures);
        }
        let corpus = self.dir.join("corpus");
        fs::create_dir_all(&corpus)?;
        Ok(corpus)
    }

    /// A saved gungraun bench, homed at `home`, with `runner` first on PATH.
    fn gungraun(&self, binary: &Path, home: &Path, runner: &Path) -> io::Result<Command> {
        gungraun_command(
            binary,
            Tool::Perf,
            home,
            &self.dir,
            runner,
            &self.fixtures()?,
        )
    }

    /// The command that runs gungraun source `name`'s saved bench.
    ///
    /// # Errors
    ///
    /// Its home or `corpus/` can't be made, or PATH can't take the runner's directory.
    pub fn bench(&self, name: &str) -> io::Result<Command> {
        self.gungraun(
            &self.dir.join("bin").join(name),
            &self.dir.join("gungraun-home").join(name),
            &self.dir.join("runner").join(RUNNER),
        )
    }

    /// The command that runs the harness's proof bench, with the side's runner, else the one built
    /// beside the proof.
    ///
    /// # Errors
    ///
    /// Why there's no proof reading: no proof executable, or a proof file failing its sums.
    pub fn proof(&self) -> Result<Command, String> {
        if !self.proof_bad.is_empty() {
            return Err(format!(
                "no setup proof reading: the proof fails MD5SUMS: {}",
                self.proof_bad.join(", ")
            ));
        }
        let dir = self.dir.join(PROOF);
        let binary = dir.join(PROOF);
        if !binary.is_file() {
            return Err("no setup proof reading: the bundle has no proof executable".to_owned());
        }
        let mut runner = self.dir.join("runner").join(RUNNER);
        if !runner.is_file() {
            runner = dir.join(RUNNER);
        }
        self.gungraun(&binary, &dir.join("gungraun-home"), &runner)
            .map_err(|why| format!("no setup proof reading: {why}"))
    }

    /// The command that runs command source `name` in its build output.
    ///
    /// # Errors
    ///
    /// The block has no command source by that name, or `corpus/` can't be made.
    pub fn command(&self, name: &str) -> io::Result<Command> {
        let run = self
            .block
            .sources
            .iter()
            .find_map(|source| match source {
                Source::Command {
                    name: found, run, ..
                } if found == name => Some(run),
                _ => None,
            })
            .ok_or_else(|| io::Error::other(format!("no command source {name}")))?;
        let (program, args) = run
            .split_first()
            .ok_or_else(|| io::Error::other(format!("{name}: run has no command")))?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(self.dir.join("cmd").join(name))
            .env(FIXTURES_ENV, self.fixtures()?);
        Ok(command)
    }
}

/// Every side of the bundle at `dir`, in build order: `before` and `after`, then whichever floor and
/// recheck rebuilds it holds.
///
/// # Errors
///
/// `before` or `after` is missing, or any side fails [`OpenSide::open`].
pub fn open(dir: &Path) -> Result<Vec<OpenSide>, BundleError> {
    let mut sides = Vec::new();
    for name in SIDES {
        let side = dir.join(name);
        if !side.is_dir() {
            return Err(BundleError(format!(
                "{} has no {name} side, so isn't a bundle",
                dir.display()
            )));
        }
        sides.push(OpenSide::open(&side)?);
    }
    for name in FLOOR_SIDES.into_iter().chain(RECHECK_SIDES) {
        let side = dir.join(name);
        if side.is_dir() {
            sides.push(OpenSide::open(&side)?);
        }
    }
    Ok(sides)
}
