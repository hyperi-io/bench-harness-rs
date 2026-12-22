// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/mod.rs
// Purpose:   Micro benches: an example's arms counted, timed and compared
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Micro benches: an example that runs `<exe> <arm> <n>`, one primitive against its alternative,
//! counted under perf stat or timed.
//!
//! [`count`](count()) gives raw counts at the iterations asked, and [`ab`] an estimate an iteration
//! for each arm of one build or two. Every count and timing runs in one host session: the host
//! lock, and this process pinned to the host check's CPUs, which every child inherits.

pub mod ab;
pub mod perf_stat;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::error::Error;
use crate::group::{Interrupt, output_group, shown};
use crate::host::{CpuChoice, Plan, Session};
use crate::work;
use perf_stat::Counter;

/// glibc's per-thread malloc cache. Its state differs between processes and moves an instruction
/// count by about 3%, so every measured run raises it.
pub const TCACHE: u32 = 4096;
/// The CPU a shared bench slot hands a job, which takes the place of `--pin`.
pub const SHARED_CPU: &str = "HYPERI_AI_BENCH_CPU";

/// `GLIBC_TUNABLES` for a measured run: any already set, then the malloc cache at `tcache`.
#[must_use]
pub fn tunables(existing: Option<&str>, tcache: u32) -> String {
    let setting = format!("glibc.malloc.tcache_count={tcache}");
    match existing.filter(|existing| !existing.is_empty()) {
        Some(existing) => format!("{existing}:{setting}"),
        None => setting,
    }
}

/// `program` as a measured run, its malloc cache at `tcache`.
fn measured(program: &Path, tcache: u32) -> Command {
    let mut command = Command::new(program);
    let existing = std::env::var("GLIBC_TUNABLES").ok();
    command.env("GLIBC_TUNABLES", tunables(existing.as_deref(), tcache));
    command
}

/// The CPUs a micro run takes: the shared bench slot's CPU, else `--pin`, else the host check's
/// pick.
///
/// # Errors
///
/// A shared slot's CPU isn't a number, or comes with `--elapsed`, which a shared slot can't time.
pub fn cpus(shared: Option<&str>, pin: Option<usize>, elapsed: bool) -> Result<CpuChoice, String> {
    match shared.filter(|cpu| !cpu.is_empty()) {
        Some(_) if elapsed => {
            Err("a shared bench slot counts instructions only: drop --elapsed".to_owned())
        }
        Some(cpu) => {
            let cpu: usize = cpu
                .trim()
                .parse()
                .map_err(|_| format!("{SHARED_CPU}={cpu:?} isn't a CPU number"))?;
            Ok(CpuChoice::List(vec![cpu]))
        }
        None => Ok(pin.map_or(CpuChoice::Auto, |cpu| CpuChoice::List(vec![cpu]))),
    }
}

/// The host check a micro run makes. A count doesn't move with the host's load, so it waits for
/// none. A timing waits for a quiet host, as a W bench's run does, and warms its own arm.
#[must_use]
pub fn plan(cpus: CpuChoice, elapsed: bool) -> Plan {
    if elapsed {
        Plan {
            warm: Duration::ZERO,
            ..Plan::full(cpus)
        }
    } else {
        Plan::pin_only(cpus)
    }
}

