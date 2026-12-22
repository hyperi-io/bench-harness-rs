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

use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use crate::error::Error;

/// The longest a running child goes unchecked. The first check comes at 1 ms and each wait doubles,
/// so 200 short processes don't take 200 of these.
const POLL: Duration = Duration::from_millis(50);
/// How long one build or bench run may take before its process group is killed.
pub const LIMIT: Duration = Duration::from_hours(24);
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

    /// Stops the caller once a signal has arrived.
    ///
    /// # Errors
    ///
    /// The signal that arrived.
    pub fn check(&self) -> Result<(), Error> {
        match self.0.load(Ordering::SeqCst) {
            0 => Ok(()),
            signal => Err(Error::Interrupted(i32::try_from(signal).unwrap_or(0))),
        }
    }

    /// Sleeps for `wait`, returning early when a signal arrives.
    ///
    /// # Errors
    ///
    /// The signal that arrived.
    pub fn sleep(&self, wait: Duration) -> Result<(), Error> {
        let end = Instant::now() + wait;
        loop {
            self.check()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(POLL));
        }
    }
}

/// `command` as a shell line shows it.
#[must_use]
pub fn shown(command: &Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs `command` in a process group of its own, killing the whole group when it runs past
/// [`LIMIT`] or `interrupt` records a signal.
///
/// # Errors
///
/// The child can't start or be waited on, ran past its time, or a signal stopped it.
pub fn run_group(command: &mut Command, interrupt: &Interrupt) -> Result<ExitStatus, Error> {
    let line = shown(command);
    command
        .process_group(0)
        .spawn()
        .map_err(Error::from_io)
        .and_then(|mut child| wait_group(&mut child, interrupt))
        .map_err(|why| why.context(&line))
}

/// [`run_group`] with nothing on the child's stdin, its stdout and stderr read as it runs.
///
/// # Errors
///
/// As [`run_group`], or a stream can't be read.
pub fn output_group(command: &mut Command, interrupt: &Interrupt) -> Result<Output, Error> {
    let line = shown(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(Error::from_io)
        .and_then(|mut child| {
            let stdout = read_all(child.stdout.take());
            let stderr = read_all(child.stderr.take());
            Ok(Output {
                status: wait_group(&mut child, interrupt)?,
                stdout: joined(stdout)?,
                stderr: joined(stderr)?,
            })
        })
        .map_err(|why| why.context(&line))
}

/// Reads `stream` to its end on a thread of its own, so a full pipe never stalls the child.
fn read_all<R: Read + Send + 'static>(stream: Option<R>) -> JoinHandle<io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stream) = stream {
            stream.read_to_end(&mut bytes)?;
        }
        Ok(bytes)
    })
}

fn joined(reader: JoinHandle<io::Result<Vec<u8>>>) -> Result<Vec<u8>, Error> {
    reader
        .join()
        .map_err(|_| Error::Failed("a stream reader panicked".to_owned()))?
        .map_err(Error::from_io)
}

/// Waits for `child`, the leader of its own group, killing the group past [`LIMIT`] or on a signal.
fn wait_group(child: &mut Child, interrupt: &Interrupt) -> Result<ExitStatus, Error> {
    let deadline = Instant::now() + LIMIT;
    let mut wait = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait().map_err(Error::from_io)? {
            return Ok(status);
        }
        let stop = interrupt.check().and_then(|()| {
            if Instant::now() < deadline {
                Ok(())
            } else {
                let hours = LIMIT.as_secs() / 3600;
                Err(Error::Failed(format!("ran past {hours}h")))
            }
        });
        if let Err(why) = stop {
            let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
            if let Some(group) = group {
                // Already gone is fine: the wait below reaps whatever is left.
                kill_process_group(group, Signal::KILL).ok();
            }
            child.wait().map_err(Error::from_io)?;
            return Err(why);
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(POLL);
    }
}
