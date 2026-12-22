// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/runner.rs
// Purpose:   The gungraun-runner a tree's gungraun version needs, installed once a version
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The gungraun-runner a tree's gungraun version needs.
//!
//! gungraun's bench refuses a runner of any other version. Each version installs under its own
//! root in `$CARGO_HOME`, so a second build of the same version installs nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cargo::{Cargo, Version};
use crate::error::{Error, at};
use crate::group::Interrupt;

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

/// Where runner `version` installs under `cargo_home`.
#[must_use]
pub fn runner_path(cargo_home: &Path, version: &Version) -> PathBuf {
    cargo_home
        .join(RUNNER)
        .join(version.to_string())
        .join("bin")
        .join(RUNNER)
}

/// Whether `binary --version` reports `version` as its last word.
fn is_version(binary: &Path, version: &Version) -> bool {
    Command::new(binary)
        .arg("--version")
        .output()
        .is_ok_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .last()
                    .is_some_and(|last| last == version.to_string())
        })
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
    /// Copies runner `version` into `dir`, installing it first when it isn't there.
    ///
    /// # Errors
    ///
    /// The install fails, or the copy does.
    pub fn runner(&self, version: &Version, dir: &Path) -> Result<(), Error> {
        let binary = runner_path(self.cargo_home, version);
        if !is_version(&binary, version) {
            let root = self.cargo_home.join(RUNNER).join(version.to_string());
            Cargo::new(self.cargo, self.home, self.interrupt).run(&[
                "install",
                RUNNER,
                "--version",
                &version.to_string(),
                "--locked",
                "--root",
                &root.to_string_lossy(),
            ])?;
            if !is_version(&binary, version) {
                return Err(Error::Failed(format!(
                    "{} isn't {RUNNER} {version} after its install",
                    binary.display()
                )));
            }
        }
        fs::create_dir_all(dir).map_err(at(dir))?;
        fs::copy(&binary, dir.join(RUNNER)).map_err(at(&binary))?;
        Ok(())
    }
}
