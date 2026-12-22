// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/perf_stat.rs
// Purpose:   One run of an example's arm counted by perf stat, or timed
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! One run of an example's arm, `<exe> <arm> <n>`, counted by `perf stat` or timed.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

use super::{measured, run_out};
use crate::error::{Error, at};
use crate::group::{Interrupt, shown};

/// The event a count reads by default.
pub const INSTRUCTIONS: &str = "instructions:u";
/// The events `--side` reads beside the instructions.
pub const SIDE_EVENTS: [&str; 2] = ["cycles:u", "branch-misses:u"];

/// Whether perf's line for `name` counts `event`, modifiers included. A hybrid CPU names
/// `instructions:u` once a core type, as `cpu_core/instructions/u`.
#[must_use]
pub fn counts_event(name: &str, event: &str) -> bool {
    let of_core_type = || {
        let (_, rest) = name.split_once('/')?;
        rest.split_once('/')
    };
    name == event || of_core_type() == Some(event.split_once(':').unwrap_or((event, "")))
}

/// Whether the count of perf's line `name` may be missing, because no run is pinned to that type of
/// core. A run on a hybrid CPU is pinned to its performance cores, `cpu_core`.
#[must_use]
pub fn may_be_missing(name: &str) -> bool {
    let pmu = name.split_once('/').map(|(pmu, _)| pmu);
    pmu.is_some_and(|pmu| !["cpu", "cpu_core"].contains(&pmu))
}

/// Each of `events`' count in perf stat's `-x,` output, in the order asked.
///
/// A hybrid CPU prints a line a core type, and `<not counted>` for the type the run wasn't on, so
/// the lines add. A line counted over part of the run was scaled up from it, which a pin prevents.
///
/// # Errors
///
/// A count was scaled, an event was counted twice or not at all, no instruction was counted on the
/// core type the run is pinned to, or a share isn't a number.
pub fn parse_perf(output: &str, events: &[String]) -> Result<Vec<(String, u64)>, String> {
    let uncounted = |event: &str| format!("perf gave no {event} count:\n{output}");
    let mut totals: Vec<(&String, Option<u64>)> =
        events.iter().map(|event| (event, None)).collect();
    let mut seen = BTreeSet::new();
    for line in output.lines() {
        let cells: Vec<&str> = line.split(',').collect();
        let (Some(count), Some(name)) = (cells.first(), cells.get(2)) else {
            continue;
        };
        let asked = totals
            .iter_mut()
            .find(|(event, _)| counts_event(name, event));
        let Some((event, total)) = asked else {
            continue;
        };
        if !seen.insert(*name) {
            return Err(format!("perf counted {name} twice:\n{output}"));
        }
        let real = |count: &u64| *count > 0 || !event.starts_with("instructions");
        let Some(count) = count.parse().ok().filter(real) else {
            if may_be_missing(name) {
                continue;
            }
            return Err(uncounted(event));
        };
        let share = cells.get(4).map_or("", |share| share.trim());
        if !share.is_empty() {
            let share: Option<f64> = share.parse().ok().filter(|share: &f64| !share.is_nan());
            let share = share
                .ok_or_else(|| format!("perf printed a share that isn't a number:\n{line}"))?;
            if share < 100.0 {
                return Err(format!(
                    "perf scaled a count, so pin the run with --pin:\n{line}"
                ));
            }
        }
        *total = Some(total.unwrap_or(0) + count);
    }
    let counts = totals.into_iter().map(|(event, total)| {
        let count = total.map(|total| (event.clone(), total));
        count.ok_or_else(|| uncounted(event))
    });
    counts.collect()
}

/// How one run of an arm is made.
#[derive(Clone, Copy, Debug)]
pub struct Counter<'a> {
    /// glibc's malloc cache count for the run.
    pub tcache: u32,
    /// The run's own directory, where perf writes its counts apart from what the example prints.
    pub dir: &'a Path,
    /// The signal that stops the run.
    pub interrupt: &'a Interrupt,
}

impl Counter<'_> {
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
        let counts = self.dir.join("perf.csv");
        fs::remove_file(&counts).ok();
        let mut command = measured(Path::new("perf"), self.tcache);
        command
            .args(["stat", "-x,", "-o"])
            .arg(&counts)
            .args(["-e", &events.join(","), "--"])
            .arg(exe)
            .args([arm, &n.to_string()]);
        run_out(&mut command, self.interrupt)?;
        let output = fs::read_to_string(&counts).map_err(at(&counts))?;
        Ok(parse_perf(&output, events)?)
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
    /// Elapsed seconds.
    Elapsed,
}

impl Measure {
    /// The unit a table names.
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::Instructions => "instructions",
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
            Self::Elapsed => counter.elapsed(exe, arm, n),
        }
    }
}
