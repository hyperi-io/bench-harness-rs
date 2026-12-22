// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/mod.rs
// Purpose:   Reading a comparison's sides: benches in ABBA order, cold arms, the read log
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Reading a comparison's sides: each source's benches in ABBA order, each cold arm from processes
//! of its own, and every read in run order.
//!
//! A filter sets what is shown. Every shown arm's workload control is read too, in the same read
//! slot, under its own escaped key.

pub mod compare;
pub mod gungraun;
pub mod output;
pub mod proof;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

use bench_harness::verdict::Cpu;
use serde_json::{Value, json};

use crate::block::Source;
use crate::bundle::open::Target;
use crate::cargo::tail;
use crate::error::{Error, at};
use crate::group::{Interrupt, run_group};
use crate::record::{Arm, Observed, Print, SideRun, collect};
use gungraun::{escape_key, filter_matches, key_of};

/// The summed ticks a cold arm's processes span.
pub const COLD_TICKS: u64 = 400;
/// The most processes a cold read takes.
pub const MAX_PROCESSES: usize = 200;
/// The side a cold read grows on.
const CANDIDATE: &str = "after";

/// What a filter shows, and what showing it reads: each shown arm and its workload's control.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// The arms shown.
    pub shown: BTreeSet<String>,
    /// The arms read: the shown ones and their controls.
    pub measured: BTreeSet<String>,
    /// The workloads of shown arms with no control read.
    pub uncontrolled: BTreeSet<String>,
}

/// Whether the arm is a control: its inventory says so, or it's the block's `control_arm`.
#[must_use]
pub fn is_control(id: &str, arm: &Arm, control_arm: &str) -> bool {
    arm.declared.as_ref().is_some_and(|row| row.control)
        || (!control_arm.is_empty() && id == control_arm)
}

/// What `pattern` shows of `arms` and what that reads. No pattern shows every arm.
#[must_use]
pub fn select(arms: &SideRun, pattern: Option<&str>, control_arm: &str) -> Selection {
    let mut selection = Selection::default();
    for (id, arm) in arms {
        if pattern.is_some_and(|pattern| !filter_matches(pattern, key_of(id, arm))) {
            continue;
        }
        let controls: Vec<String> = arms
            .iter()
            .filter(|(other, row)| {
                is_control(other, row, control_arm) && row.workload() == arm.workload()
            })
            .map(|(other, _)| other.clone())
            .collect();
        if controls.is_empty() {
            selection.uncontrolled.insert(arm.workload().to_owned());
        }
        selection.shown.insert(id.clone());
        selection.measured.insert(id.clone());
        selection.measured.extend(controls);
    }
    selection
}

/// Every bench invocation of a run: its stdout and stderr kept, one line each in `invocations.jsonl`.
#[derive(Debug)]
pub struct Invocations<'a> {
    dir: PathBuf,
    interrupt: &'a Interrupt,
    /// One record an invocation.
    pub entries: Vec<Value>,
}

impl<'a> Invocations<'a> {
    /// Invocations kept under `dir`, each killed when `interrupt` records a signal.
    #[must_use]
    pub const fn new(dir: PathBuf, interrupt: &'a Interrupt) -> Self {
        Self {
            dir,
            interrupt,
            entries: Vec::new(),
        }
    }

    /// Runs `command` in its own process group with its output in files here, and returns its
    /// stdout.
    fn run(
        &mut self,
        side: &str,
        source: &str,
        filter: Option<&str>,
        command: &mut Command,
    ) -> Result<String, Error> {
        let n = self.entries.len() + 1;
        fs::create_dir_all(&self.dir).map_err(at(&self.dir))?;
        let [out, err] =
            ["out", "err"].map(|kind| self.dir.join(format!("{n:05}-{side}-{source}.{kind}")));
        command
            .stdout(File::create(&out).map_err(at(&out))?)
            .stderr(File::create(&err).map_err(at(&err))?);
        let argv: Vec<String> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let ended = run_group(command, self.interrupt);
        self.entries.push(json!({
            "n": n, "side": side, "source": source, "argv": argv, "filter": filter,
            "exit": ended.as_ref().ok().and_then(ExitStatus::code), "stdout": out, "stderr": err,
        }));
        let status = ended?;
        if status.success() {
            return fs::read_to_string(&out).map_err(at(&out));
        }
        let stderr = fs::read(&err).unwrap_or_default();
        Err(Error::Failed(format!(
            "{side}/{source}: {status}\n{}",
            tail(&String::from_utf8_lossy(&stderr), 2000)
        )))
    }
}

