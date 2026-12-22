// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/sums.rs
// Purpose:   MD5SUMS over a bundle side, and the copy of a file or a tree
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! MD5SUMS over a bundle side, and the copy of a file or a tree.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};

use crate::error::{Error, at};

/// The checksum file each side holds.
pub const SUMS: &str = "MD5SUMS";

/// Every file under `dir`, relative to it and in path order.
///
/// # Errors
///
/// A directory can't be read, or an entry at any depth is a link or a special file, which no side
/// this tool builds holds.
fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(rel) = todo.pop() {
        for entry in fs::read_dir(dir.join(&rel))? {
            let entry = entry?;
            let (path, kind) = (rel.join(entry.file_name()), entry.file_type()?);
            if kind.is_dir() {
                todo.push(path);
            } else if kind.is_file() {
                found.push(path);
            } else {
                let why = format!("{} is a link or a special file", path.display());
                return Err(io::Error::other(why));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn md5_of(path: &Path) -> io::Result<String> {
    let mut file = BufReader::with_capacity(1 << 16, File::open(path)?);
    let mut md5 = Md5::new();
    loop {
        let read = file.fill_buf()?;
        if read.is_empty() {
            break;
        }
        md5.update(read);
        let read = read.len();
        file.consume(read);
    }
    let digest: [u8; 16] = md5.finalize().into();
    Ok(format!("{:032x}", u128::from_be_bytes(digest)))
}

/// Writes `dir`'s MD5SUMS, one `<md5>  <path>` line a file as `md5sum` prints it.
///
/// # Errors
///
/// A file can't be read, one is a link or a special file, or the sums can't be written.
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

/// Each file of `dir` that isn't as its MD5SUMS has it, one the sums don't list included, the first
/// link or special file there, or the sums themselves when there are none.
#[must_use]
pub fn check_sums(dir: &Path) -> Vec<String> {
    let found = match files(dir) {
        Ok(found) => found,
        Err(why) => return vec![why.to_string()],
    };
    let Ok(text) = fs::read(dir.join(SUMS)) else {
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

/// Copies the file or the tree at `from` to `to`, making the directories above it, and follows
/// symlinks so the copy holds none.
///
/// # Errors
///
/// A file can't be read or written, or a symlink leads nowhere.
pub fn copy(from: &Path, to: &Path) -> Result<(), Error> {
    if from.is_dir() {
        fs::create_dir_all(to).map_err(at(to))?;
        for entry in fs::read_dir(from).map_err(at(from))? {
            let entry = entry.map_err(at(from))?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir).map_err(at(dir))?;
    }
    fs::copy(from, to).map_err(at(from))?;
    Ok(())
}
