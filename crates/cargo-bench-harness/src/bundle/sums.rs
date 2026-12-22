// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/sums.rs
// Purpose:   MD5SUMS over a bundle side, and the tree copy
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! MD5SUMS over a bundle side, and the tree copy.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};

/// The checksum file each side holds.
pub const SUMS: &str = "MD5SUMS";

/// Every file under `dir`, relative to it and in path order. A symlink to a file counts, and one to
/// a directory isn't followed.
fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(rel) = todo.pop() {
        for entry in fs::read_dir(dir.join(&rel))? {
            let entry = entry?;
            let path = rel.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                todo.push(path);
            } else if dir.join(&path).is_file() {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn md5_of(path: &Path) -> io::Result<String> {
    let digest: [u8; 16] = Md5::digest(fs::read(path)?).into();
    Ok(format!("{:032x}", u128::from_be_bytes(digest)))
}

/// Writes `dir`'s MD5SUMS, one `<md5>  <path>` line a file as `md5sum` prints it.
///
/// # Errors
///
/// A file can't be read or the sums can't be written.
pub fn write_sums(dir: &Path) -> io::Result<()> {
    let mut text = Vec::new();
    for path in files(dir)?.iter().filter(|path| *path != Path::new(SUMS)) {
        text.extend_from_slice(md5_of(&dir.join(path))?.as_bytes());
        text.extend_from_slice(b"  ");
        text.extend_from_slice(path.as_os_str().as_bytes());
        text.push(b'\n');
    }
    fs::write(dir.join(SUMS), text)
}

/// Each file of `dir` that isn't as its MD5SUMS has it, one the sums don't list included, or the sums
/// themselves when there are none.
#[must_use]
pub fn check_sums(dir: &Path) -> Vec<String> {
    let (Ok(text), Ok(found)) = (fs::read(dir.join(SUMS)), files(dir)) else {
        return vec![SUMS.to_owned()];
    };
    let mut unlisted: BTreeSet<PathBuf> = found.into_iter().collect();
    unlisted.remove(Path::new(SUMS));
    let mut wrong: Vec<String> = text
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let at = line.windows(2).position(|pair| pair == b"  ");
            let (sum, name) = at.map_or((line, &[][..]), |at| (&line[..at], &line[at + 2..]));
            let name = Path::new(OsStr::from_bytes(name));
            unlisted.remove(name);
            let same = md5_of(&dir.join(name)).is_ok_and(|found| found.as_bytes() == sum);
            (!same).then(|| name.display().to_string())
        })
        .collect();
    wrong.extend(unlisted.iter().map(|name| name.display().to_string()));
    wrong
}

/// Copies the tree at `from` into `to`, following symlinks so the copy holds none.
///
/// # Errors
///
/// A file can't be read or written, or a symlink leads nowhere.
pub fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, dest) = (entry.path(), to.join(entry.file_name()));
        if fs::metadata(&source)?.is_dir() {
            copy_tree(&source, &dest)?;
        } else {
            fs::copy(&source, &dest)?;
        }
    }
    Ok(())
}