/// Fails an arm whose observed `cold` isn't its inventory's.
fn check_cold_flag(id: &str, arm: &Arm) -> Result<(), String> {
    match arm.observed.as_ref().and_then(|seen| seen.cold) {
        Some(seen) if seen != arm.is_cold() => Err(format!(
            "{id} observed cold {seen}, its static inventory says {}",
            arm.is_cold()
        )),
        _ => Ok(()),
    }
}

/// How many processes each cold arm's read sums, calibrated in this run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColdPlan {
    /// P per arm.
    pub processes: BTreeMap<String, usize>,
    /// The arms below the floor, which read nothing.
    pub below_floor: BTreeSet<String>,
    /// P changed, so every side reads again.
    pub restart: bool,
}

/// A cold read's pinned CPUs with each process's ticks summed. Empty when a process recorded no
/// CPU. A CPU with no SMT sibling keeps no busy count.
///
/// # Errors
///
/// The processes ran on different CPUs, or disagree on whether one has an SMT sibling.
pub fn sum_cpus(id: &str, reads: &[&[Cpu]]) -> Result<Vec<Cpu>, String> {
    let sorted = |read: &[Cpu]| -> Vec<Cpu> {
        let mut read = read.to_vec();
        read.sort_unstable_by_key(|cpu| cpu.cpu);
        read
    };
    let Some((first, rest)) = reads.split_first() else {
        return Ok(Vec::new());
    };
    if reads.iter().any(|read| read.is_empty()) {
        return Ok(Vec::new());
    }
    let mut summed = sorted(first);
    for read in rest {
        let read = sorted(read);
        if !summed
            .iter()
            .map(|cpu| cpu.cpu)
            .eq(read.iter().map(|cpu| cpu.cpu))
        {
            return Err(format!("{id}'s processes ran on different CPUs"));
        }
        for (total, cpu) in summed.iter_mut().zip(&read) {
            total.interval_ticks += cpu.interval_ticks;
            total.sibling_busy_ticks = match (total.sibling_busy_ticks, cpu.sibling_busy_ticks) {
                (Some(a), Some(b)) => Some(a + b),
                (None, None) => None,
                _ => return Err(format!("{id}'s processes disagree on an SMT sibling")),
            };
        }
    }
    Ok(summed)
}

/// The pinned CPUs of a cold read's processes, summed.
fn summed(id: &str, parts: &[Arm]) -> Result<Vec<Cpu>, String> {
    let reads: Vec<&[Cpu]> = parts
        .iter()
        .map(|part| part.observed.as_ref().map_or(&[][..], |seen| &seen.cpus))
        .collect();
    sum_cpus(id, &reads)
}

/// The least a pinned CPU's summed ticks span, `None` when a process recorded no CPU.
fn span(id: &str, parts: &[Arm]) -> Result<Option<u64>, String> {
    let cpus = summed(id, parts)?;
    Ok(cpus.iter().map(|cpu| cpu.interval_ticks).min())
}

/// Replaces a cold arm's read with the mean of P processes that each run it alone. An arm with no
/// P calibrates it, and the candidate grows a P whose summed ticks are short. A candidate still
/// short at [`MAX_PROCESSES`] is below the floor and reads nothing.
fn cold_read(
    run: &mut SideRun,
    target: &Target,
    source: &str,
    id: &str,
    plan: &mut ColdPlan,
    log: &mut Invocations<'_>,
) -> Result<(), Error> {
    let count = plan.processes.get(id).copied();
    let pattern = escape_key(run.get(id).map_or(id, |arm| key_of(id, arm)));
    let grows = count.is_none() || target.side == CANDIDATE;
    let mut parts: Vec<Arm> = Vec::new();
    let mut wanted = count.unwrap_or(1);
    while parts.len() < wanted {
        let mut part = SideRun::new();
        let bench = target.bench(source)?;
        gungraun::read(
            &mut part,
            (&target.side, source),
            bench,
            Some(&pattern),
            log,
        )?;
        let arm = part
            .remove(id)
            .filter(|arm| arm.value.is_some())
            .ok_or_else(|| format!("{}/{source}: {id} ran alone reads none", target.side))?;
        check_cold_flag(id, &arm)?;
        parts.push(arm);
        if parts.len() == wanted && grows && wanted < MAX_PROCESSES {
            match span(id, &parts)? {
                None if count.is_none() => {
                    return Err(Error::Failed(format!(
                        "{id} is cold and records no pinned CPU to calibrate on"
                    )));
                }
                Some(ticks) if ticks < COLD_TICKS => wanted += 1,
                _ => {}
            }
        }
    }
    if parts
        .iter()
        .any(|part| part.fingerprint() != parts[0].fingerprint())
    {
        return Err(Error::Failed(format!(
            "{}: {id}'s fingerprint changed by process",
            target.side
        )));
    }
    let short = span(id, &parts)?.is_some_and(|ticks| ticks < COLD_TICKS);
    plan.processes.insert(id.to_owned(), parts.len());
    if target.side == CANDIDATE {
        if short && parts.len() >= MAX_PROCESSES {
            plan.below_floor.insert(id.to_owned());
        } else if count.is_some_and(|count| count != parts.len()) {
            plan.restart = true;
        }
    }
    let cpus = summed(id, &parts)?;
    #[allow(clippy::cast_precision_loss, reason = "P is at most 200")]
    let mean = parts.iter().filter_map(|part| part.value).sum::<f64>() / parts.len() as f64;
    let mut arm = parts.swap_remove(0);
    if let Some(seen) = &mut arm.observed {
        seen.cpus = cpus;
    }
    arm.value = (!plan.below_floor.contains(id)).then_some(mean);
    run.insert(id.to_owned(), arm);
    Ok(())
}

