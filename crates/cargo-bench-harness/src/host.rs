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
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use bench_harness::topology::{self, CoreTypes};
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
use serde_json::{Value, json};

use crate::bundle::{MANIFEST, SIDES};
use crate::group::{Ended, Interrupt, run_group};
use crate::lock::{HostLock, LockError};

/// The 1-minute load a run waits under.
pub const LOAD_CEILING: f64 = 0.1;
/// How long a run waits for the load.
pub const WAIT: Duration = Duration::from_mins(15);
/// How often the load is read again.
pub const POLL: Duration = Duration::from_secs(15);
/// How long the picked CPUs warm.
pub const WARM: Duration = Duration::from_secs(45);
/// How long past its time the warm-up may run before its group is killed.
pub const WARM_GRACE: Duration = Duration::from_secs(30);
/// The reading a bundle keeps for the run that measures it.
pub const LOAD_FILE: &str = "load_1m.json";
/// One busy loop a CPU, each ending by `timeout` (124). `--foreground` keeps `timeout` in the
/// warm-up's group, so killing the group reaches it.
const WARM_SCRIPT: &str = "rc=0; pids=; for c in \"$@\"; do taskset -c \"$c\" timeout \
     --foreground {s} sh -c 'while :; do :; done' & pids=\"$pids $!\"; done; for p in $pids; do \
     wait \"$p\"; [ \"$?\" -eq 124 ] || rc=1; done; exit $rc";

/// Why a host check stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    /// Another run held the host lock past the wait.
    Held(String),
    /// The check failed.
    Failed(String),
    /// A stopping signal arrived, its number.
    Interrupted(i32),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held(why) | Self::Failed(why) => f.write_str(why),
            Self::Interrupted(signal) => write!(f, "stopped by signal {signal}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<LockError> for HostError {
    fn from(why: LockError) -> Self {
        match why {
            LockError::Held { .. } => Self::Held(why.to_string()),
            LockError::Failed(why) => Self::Failed(why),
            LockError::Interrupted(signal) => Self::Interrupted(signal),
        }
    }
}

/// Which CPUs a run takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpuChoice {
    /// One CPU on each of two physical cores, picked from `/sys`.
    Auto,
    /// These CPUs.
    List(Vec<usize>),
}

