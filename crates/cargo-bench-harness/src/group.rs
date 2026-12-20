// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/group.rs
// Purpose:   A child in its own process group, killed whole on a timeout or an interrupt
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A child in its own process group, killed whole on a timeout or an interrupt.
//!
//! A terminal's Ctrl-C reaches the foreground group only, and a `kill` reaches one process, so a
//! child's own group outlives this process unless it's killed here. The lock goes with this
//! process when it exits.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

/// How often a running child is checked.
const POLL: Duration = Duration::from_millis(50);
/// The signals that stop a run: Ctrl-C, `kill` and a closed terminal.
const STOPS: [Signal; 3] = [Signal::INT, Signal::TERM, Signal::HUP];

/// The last stopping signal this process received, 0 for none.
#[derive(Clone, Debug, Default)]
pub struct Interrupt(Arc<AtomicUsize>);

impl Interrupt {
    /// Records SIGINT, SIGTERM and SIGHUP from now on, rather than dying on them.
    ///
    /// # Errors
    ///
    /// A handler can't be registered.
    pub fn install() -> io::Result<Self> {
        let flag = Arc::new(AtomicUsize::new(0));
        for signal in STOPS {
            let value = usize::try_from(signal.as_raw()).map_err(io::Error::other)?;
            signal_hook::flag::register_usize(signal.as_raw(), Arc::clone(&flag), value)?;
        }
        Ok(Self(flag))
    }

    /// The signal received, `None` before one.
    #[must_use]
    pub fn signal(&self) -> Option<i32> {
        match self.0.load(Ordering::SeqCst) {
            0 => None,
            signal => i32::try_from(signal).ok(),
        }
    }

    /// Sleeps for `wait`, returning early with the signal when one arrives.
    ///
    /// # Errors
    ///
    /// The signal that arrived.
    pub fn sleep(&self, wait: Duration) -> Result<(), i32> {
        let end = Instant::now() + wait;
        loop {
            if let Some(signal) = self.signal() {
                return Err(signal);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(POLL));
        }
    }
}

/// How a child in its own group ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It exited by itself.
    Exited(ExitStatus),
    /// It ran past its time and its group was killed.
    TimedOut,
    /// A stopping signal arrived and its group was killed.
    Interrupted(i32),
}

/// Runs `command` in a process group of its own, killing the whole group when it runs past
/// `timeout` or `interrupt` records a signal.
///
/// # Errors
///
/// The child can't start or be waited on.
pub fn run_group(
    command: &mut Command,
    timeout: Duration,
    interrupt: &Interrupt,
) -> io::Result<Ended> {
    let mut child = command.process_group(0).spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Ended::Exited(status));
        }
        let ended = match interrupt.signal() {
            Some(signal) => Some(Ended::Interrupted(signal)),
            None if Instant::now() >= deadline => Some(Ended::TimedOut),
            None => None,
        };
        if let Some(ended) = ended {
            let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
            if let Some(group) = group {
                // Already gone is fine: the wait below reaps whatever is left.
                kill_process_group(group, Signal::KILL).ok();
            }
            child.wait()?;
            return Ok(ended);
        }
        std::thread::sleep(POLL);
    }
}
