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

use std::path::Path;

use tempfile::{Builder, TempDir};

use crate::error::{Error, at};

/// Where cargo builds, inside a run's own directory.
pub const TARGET: &str = "target";

/// A run's own directory under `$TMPDIR`, else `/tmp`.
///
/// # Errors
///
/// It can't be made.
pub fn fresh() -> Result<TempDir, Error> {
    let parent = std::env::temp_dir();
    Builder::new()
        .prefix("bench-harness-")
        .tempdir_in(&parent)
        .map_err(at(&parent))
}

/// A run's own directory next to `path`, whose parents are made when they're missing.
///
/// # Errors
///
/// It or a parent can't be made.
pub fn beside(path: &Path) -> Result<TempDir, Error> {
    let parent = path.parent().unwrap_or(path);
    std::fs::create_dir_all(parent).map_err(at(parent))?;
    Builder::new()
        .prefix(".bench-harness-")
        .tempdir_in(parent)
        .map_err(at(parent))
}
