// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/out.rs
// Purpose:   What --out may hold, and a whole bundle swapped into its place
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! What `--out` may hold, and a whole bundle swapped into its place.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use super::sums::check_sums;
use super::{all_sides, manifest};
use crate::error::{Error, at};
use crate::work;

/// Where a directory's runs go, one directory each.
pub const RUNS: &str = "runs";

/// Refuses an `out` this tool can't call its own. One that is absent or empty is fine, and so is one
/// that holds nothing but runs and bundle sides, each side just as it was built.
///
/// # Errors
///
/// A conflict naming the first thing in it that is neither, or a file or a link in its place.
pub fn check(out: &Path) -> Result<(), Error> {
    let refused = |why: &str| Err(Error::Conflict(format!("{} {why}", out.display())));
    match fs::symlink_metadata(out) {
        Err(why) if why.kind() == ErrorKind::NotFound => return Ok(()),
        Err(why) => return Err(at(out)(why)),
        Ok(found) if !found.is_dir() => return refused("isn't a directory"),
        Ok(_) => {}
    }
    for entry in fs::read_dir(out).map_err(at(out))? {
        let entry = entry.map_err(at(out))?;
        let (name, path) = (entry.file_name(), entry.path());
        let side = all_sides().any(|side| name == side);
        let whole = || side && manifest(&path).is_some() && check_sums(&path).is_empty();
        // By its own type, so a link in a directory's place is refused.
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !(is_dir && (name == RUNS || whole())) {
            return refused(&format!(
                "holds {}, which this command didn't make or which changed since, so nothing there \
                 is replaced",
                name.display()
            ));
        }
    }
    Ok(())
}

/// Puts the bundle at `whole`, built beside `out`, in `out`'s place, and moves the runs `out` held
/// into it. What `out` held stays where it was until then, and goes back when the swap fails.
///
/// # Errors
///
/// `out` fails [`check`] by now, or a rename fails. What can't go back is kept, and the message says
/// where.
pub fn swap(whole: &Path, out: &Path) -> Result<(), Error> {
    check(out)?;
    // A rename takes the place of an empty directory, never of one that holds something, which XFS
    // calls EEXIST and other file systems ENOTEMPTY.
    let full = [ErrorKind::DirectoryNotEmpty, ErrorKind::AlreadyExists];
    match fs::rename(whole, out) {
        Err(why) if full.contains(&why.kind()) => {}
        done => return done.map_err(at(out)),
    }
    let aside = work::beside(out)?;
    let old = aside.path().join("replaced");
    fs::rename(out, &old).map_err(at(out))?;
    let swapped = fs::rename(whole, out)
        .inspect_err(|_| {
            fs::rename(&old, out).ok();
        })
        .and_then(|()| match old.join(RUNS) {
            runs if runs.is_dir() => fs::rename(runs, out.join(RUNS)),
            _ => Ok(()),
        });
    swapped.map_err(|why| {
        if old.exists() {
            let kept = aside.keep();
            let (out, kept) = (out.display(), kept.display());
            Error::Failed(format!("{out}: {why}, and what it held is in {kept}"))
        } else {
            at(out)(why)
        }
    })
}
