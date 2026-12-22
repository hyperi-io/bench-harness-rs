// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/lock.rs
// Purpose:   The host-wide lock a command measures under, and the checkout's it builds under
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The two locks a command holds: the host's while it warms or measures, and its checkout's from its
//! first build until it ends.
//!
//! Every client of a host takes an exclusive lock on one fixed file, so two ssh aliases of one host,
//! and a direct and a remote client, all meet on it. The checkout's lock file sits in its git
//! directory, because two commands building there would swap sources and benches under each other.
//! The kernel drops a lock when the process ends, however it ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The lock file every client of a host meets on.
pub const LOCK_PATH: &str = "/run/lock/bench-harness.lock";
/// Another lock file, for a host with no `/run/lock` and for tests.
pub const LOCK_ENV: &str = "BENCH_HARNESS_LOCK";
/// The checkout's lock file, in its git directory.
pub const CHECKOUT_LOCK: &str = "bench-harness.lock";
/// How often a waiting client tries the lock again.
const POLL: Duration = Duration::from_millis(200);

/// Why the lock wasn't taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockError {
    /// Another process held it past the wait.
    Held {
        /// The lock file.
        path: PathBuf,
        /// How long this client waited.
        waited: Duration,
    },
    /// The lock file can't be opened or locked, or sits where anyone could replace it.
    Failed(String),
    /// A stopping signal arrived during the wait, its number.
    Interrupted(i32),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held { path, waited } => write!(
                f,
                "another run holds {} and still held it after {}s",
                path.display(),
                waited.as_secs()
            ),
            Self::Failed(why) => f.write_str(why),
            Self::Interrupted(signal) => write!(f, "stopped by signal {signal}"),
        }
    }
}

impl std::error::Error for LockError {}

/// The lock file: `$BENCH_HARNESS_LOCK` when set, else [`LOCK_PATH`].
#[must_use]
pub fn lock_path() -> PathBuf {
    std::env::var_os(LOCK_ENV)
        .filter(|path| !path.is_empty())
        .map_or_else(|| PathBuf::from(LOCK_PATH), PathBuf::from)
}

/// A duration as `90`, `90s`, `15m` or `1h`, `None` for anything else.
#[must_use]
pub fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().last()? {
        (at, 's' | 'm' | 'h') => (&text[..at], &text[at..]),
        _ => (text, "s"),
    };
    let number: u64 = number.parse().ok()?;
    let seconds = match unit {
        "m" => number.checked_mul(60)?,
        "h" => number.checked_mul(3600)?,
        _ => number,
    };
    Some(Duration::from_secs(seconds))
}

/// Refuses a lock file whose directory anyone may write without the sticky bit, where another
/// user could swap the file and split the lock.
fn check_dir(path: &Path) -> Result<(), LockError> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mode = std::fs::metadata(dir)
        .map_err(|why| LockError::Failed(format!("{}: {why}", dir.display())))?
        .permissions()
        .mode();
    if mode & 0o002 != 0 && mode & 0o1000 == 0 {
        return Err(LockError::Failed(format!(
            "{} is writable by anyone and not sticky, so another user could replace the lock",
            dir.display()
        )));
    }
    Ok(())
}

/// Opens the lock file, making it when it's missing. One another user made opens read-only,
/// which locks as well.
fn open(path: &Path) -> Result<File, LockError> {
    let made = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o666)
        .open(path);
    match made {
        Ok(file) => Ok(file),
        Err(why) if why.kind() == io::ErrorKind::PermissionDenied => {
            File::open(path).map_err(|why| LockError::Failed(format!("{}: {why}", path.display())))
        }
        Err(why) => Err(LockError::Failed(format!("{}: {why}", path.display()))),
    }
}

/// An exclusive lock on one file, held until it drops.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
    acquired_at: String,
}

impl FileLock {
    /// Takes the lock at `path`, trying again every 200 ms for up to `wait`. `sleep` waits between
    /// tries and stops the wait with a signal.
    ///
    /// # Errors
    ///
    /// [`LockError::Held`] when another process still holds it at the deadline,
    /// [`LockError::Interrupted`] when `sleep` stops, else [`LockError::Failed`] when the file can't
    /// be opened or locked or its directory is unsafe.
    pub fn acquire(
        path: &Path,
        wait: Duration,
        mut sleep: impl FnMut(Duration) -> Result<(), i32>,
    ) -> Result<Self, LockError> {
        check_dir(path)?;
        let file = open(path)?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        file,
                        path: path.to_path_buf(),
                        acquired_at: jiff::Timestamp::now().to_string(),
                    });
                }
                Err(TryLockError::WouldBlock) => {
                    let waited = start.elapsed();
                    if waited >= wait {
                        return Err(LockError::Held {
                            path: path.to_path_buf(),
                            waited,
                        });
                    }
                    sleep(POLL.min(wait.saturating_sub(waited))).map_err(LockError::Interrupted)?;
                }
                Err(TryLockError::Error(why)) => {
                    return Err(LockError::Failed(format!("{}: {why}", path.display())));
                }
            }
        }
    }

    /// The lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Releases the lock and returns the run record's `lock` field: the path and when it was taken
    /// and released.
    #[must_use]
    pub fn release(self) -> Value {
        let record = json!({
            "path": self.path,
            "acquired_at": self.acquired_at,
            "released_at": jiff::Timestamp::now().to_string(),
        });
        drop(self.file);
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_is_seconds_minutes_or_hours() {
        let cases = [
            ("90", Some(90)),
            ("90s", Some(90)),
            ("15m", Some(900)),
            ("1h", Some(3600)),
            (" 0s ", Some(0)),
            ("", None),
            ("m", None),
            ("1.5m", None),
            ("-1", None),
            ("5d", None),
        ];
        for (text, want) in cases {
            assert_eq!(
                parse_duration(text),
                want.map(Duration::from_secs),
                "{text:?}"
            );
        }
    }
}