/// `auto` or a kernel CPU list such as `0,2`, each CPU named once.
///
/// # Errors
///
/// Anything else, or a CPU named twice.
pub fn parse_cpus(text: &str) -> Result<CpuChoice, String> {
    if text.trim() == "auto" {
        return Ok(CpuChoice::Auto);
    }
    let cpus = topology::cpu_list(text)
        .ok_or_else(|| format!("{text:?} is neither auto nor a CPU list such as 0,2"))?;
    if cpus.iter().collect::<BTreeSet<_>>().len() != cpus.len() {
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

/// The performance-monitoring units that count on the picked CPUs.
#[must_use]
pub fn pmus(types: &CoreTypes) -> Vec<String> {
    let name = match types {
        CoreTypes::Hybrid(_) => "cpu_core",
        CoreTypes::Uniform | CoreTypes::Unknown => "cpu",
    };
    vec![name.to_owned()]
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

/// The CPUs `choice` names on this host.
///
/// # Errors
///
/// As [`pick`] or [`chosen`].
pub fn select(choice: &CpuChoice) -> Result<(Vec<usize>, CoreTypes), String> {
    let allowed = allowed()?;
    let types = core_types();
    let cpus = match choice {
        CpuChoice::Auto => {
            let max_freqs: Vec<u64> = allowed
                .iter()
                .filter_map(|cpu| {
                    let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq");
                    fs::read_to_string(path).ok()?.trim().parse().ok()
                })
                .collect();
            pick(&allowed, &types, topology::siblings_of, &max_freqs)?
        }
        CpuChoice::List(cpus) => chosen(cpus, &allowed, &types, topology::siblings_of)?,
    };
    Ok((cpus, types))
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

/// `wait` as people say it: whole minutes past the first, else seconds.
fn spoken(wait: Duration) -> String {
    let seconds = wait.as_secs();
    if seconds > 60 && seconds.is_multiple_of(60) {
        format!("{} minutes", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

/// A sleep for one wait: it passes `what` to `say` the first time it's called, and stops with a
/// signal.
fn told(
    interrupt: &Interrupt,
    say: &dyn Fn(&str),
    what: impl Fn() -> String,
) -> impl FnMut(Duration) -> Result<(), i32> {
    let mut told = false;
    move |wait| {
        if !told {
            say(&what());
            told = true;
        }
        interrupt.sleep(wait)
    }
}

/// Takes the host lock at `path`, waiting up to `wait` and telling `say` when it waits.
///
/// # Errors
///
/// As [`HostLock::acquire`].
pub fn take_lock(
    path: &Path,
    wait: Duration,
    interrupt: &Interrupt,
    say: &dyn Fn(&str),
) -> Result<HostLock, HostError> {
    let waiting = || {
        format!(
            "another run holds {}, waiting up to {}",
            path.display(),
            spoken(wait)
        )
    };
    let sleep = told(interrupt, say, waiting);
    Ok(HostLock::acquire(path, wait, sleep)?)
}

/// The first 1-minute load under `ceiling`, read every [`POLL`].
///
/// `clock` is the time since some fixed moment, and `sleep` stops early with a signal.
///
/// # Errors
///
/// The load stayed at or over `ceiling` for `wait`, it couldn't be read, or a signal arrived.
pub fn wait_for_quiet(
    mut read_load: impl FnMut() -> Result<f64, String>,
    mut clock: impl FnMut() -> Duration,
    mut sleep: impl FnMut(Duration) -> Result<(), i32>,
    ceiling: f64,
    wait: Duration,
) -> Result<f64, HostError> {
    let start = clock();
    loop {
        let load = read_load().map_err(HostError::Failed)?;
        if load < ceiling {
            return Ok(load);
        }
        if clock().saturating_sub(start) >= wait {
            return Err(HostError::Failed(format!(
                "1-minute load {load:.2} still at or over {ceiling} after {}",
                spoken(wait)
            )));
        }
        sleep(POLL).map_err(HostError::Interrupted)?;
    }
}

/// The warm-up: one busy loop on each of `cpus` for `warm`, all at once, in one `sh`.
#[must_use]
pub fn warm_command(cpus: &[usize], warm: Duration) -> Command {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(WARM_SCRIPT.replace("{s}", &warm.as_secs().to_string()))
        .arg("warm")
        .args(cpus.iter().map(usize::to_string));
    command
}

/// Warms `cpus` for `warm`, killing the warm-up's group when it runs [`WARM_GRACE`] past or a
/// signal arrives. A zero `warm` warms nothing.
///
/// # Errors
///
/// A loop ended other than by its timeout, the warm-up ran past its time or couldn't start, or a
/// signal arrived.
pub fn warm_up(cpus: &[usize], warm: Duration, interrupt: &Interrupt) -> Result<(), HostError> {
    if warm.is_zero() {
        return Ok(());
    }
    let ended = run_group(&mut warm_command(cpus, warm), warm + WARM_GRACE, interrupt)
        .map_err(|why| HostError::Failed(format!("warm-up of CPUs {cpus:?} failed: {why}")))?;
    match ended {
        Ended::Exited(status) if status.success() => Ok(()),
        Ended::Exited(status) => Err(HostError::Failed(format!(
            "warm-up of CPUs {cpus:?} exited {}",
            status.code().unwrap_or(-1)
        ))),
        Ended::TimedOut => Err(HostError::Failed(format!(
            "warm-up of CPUs {cpus:?} ran past {}s",
            (warm + WARM_GRACE).as_secs()
        ))),
        Ended::Interrupted(signal) => Err(HostError::Interrupted(signal)),
    }
}

/// Waits for a quiet host, warms `cpus`, then saves the reading in the bundle at `out`.
///
/// The old reading goes first, the load is read before the warm-up, and the reading is saved only
/// once the warm-up succeeds.
///
/// # Errors
///
/// No CPU or a CPU named twice, an unbuilt side, or `quiet` or `warm` failing.
pub fn wait_load(
    out: &Path,
    cpus: &[usize],
    quiet: impl FnOnce() -> Result<f64, HostError>,
    warm: impl FnOnce(&[usize]) -> Result<(), HostError>,
) -> Result<f64, HostError> {
    let path = out.join(LOAD_FILE);
    if let Err(why) = fs::remove_file(&path)
        && why.kind() != std::io::ErrorKind::NotFound
    {
        return Err(HostError::Failed(format!("{}: {why}", path.display())));
    }
    if cpus.is_empty() || cpus.iter().collect::<BTreeSet<_>>().len() != cpus.len() {
        return Err(HostError::Failed(format!(
            "the CPUs need to be distinct, and at least one, got {cpus:?}"
        )));
    }
    let unbuilt: Vec<&str> = SIDES
        .into_iter()
        .filter(|side| !out.join(side).join(MANIFEST).is_file())
        .collect();
    if !unbuilt.is_empty() {
        return Err(HostError::Failed(format!(
            "{} has no built {}: build the bundle first",
            out.display(),
            unbuilt.join(" or ")
        )));
    }
    let load = quiet()?;
    warm(cpus)?;
    let text = json!({ "load_1m": load, "cpus": cpus }).to_string() + "\n";
    fs::write(&path, text)
        .map_err(|why| HostError::Failed(format!("{}: {why}", path.display())))?;
    Ok(load)
}

/// The reading [`wait_load`] saved in the bundle at `out`.
///
/// # Errors
///
/// The bundle has none.
pub fn saved_load(out: &Path) -> Result<f64, HostError> {
    let path = out.join(LOAD_FILE);
    fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|reading| reading["load_1m"].as_f64())
        .ok_or_else(|| {
            HostError::Failed(format!(
                "{} has no {LOAD_FILE}: wait for a quiet host before measuring it",
                out.display()
            ))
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

/// What a host check sets: the CPUs, the load to wait under, how long to wait and to warm.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Which CPUs.
    pub cpus: CpuChoice,
    /// The 1-minute load to wait under.
    pub load_ceiling: f64,
    /// How long to wait for it.
    pub wait: Duration,
    /// How long to warm the CPUs, zero for no warm-up.
    pub warm: Duration,
}

impl Plan {
    /// A plan that picks and pins `cpus` and waits for and warms nothing, for a count the host's
    /// load and clock don't move.
    #[must_use]
    pub const fn pin_only(cpus: CpuChoice) -> Self {
        Self {
            cpus,
            load_ceiling: f64::INFINITY,
            wait: Duration::ZERO,
            warm: Duration::ZERO,
        }
    }
}

/// The host check a run records.
#[derive(Clone, Debug, PartialEq)]
pub struct HostCheck {
    /// The CPUs the run is pinned to.
    pub cpus: Vec<usize>,
    /// Each picked CPU's SMT siblings, left idle.
    pub siblings: Vec<Vec<usize>>,
    /// The performance-monitoring units that count on them.
    pub pmus: Vec<String>,
    /// The 1-minute load that cleared the wait.
    pub load_1m: f64,
    /// How long the CPUs warmed.
    pub warm: Duration,
    /// When the warm-up ended, UTC.
    pub warm_ended_at: String,
    /// The host name, the first picked CPU's model and the kernel.
    pub host: Value,
}

impl HostCheck {
    /// The run record's `host_check` field.
    #[must_use]
    pub fn json(&self) -> Value {
        json!({
            "cpus": self.cpus, "siblings": self.siblings, "pmus": self.pmus,
            "load_1m": self.load_1m, "warm_seconds": self.warm.as_secs(),
            "warm_ended_at": self.warm_ended_at, "host": self.host,
        })
    }
}

/// Picks the CPUs, waits for a quiet host, warms the CPUs and pins this thread to them, telling
/// `say` of each wait.
///
/// # Errors
///
/// Any step's failure, or a signal arriving.
pub fn check(
    plan: &Plan,
    interrupt: &Interrupt,
    say: &dyn Fn(&str),
) -> Result<HostCheck, HostError> {
    let (cpus, types) = select(&plan.cpus).map_err(HostError::Failed)?;
    let start = Instant::now();
    let waiting = || {
        format!(
            "waiting up to {} for the 1-minute load, {:.2}, to fall under {}",
            spoken(plan.wait),
            read_load().unwrap_or_default(),
            plan.load_ceiling
        )
    };
    let load_1m = wait_for_quiet(
        read_load,
        || start.elapsed(),
        told(interrupt, say, waiting),
        plan.load_ceiling,
        plan.wait,
    )?;
    if !plan.warm.is_zero() {
        say(&format!("warming CPUs {cpus:?} for {}", spoken(plan.warm)));
    }
    warm_up(&cpus, plan.warm, interrupt)?;
    let warm_ended_at = jiff::Timestamp::now().to_string();
    pin(&cpus).map_err(HostError::Failed)?;
    let siblings = cpus
        .iter()
        .map(|&cpu| {
            topology::siblings_of(cpu)
                .into_iter()
                .filter(|&other| other != cpu)
                .collect()
        })
        .collect();
    Ok(HostCheck {
        siblings,
        pmus: pmus(&types),
        load_1m,
        warm: plan.warm,
        warm_ended_at,
        host: topology::host(cpus.first().copied())["host"].clone(),
        cpus,
    })
}

/// The host lock and one host check, held across every step of a run.
#[derive(Debug)]
pub struct Session {
    lock: HostLock,
    check: HostCheck,
}

impl Session {
    /// Takes the lock at `lock_path`, waiting up to `lock_wait`, then checks the host once, telling
    /// `say` of each wait.
    ///
    /// # Errors
    ///
    /// [`HostError::Held`] when another run keeps the lock, else the check's failure.
    pub fn open(
        lock_path: &Path,
        lock_wait: Duration,
        plan: &Plan,
        interrupt: &Interrupt,
        say: &dyn Fn(&str),
    ) -> Result<Self, HostError> {
        let lock = take_lock(lock_path, lock_wait, interrupt, say)?;
        let check = check(plan, interrupt, say)?;
        Ok(Self { lock, check })
    }

    /// The check the session made.
    #[must_use]
    pub const fn check(&self) -> &HostCheck {
        &self.check
    }

    /// Releases the lock and returns the run record's `host_check` and `lock` fields.
    #[must_use]
    pub fn close(self) -> Value {
        json!({ "host_check": self.check.json(), "lock": self.lock.release() })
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
        let cases: [(&str, Result<&[usize], &str>); 7] = [
            ("0,2", Ok(&[0, 2])),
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
                CpuChoice::Auto => Err("auto".to_owned()),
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
        assert_eq!(pmus(&CoreTypes::Hybrid(vec![0])), ["cpu_core"]);
        assert_eq!(pmus(&CoreTypes::Uniform), ["cpu"]);
    }

    /// A host whose load falls through `loads` while the clock moves on by each sleep.
    struct Load {
        loads: Vec<f64>,
        now: Duration,
        sleeps: Vec<Duration>,
    }

    fn wait_on(loads: &[f64], ceiling: f64) -> (Result<f64, HostError>, Load) {
        let host = std::cell::RefCell::new(Load {
            loads: loads.to_vec(),
            now: Duration::ZERO,
            sleeps: Vec::new(),
        });
        let read = || {
            let mut host = host.borrow_mut();
            Ok(if host.loads.len() > 1 {
                host.loads.remove(0)
            } else {
                host.loads[0]
            })
        };
        let got = wait_for_quiet(
            read,
            || host.borrow().now,
            |wait| {
                let mut host = host.borrow_mut();
                host.sleeps.push(wait);
                host.now += wait;
                Ok(())
            },
            ceiling,
            WAIT,
        );
        (got, host.into_inner())
    }

    #[test]
    fn the_wait_returns_the_reading_that_cleared_it_and_fails_past_15_minutes() {
        let cases: [(&[f64], f64, usize); 4] = [
            (&[0.05], 0.05, 0),
            (&[0.5, 0.2, 0.09], 0.09, 2),
            (&[0.1, 0.0], 0.0, 1),
            (&[0.02], 0.02, 0),
        ];
        for (loads, want, sleeps) in cases {
            let (got, host) = wait_on(loads, LOAD_CEILING);
            assert_eq!(got, Ok(want), "{loads:?}");
            assert_eq!(host.sleeps, vec![POLL; sleeps], "{loads:?}");
        }
        let (got, host) = wait_on(&[0.3], LOAD_CEILING);
        assert_eq!(
            got,
            Err(HostError::Failed(
                "1-minute load 0.30 still at or over 0.1 after 15 minutes".to_owned()
            ))
        );
        assert_eq!(host.now, WAIT);
        let interrupted = wait_for_quiet(|| Ok(0.5), || Duration::ZERO, |_| Err(15), 0.1, WAIT);
        assert_eq!(interrupted, Err(HostError::Interrupted(15)));
        let unreadable = wait_for_quiet(
            || Err("no loadavg".to_owned()),
            || Duration::ZERO,
            |_| Ok(()),
            0.1,
            WAIT,
        );
        assert_eq!(unreadable, Err(HostError::Failed("no loadavg".to_owned())));
    }

    #[test]
    fn the_warm_up_is_one_timed_busy_loop_a_cpu_that_sh_reads() {
        let command = warm_command(&[0, 2], WARM);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(command.get_program(), "sh");
        assert_eq!(args[0], "-c");
        assert_eq!(args[2..], ["warm", "0", "2"]);
        assert!(
            args[1].contains("taskset -c \"$c\" timeout --foreground 45 "),
            "{}",
            args[1]
        );
        let parsed = Command::new("sh")
            .args(["-n", "-c", &args[1]])
            .status()
            .unwrap();
        assert!(parsed.success(), "the warm-up script doesn't parse");
    }
}
