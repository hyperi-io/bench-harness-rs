// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/runner.rs
// Purpose:   The gungraun-runner a tree's resolved gungraun needs, installed once a version
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The gungraun-runner a tree's resolved gungraun version needs.
//!
//! gungraun's bench refuses a runner of any other version. The version comes from
//! `cargo metadata` after resolution, never a committed `Cargo.lock`, because a library commits
//! none. Each version installs under its own root in `$CARGO_HOME`, so a second build of the same
//! version installs nothing.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cargo::{Cargo, GUNGRAUN};
use crate::group::{Interrupt, output_group};

/// The runner's binary and package name.
pub const RUNNER: &str = "gungraun-runner";
/// The runner's path, as gungraun names it.
pub const RUNNER_ENV: &str = "GUNGRAUN_RUNNER";
/// What a gungraun bench reads its runner's path from at compile time, before looking on PATH. A
/// build for another host clears all three.
pub const BAKED: [&str; 3] = [
    RUNNER_ENV,
    "IAI_CALLGRIND_RUNNER",
    "CARGO_BIN_EXE_gungraun-runner",
];

/// The gungraun versions `cargo`'s directory resolves with `feature_args`, `None` when cargo fails.
/// Only packages in the resolve graph count, so a gungraun behind a bench feature counts only with
/// it on.
#[must_use]
pub fn resolved_versions(cargo: Cargo<'_>, feature_args: &[String]) -> Option<BTreeSet<String>> {
    let metadata = cargo.metadata(feature_args)?;
    let resolved: BTreeSet<&str> = metadata["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["id"].as_str())
        .collect();
    Some(
        metadata["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|package| {
                package["name"] == GUNGRAUN
                    && package["id"]
                        .as_str()
                        .is_some_and(|id| resolved.contains(id))
            })
            .filter_map(|package| package["version"].as_str().map(str::to_owned))
            .collect(),
    )
}

/// Where runner `version` installs under `cargo_home`.
#[must_use]
pub fn runner_path(cargo_home: &Path, version: &str) -> PathBuf {
    cargo_home
        .join(RUNNER)
        .join(version)
        .join("bin")
        .join(RUNNER)
}

/// The version `binary --version` reports, its last word, `None` when it can't run.
#[must_use]
pub fn installed_version(binary: &Path) -> Option<String> {
    if !binary.is_file() {
        return None;
    }
    let out = Command::new(binary).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()
        .map(str::to_owned)
}

/// Where cargo lives and works when it installs a runner.
#[derive(Clone, Copy, Debug)]
pub struct Install<'a> {
    /// `cargo`.
    pub cargo: &'a Path,
    /// `$CARGO_HOME`.
    pub cargo_home: &'a Path,
    /// The directory `cargo install` runs from, so no project's toolchain file picks the toolchain.
    pub home: &'a Path,
    /// The signal that stops it.
    pub interrupt: &'a Interrupt,
}

impl Install<'_> {
    /// Installs the runner `dir`'s one resolved gungraun needs, unless that version is installed
    /// already, copies it into `copy_to` when given, and returns its path.
    ///
    /// # Errors
    ///
    /// cargo metadata fails, the tree resolves no gungraun or several, or the install fails.
    pub fn runner(
        &self,
        dir: &Path,
        feature_args: &[String],
        copy_to: Option<&Path>,
    ) -> Result<PathBuf, String> {
        let cargo = Cargo::new(self.cargo, dir, self.interrupt);
        let versions = resolved_versions(cargo, feature_args)
            .ok_or_else(|| format!("{RUNNER}: cargo metadata failed in {}", dir.display()))?;
        let version = match versions.iter().collect::<Vec<_>>().as_slice() {
            [] => {
                return Err(format!(
                    "{RUNNER}: the workspace resolves no {GUNGRAUN} with these features. \
                     Pass the bench features (--features or --all-features)."
                ));
            }
            [one] => (*one).clone(),
            several => {
                let listed: Vec<&str> = several.iter().map(|version| version.as_str()).collect();
                return Err(format!(
                    "{RUNNER}: the workspace resolves several {GUNGRAUN} versions: {}. One \
                     runner can serve only one.",
                    listed.join(", ")
                ));
            }
        };
        let binary = runner_path(self.cargo_home, &version);
        if installed_version(&binary).as_deref() != Some(version.as_str()) {
            let root = binary
                .parent()
                .and_then(Path::parent)
                .unwrap_or(self.cargo_home);
            let mut install = Command::new(self.cargo);
            install
                .current_dir(self.home)
                .args([
                    "install",
                    RUNNER,
                    "--version",
                    &version,
                    "--locked",
                    "--root",
                ])
                .arg(root);
            let out = output_group(&mut install, self.interrupt)
                .map_err(|why| format!("{RUNNER}: cargo install of {version} failed: {why}"))?;
            if !out.status.success() || installed_version(&binary).as_deref() != Some(&version) {
                return Err(format!(
                    "{RUNNER}: cargo install of {version} failed\n{}",
                    crate::cargo::tail(&String::from_utf8_lossy(&out.stderr), 2000)
                ));
            }
        }
        if let Some(dir) = copy_to {
            fs::create_dir_all(dir).map_err(|why| format!("{}: {why}", dir.display()))?;
            fs::copy(&binary, dir.join(RUNNER))
                .map_err(|why| format!("{}: {why}", dir.display()))?;
        }
        Ok(binary)
    }
}
