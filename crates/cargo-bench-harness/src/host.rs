// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/host.rs
// Purpose:   The host check: CPUs picked, a quiet host, the picked CPUs warmed, the run pinned
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The host check a measuring command makes under the host lock.
//!
//! It picks one logical CPU on each of two physical cores, waits for the 1-minute load to fall
//! under 0.1, warms the picked CPUs for 45 s together, and pins the command to them. A
//! [`Session`] holds the lock and one check across every step of a run, so nothing else measures
//! between its samples and the check runs once.

use std::collections::BTreeSet;
use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bench_harness::internal::{self as topology, CoreTypes};
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
use serde::Serialize;
use serde_json::{Value, json};

use crate::error::Error;
use crate::group::Interrupt;
use crate::lock::{FileLock, lock_path, spoken};

/// The 1-minute load a run waits under.
pub const LOAD_CEILING: f64 = 0.1;
/// How long a run waits for the load.
pub const WAIT: Duration = Duration::from_mins(15);
/// How often the load is read again.
pub const POLL: Duration = Duration::from_secs(15);
/// How long the picked CPUs warm.
pub const WARM: Duration = Duration::from_secs(45);

/// Which CPUs a run takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpuChoice {
    /// One CPU on each of two physical cores, picked from `/sys`.
    Auto,
    /// These CPUs.
    List(Vec<usize>),
    /// The process's own mask, whatever it is.
    Unpinned,
}

/// `auto` or a kernel CPU list such as `0,2`, in any order, each CPU named once.
///
/// # Errors
///
/// Anything else, or a CPU named twice.
pub fn parse_cpus(text: &str) -> Result<CpuChoice, String> {
    if text.trim() == "auto" {
        return Ok(CpuChoice::Auto);
    }
    let mut cpus = topology::cpu_list(text)
        .ok_or_else(|| format!("{text:?} is neither auto nor a CPU list such as 0,2"))?;
    let named = cpus.len();
    // As the kernel lists the mask [`pin`] reads back.
    cpus.sort_unstable();
    cpus.dedup();
    if cpus.len() != named {
        return Err(format!("{text:?} names a CPU twice"));
    }
    Ok(CpuChoice::List(cpus))
}

/// One CPU on each of the first two physical cores `allowed` holds, of the counted core type.
///
/// # Errors
///
/// The core types are unknown, a host with no core-type list reports more than one maximum
/// frequency, or fewer than two physical cores qualify.
pub fn pick(
    allowed: &[usize],
    types: &CoreTypes,
    siblings: impl Fn(usize) -> Vec<usize>,
    max_freqs: &[u64],
) -> Result<Vec<usize>, String> {
    if *types == CoreTypes::Unknown {
        return Err(
            "/sys/devices/cpu_atom exists without /sys/devices/cpu_core/cpus, so the cores can't be told apart"
                .to_owned(),
        );
    }
    let freqs: BTreeSet<&u64> = max_freqs.iter().collect();
    if *types == CoreTypes::Uniform && freqs.len() > 1 {
        return Err(format!(
            "no core-type list, and the CPUs report {} maximum frequencies, so the cores can't be told apart",
            freqs.len()
        ));
    }
    let cores = topology::narrow(allowed, types, siblings);
    match cores.as_slice() {
        [first, second, ..] => Ok(vec![*first, *second]),
        _ => Err(format!(
            "{} physical core(s) qualify of the CPUs this process may run on ({allowed:?}{}), and a \
             run picks two: widen its affinity, or name one with --cpus, or --pin under micro",
            cores.len(),
            if matches!(types, CoreTypes::Hybrid(_)) {
                ", performance cores only"
            } else {
                ""
            }
        )),
    }
}

/// `cpus` checked as a run's own choice: each allowed, no two on one physical core, all of the
/// counted core type.
///
/// # Errors
///
/// A CPU outside `allowed`, or [`topology::check_mask`]'s reason.
pub fn chosen(
    cpus: &[usize],
    allowed: &[usize],
    types: &CoreTypes,
    siblings: impl Fn(usize) -> Vec<usize>,
) -> Result<Vec<usize>, String> {
    if let Some(cpu) = cpus.iter().find(|cpu| !allowed.contains(cpu)) {
        return Err(format!(
            "cpu {cpu} is outside the CPUs this process may run on"
        ));
    }
    topology::check_mask(cpus, types, siblings)?;
    Ok(cpus.to_vec())
}

/// The CPUs this thread may run on, lowest first.
fn allowed() -> Result<Vec<usize>, String> {
    let set = sched_getaffinity(None).map_err(|why| format!("the affinity mask: {why}"))?;
    Ok((0..CpuSet::MAX_CPU)
        .filter(|&cpu| set.is_set(cpu))
        .collect())
}