/// What a run printed on stdout, once it exited 0.
///
/// # Errors
///
/// The program can't start, exits non-zero (its stderr in the message), runs past its time, or a
/// signal arrives.
pub fn run_out(command: &mut Command, interrupt: &Interrupt) -> Result<String, Error> {
    let out = output_group(command, interrupt)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = shown(command);
        return Err(Error::of_program(
            format!("{line} failed:\n{stderr}"),
            &stderr,
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The arms `exe list` prints, split on whitespace.
///
/// # Errors
///
/// `exe list` fails, prints no arm, or prints one twice.
pub fn arms(exe: &Path, interrupt: &Interrupt) -> Result<Vec<String>, Error> {
    let stdout = run_out(Command::new(exe).arg("list"), interrupt)?;
    let arms: Vec<String> = stdout.split_whitespace().map(str::to_owned).collect();
    if arms.is_empty() {
        return Err(Error::Failed(format!("{} lists no arm", exe.display())));
    }
    once_each(&arms).map_err(|why| format!("{} lists {why}", exe.display()))?;
    Ok(arms)
}

/// Fails on the first of `names` that comes twice.
fn once_each(names: &[String]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    let twice = names.iter().find(|name| !seen.insert(*name));
    twice.map_or(Ok(()), |name| Err(format!("{name} twice")))
}

/// The arms asked for, `wanted` a comma list, every one of them listed. No list asks for all.
///
/// # Errors
///
/// An arm asked for isn't listed, or is asked for twice.
pub fn chosen_arms(
    exe: &Path,
    listed: &[String],
    wanted: Option<&str>,
) -> Result<Vec<String>, String> {
    let Some(wanted) = wanted.filter(|wanted| !wanted.is_empty()) else {
        return Ok(listed.to_vec());
    };
    let chosen: Vec<String> = wanted.split(',').map(str::to_owned).collect();
    once_each(&chosen).map_err(|why| format!("--arms names {why}"))?;
    let missing: Vec<&str> = chosen
        .iter()
        .filter(|arm| !listed.contains(arm))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return Ok(chosen);
    }
    Err(format!(
        "{} has no arm {}, it has {}",
        exe.display(),
        missing.join(", "),
        listed.join(", ")
    ))
}

/// What `micro count` counts.
#[derive(Clone, Debug)]
pub struct Ask<'a> {
    /// The example.
    pub exe: &'a Path,
    /// Its arm.
    pub arm: &'a str,
    /// The iterations, each counted in turn.
    pub iterations: &'a [u64],
    /// perf's events.
    pub events: Vec<String>,
    /// glibc's malloc cache count.
    pub tcache: u32,
    /// The CPUs.
    pub cpus: CpuChoice,
    /// How long to wait for the host lock.
    pub lock_wait: Duration,
}

/// One count: the iterations, then each event's count in the order asked.
pub type Counted = (u64, Vec<(String, u64)>);

/// Counts `ask.arm` at each of `ask.iterations` under one host session, so a caller's sample
/// sequence shares one lock and one pick. Returns the counts and the session's record.
///
/// # Errors
///
/// The lock is held, the host check fails, a count fails, or a signal arrives.
pub fn count(
    ask: &Ask<'_>,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<(Vec<Counted>, Value), Error> {
    let plan = plan(ask.cpus.clone(), false);
    let work = work::fresh()?;
    let session = Session::open(ask.lock_wait, &plan, interrupt, progress)?;
    let counter = Counter {
        tcache: ask.tcache,
        dir: work.path(),
        interrupt,
    };
    let mut readings = Vec::with_capacity(ask.iterations.len());
    for &n in ask.iterations {
        readings.push((n, counter.perf(ask.exe, ask.arm, n, &ask.events)?));
    }
    Ok((readings, session.close()))
}

/// A count as JSON.
#[must_use]
pub fn count_json((n, counts): &Counted) -> Value {
    let counts: Map<String, Value> = counts
        .iter()
        .map(|(event, count)| (event.clone(), Value::from(*count)))
        .collect();
    json!({ "n": n, "counts": counts })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_measured_run_raises_the_malloc_cache_after_any_tunable_set() {
        for (existing, want) in [
            (None, "glibc.malloc.tcache_count=4096"),
            (Some(""), "glibc.malloc.tcache_count=4096"),
            (
                Some("glibc.malloc.arena_max=2"),
                "glibc.malloc.arena_max=2:glibc.malloc.tcache_count=4096",
            ),
        ] {
            assert_eq!(tunables(existing, TCACHE), want);
        }
    }

    #[test]
    fn a_shared_slot_sets_the_cpu_and_refuses_a_timing() {
        let cases: [(Option<&str>, Option<usize>, bool, Result<CpuChoice, &str>); 6] = [
            (None, None, false, Ok(CpuChoice::Auto)),
            (None, Some(3), true, Ok(CpuChoice::List(vec![3]))),
            (Some("5"), Some(3), false, Ok(CpuChoice::List(vec![5]))),
            (Some(""), Some(3), false, Ok(CpuChoice::List(vec![3]))),
            (
                Some("5"),
                None,
                true,
                Err("a shared bench slot counts instructions only: drop --elapsed"),
            ),
            (
                Some("x"),
                None,
                false,
                Err("HYPERI_AI_BENCH_CPU=\"x\" isn't a CPU number"),
            ),
        ];
        for (shared, pin, elapsed, want) in cases {
            assert_eq!(
                cpus(shared, pin, elapsed),
                want.map_err(str::to_owned),
                "{shared:?} {pin:?} {elapsed}"
            );
        }
    }

    #[test]
    fn the_arms_asked_for_must_all_be_listed() {
        let listed: Vec<String> = ["a", "b", "c"].map(str::to_owned).to_vec();
        let exe = Path::new("/x/instr_csv");
        for (wanted, want) in [
            (None, Ok(vec!["a", "b", "c"])),
            (Some(""), Ok(vec!["a", "b", "c"])),
            (Some("c,a"), Ok(vec!["c", "a"])),
            (
                Some("a,z"),
                Err("/x/instr_csv has no arm z, it has a, b, c"),
            ),
            (Some("a,b,a"), Err("--arms names a twice")),
        ] {
            let want = want
                .map(|arms| arms.into_iter().map(str::to_owned).collect())
                .map_err(str::to_owned);
            assert_eq!(chosen_arms(exe, &listed, wanted), want, "{wanted:?}");
        }
    }
}
