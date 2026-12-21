// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/bundle/sums.rs
// Purpose:   MD5SUMS over a bundle side, the fixture fingerprint and the tree copy
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! MD5SUMS over a bundle side, the fixture fingerprint, and the copy that fills both.

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use md5::Md5;
use sha2::{Digest, Sha256};

/// The checksum file each side holds.
pub const SUMS: &str = "MD5SUMS";

/// Lower-case hex of `bytes`.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    text
}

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
            } else if fs::metadata(dir.join(&path)).is_ok_and(|meta| meta.is_file()) {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// A sha256 over each file's relative path and its content's sha256, in path order.
///
/// # Errors
///
/// A file or directory can't be read.
pub fn fingerprint(dir: &Path) -> io::Result<String> {
    let mut digest = Sha256::new();
    for path in files(dir)? {
        digest.update(path.as_os_str().as_bytes());
        digest.update(Sha256::digest(fs::read(dir.join(&path))?));
    }
    Ok(hex(&digest.finalize()))
}

/// The lower-case hex MD5 of the file at `path`.
///
/// # Errors
///
/// The file can't be read.
pub fn md5_of(path: &Path) -> io::Result<String> {
    Ok(hex(&Md5::digest(fs::read(path)?)))
}

/// One `<md5>  <prefix>/<path>` line, as `md5sum` prints it, for each file under `dir` but `skip`,
/// in path order. `dir` may be a file, which is one line named `prefix`.
///
/// # Errors
///
/// A file or directory can't be read.
pub fn md5_lines(dir: &Path, prefix: &Path, skip: &Path) -> io::Result<Vec<u8>> {
    let named: Vec<(PathBuf, PathBuf)> = if fs::metadata(dir)?.is_dir() {
        files(dir)?
            .into_iter()
            .filter(|path| path != skip)
            .map(|path| (dir.join(&path), prefix.join(path)))
            .collect()
    } else {
        vec![(dir.to_path_buf(), prefix.to_path_buf())]
    };
    let mut text = Vec::new();
    for (path, name) in named {
        text.extend_from_slice(md5_of(&path)?.as_bytes());
        text.extend_from_slice(b"  ");
        text.extend_from_slice(name.as_os_str().as_bytes());
        text.push(b'\n');
    }
    Ok(text)
}

/// Writes `dir`'s MD5SUMS, one `<md5>  <path>` line a file but itself.
///
/// # Errors
///
/// A file can't be read or the sums can't be written.
pub fn write_sums(dir: &Path) -> io::Result<()> {
    let text = md5_lines(dir, Path::new(""), Path::new(SUMS))?;
    fs::write(dir.join(SUMS), text)
}

/// Each file `dir`'s MD5SUMS lists that is missing or changed, as `<dir name>/<path>`, or one
/// entry saying the sums are missing.
#[must_use]
pub fn check_sums(dir: &Path) -> Vec<String> {
    let side = super::name_of(dir);
    let Ok(text) = fs::read(dir.join(SUMS)) else {
        return vec![format!("{side}: no {SUMS}")];
    };
    let mut bad = Vec::new();
    for line in text
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let (expected, name) = line
            .windows(2)
            .position(|pair| pair == b"  ")
            .map_or((line, &[][..]), |at| (&line[..at], &line[at + 2..]));
        let path = dir.join(std::ffi::OsStr::from_bytes(name));
        if !path.is_file() || md5_of(&path).ok().as_deref().map(str::as_bytes) != Some(expected) {
            bad.push(format!("{side}/{}", String::from_utf8_lossy(name)));
        }
    }
    bad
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