/// This host's core types from `/sys`.
fn core_types() -> CoreTypes {
    let cpu_core = fs::read_to_string("/sys/devices/cpu_core/cpus").ok();
    let has_atom = Path::new("/sys/devices/cpu_atom").exists();
    topology::core_types(cpu_core.as_deref(), has_atom)
}

/// The CPUs `choice` names on this host, none for [`CpuChoice::Unpinned`].
///
/// # Errors
///
/// As [`pick`] or [`chosen`].
pub fn select(choice: &CpuChoice, types: &CoreTypes) -> Result<Vec<usize>, String> {
    let allowed = allowed()?;
    match choice {
        CpuChoice::Auto => {
            let max_freqs: Vec<u64> = allowed
                .iter()
                .filter_map(|cpu| {
                    let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq");
                    fs::read_to_string(path).ok()?.trim().parse().ok()
                })
                .collect();
            pick(&allowed, types, topology::siblings_of, &max_freqs)
        }
        CpuChoice::List(cpus) => chosen(cpus, &allowed, types, topology::siblings_of),
        CpuChoice::Unpinned => Ok(Vec::new()),
    }
}

/// The 1-minute load from `/proc/loadavg`.
///
/// # Errors
///
/// The file can't be read or parsed.
pub fn read_load() -> Result<f64, String> {
    fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .ok_or_else(|| "/proc/loadavg can't be read".to_owned())
}

/// The first 1-minute load under `ceiling`, read every [`POLL`]. `sleep` gets the load it waits on.
///
/// # Errors
///
/// The load stayed at or over `ceiling` for `wait`, it couldn't be read, or `sleep` stopped.
pub fn wait_for_quiet(
    mut read_load: impl FnMut() -> Result<f64, String>,
    mut sleep: impl FnMut(Duration, f64) -> Result<(), Error>,
    ceiling: f64,
    wait: Duration,
) -> Result<f64, Error> {
    let mut waited = Duration::ZERO;
    loop {
        let load = read_load()?;
        if load < ceiling {
            return Ok(load);
        }
        if waited >= wait {
            return Err(Error::Failed(format!(
                "1-minute load {load:.2} still at or over {ceiling} after {}",
                spoken(wait)
            )));
        }
        sleep(POLL, load)?;
        waited += POLL;
    }
}

/// Runs one busy loop pinned to each of `cpus` for `warm`, all at once.
///
/// # Errors
///
/// A thread can't be pinned, or a signal arrived.
pub fn warm_up(cpus: &[usize], warm: Duration, interrupt: &Interrupt) -> Result<(), Error> {
    if warm.is_zero() {
        return Ok(());
    }
    let done = AtomicBool::new(false);
    let spin = |cpu: usize| -> Result<(), String> {
        pin(&[cpu])?;
        let mut turns = 0_u64;
        while !done.load(Ordering::Relaxed) {
            turns = black_box(turns.wrapping_add(1));
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let loops: Vec<_> = cpus
            .iter()
            .map(|&cpu| scope.spawn(move || spin(cpu)))
            .collect();
        let slept = interrupt.sleep(warm);
        done.store(true, Ordering::Relaxed);
        for one in loops {
            one.join()
                .map_err(|_| "a warm-up thread panicked".to_owned())??;
        }
        slept
    })
}

/// Pins this thread, and every child it starts after, to `cpus`, and reads the mask back.
///
/// # Errors
///
/// A CPU past the largest the kernel takes, or the mask read back differs.
pub fn pin(cpus: &[usize]) -> Result<(), String> {
    let mut set = CpuSet::new();
    for &cpu in cpus {
        if cpu >= CpuSet::MAX_CPU {
            return Err(format!("cpu {cpu} is past the largest the kernel takes"));
        }
        set.set(cpu);
    }
    sched_setaffinity(None, &set).map_err(|why| format!("pinning to {cpus:?}: {why}"))?;
    let got = allowed()?;
    if got != cpus {
        return Err(format!(
            "pinned to {cpus:?} and the mask reads back {got:?}"
        ));
    }
    Ok(())
}

/// What a host check sets.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Which CPUs.
    pub cpus: CpuChoice,
    /// The 1-minute load to wait under, `None` to measure whatever the load.
    pub load_ceiling: Option<f64>,
    /// How long to wait for it.
    pub wait: Duration,
    /// How long to warm the CPUs, zero for no warm-up.
    pub warm: Duration,
}

impl Plan {
    /// The check a W bench's run makes: a quiet host, then warmed CPUs.
    #[must_use]
    pub const fn full(cpus: CpuChoice) -> Self {
        Self {
            cpus,
            load_ceiling: Some(LOAD_CEILING),
            wait: WAIT,
            warm: WARM,
        }
    }

