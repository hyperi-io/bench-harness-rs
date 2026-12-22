// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/perf_stat.rs
// Purpose:   One run of an example's arm counted by perf stat or Callgrind, or timed
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! One run of an example's arm, `<exe> <arm> <n>`: counted by `perf stat`, counted under
//! Callgrind, or timed.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use super::{measured, run_out};
use crate::error::Error;
use crate::group::{Interrupt, shown};

/// The event a count reads by default.
pub const INSTRUCTIONS: &str = "instructions:u";
/// The events `--side` reads beside the instructions.
pub const SIDE_EVENTS: [&str; 2] = ["cycles:u", "branch-misses:u"];

/// Whether perf's line for `name` counts `event`: the event as asked, or its name without the
/// modifiers as one whole part of `name`, so `instructions` never takes in `branch-instructions`.
#[must_use]
pub fn counts_event(name: &str, event: &str) -> bool {
    let stem = event.split(':').next().unwrap_or_default();
    name == event || name.split(['/', ':']).any(|part| part == stem)
}

/// Each of `events`' count in perf stat's `-x,` output, in the order asked.
///
/// A hybrid CPU prints a line a core type, such as `cpu_core/instructions/u`, and the type the run
/// wasn't on `<not counted>`, so the lines add. A line counted over part of the run was scaled up
/// from it, which a pin prevents.
///
/// # Errors
///
/// A count was scaled, an event has no count or counts 0, or a share isn't a number.
pub fn parse_perf(stderr: &str, events: &[String]) -> Result<Vec<(String, u64)>, String> {
    let mut totals: Vec<(String, u64)> = events.iter().map(|event| (event.clone(), 0)).collect();
    for line in stderr.lines() {
        let cells: Vec<&str> = line.split(',').collect();
        let (Some(Ok(count)), Some(name)) = (cells.first().map(|c| c.parse::<u64>()), cells.get(2))
        else {
            continue;
        };
        let share = cells.get(4).map_or("", |share| share.trim());
        if !share.is_empty() {
            let share: f64 = share
                .parse()
                .map_err(|_| format!("perf printed a share that isn't a number:\n{line}"))?;
            if share < 100.0 {
                return Err(format!(
                    "perf scaled a count, so pin the run with --pin:\n{line}"
                ));
            }
        }
        for (event, total) in &mut totals {
            if counts_event(name, event) {
                *total += count;
            }
        }
    }
    match totals.iter().find(|(_, total)| *total == 0) {
        Some((event, _)) => Err(format!("perf gave no {event} count:\n{stderr}")),
        None => Ok(totals),
    }
}

/// The count Callgrind prints in `Collected : <count>`.
#[must_use]
pub fn parse_callgrind(stderr: &str) -> Option<u64> {
    stderr.lines().find_map(|line| {
        let (_, count) = line.split_once("Collected : ")?;
        count.trim().parse().ok()
    })
}

/// Whether perf's stderr says it may not count here.
fn denied(stderr: &str) -> bool {
    ["perf_event_paranoid", "Permission denied", "No permission"]
        .iter()
        .any(|sign| stderr.contains(sign))
}

/// How one run of an arm is made: its malloc cache, and the signal that stops it.
#[derive(Clone, Copy, Debug)]
pub struct Counter<'a> {
    /// glibc's malloc cache count for the run.
    pub tcache: u32,
    /// The signal that stops the run.
    pub interrupt: &'a Interrupt,
}

