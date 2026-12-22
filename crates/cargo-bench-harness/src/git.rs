// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/git.rs
// Purpose:   The git calls a bundle build makes: commits, committed files, archives, snapshots
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The git calls a bundle build makes, through the system `git`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The identity a working-tree commit is made under, so a host with no git identity can make one.
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "bench-harness"),
    ("GIT_AUTHOR_EMAIL", "bench-harness@localhost"),
    ("GIT_COMMITTER_NAME", "bench-harness"),
    ("GIT_COMMITTER_EMAIL", "bench-harness@localhost"),
];

/// The working tree as a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// A repository and the `git` that reads it.
#[derive(Clone, Copy, Debug)]
pub struct Git<'a> {
    program: &'a Path,
    repo: &'a Path,
}

impl<'a> Git<'a> {
    /// `program` working in `repo`.
    #[must_use]
    pub const fn new(program: &'a Path, repo: &'a Path) -> Self {
        Self { program, repo }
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
        Git::new(program, dir)
            .text(&["rev-parse", "--show-toplevel"])
            .map(PathBuf::from)
    }

    /// Where git keeps `name` for this checkout, inside its git directory, `None` outside one.
    #[must_use]
    pub fn own_path(&self, name: &str) -> Option<PathBuf> {
        self.text(&["rev-parse", "--git-path", name])
            .map(|path| self.repo.join(path))
    }

    /// The full id of the commit `rev` names, `None` when it names none.
    #[must_use]
    pub fn commit(&self, rev: &str) -> Option<String> {
        self.text(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
    }

    /// Whether git ignores `path`, relative to the repo.
    #[must_use]
    pub fn ignored(&self, path: &str) -> bool {
        self.stdout(&["check-ignore", "--quiet", "--", path])
            .is_some()
    }

    /// The text of `path` at `commit`, `None` when the commit has no such file.
    #[must_use]
    pub fn show(&self, commit: &str, path: &str) -> Option<String> {
        self.stdout(&["show", &format!("{commit}:{path}")])
    }

    /// The id of the tree or blob at `path` in `commit`, the root tree for an empty path.
    #[must_use]
    pub fn tree_id(&self, commit: &str, path: &str) -> Option<String> {
        self.text(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{commit}:{path}"),
        ])
    }

    /// `git archive` of `commit` as a tar stream, handed to `read`.
    ///
    /// # Errors
    ///
    /// git can't start or exits non-zero, or `read` fails.
    pub fn archive<T>(
        &self,
        commit: &str,
        read: impl FnOnce(&mut dyn Read) -> Result<T, String>,
    ) -> Result<T, String> {
        let failed = || format!("git archive {commit} failed");
        let mut child = self
            .command()
            .args(["archive", "--format=tar", commit])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|why| format!("{}: {why}", failed()))?;
        let Some(mut stream) = child.stdout.take() else {
            return Err(failed());
        };
        let read = read(&mut stream);
        // Closed first, so a git still writing after a failed read stops rather than blocks.
        drop(stream);
        let status = child.wait().map_err(|why| format!("{}: {why}", failed()))?;
        if !status.success() {
            return Err(failed());
        }
        read
    }

    /// The working tree, untracked files included and ignored ones left out, as a commit on
    /// `HEAD`. It's built in a private index, so the repo's own index is never read or written.
    ///
    /// `excludes` are pathspecs left out of it.
    ///
    /// # Errors
    ///
    /// The repo has no `HEAD` commit, or a git call fails.
    pub fn snapshot(&self, excludes: &[String]) -> Result<Snapshot, String> {
        let parent = self
            .commit("HEAD")
            .ok_or_else(|| "the working tree has no HEAD commit".to_owned())?;
        let index = self
            .own_path(&format!("bench-harness-{}.index", std::process::id()))
            .ok_or_else(|| "git can't name a private index".to_owned())?;
        let snapshot = self.snapshot_into(&index, excludes, parent);
        fs::remove_file(&index).ok();
        snapshot
    }

    fn snapshot_into(
        &self,
        index: &Path,
        excludes: &[String],
        parent: String,
    ) -> Result<Snapshot, String> {
        let indexed = |args: &[&str]| -> Result<String, String> {
            let out = self
                .command()
                .env("GIT_INDEX_FILE", index)
                .envs(IDENTITY)
                .args(args)
                .output()
                .map_err(|why| format!("git {}: {why}", args.join(" ")))?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
            } else {
                Err(format!(
                    "git {} failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        };
        indexed(&["read-tree", "HEAD"])?;
        let mut add = vec!["add", "-A", "--", "."];
        add.extend(excludes.iter().map(String::as_str));
        indexed(&add)?;
        let tree = indexed(&["write-tree"])?;
        let head_tree = self
            .tree_id(&parent, "")
            .ok_or_else(|| "git can't read HEAD's tree".to_owned())?;
        let dirty = tree != head_tree;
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