/// Reads every source of one side once.
///
/// A filtered gungraun source runs again for each control the shown arms need that the filter left
/// out, under that arm's escaped key. A cold arm is read again from processes of its own, and one
/// below the floor reads nothing.
///
/// # Errors
///
/// A run or record failed, an observed cold flag differs from the inventory's, or a signal arrived.
pub fn run_side(
    target: &Target,
    plan: &mut ColdPlan,
    pattern: Option<&str>,
    log: &mut Invocations<'_>,
) -> Result<SideRun, Error> {
    let mut run = SideRun::new();
    for source in &target.block.sources {
        let name = source.name();
        if let Source::Command { run: argv, .. } = source {
            let context = format!("{}/{name}", target.side);
            let mut command = target
                .command(name, argv)
                .map_err(|why| why.context(&context))?;
            let stdout = log.run(&target.side, name, None, &mut command)?;
            collect(&mut run, name, &stdout).map_err(|why| Error::Failed(why).context(&context))?;
            continue;
        }
        let side = (target.side.as_str(), name);
        let mut counted = gungraun::read(&mut run, side, target.bench(name)?, pattern, log)?;
        if pattern.is_some() {
            let arms: SideRun = run
                .iter()
                .filter(|(_, arm)| arm.declared.is_some() && arm.source == name)
                .map(|(id, arm)| (id.clone(), arm.clone()))
                .collect();
            let selection = select(&arms, pattern, &target.block.control_arm);
            for id in selection.measured.difference(&selection.shown) {
                if run[id].value.is_some() {
                    continue;
                }
                let key = escape_key(key_of(id, &arms[id]));
                let bench = target.bench(name)?;
                counted.extend(gungraun::read(&mut run, side, bench, Some(&key), log)?);
            }
        }
        for id in counted {
            check_cold_flag(&id, &run[&id])?;
            if !run[&id].is_cold() {
                continue;
            }
            if plan.below_floor.contains(&id) {
                run.entry(id).or_default().value = None;
            } else {
                cold_read(&mut run, target, name, &id, plan, log)?;
            }
        }
    }
    Ok(run)
}

/// One read of one arm.
#[derive(Clone, Debug, PartialEq)]
pub struct Read {
    /// Its place in the run order, counted across every side.
    pub seq: usize,
    /// One operation's count.
    pub value: f64,
    /// What teardown saw.
    pub observed: Option<Observed>,
}

/// One arm's reads of one side across a run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Taken {
    /// Its records, the last read's over the earlier ones'.
    pub arm: Arm,
    /// The fingerprints the reads reported.
    pub prints: BTreeSet<Print>,
    /// Its reads in run order.
    pub reads: Vec<Read>,
}

/// Every side's reads by side name, each by row id.
pub type Reads = BTreeMap<String, BTreeMap<String, Taken>>;

/// Reads each side `blocks` times in `order`, numbering reads from `start`.
///
/// A candidate read that raises a P drops every read and starts again, so both sides read at one
/// P, and each restart raises a P, so the restarts end.
///
/// # Errors
///
/// As [`run_side`].
pub fn read_all(
    targets: &BTreeMap<String, Target>,
    order: &[String],
    (blocks, start): (usize, usize),
    plan: &mut ColdPlan,
    pattern: Option<&str>,
    log: &mut Invocations<'_>,
) -> Result<Reads, Error> {
    'restart: loop {
        plan.restart = false;
        let mut reads = Reads::new();
        let turns = std::iter::repeat_n(order, blocks).flatten();
        for (seq, side) in (start + 1..).zip(turns) {
            let target = targets
                .get(side)
                .ok_or_else(|| format!("no {side} side to read"))?;
            let run = run_side(target, plan, pattern, log)?;
            if plan.restart {
                continue 'restart;
            }
            let taken = reads.entry(side.clone()).or_default();
            for (id, arm) in run {
                let one = taken.entry(id).or_default();
                one.prints.extend(arm.fingerprint().cloned());
                if let Some(value) = arm.value {
                    one.reads.push(Read {
                        seq,
                        value,
                        observed: arm.observed.clone(),
                    });
                }
                one.arm.merge(arm);
            }
        }
        return Ok(reads);
    }
}