impl Counter<'_> {
    /// The run `exe arm n` behind a counting `tool` and its flags.
    fn under(&self, tool: &[&str], exe: &Path, arm: &str, n: u64) -> Command {
        let mut command = measured(Path::new(tool[0]), self.tcache);
        command
            .args(&tool[1..])
            .arg(exe)
            .args([arm, &n.to_string()]);
        command
    }

    /// `events`' counts of `exe arm n`, from one `perf stat` run.
    ///
    /// # Errors
    ///
    /// perf fails, may not count here (a permission failure), or its output fails [`parse_perf`].
    pub fn perf(
        &self,
        exe: &Path,
        arm: &str,
        n: u64,
        events: &[String],
    ) -> Result<Vec<(String, u64)>, Error> {
        let events_flag = events.join(",");
        let tool = ["perf", "stat", "-x,", "-e", &events_flag, "--"];
        let mut command = self.under(&tool, exe, arm, n);
        let (_, stderr) = run_out(&mut command, self.interrupt).map_err(|why| match why {
            Error::Failed(message) if denied(&message) => Error::Permission(message),
            other => other,
        })?;
        Ok(parse_perf(&stderr, events)?)
    }

    /// The instructions `exe arm n` executes under Callgrind, which counts on a simulated CPU.
    ///
    /// # Errors
    ///
    /// Valgrind fails, or prints no count.
    pub fn callgrind(&self, exe: &Path, arm: &str, n: u64) -> Result<u64, Error> {
        let tool = [
            "valgrind",
            "--tool=callgrind",
            "--callgrind-out-file=/dev/null",
        ];
        let (_, stderr) = run_out(&mut self.under(&tool, exe, arm, n), self.interrupt)?;
        parse_callgrind(&stderr)
            .ok_or_else(|| Error::Failed(format!("callgrind gave no count:\n{stderr}")))
    }

    /// Seconds `exe arm n` takes from start to exit, its output dropped. The wait blocks, so a
    /// signal stops the run after this run ends.
    ///
    /// # Errors
    ///
    /// The run can't start or exits non-zero, or a signal arrived.
    pub fn elapsed(&self, exe: &Path, arm: &str, n: u64) -> Result<f64, Error> {
        let mut command = measured(exe, self.tcache);
        command
            .args([arm, &n.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let line = shown(&command);
        let start = Instant::now();
        let status = command
            .status()
            .map_err(|why| Error::from_io(why).context(&line))?;
        let took = start.elapsed().as_secs_f64();
        self.interrupt.check()?;
        if !status.success() {
            return Err(Error::Failed(format!("{line} failed: {status}")));
        }
        Ok(took)
    }
}

/// How a run's count is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// perf stat's instructions.
    Instructions,
    /// Callgrind's instructions, on a simulated CPU, so never a gate's count.
    Callgrind,
    /// Elapsed seconds.
    Elapsed,
}

impl Measure {
    /// The unit a table names.
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::Instructions => "instructions",
            Self::Callgrind => "simulated instructions",
            Self::Elapsed => "elapsed",
        }
    }

    /// One reading of `exe arm n` in this measure, a count or seconds.
    ///
    /// # Errors
    ///
    /// The run fails.
    #[allow(clippy::cast_precision_loss, reason = "a count is under 2^53")]
    pub fn read(self, counter: &Counter<'_>, exe: &Path, arm: &str, n: u64) -> Result<f64, Error> {
        match self {
            Self::Instructions => {
                let counts = counter.perf(exe, arm, n, &[INSTRUCTIONS.to_owned()])?;
                Ok(counts.iter().map(|(_, count)| *count).sum::<u64>() as f64)
            }
            Self::Callgrind => Ok(counter.callgrind(exe, arm, n)? as f64),
            Self::Elapsed => counter.elapsed(exe, arm, n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callgrind_count_is_the_first_collected() {
        for (stderr, want) in [
            ("==9== Collected : 123456789\n", Some(123_456_789)),
            ("==9== Collected : 5\n==9== Collected : 6\n", Some(5)),
            ("==9== Collected : \n", None),
            ("==9== Collected : x\n==9== Collected : 7\n", Some(7)),
            ("nothing", None),
        ] {
            assert_eq!(parse_callgrind(stderr), want, "{stderr:?}");
        }
    }

    #[test]
    fn a_permission_failure_is_told_apart() {
        for (stderr, want) in [
            (
                "Error:\nAccess to performance monitoring ... perf_event_paranoid setting is 4",
                true,
            ),
            ("perf: Permission denied", true),
            ("perf: some error", false),
        ] {
            assert_eq!(denied(stderr), want, "{stderr}");
        }
    }
}
