// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/perf_stat.rs
// Purpose:   One run of an example's arm counted by perf stat or Callgrind, or timed
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! One run of an example's arm, `<exe> <arm> <n>`: counted by `perf stat`, counted under
//! Callgrind, or timed. The counts are read as grippo's `bench_optimised.py` reads them.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

use super::{measured, run_out, shown};
use crate::ab::AbError;
use crate::group::Interrupt;
use crate::run_record::python_lines;

/// The event a count reads by default.
pub const INSTRUCTIONS: &str = "instructions:u";
/// The events `--side` reads beside the instructions.
pub const SIDE_EVENTS: [&str; 2] = ["cycles:u", "branch-misses:u"];

/// Whether perf's line for `name` counts `event`: the event as asked, or its name without the
/// modifiers as one whole part of `name`, so `instructions` never takes in `branch-instructions`.
fn counts(name: &str, event: &str) -> bool {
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
    let mut totals: Vec<(String, u64)> = Vec::new();
    for event in events {
        if !totals.iter().any(|(known, _)| known == event) {
            totals.push((event.clone(), 0));
        }
    }
    for line in python_lines(stderr) {
        let cells: Vec<&str> = line.split(',').collect();
        let counted = cells
            .first()
            .is_some_and(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()));
        if !counted {
            continue;
        }
        if let Some(share) = cells.get(4) {
            let share: f64 = if share.is_empty() {
                100.0
            } else {
                share
                    .trim()
                    .parse()
                    .map_err(|_| format!("perf printed a share that isn't a number:\n{line}"))?
            };
            if share < 100.0 {
                return Err(format!(
                    "perf scaled a count, so pin the run with --pin:\n{line}"
                ));
            }
        }
        let Some(name) = cells.get(2) else {
            continue;
        };
        let count: u64 = cells[0]
            .parse()
            .map_err(|_| format!("perf printed a count past 2^64:\n{line}"))?;
        for (event, total) in &mut totals {
            if counts(name, event) {
                *total += count;
            }
        }
    }
    if let Some((event, _)) = totals.iter().find(|(_, total)| *total == 0) {
        return Err(format!("perf gave no {event} count:\n{stderr}"));
    }
    Ok(totals)
}

/// The count Callgrind prints in `Collected : <count>`, the first that has digits.
#[must_use]
pub fn parse_callgrind(stderr: &str) -> Option<u64> {
    const MARK: &str = "Collected : ";
    stderr.match_indices(MARK).find_map(|(at, _)| {
        let rest = &stderr[at + MARK.len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse().ok()
    })
}

/// Why perf can't count here, when its stderr says so.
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
    /// The run, `exe arm n`, as a counting tool's trailing arguments.
    fn run_line(exe: &Path, arm: &str, n: u64) -> [String; 3] {
        [exe.display().to_string(), arm.to_owned(), n.to_string()]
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
    ) -> Result<Vec<(String, u64)>, AbError> {
        let mut perf = vec![
            "stat".to_owned(),
            "-x,".to_owned(),
            "-e".to_owned(),
            events.join(","),
            "--".to_owned(),
        ];
        perf.extend(Self::run_line(exe, arm, n));
        let mut command = measured(Path::new("perf"), &perf, self.tcache);
        let (_, stderr) = run_out(&mut command, self.interrupt).map_err(|why| match why {
            AbError::Failed(message) if denied(&message) => AbError::Permission(message),
            other => other,
        })?;
        parse_perf(&stderr, events).map_err(AbError::Failed)
    }

    /// The instructions `exe arm n` executes under Callgrind, which counts on a simulated CPU.
    ///
    /// # Errors
    ///
    /// Valgrind fails, or prints no count.
    pub fn callgrind(&self, exe: &Path, arm: &str, n: u64) -> Result<u64, AbError> {
        let mut valgrind = vec![
            "--tool=callgrind".to_owned(),
            "--callgrind-out-file=/dev/null".to_owned(),
        ];
        valgrind.extend(Self::run_line(exe, arm, n));
        let mut command = measured(Path::new("valgrind"), &valgrind, self.tcache);
        let (_, stderr) = run_out(&mut command, self.interrupt)?;
        parse_callgrind(&stderr)
            .ok_or_else(|| AbError::Failed(format!("callgrind gave no count:\n{stderr}")))
    }

    /// Seconds `exe arm n` takes from start to exit, its output dropped. The wait blocks, so a
    /// signal stops the run after this run ends.
    ///
    /// # Errors
    ///
    /// The run can't start or exits non-zero, or a signal arrived.
    pub fn elapsed(&self, exe: &Path, arm: &str, n: u64) -> Result<f64, AbError> {
        let mut command = measured(exe, &[arm.to_owned(), n.to_string()], self.tcache);
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let line = shown(&command);
        let start = Instant::now();
        let status = command
            .status()
            .map_err(|why| AbError::Failed(format!("{line}: {why}")))?;
        let took = start.elapsed().as_secs_f64();
        if let Some(signal) = self.interrupt.signal() {
            return Err(AbError::Interrupted(signal));
        }
        if !status.success() {
            return Err(AbError::Failed(format!("{line} failed: {status}")));
        }
        Ok(took)
    }
}

/// How a run's count is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// perf stat's instructions.
    Instructions,
    /// Callgrind's instructions.
    Callgrind,
    /// Elapsed seconds.
    Elapsed,
}

impl Measure {
    /// The unit a table names.
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::Instructions | Self::Callgrind => "instructions",
            Self::Elapsed => "elapsed",
        }
    }

    /// One reading of `exe arm n` in this measure, a count or seconds.
    ///
    /// # Errors
    ///
    /// The run fails.
    #[allow(
        clippy::cast_precision_loss,
        reason = "a count reads as a float in the slope, as Python's does"
    )]
    pub fn read(
        self,
        counter: &Counter<'_>,
        exe: &Path,
        arm: &str,
        n: u64,
    ) -> Result<f64, AbError> {
        match self {
            Self::Instructions => {
                let counts = counter.perf(exe, arm, n, &[INSTRUCTIONS.to_owned()])?;
                Ok(counts.first().map_or(0, |(_, count)| *count) as f64)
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