/// Every read of `reads` in run order, each with its side's revision.
#[must_use]
pub fn read_log(reads: &Reads, revisions: &BTreeMap<String, String>) -> Vec<Value> {
    let mut log: Vec<(usize, &str, Value)> = Vec::new();
    for (side, arms) in reads {
        for (id, taken) in arms {
            for read in &taken.reads {
                let seen = read.observed.as_ref();
                let cpus: Option<Vec<Value>> = seen.map(|seen| {
                    let cpu = |cpu: &Cpu| {
                        json!({
                            "cpu": cpu.cpu, "sibling_cpu": cpu.sibling_cpu,
                            "interval_ticks": cpu.interval_ticks,
                            "sibling_busy_ticks": cpu.sibling_busy_ticks,
                        })
                    };
                    seen.cpus.iter().map(cpu).collect()
                });
                let line = json!({
                    "seq": read.seq, "side": side, "revision": revisions.get(side), "id": id,
                    "metric": taken.arm.metric(), "value": read.value, "cpus": cpus,
                    "warm_count": seen.and_then(|seen| seen.warm_count),
                    "host": seen.and_then(|seen| seen.host.as_ref()),
                });
                log.push((read.seq, id, line));
            }
        }
    }
    log.sort_by_key(|(seq, id, _)| (*seq, *id));
    log.into_iter().map(|(_, _, line)| line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_shows_some_arms_and_reads_their_controls_too() {
        let mut arms = SideRun::new();
        for (id, key, control) in [
            ("W3/frame", "instr::receiver::frame", false),
            ("W3/control", "instr::control::w3", true),
            ("W1/flat", "instr::loader::flat", false),
        ] {
            let (workload, _) = id.split_once('/').expect("a workload");
            let row = json!({"id": id, "n": 1, "b": 1, "unit": "record", "workload": workload,
                             "bench_key": key, "control": control});
            let row = serde_json::from_value(row).expect("an inventory row");
            arms.entry(id.to_owned()).or_default().declared = Some(row);
        }
        let set = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
        let cases: [(Option<&str>, &str, Selection); 3] = [
            (
                Some("instr::receiver::*"),
                "",
                Selection {
                    shown: set(&["W3/frame"]),
                    measured: set(&["W3/frame", "W3/control"]),
                    uncontrolled: set(&[]),
                },
            ),
            (
                Some("instr::loader::*"),
                "",
                Selection {
                    shown: set(&["W1/flat"]),
                    measured: set(&["W1/flat"]),
                    uncontrolled: set(&["W1"]),
                },
            ),
            (
                None,
                "W1/flat",
                Selection {
                    shown: set(&["W1/flat", "W3/control", "W3/frame"]),
                    measured: set(&["W1/flat", "W3/control", "W3/frame"]),
                    uncontrolled: set(&[]),
                },
            ),
        ];
        for (pattern, control_arm, want) in cases {
            assert_eq!(select(&arms, pattern, control_arm), want, "{pattern:?}");
        }
    }

    #[test]
    fn a_cold_reads_cpus_sum_and_must_agree() {
        let smt = |ticks, busy| Cpu::new(0, Some(1), ticks, Some(busy));
        let lone = |cpu, ticks| Cpu::new(cpu, None, ticks, None);
        let cases: [(&[&[Cpu]], Result<&[Cpu], &str>); 6] = [
            (&[&[smt(150, 1)], &[smt(260, 2)]], Ok(&[smt(410, 3)])),
            (&[&[lone(0, 1)], &[lone(0, 2)]], Ok(&[lone(0, 3)])),
            (
                &[&[lone(2, 1), lone(0, 5)], &[lone(0, 5), lone(2, 1)]],
                Ok(&[lone(0, 10), lone(2, 2)]),
            ),
            (&[&[lone(0, 1)], &[]], Ok(&[])),
            (
                &[&[lone(0, 1)], &[lone(2, 1)]],
                Err("a's processes ran on different CPUs"),
            ),
            (
                &[&[lone(0, 1)], &[smt(1, 0)]],
                Err("a's processes disagree on an SMT sibling"),
            ),
        ];
        for (reads, want) in cases {
            let want = want.map(<[Cpu]>::to_vec).map_err(str::to_owned);
            assert_eq!(sum_cpus("a", reads), want, "{reads:?}");
        }
    }
}
