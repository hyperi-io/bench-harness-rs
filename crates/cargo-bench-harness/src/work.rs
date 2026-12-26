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
//! from. They're under `TMPDIR`, else in the user's cache. cargo reads config from every directory
//! above a build, so neither may be in the checkout. [`beside`] makes one in the same filesystem as
//! `--out`, for a bundle to be renamed from.

use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tempfile::{Builder, TempDir};

use crate::error::{Error, at};

/// Where cargo builds, inside a run's own directory.
pub const TARGET: &str = "target";

/// A run's own directory under `$TMPDIR`, else under `bench-harness` in `$XDG_CACHE_HOME` or
/// `~/.cache`.
///
/// # Errors
///
/// It can't be made.
pub fn fresh() -> Result<TempDir, Error> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    under(var("TMPDIR"), var("XDG_CACHE_HOME"), &home)
}

/// [`fresh`], with the two variables and the home directory given.
fn under(tmpdir: Option<PathBuf>, cache: Option<PathBuf>, home: &Path) -> Result<TempDir, Error> {
    let parent = if let Some(set) = tmpdir.filter(|dir| !dir.as_os_str().is_empty()) {
        set
    } else {
        // cargo reads config from every directory above a build, so no other account may write one.
        let cache = cache.filter(|dir| dir.is_absolute());
        let own = cache.unwrap_or_else(|| home.join(".cache"));
        let own = own.join("bench-harness");
        let mut made = DirBuilder::new();
        made.recursive(true).mode(0o700);
        made.create(&own).map_err(at(&own))?;
        own
    };
    private("bench-harness-", &parent)
}

/// A new directory in `parent` that no other account can enter.
fn private(prefix: &str, parent: &Path) -> Result<TempDir, Error> {
    Builder::new()
        .prefix(prefix)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(at(parent))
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
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn a_run_directory_is_private_and_by_default_in_the_users_cache() {
        let bits = |dir: &Path| fs::metadata(dir).unwrap().mode() & 0o777;
        let scratch = tempfile::tempdir().unwrap();
        let (home, set) = (scratch.path().join("home"), scratch.path().join("set"));
        fs::create_dir(&set).unwrap();
        let ours = home.join(".cache/bench-harness");
        let xdg = set.join("bench-harness");
        for (tmpdir, cache, parent) in [
            (Some(set.clone()), Some(home.clone()), &set),
            (None, Some(set.clone()), &xdg),
            (None, Some("relative".into()), &ours),
            (Some(PathBuf::new()), None, &ours),
        ] {
            let made = under(tmpdir, cache, &home).unwrap();
            assert_eq!(made.path().parent(), Some(&**parent));
            assert_eq!(bits(made.path()), 0o700);
        }
        assert_eq!((bits(&ours), bits(&xdg)), (0o700, 0o700));
        let beside = beside(&scratch.path().join("out")).unwrap();
        assert_eq!(bits(beside.path()), 0o700);
    }
}
