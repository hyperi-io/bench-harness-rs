// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/error.rs
// Purpose:   Why a command stopped, and the exit code each reason has
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Why a command stopped, and the exit code each reason has.

use std::io;
use std::path::Path;

use thiserror::Error;

/// Why a command stopped.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum Error {
    /// A build, a read or a check failed.
    #[error("{0}")]
    Failed(String),
    /// The command line asked for something this command can't do.
    #[error("{0}")]
    Usage(String),
    /// A bundle, a side or a revision doesn't exist.
    #[error("{0}")]
    NotFound(String),
    /// perf may not count here.
    #[error("{0}")]
    Permission(String),
    /// Another run held the host past `--lock-wait`, or `--out` holds something else.
    #[error("{0}")]
    Conflict(String),
    /// A signal stopped it after its children were killed: its number.
    #[error("stopped by signal {0}")]
    Interrupted(i32),
}

impl From<String> for Error {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl Error {
    /// An I/O error as a failure.
    #[must_use]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "`map_err` hands it over by value"
    )]
    pub fn from_io(why: io::Error) -> Self {
        Self::Failed(why.to_string())
    }

    /// A measured program's failure, for want of permission where its `stderr` names the setting that
    /// stops perf counting.
    #[must_use]
    pub fn of_program(why: String, stderr: &str) -> Self {
        if stderr.contains("perf_event_paranoid") {
            Self::Permission(why)
        } else {
            Self::Failed(why)
        }
    }

    /// The name `-o json` reports it under.
    #[must_use]
    pub const fn error_type(&self) -> &'static str {
        match self {
            Self::Failed(_) => "failed",
            Self::Usage(_) => "usage",
            Self::NotFound(_) => "not_found",
            Self::Permission(_) => "permission",
            Self::Conflict(_) => "conflict",
            Self::Interrupted(_) => "interrupted",
        }
    }

    /// The process exit code: 1 to 5, or 128 and the signal's number.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Failed(_) => 1,
            Self::Usage(_) => 2,
            Self::NotFound(_) => 3,
            Self::Permission(_) => 4,
            Self::Conflict(_) => 5,
            Self::Interrupted(signal) => u8::try_from(128 + signal).unwrap_or(u8::MAX),
        }
    }

    /// What to do about it.
    #[must_use]
    pub const fn suggestion(&self) -> &'static str {
        match self {
            Self::Failed(_) => "fix what the message names, then run it again",
            Self::Usage(_) => "see --help",
            Self::NotFound(_) => "build a bundle with `ab build`, or name what exists",
            Self::Permission(_) => "lower kernel.perf_event_paranoid to 2 or under",
            Self::Conflict(_) => {
                "wait for the other run or raise --lock-wait, or name another --out"
            }
            Self::Interrupted(_) => "run it again",
        }
    }

    /// Whether running the same command again could work.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::Conflict(_) | Self::Interrupted(_))
    }

    /// A failure's message with `context` ahead of it. Any other reason stays as it is.
    #[must_use]
    pub fn context(self, context: &str) -> Self {
        match self {
            Self::Failed(why) => Self::Failed(format!("{context}: {why}")),
            other => other,
        }
    }
}

/// An I/O error on `path`, as a failure that names it.
pub fn at(path: &Path) -> impl Fn(io::Error) -> Error + '_ {
    move |why| Error::Failed(format!("{}: {why}", path.display()))
}