    /// A plan that pins and waits for nothing, for a count the host's load and clock don't move.
    #[must_use]
    pub const fn pin_only(cpus: CpuChoice) -> Self {
        Self {
            cpus,
            load_ceiling: None,
            wait: Duration::ZERO,
            warm: Duration::ZERO,
        }
    }
}

/// The host check a run records.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HostCheck {
    /// The CPUs the run is pinned to, empty when it isn't.
    pub cpus: Vec<usize>,
    /// Each pinned CPU's SMT siblings, left idle.
    pub siblings: Vec<Vec<usize>>,
    /// The performance-monitoring unit that counts on them.
    pub pmu: &'static str,
    /// The 1-minute load when it measured.
    pub load_1m: f64,
    /// The load it waited under, `None` when it didn't wait.
    pub load_ceiling: Option<f64>,
    /// How long the CPUs warmed.
    pub warm_seconds: u64,
    /// When the warm-up ended, UTC.
    pub warm_ended_at: String,
    /// The host name, the first pinned CPU's model and the kernel.
    pub host: Value,
}

/// Picks the CPUs, waits for a quiet host, warms the CPUs and pins this thread to them, telling
/// `say` of each wait.
///
/// # Errors
///
/// Any step's failure, or a signal arriving.
pub fn check(plan: &Plan, interrupt: &Interrupt, say: &dyn Fn(&str)) -> Result<HostCheck, Error> {
    let types = core_types();
    let cpus = select(&plan.cpus, &types)?;
    let load_1m = if let Some(ceiling) = plan.load_ceiling {
        let mut told = false;
        let sleep = |wait, load| {
            if !told {
                let most = spoken(plan.wait);
                say(&format!(
                    "waiting up to {most} for the 1-minute load, {load:.2}, to fall under {ceiling}"
                ));
                told = true;
            }
            interrupt.sleep(wait)
        };
        wait_for_quiet(read_load, sleep, ceiling, plan.wait)?
    } else {
        read_load()?
    };
    if !plan.warm.is_zero() {
        say(&format!("warming CPUs {cpus:?} for {}", spoken(plan.warm)));
    }
    warm_up(&cpus, plan.warm, interrupt)?;
    let warm_ended_at = jiff::Timestamp::now().to_string();
    if !cpus.is_empty() {
        pin(&cpus)?;
    }
    let siblings = |cpu: &usize| -> Vec<usize> {
        let mut found = topology::siblings_of(*cpu);
        found.retain(|other| other != cpu);
        found
    };
    Ok(HostCheck {
        siblings: cpus.iter().map(siblings).collect(),
        pmu: if matches!(types, CoreTypes::Hybrid(_)) {
            "cpu_core"
        } else {
            "cpu"
        },
        load_1m,
        load_ceiling: plan.load_ceiling,
        warm_seconds: plan.warm.as_secs(),
        warm_ended_at,
        host: topology::host(cpus.first().copied())["host"].clone(),
        cpus,
    })
}

/// The host lock and one host check, held across every step of a run.
#[derive(Debug)]
pub struct Session {
    lock: FileLock,
    /// The check it made.
    pub check: HostCheck,
}

impl Session {
    /// Takes the host lock, waiting up to `lock_wait`, then checks the host once, telling `say` of
    /// each wait.
    ///
    /// # Errors
    ///
    /// A conflict when another run keeps the lock, else the check's failure.
    pub fn open(
        lock_wait: Duration,
        plan: &Plan,
        interrupt: &Interrupt,
        say: &dyn Fn(&str),
    ) -> Result<Self, Error> {
        let lock = FileLock::acquire(&lock_path(), lock_wait, interrupt, say)?;
        let check = check(plan, interrupt, say)?;
        Ok(Self { lock, check })
    }

