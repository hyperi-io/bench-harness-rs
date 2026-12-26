// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/work.rs
// Purpose:   The directories a run makes for itself and removes when it ends
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The directories a run makes for itself, each under a name nothing else has, and removed when it
//! ends. A run deletes nothing outside them.
//!
//! [`fresh`] makes the ones that hold a run's source trees and builds, and the copy each side runs
//! from. They're in the system's temporary directory, outside the repo, so cargo reads no config from
//! the checkout above them. [`beside`] makes one in the same filesystem as `--out`, for a bundle to
//! be renamed from.

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tempfile::{Builder, TempDir};

use crate::error::{Error, at};

/// Where cargo builds, inside a run's own directory.
pub const TARGET: &str = "target";

/// A run's own directory under `$TMPDIR`, else `/tmp`.
///
/// # Errors
///
/// It can't be made, or cargo would read another account's file from a directory above it.
pub fn fresh() -> Result<TempDir, Error> {
    let made = private("bench-harness-", &std::env::temp_dir())?;
    let real = fs::canonicalize(made.path()).map_err(at(made.path()))?;
    let me = rustix::process::geteuid().as_raw();
    if let Some(file) = foreign(&real, &[me, 0]) {
        return Err(Error::Permission(format!(
            "{}: another account owns it, and a build under {} would read it",
            file.display(),
            real.display()
        )));
    }
    Ok(made)
}

/// A new directory in `parent` that no other account can enter.
fn private(prefix: &str, parent: &Path) -> Result<TempDir, Error> {
    Builder::new()
        .prefix(prefix)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(at(parent))
}

/// What cargo, and rustup ahead of it, read from the directories above a build.
const ABOVE: [&str; 5] = [
    ".cargo/config",
    ".cargo/config.toml",
    "Cargo.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
];

/// The nearest of [`ABOVE`] over `work` that no account in `owners` owns.
fn foreign(work: &Path, owners: &[u32]) -> Option<PathBuf> {
    work.ancestors()
        .skip(1)
        .flat_map(|dir| ABOVE.map(|name| dir.join(name)))
        .find(|file| fs::symlink_metadata(file).is_ok_and(|found| !owners.contains(&found.uid())))
}

/// A run's own directory next to `path`, whose parents are made when they're missing.
///
/// # Errors
///
/// It or a parent can't be made.
pub fn beside(path: &Path) -> Result<TempDir, Error> {
    let parent = path.parent().unwrap_or(path);
    fs::create_dir_all(parent).map_err(at(parent))?;
    private(".bench-harness-", parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_directory_is_private_and_another_accounts_cargo_file_above_it_is_named() {
        let mode = |dir: &TempDir| fs::metadata(dir.path()).unwrap().mode() & 0o777;
        let above = tempfile::tempdir().unwrap();
        let beside = beside(&above.path().join("out")).unwrap();
        assert_eq!((mode(&fresh().unwrap()), mode(&beside)), (0o700, 0o700));
        let me = rustix::process::geteuid().as_raw();
        for name in ABOVE {
            let dir = tempfile::tempdir_in(above.path()).unwrap();
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "").unwrap();
            let work = dir.path().join("work");
            // With no account trusted, this one's own file stands in for another's.
            assert_eq!(foreign(&work, &[]), Some(file), "{name}");
            assert_eq!(foreign(&work, &[me, 0]), None, "{name}");
        }
    }
}
