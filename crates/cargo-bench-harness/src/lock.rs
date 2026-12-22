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
//! Every run on a host takes an exclusive lock on one fixed file. The checkout's lock file sits in
//! its git directory, because two commands building there would swap sources and benches under each
//! other. The kernel drops a lock when the process ends, however it ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::{Error, at};
use crate::group::Interrupt;

/// The lock file every run on a host meets on.
pub const LOCK_PATH: &str = "/run/lock/bench-harness.lock";
/// Another lock file, for a host with no `/run/lock` and for tests.
pub const LOCK_ENV: &str = "BENCH_HARNESS_LOCK";
/// The checkout's lock file, in its git directory.
pub const CHECKOUT_LOCK: &str = "bench-harness.lock";
/// How often a waiting run tries the lock again.
const POLL: Duration = Duration::from_millis(200);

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
    let (number, seconds) = match text.chars().last()? {
        's' => (&text[..text.len() - 1], 1),
        'm' => (&text[..text.len() - 1], 60),
        'h' => (&text[..text.len() - 1], 3600),
        _ => (text, 1),
    };
    let number: u64 = number.parse().ok()?;
    number.checked_mul(seconds).map(Duration::from_secs)
}

/// `wait` as people say it: whole minutes past the first, else seconds.
#[must_use]
pub fn spoken(wait: Duration) -> String {
    let seconds = wait.as_secs();
    if seconds > 60 && seconds.is_multiple_of(60) {
        format!("{} minutes", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

/// Refuses a lock file whose directory anyone may write without the sticky bit, where another
/// user could swap the file and split the lock.
fn check_dir(path: &Path) -> Result<(), Error> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mode = std::fs::metadata(dir)
        .map_err(at(dir))?
        .permissions()
        .mode();
    if mode & 0o002 != 0 && mode & 0o1000 == 0 {
        return Err(Error::Failed(format!(
            "{} is writable by anyone and not sticky, so another user could replace the lock",
            dir.display()
        )));
    }
    Ok(())
}

/// Opens the lock file, making it when it's missing. One another user made opens read-only,
/// which locks as well.
fn open(path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o666)
        .open(path)
        .or_else(|why| match why.kind() {
            io::ErrorKind::PermissionDenied => File::open(path),
            _ => Err(why),
        })
        .map_err(at(path))
}

/// An exclusive lock on one file, held until it drops.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
    acquired_at: String,
}

impl FileLock {
    /// Takes the lock at `path`, telling `say` once when it has to wait, for up to `wait`.
    ///
    /// # Errors
    ///
    /// A conflict when another process still holds it at the deadline, a signal, or a failure when
    /// the file can't be opened or locked or its directory is unsafe.
    pub fn acquire(
        path: &Path,
        wait: Duration,
        interrupt: &Interrupt,
        say: &dyn Fn(&str),
    ) -> Result<Self, Error> {
        check_dir(path)?;
        let file = open(path)?;
        let start = Instant::now();
        let mut told = false;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        file,
                        path: path.to_path_buf(),
                        acquired_at: jiff::Timestamp::now().to_string(),
                    });
                }
                Err(TryLockError::Error(why)) => return Err(at(path)(why)),
                Err(TryLockError::WouldBlock) => {}
            }
            let waited = start.elapsed();
            if waited >= wait {
                return Err(Error::Conflict(format!(
                    "another run holds {} and still held it after {}s",
                    path.display(),
                    waited.as_secs()
                )));
            }
            if !told {
                let most = spoken(wait);
                say(&format!(
                    "another run holds {}, waiting up to {most}",
                    path.display()
                ));
                told = true;
            }
            interrupt.sleep(POLL.min(wait.saturating_sub(waited)))?;
        }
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
            ("5\u{b5}", None),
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
