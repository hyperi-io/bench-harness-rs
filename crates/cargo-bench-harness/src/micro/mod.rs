// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/mod.rs
// Purpose:   Micro benches: an example's arms counted, timed and compared, and a PGO bench build
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Micro benches: an example that runs `<exe> <arm> <n>`, one primitive against its alternative,
//! counted under perf stat or Callgrind, or timed.
//!
//! [`count`] gives raw counts at the iterations asked, [`ab`] an estimate an iteration for each
//! arm of one build or two, and [`pgo`] builds a bench target through PGO and BOLT. Every count
//! and timing runs in one host session: the host lock, and this process pinned to the host
//! check's CPUs, which every child inherits.

pub mod ab;
pub mod count;
pub mod perf_stat;
pub mod pgo;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::ab::AbError;
use crate::cargo::python_list;
use crate::group::{Ended, Interrupt, capture_group};
use crate::host::{self, CpuChoice, Plan, Session};
use crate::lock::lock_path;

/// glibc's per-thread malloc cache. Its state differs between processes and moves an instruction
/// count by about 3%, so every measured run raises it.
pub const TCACHE: u32 = 4096;
/// The CPU a shared bench slot hands a job, which takes the place of `--pin`.
pub const SHARED_CPU: &str = "HYPERI_AI_BENCH_CPU";
/// How long one run of an example may take before its process group is killed.
pub const RUN_LIMIT: Duration = Duration::from_hours(4);

/// `GLIBC_TUNABLES` for a measured run: any already set, then the malloc cache at `tcache`.
#[must_use]
pub fn tunables(existing: Option<&str>, tcache: u32) -> String {
    let setting = format!("glibc.malloc.tcache_count={tcache}");
    match existing.filter(|existing| !existing.is_empty()) {
        Some(existing) => format!("{existing}:{setting}"),
        None => setting,
    }
}

/// The command that runs `exe` with `args` as a measured run, its malloc cache at `tcache`.
#[must_use]
pub fn measured(exe: &Path, args: &[String], tcache: u32) -> Command {
    let mut command = Command::new(exe);
    let existing = std::env::var("GLIBC_TUNABLES").ok();
    command
        .args(args)
        .env("GLIBC_TUNABLES", tunables(existing.as_deref(), tcache));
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
/// none. A timing waits for a quiet host, as a W bench's run does.
#[must_use]
pub const fn plan(cpus: CpuChoice, elapsed: bool) -> Plan {
    if elapsed {
        Plan {
            cpus,
            load_ceiling: host::LOAD_CEILING,
            wait: host::WAIT,
            warm: Duration::ZERO,
        }
    } else {
        Plan::pin_only(cpus)
    }
}

/// Opens the session a micro run measures in, telling `say` of each wait.
///
/// # Errors
///
/// The lock is held past `lock_wait`, the check fails, or a signal arrives.
pub fn session(
    cpus: CpuChoice,
    elapsed: bool,
    lock_wait: Duration,
    interrupt: &Interrupt,
    say: &dyn Fn(&str),
) -> Result<Session, AbError> {
    Ok(Session::open(
        &lock_path(),
        lock_wait,
        &plan(cpus, elapsed),
        interrupt,
        say,
    )?)
}

/// What a run printed, once it exited 0.
///
/// # Errors
///
/// The program can't start, exits non-zero (its stderr in the message), runs past its time, or a
/// signal arrives.
pub fn run_out(command: &mut Command, interrupt: &Interrupt) -> Result<(String, String), AbError> {
    let argv = shown(command);
    let captured = capture_group(command, RUN_LIMIT, interrupt)
        .map_err(|why| AbError::Failed(format!("{argv}: {why}")))?;
    let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&captured.stderr).into_owned();
    match captured.ended {
        Ended::Exited(status) if status.success() => Ok((stdout, stderr)),
        Ended::Exited(_) => Err(AbError::Failed(format!("{argv} failed:\n{stderr}"))),
        Ended::TimedOut => Err(AbError::Failed(format!(
            "{argv} ran past {}h",
            RUN_LIMIT.as_secs() / 3600
        ))),
        Ended::Interrupted(signal) => Err(AbError::Interrupted(signal)),
    }
}

/// A command as a shell line shows it.
#[must_use]
pub fn shown(command: &Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The arms `exe list` prints, split on whitespace.
///
/// # Errors
///
/// `exe list` fails.
pub fn arms(exe: &Path, interrupt: &Interrupt) -> Result<Vec<String>, AbError> {
    let mut command = Command::new(exe);
    command.arg("list");
    let (stdout, _) = run_out(&mut command, interrupt)?;
    Ok(stdout.split_whitespace().map(str::to_owned).collect())
}

/// The arms asked for, `wanted` a comma list, every one of them listed. No list asks for all.
///
/// # Errors
///
/// An arm asked for isn't listed.
pub fn chosen_arms(
    exe: &Path,
    listed: &[String],
    wanted: Option<&str>,
) -> Result<Vec<String>, String> {
    let Some(wanted) = wanted.filter(|wanted| !wanted.is_empty()) else {
        return Ok(listed.to_vec());
    };
    let chosen: Vec<String> = wanted.split(',').map(str::to_owned).collect();
    let missing: Vec<String> = chosen
        .iter()
        .filter(|arm| !listed.contains(arm))
        .cloned()
        .collect();
    if missing.is_empty() {
        Ok(chosen)
    } else {
        let name = exe
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        Err(format!(
            "{name} has no arm {}, it has {}",
            python_list(&missing),
            python_list(listed)
        ))
    }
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
                Err("instr_csv has no arm ['z'], it has ['a', 'b', 'c']"),
            ),
        ] {
            let want = want
                .map(|arms| arms.into_iter().map(str::to_owned).collect())
                .map_err(str::to_owned);
            assert_eq!(chosen_arms(exe, &listed, wanted), want, "{wanted:?}");
        }
    }
}
