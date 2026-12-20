// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/extract.rs
// Purpose:   A git archive written into a directory, every path and link checked first
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A `git archive` tar written into a directory, every path and link checked first.
//!
//! The `tar` crate reads the archive and the entries are written here, because its own unpack
//! skips a `..` entry without saying so, makes a symlink to any target and keeps the archive's
//! file times. A path is refused when it's absolute or holds `..`, and a link when it would lead
//! out of the directory, through links written before it included.
//!
//! Every file takes the time it's written. git archive dates each file at its commit, so a kept
//! time would make a later revision's source look older than an earlier revision's build output in
//! a shared build directory, and cargo would reuse that output.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use tar::{Archive, EntryType};

/// Symlinks followed for one path before it counts as a loop, Linux's own limit.
const MAX_HOPS: usize = 40;

/// One step along a path.
enum Step {
    Up,
    Down(OsString),
}

/// `path`'s steps, `None` for an absolute path.
fn steps(path: &Path) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => steps.push(Step::Up),
            Component::Normal(name) => steps.push(Step::Down(name.to_owned())),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(steps)
}

/// `path`'s names, `None` when it's absolute or holds `..`.
fn names(path: &Path) -> Option<Vec<OsString>> {
    steps(path)?
        .into_iter()
        .map(|step| match step {
            Step::Down(name) => Some(name),
            Step::Up => None,
        })
        .collect()
}

fn join(root: &Path, names: &[OsString]) -> PathBuf {
    names
        .iter()
        .fold(root.to_path_buf(), |path, name| path.join(name))
}

/// Where `path` leads from `start` (names under `root`), following the symlinks already on disk the
/// way the kernel would.
fn resolve(root: &Path, start: Vec<OsString>, path: Vec<Step>) -> Result<Vec<OsString>, String> {
    let mut at = start;
    let mut todo: Vec<Step> = path.into_iter().rev().collect();
    let mut hops = 0;
    while let Some(step) = todo.pop() {
        match step {
            Step::Up => {
                if at.pop().is_none() {
                    return Err("leads out of the tree".to_owned());
                }
            }
            Step::Down(name) => {
                at.push(name);
                let Ok(target) = fs::read_link(join(root, &at)) else {
                    continue;
                };
                at.pop();
                hops += 1;
                if hops > MAX_HOPS {
                    return Err("follows a symlink loop".to_owned());
                }
                let Some(more) = steps(&target) else {
                    return Err(format!(
                        "passes a symlink to the absolute path {}",
                        target.display()
                    ));
                };
                todo.extend(more.into_iter().rev());
            }
        }
    }
    Ok(at)
}

/// Removes what a later entry of the same name replaces, never writing through a link.
fn clear(at: &Path) -> Result<(), String> {
    match fs::symlink_metadata(at) {
        Ok(meta) if meta.is_dir() => Err(format!("{} is a directory already", at.display())),
        Ok(_) => fs::remove_file(at).map_err(|why| format!("{}: {why}", at.display())),
        Err(_) => Ok(()),
    }
}

/// Writes the tar stream `archive` into `dest`, an existing directory.
///
/// # Errors
///
/// The stream isn't a tar, an entry's path is absolute or holds `..`, a link leads out of `dest`
/// or is absolute, an entry is a device or pipe, or a write fails.
pub fn extract(archive: &mut dyn Read, dest: &Path) -> Result<(), String> {
    let root = fs::canonicalize(dest).map_err(|why| format!("{}: {why}", dest.display()))?;
    let mut archive = Archive::new(archive);
    let entries = archive
        .entries()
        .map_err(|why| format!("not a tar archive: {why}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|why| format!("a damaged tar entry: {why}"))?;
        let kind = entry.header().entry_type();
        // git archive's comment holding the commit id, which names no file.
        if kind.is_pax_global_extensions() {
            continue;
        }
        let name = entry
            .path()
            .map_err(|why| format!("an entry's path: {why}"))?
            .into_owned();
        let shown = name.display().to_string();
        let at_err = |why: String| format!("{shown}: {why}");
        let parts = names(&name).ok_or_else(|| at_err("absolute, or holds ..".to_owned()))?;
        let Some((last, parent)) = parts.split_last() else {
            if kind.is_dir() {
                continue;
            }
            return Err(at_err("names no file".to_owned()));
        };
        let down = |names: &[OsString]| names.iter().cloned().map(Step::Down).collect();
        let dir = resolve(&root, Vec::new(), down(parent)).map_err(at_err)?;
        fs::create_dir_all(join(&root, &dir)).map_err(|why| at_err(why.to_string()))?;
        let at = join(&root, &dir).join(last);
        match kind {
            EntryType::Directory => {
                let inside =
                    resolve(&root, dir, down(std::slice::from_ref(last))).map_err(at_err)?;
                fs::create_dir_all(join(&root, &inside)).map_err(|why| at_err(why.to_string()))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                // git's own two modes: executable by its owner or not.
                let executable = entry
                    .header()
                    .mode()
                    .map_err(|why| at_err(why.to_string()))?
                    & 0o100
                    != 0;
                clear(&at)?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(if executable { 0o755 } else { 0o644 })
                    .open(&at)
                    .map_err(|why| at_err(why.to_string()))?;
                io::copy(&mut entry, &mut file).map_err(|why| at_err(why.to_string()))?;
            }
            EntryType::Symlink => {
                let target = link_target(&entry).map_err(at_err)?;
                let Some(path) = steps(&target) else {
                    return Err(at_err(format!(
                        "a link to the absolute path {}",
                        target.display()
                    )));
                };
                resolve(&root, dir, path).map_err(|why| {
                    at_err(format!("a link to {}, which {why}", target.display()))
                })?;
                clear(&at)?;
                symlink(&target, &at).map_err(|why| at_err(why.to_string()))?;
            }
            EntryType::Link => {
                let target = link_target(&entry).map_err(at_err)?;
                let source = names(&target)
                    .map(|names| down(&names))
                    .ok_or_else(|| at_err(format!("a hard link to {}", target.display())))
                    .and_then(|path| resolve(&root, Vec::new(), path).map_err(at_err))
                    .map(|inside| join(&root, &inside))?;
                if !source.is_file() {
                    return Err(at_err(format!(
                        "a hard link to {}, which isn't a file written before it",
                        target.display()
                    )));
                }
                clear(&at)?;
                fs::hard_link(&source, &at).map_err(|why| at_err(why.to_string()))?;
            }
            other => {
                return Err(at_err(format!(
                    "a {other:?} entry, which a source tree never holds"
                )));
            }
        }
    }
    Ok(())
}

fn link_target(entry: &tar::Entry<'_, &mut dyn Read>) -> Result<PathBuf, String> {
    entry
        .link_name()
        .map_err(|why| why.to_string())?
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| "a link with no target".to_owned())
}
