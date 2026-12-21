// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/remote/ssh.rs
// Purpose:   The ssh, rsync and git push calls remote makes
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The ssh, rsync and `git push` calls `remote` makes. ssh runs in batch mode, so a host that would
//! prompt fails instead of waiting, and every call runs in a process group a signal kills whole.

use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::group::{Captured, Ended, Interrupt, capture_group, feed_group};

/// The ssh command `remote` runs, split on whitespace, else `ssh`.
pub const SSH_ENV: &str = "BENCH_HARNESS_SSH";
/// How long one staging call may take.
const STEP_LIMIT: Duration = Duration::from_hours(4);

/// Why a call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The host couldn't be reached, or the connection dropped.
    Transport(String),
    /// The call ran and failed.
    Failed(String),
    /// A signal arrived: its number.
    Interrupted(i32),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(why) | Self::Failed(why) => f.write_str(why),
            Self::Interrupted(signal) => write!(f, "stopped by signal {signal}"),
        }
    }
}

impl std::error::Error for Fault {}

/// `text` as one word of a POSIX shell line.
#[must_use]
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A path on the host as a shell word, `~` and a leading `~/` taken as the home directory.
#[must_use]
pub fn home_quoted(path: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => "\"$HOME\"".to_owned(),
        Some(rest) if rest.starts_with('/') => format!("\"$HOME\"{}", quote(rest)),
        _ => quote(path),
    }
}

/// A host reached over ssh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    ssh: Vec<String>,
    destination: String,
}

impl Link {
    /// `destination` reached by the `ssh` command line given, else `ssh`, in batch mode.
    #[must_use]
    pub fn new(ssh: Option<&str>, destination: &str) -> Self {
        let mut ssh: Vec<String> = ssh
            .map(|line| line.split_whitespace().map(str::to_owned).collect())
            .filter(|words: &Vec<String>| !words.is_empty())
            .unwrap_or_else(|| vec!["ssh".to_owned()]);
        ssh.extend(["-o".to_owned(), "BatchMode=yes".to_owned()]);
        Self {
            ssh,
            destination: destination.to_owned(),
        }
    }

    /// The ssh command as one line, as rsync's `-e` and `GIT_SSH_COMMAND` take it.
    #[must_use]
    pub fn line(&self) -> String {
        self.ssh.join(" ")
    }

    /// `path` on the host as rsync and git name it.
    #[must_use]
    pub fn at(&self, path: &str) -> String {
        format!("{}:{path}", self.destination)
    }

    /// ssh running `line` through the host's login shell.
    #[must_use]
    pub fn command(&self, line: &str) -> Command {
        let mut command = Command::new(&self.ssh[0]);
        command
            .args(&self.ssh[1..])
            .arg(&self.destination)
            .arg(line);
        command
    }

    /// `script` run by `sh -s` on the host, fed on its stdin so no length limit applies. Returns
    /// its stdout.
    ///
    /// # Errors
    ///
    /// ssh can't reach the host (its exit 255), the script fails, or a signal arrives.
    pub fn script(&self, script: &str, interrupt: &Interrupt) -> Result<String, Fault> {
        let captured = feed_group(
            &mut self.command("sh -s"),
            script.as_bytes().to_vec(),
            STEP_LIMIT,
            interrupt,
        );
        finished("ssh", captured, |code, _| code == 255)
            .map(|stdout| String::from_utf8_lossy(&stdout).into_owned())
    }

    /// rsync of `from` to `to`, one of them [`at`](Self::at) the host, each file compared by its
    /// content and symlinks copied as what they name.
    ///
    /// # Errors
    ///
    /// The host can't be reached (rsync's 12 or 255), rsync fails, or a signal arrives.
    pub fn rsync(&self, from: &str, to: &str, interrupt: &Interrupt) -> Result<(), Fault> {
        let mut command = Command::new("rsync");
        command.args([
            "-a",
            "--checksum",
            "--copy-links",
            "-e",
            &self.line(),
            from,
            to,
        ]);
        finished(
            "rsync",
            capture_group(&mut command, STEP_LIMIT, interrupt),
            |code, _| matches!(code, 12 | 255),
        )
        .map(drop)
    }

    /// `git push --force` of `refspecs` from the repo at `repo` to the bare repository `store` on
    /// the host.
    ///
    /// # Errors
    ///
    /// The host can't be reached, the push fails, or a signal arrives.
    pub fn push(
        &self,
        git: &Path,
        repo: &Path,
        store: &str,
        refspecs: &[String],
        interrupt: &Interrupt,
    ) -> Result<(), Fault> {
        let mut command = Command::new(git);
        command
            .current_dir(repo)
            .env("GIT_SSH_COMMAND", self.line())
            .args(["push", "--quiet", "--force", "--no-verify", &self.at(store)])
            .args(refspecs);
        finished(
            "git push",
            capture_group(&mut command, STEP_LIMIT, interrupt),
            |code, stderr| code == 128 && stderr.contains("Could not read from remote repository"),
        )
        .map(drop)
    }
}

/// A call's stdout once it exited 0. `transport` tells a lost host from a failed call by the exit
/// code and stderr.
fn finished(
    what: &str,
    captured: io::Result<Captured>,
    transport: impl Fn(i32, &str) -> bool,
) -> Result<Vec<u8>, Fault> {
    let captured = captured.map_err(|why| Fault::Failed(format!("{what}: {why}")))?;
    let stderr = String::from_utf8_lossy(&captured.stderr).trim().to_owned();
    match captured.ended {
        Ended::Exited(status) if status.success() => Ok(captured.stdout),
        Ended::Exited(status) => {
            let code = status.code().unwrap_or(-1);
            let why = format!("{what} exited {code}: {stderr}");
            Err(if transport(code, &stderr) {
                Fault::Transport(why)
            } else {
                Fault::Failed(why)
            })
        }
        Ended::TimedOut => Err(Fault::Failed(format!(
            "{what} ran past {}h",
            STEP_LIMIT.as_secs() / 3600
        ))),
        Ended::Interrupted(signal) => Err(Fault::Interrupted(signal)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_quoted_for_the_hosts_shell_and_home_expands() {
        for (text, quoted, homed) in [
            ("plain", "'plain'", "'plain'"),
            ("it's", r"'it'\''s'", r"'it'\''s'"),
            ("~", "'~'", "\"$HOME\""),
            ("~/.cache/b h", "'~/.cache/b h'", "\"$HOME\"'/.cache/b h'"),
            ("~user/x", "'~user/x'", "'~user/x'"),
            ("/abs", "'/abs'", "'/abs'"),
        ] {
            assert_eq!(
                (quote(text), home_quoted(text)),
                (quoted.to_owned(), homed.to_owned())
            );
        }
    }

    #[test]
    fn the_ssh_line_comes_from_the_environment_in_batch_mode() {
        for (given, want) in [
            (None, "ssh -o BatchMode=yes"),
            (Some("  "), "ssh -o BatchMode=yes"),
            (Some("ssh -F /c"), "ssh -F /c -o BatchMode=yes"),
        ] {
            let link = Link::new(given, "quiet");
            assert_eq!(
                (link.line(), link.at("/w")),
                (want.to_owned(), "quiet:/w".to_owned())
            );
        }
        let shown: Vec<String> = Link::new(Some("ssh -F /c"), "quiet")
            .command("sh -s")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(shown, ["-F", "/c", "-o", "BatchMode=yes", "quiet", "sh -s"]);
    }
}