    /// Releases the lock and returns the run record's `host_check` and `lock` fields.
    #[must_use]
    pub fn close(self) -> Value {
        json!({ "host_check": self.check, "lock": self.lock.release() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose CPUs 0-3 are two SMT cores (0 with 1, 2 with 3) and 4 and 5 two lone cores.
    fn smt(cpu: usize) -> Vec<usize> {
        let lists = ["0-1", "0-1", "2-3", "2-3", "4", "5", "6", "7"];
        topology::cpu_list(lists[cpu]).unwrap()
    }

    #[test]
    fn a_run_picks_one_cpu_on_each_of_two_physical_cores_of_the_counted_type() {
        type Case<'a> = (
            &'a [usize],
            CoreTypes,
            &'a [u64],
            Result<&'a [usize], &'a str>,
        );
        let p_cores = CoreTypes::Hybrid(vec![0, 1, 2, 3]);
        let all: Vec<usize> = (0..6).collect();
        let cases: [Case<'_>; 9] = [
            (&all, CoreTypes::Uniform, &[], Ok(&[0, 2])),
            (&all, CoreTypes::Uniform, &[4_000_000; 6], Ok(&[0, 2])),
            (&[1, 3, 4, 5], CoreTypes::Uniform, &[], Ok(&[1, 3])),
            (&[4, 5], CoreTypes::Uniform, &[], Ok(&[4, 5])),
            (&all, p_cores.clone(), &[4_700_000, 3_500_000], Ok(&[0, 2])),
            (
                &[0, 1, 4, 5],
                p_cores,
                &[],
                Err("1 physical core(s) qualify"),
            ),
            (
                &[0, 1],
                CoreTypes::Uniform,
                &[],
                Err("1 physical core(s) qualify"),
            ),
            (
                &all,
                CoreTypes::Unknown,
                &[],
                Err("cpu_atom exists without"),
            ),
            (
                &all,
                CoreTypes::Uniform,
                &[4_700_000, 3_500_000],
                Err("report 2 maximum frequencies"),
            ),
        ];
        for (allowed, types, freqs, want) in cases {
            let got = pick(allowed, &types, smt, freqs);
            match want {
                Ok(cpus) => assert_eq!(got.as_deref(), Ok(cpus), "{allowed:?} {types:?}"),
                Err(why) => {
                    let got = got.expect_err("no pick");
                    assert!(got.contains(why), "{allowed:?} {types:?}: {got}");
                }
            }
        }
    }

    #[test]
    fn a_chosen_list_is_distinct_allowed_and_on_separate_cores() {
        let cases: [(&str, Result<&[usize], &str>); 9] = [
            ("0,2", Ok(&[0, 2])),
            ("2,0", Ok(&[0, 2])),
            ("2,0,2", Err("names a CPU twice")),
            ("4", Ok(&[4])),
            ("0,1", Err("cpus 0 and 1 share a physical core")),
            ("0,7", Err("cpu 7 is outside the CPUs")),
            ("0,0", Err("names a CPU twice")),
            ("-1", Err("neither auto nor a CPU list")),
            ("", Err("neither auto nor a CPU list")),
        ];
        let allowed: Vec<usize> = (0..6).collect();
        for (text, want) in cases {
            let got = parse_cpus(text).and_then(|choice| match choice {
                CpuChoice::List(cpus) => chosen(&cpus, &allowed, &CoreTypes::Uniform, smt),
                other => Err(format!("{other:?}")),
            });
            match want {
                Ok(cpus) => assert_eq!(got.as_deref(), Ok(cpus), "{text}"),
                Err(why) => {
                    let got = got.expect_err("refused");
                    assert!(got.contains(why), "{text}: {got}");
                }
            }
        }
        assert_eq!(parse_cpus(" auto "), Ok(CpuChoice::Auto));
    }

    #[test]
    fn the_wait_returns_the_reading_that_cleared_it_and_fails_past_15_minutes() {
        let wait_on = |loads: &[f64]| {
            let (mut at, mut sleeps) = (0, 0_u32);
            let read = || {
                let load = loads[at.min(loads.len() - 1)];
                at += 1;
                Ok(load)
            };
            let sleep = |wait, _| {
                assert_eq!(wait, POLL);
                sleeps += 1;
                Ok(())
            };
            let got = wait_for_quiet(read, sleep, LOAD_CEILING, WAIT);
            (got, sleeps)
        };
        let late = "1-minute load 0.30 still at or over 0.1 after 15 minutes";
        let cases: [(&[f64], Result<f64, &str>, u32); 5] = [
            (&[0.05], Ok(0.05), 0),
            (&[0.5, 0.2, 0.09], Ok(0.09), 2),
            (&[0.1, 0.0], Ok(0.0), 1),
            (&[0.02], Ok(0.02), 0),
            (&[0.3], Err(late), 60),
        ];
        for (loads, want, sleeps) in cases {
            let want = want.map_err(|why| Error::Failed(why.to_owned()));
            assert_eq!(wait_on(loads), (want, sleeps), "{loads:?}");
        }
        let stopped = wait_for_quiet(
            || Ok(0.5),
            |_, _| Err(Error::Interrupted(15)),
            LOAD_CEILING,
            WAIT,
        );
        assert_eq!(stopped, Err(Error::Interrupted(15)));
        let unreadable = wait_for_quiet(|| Err("no loadavg".to_owned()), |_, _| Ok(()), 0.1, WAIT);
        assert_eq!(unreadable, Err(Error::Failed("no loadavg".to_owned())));
    }
}
