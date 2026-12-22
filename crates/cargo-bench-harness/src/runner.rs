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

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::bundle::Tools;
use crate::bundle::sums::copy;
use crate::cargo::Version;
use crate::error::Error;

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

/// Copies runner `version` into `dir`, installing it first when it isn't there.
///
/// `cargo install` runs from the home directory, so no project's toolchain file picks the
/// toolchain, and it builds in `target`.
///
/// # Errors
///
/// The install fails, or the copy does.
pub fn install(tools: &Tools, version: &Version, target: &Path, dir: &Path) -> Result<(), Error> {
    let binary = runner_path(&tools.cargo_home, version);
    if !is_version(&binary, version) {
        let root = tools.cargo_home.join(RUNNER).join(version.to_string());
        tools.cargo_in(&tools.home, Some(target)).run(&[
            "install",
            RUNNER,
            "--version",
            &version.to_string(),
            "--locked",
            // cargo leaves a binary that's already there as it is, whatever its version.
            "--force",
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
    copy(&binary, &dir.join(RUNNER))
}
