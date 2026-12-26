// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/git.rs
// Purpose:   The git calls a build makes: commits, committed files, archives, snapshots
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The git calls a build makes, through the system `git`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use tar::Archive;

/// The identity a working-tree commit is made under, so a host with no git identity can make one.
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "bench-harness"),
    ("GIT_AUTHOR_EMAIL", "bench-harness@localhost"),
    ("GIT_COMMITTER_NAME", "bench-harness"),
    ("GIT_COMMITTER_EMAIL", "bench-harness@localhost"),
];

/// The working tree as a commit.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    /// The commit holding the working tree, `HEAD` itself when nothing differs.
    pub commit: String,
    /// `HEAD`.
    pub parent: String,
    /// The working tree's tree id.
    pub tree: String,
    /// Whether the working tree differs from `HEAD`.
    pub dirty: bool,
}

/// A repository, a project in it and the `git` that reads them.
#[derive(Clone, Copy, Debug)]
pub struct Git<'a> {
    program: &'a Path,
    repo: &'a Path,
    /// The project's folder in `repo`, empty at the top.
    folder: &'a Path,
}

impl<'a> Git<'a> {
    /// `program` working in `repo`, on the project at `project`.
    #[must_use]
    pub fn new(program: &'a Path, repo: &'a Path, project: &'a Path) -> Self {
        Self {
            program,
            repo,
            folder: project.strip_prefix(repo).unwrap_or_else(|_| Path::new("")),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.program);
        command.current_dir(self.repo);
        command
    }

    /// The raw stdout of a call that exited 0.
    fn stdout(&self, args: &[&str]) -> Option<String> {
        let out = self.command().args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn text(&self, args: &[&str]) -> Option<String> {
        self.stdout(args).map(|text| text.trim().to_owned())
    }

    /// The top directory of the repository holding `dir`, `None` outside one.
    #[must_use]
    pub fn top_level(program: &Path, dir: &Path) -> Option<PathBuf> {
        Git::new(program, dir, dir)
            .text(&["rev-parse", "--show-toplevel"])
            .map(PathBuf::from)
    }

    fn id(&self, object: &str) -> Option<String> {
        self.text(&["rev-parse", "--verify", "--quiet", object])
    }

    /// The full id of the commit `rev` names, `None` when it names none.
    #[must_use]
    pub fn commit(&self, rev: &str) -> Option<String> {
        self.id(&format!("{rev}^{{commit}}"))
    }

    /// The text of the project's `file` at `commit`, `None` when the commit has no such file.
    #[must_use]
    pub fn show(&self, commit: &str, file: &str) -> Option<String> {
        let path = self.folder.join(file);
        self.stdout(&["show", &format!("{commit}:{}", path.display())])
    }

    /// Writes the repository's tree at `commit` into `dest`, each file dated now, and returns the
    /// project's directory there.
    ///
    /// git archive dates every file at its commit, which would make a later revision's source look
    /// older than an earlier one's build output, and cargo would reuse that output.
    ///
    /// # Errors
    ///
    /// git can't start or exits non-zero, a file can't be written, or `commit` has no project there.
    pub fn extract(&self, commit: &str, dest: &Path) -> Result<PathBuf, String> {
        let failed = |why: &str| format!("git archive {commit}: {why}");
        let mut child = self
            .command()
            .args(["archive", "--format=tar", commit])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|why| failed(&why.to_string()))?;
        let unpacked = child.stdout.take().map_or(Ok(()), |stream| {
            let mut archive = Archive::new(stream);
            archive.set_preserve_mtime(false);
            archive.unpack(dest)
        });
        let status = child.wait().map_err(|why| failed(&why.to_string()))?;
        if !status.success() {
            return Err(failed(&status.to_string()));
        }
        unpacked.map_err(|why| failed(&why.to_string()))?;
        // Below the top, cargo run in a folder with no manifest builds the package above it.
        let manifest = self.folder.join("Cargo.toml");
        let there = self.folder.as_os_str().is_empty() || dest.join(&manifest).is_file();
        let missing = || format!("{commit} has no {}", manifest.display());
        there.then(|| dest.join(self.folder)).ok_or_else(missing)
    }

    /// The pathspec that leaves `dir` out of a snapshot, `None` outside the repo or where git ignores
    /// it already: `git add` refuses a pathspec that names an ignored path, an exclude included.
    fn without(&self, dir: &Path) -> Option<String> {
        let inside = dir.strip_prefix(self.repo).ok()?;
        let path = inside.to_str().filter(|path| !path.is_empty())?;
        let ignored = self.stdout(&["check-ignore", "--quiet", "--", path]);
        ignored
            .is_none()
            .then(|| format!(":(exclude,literal){path}"))
    }

    /// The working tree, untracked files included and ignored ones and `out` left out, as a commit
    /// on `HEAD`. It's built in a new index at `index`, so the repo's own is never read or written.
    ///
    /// # Errors
    ///
    /// The repo has no `HEAD` commit, or a git call fails.
    pub fn snapshot(&self, index: &Path, out: Option<&Path>) -> Result<Snapshot, String> {
        let parent = self
            .commit("HEAD")
            .ok_or_else(|| "the working tree has no HEAD commit".to_owned())?;
        let exclude = out.and_then(|out| self.without(out));
        let indexed = |args: &[&str]| -> Result<String, String> {
            let failed = |why: &str| format!("git {}: {why}", args.join(" "));
            let out = self
                .command()
                .env("GIT_INDEX_FILE", index)
                .envs(IDENTITY)
                .args(args)
                .output()
                .map_err(|why| failed(&why.to_string()))?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
            } else {
                Err(failed(String::from_utf8_lossy(&out.stderr).trim()))
            }
        };
        indexed(&["read-tree", "HEAD"])?;
        let mut add = vec!["add", "-A", "--", "."];
        add.extend(exclude.as_deref());
        indexed(&add)?;
        let tree = indexed(&["write-tree"])?;
        let dirty = self.id(&format!("{parent}^{{tree}}")).as_ref() != Some(&tree);
        let commit = if dirty {
            indexed(&[
                "commit-tree",
                "--no-gpg-sign",
                &tree,
                "-p",
                &parent,
                "-m",
                "bench-harness: the working tree",
            ])?
        } else {
            parent.clone()
        };
        Ok(Snapshot {
            commit,
            parent,
            tree,
            dirty,
        })
    }
}
