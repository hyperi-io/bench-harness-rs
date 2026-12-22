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

use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

/// How often a running child is checked.
const POLL: Duration = Duration::from_millis(50);
/// How long one build step may take.
pub const BUILD_LIMIT: Duration = Duration::from_hours(24);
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
    wait_group(&mut child, timeout, interrupt)
}

/// How a child in its own group ended, and what it printed.
#[derive(Debug)]
pub struct Captured {
    /// How it ended.
    pub ended: Ended,
    /// Its stdout.
    pub stdout: Vec<u8>,
    /// Its stderr.
    pub stderr: Vec<u8>,
}

/// [`run_group`] with the child's stdout and stderr read in full as it runs.
///
/// # Errors
///
/// The child can't start or be waited on, or a stream can't be read.
pub fn capture_group(
    command: &mut Command,
    timeout: Duration,
    interrupt: &Interrupt,
) -> io::Result<Captured> {
    captured(command, None, timeout, interrupt)
}

/// [`capture_group`] with `input` written to the child's stdin, which then closes.
///
/// # Errors
///
/// The child can't start or be waited on, or a stream can't be read.
pub fn feed_group(
    command: &mut Command,
    input: Vec<u8>,
    timeout: Duration,
    interrupt: &Interrupt,
) -> io::Result<Captured> {
    captured(command, Some(input), timeout, interrupt)
}

/// [`Command::output`] in a process group of its own, killed whole when `interrupt` records a
/// signal.
///
/// # Errors
///
/// The child can't start or be read, runs past [`BUILD_LIMIT`], or a signal stopped it.
pub fn output_group(command: &mut Command, interrupt: &Interrupt) -> io::Result<Output> {
    let captured = capture_group(command.stdin(Stdio::null()), BUILD_LIMIT, interrupt)?;
    match captured.ended {
        Ended::Exited(status) => Ok(Output {
            status,
            stdout: captured.stdout,
            stderr: captured.stderr,
        }),
        Ended::TimedOut => Err(io::Error::other(format!(
            "ran past {}h",
            BUILD_LIMIT.as_secs() / 3600
        ))),
        Ended::Interrupted(signal) => Err(io::Error::other(format!("stopped by signal {signal}"))),
    }
}

fn captured(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    interrupt: &Interrupt,
) -> io::Result<Captured> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let writer = child
        .stdin
        .take()
        .zip(input)
        .map(|(mut stdin, bytes)| std::thread::spawn(move || stdin.write_all(&bytes)));
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let ended = wait_group(&mut child, timeout, interrupt)?;
    // A child that exits without reading its input fails the write, and its exit says why.
    if let Some(writer) = writer {
        writer.join().ok();
    }
    Ok(Captured {
        ended,
        stdout: joined(stdout)?,
        stderr: joined(stderr)?,
    })
}

/// What a [`read_all`] thread read.
///
/// # Errors
///
/// The stream couldn't be read, or its reader panicked.
pub(crate) fn joined(reader: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
    reader
        .join()
        .map_err(|_| io::Error::other("a stream reader panicked"))?
}

/// Reads `stream` to its end on a thread of its own, so a full pipe never stalls the child.
pub(crate) fn read_all<R: Read + Send + 'static>(
    stream: Option<R>,
) -> JoinHandle<io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stream) = stream {
            stream.read_to_end(&mut bytes)?;
        }
        Ok(bytes)
    })
}

/// Waits for `child`, the leader of its own group, killing the group past `timeout` or on a
/// signal.
///
/// # Errors
///
/// The child can't be waited on.
pub(crate) fn wait_group(
    child: &mut Child,
    timeout: Duration,
    interrupt: &Interrupt,
) -> io::Result<Ended> {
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
