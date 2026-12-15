// Project:   bench-harness
// File:      crates/bench-harness/src/pin.rs
// Purpose:   The CPUs a run may use, how setup pins its threads to them and the checks that they stay
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A run's CPUs are its affinity mask cut to one logical CPU on each physical core. Setup reads the
//! mask before it pins anything, pins the driver to the lowest CPU and any worker thread to the
//! next, and reads each pin back. A thread that runs the arm's loop notes the CPU it is on after
//! every iteration into its own [`Slot`], and teardown fails the run if one names another CPU.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};

use crate::noise::{cpu_list, read_cpu_list};
use crate::row::ROWS_VAR;
use crate::sys;

/// Says once a process that a run which can't pin counts unpinned, with no noise fields.
static UNPINNED: Once = Once::new();

static RUN: Mutex<Option<Run>> = Mutex::new(None);

/// A pinned run's state, which setup builds and teardown reads.
struct Run {
    /// The CPUs the process may use, lowest first.
    mask: Vec<usize>,
    /// Thread ids of the runtime workers and loop threads, each pinned to the second CPU.
    workers: Vec<u32>,
    /// Each thread's record of the CPU it ran on, the driver's first.
    slots: Vec<Arc<Slot>>,
    /// What went wrong off the driver thread, reported by [`readback`].
    problems: Vec<String>,
}

fn with_run<T>(f: impl FnOnce(&mut Run) -> T) -> Option<T> {
    RUN.lock().expect("the run's pin state").as_mut().map(f)
}

/// What `/sys` says about core types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreTypes {
    /// One core type, so every CPU qualifies.
    Uniform,
    /// A hybrid host, where only the CPUs of `/sys/devices/cpu_core/cpus` qualify.
    Hybrid(Vec<usize>),
    /// `/sys/devices/cpu_atom` without a `cpu_core` list, so the cores can't be told apart.
    Unknown,
}

/// The host's core types from the text of `/sys/devices/cpu_core/cpus` and whether
/// `/sys/devices/cpu_atom` exists.
pub fn core_types(cpu_core: Option<&str>, has_cpu_atom: bool) -> CoreTypes {
    match cpu_core {
        Some(text) => cpu_list(text).map_or(CoreTypes::Unknown, CoreTypes::Hybrid),
        None if has_cpu_atom => CoreTypes::Unknown,
        None => CoreTypes::Uniform,
    }
}

/// Why `mask` can't carry a measured run: it names two CPUs of one physical core, or on a hybrid host
/// a CPU outside `cpu_core`, or the host's core types are unknown. `siblings` is a CPU's
/// `thread_siblings_list`, itself included.
pub fn check_mask(
    mask: &[usize],
    types: &CoreTypes,
    siblings: impl Fn(usize) -> Vec<usize>,
) -> Result<(), String> {
    if mask.is_empty() {
        return Err("the affinity mask is empty".to_owned());
    }
    match types {
        CoreTypes::Unknown => {
            return Err(
                "/sys/devices/cpu_atom exists without /sys/devices/cpu_core/cpus, so the cores can't be told apart"
                    .to_owned(),
            );
        }
        CoreTypes::Hybrid(core) => {
            if let Some(cpu) = mask.iter().find(|cpu| !core.contains(cpu)) {
                return Err(format!("cpu {cpu} is outside /sys/devices/cpu_core/cpus"));
            }
        }
        CoreTypes::Uniform => {}
    }
    for &cpu in mask {
        let twin = siblings(cpu)
            .into_iter()
            .find(|&other| other != cpu && mask.contains(&other));
        if let Some(other) = twin {
            return Err(format!("cpus {cpu} and {other} share a physical core"));
        }
    }
    Ok(())
}

/// `mask` cut to its lowest CPU on each physical core, and on a hybrid host to `cpu_core` CPUs. A
/// runner such as Gungraun's hands over every P-core thread under `taskset`, siblings included.
pub fn narrow(
    mask: &[usize],
    types: &CoreTypes,
    siblings: impl Fn(usize) -> Vec<usize>,
) -> Vec<usize> {
    let mut kept: Vec<usize> = Vec::new();
    for &cpu in mask {
        let wrong_type = matches!(types, CoreTypes::Hybrid(core) if !core.contains(&cpu));
        if !wrong_type && !siblings(cpu).iter().any(|other| kept.contains(other)) {
            kept.push(cpu);
        }
    }
    kept
}

/// A CPU's `thread_siblings_list`, empty where it can't be read.
fn siblings_of(cpu: usize) -> Vec<usize> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    read_cpu_list(Path::new(&path)).unwrap_or_default()
}

/// The CPUs this process may run on, narrowed to one per physical core, if they can carry a measured
/// run.
fn reserve() -> Result<Vec<usize>, String> {
    let mask = sys::affinity(None).map_err(|e| format!("can't read the affinity mask: {e}"))?;
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let types = core_types(
        read("/sys/devices/cpu_core/cpus").as_deref(),
        Path::new("/sys/devices/cpu_atom").exists(),
    );
    let mask = narrow(&mask, &types, siblings_of);
    check_mask(&mask, &types, siblings_of)?;
    Ok(mask)
}

/// Read the mask before any thread is pinned, then pin the driver to its lowest CPU, and return the
/// driver's slot.
///
/// A mask that can't carry a measured run fails the run when `records_rows`, and otherwise goes ahead
/// unpinned with no slot, saying so once.
pub fn start(records_rows: bool) -> Option<Arc<Slot>> {
    *RUN.lock().expect("the run's pin state") = None;
    let mask = match reserve() {
        Ok(mask) => mask,
        Err(why) => {
            assert!(
                !records_rows,
                "{ROWS_VAR} is set, so the run must be pinned: {why}"
            );
            UNPINNED.call_once(|| eprintln!("unpinned: {why}, so rows carry no noise fields"));
            return None;
        }
    };
    let driver = mask[0];
    sys::pin(None, driver).unwrap_or_else(|e| panic!("pinning the driver to cpu {driver}: {e}"));
    let slot = Arc::new(Slot::new(driver));
    *RUN.lock().expect("the run's pin state") = Some(Run {
        mask,
        workers: Vec::new(),
        slots: vec![Arc::clone(&slot)],
        problems: Vec::new(),
    });
    Some(slot)
}

/// The CPUs the run may use, empty when it isn't pinned.
pub fn cpus() -> Vec<usize> {
    with_run(|run| run.mask.clone()).unwrap_or_default()
}

/// Pin the calling thread to the worker CPU, the second of the mask, and register its thread id for
/// the read-back. A failure is kept for [`readback`], because a runtime's thread-start hook can't
/// stop the run.
fn claim(run: &mut Run) -> Option<usize> {
    let tid = sys::current_tid();
    let Some(&cpu) = run.mask.get(1) else {
        run.problems.push(format!(
            "thread {tid} is a worker, and the mask holds one CPU"
        ));
        return None;
    };
    if let Err(why) = sys::pin(None, cpu) {
        run.problems
            .push(format!("pinning thread {tid} to cpu {cpu}: {why}"));
        return None;
    }
    run.workers.push(tid);
    Some(cpu)
}

/// A runtime worker's thread-start hook, for tokio's `on_thread_start`.
///
/// It pins the thread to the worker CPU and registers its id, so setup's read-back checks the pin.
/// The thread runs no loop of its own, so it has no slot. Nothing happens in a run that isn't pinned.
pub fn worker_started() {
    with_run(claim);
}

/// The first call of a thread that runs part of the arm's loop: it pins the thread to the worker CPU
/// and returns the slot the thread notes its CPU into after every iteration.
#[must_use]
pub fn loop_thread() -> Arc<Slot> {
    let slot = with_run(|run| {
        let cpu = claim(run)?;
        let slot = Arc::new(Slot::new(cpu));
        run.slots.push(Arc::clone(&slot));
        Some(slot)
    });
    slot.flatten().unwrap_or_else(|| Arc::new(Slot::inert()))
}

/// What a thread's affinity says against the CPU it was pinned to, `None` when it is that CPU alone.
pub fn affinity_problem(who: &str, want: usize, got: &[usize]) -> Option<String> {
    (got != [want]).then(|| format!("{who} is allowed on cpus {got:?}, and was pinned to {want}"))
}

/// Setup's read-back: each pinned thread's mask is its CPU alone, nothing went wrong in a worker's
/// start hook, and every thread setup started for the arm (`counted`, the ids of the declared ones)
/// went through one. A thread that skipped the hooks keeps the driver's CPU and would pass the mask
/// check, so it is named here.
///
/// # Errors
///
/// Every mismatch, every unregistered thread and every failure the hooks kept, joined.
pub fn readback(counted: &[u32]) -> Result<(), String> {
    let Some((mask, workers, mut problems)) =
        with_run(|run| (run.mask.clone(), run.workers.clone(), run.problems.clone()))
    else {
        return Ok(());
    };
    problems.extend(
        counted
            .iter()
            .filter(|tid| !workers.contains(tid))
            .map(|tid| {
                format!("thread {tid} runs the arm and never called worker_started or loop_thread, so it kept the driver's cpu")
            }),
    );
    let mut check = |who: String, tid: Option<u32>, want: usize| {
        let got = sys::affinity(tid).map_err(|e| format!("{who}: can't read its affinity: {e}"));
        match got {
            Ok(got) => problems.extend(affinity_problem(&who, want, &got)),
            Err(why) => problems.push(why),
        }
    };
    check("the driver".to_owned(), None, mask[0]);
    for tid in workers {
        check(format!("worker thread {tid}"), Some(tid), mask[1]);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join(", "))
    }
}

/// Teardown's check that no thread that ran the arm's loop left its CPU.
///
/// # Errors
///
/// The first CPU a slot saw that wasn't its thread's own.
pub fn strays() -> Result<(), String> {
    let slots = with_run(|run| run.slots.clone()).unwrap_or_default();
    match slots.iter().find_map(|slot| slot.stray()) {
        Some((pinned, cpu)) => Err(format!("a thread pinned to cpu {pinned} ran on cpu {cpu}")),
        None => Ok(()),
    }
}

/// Nothing seen yet in a slot.
const NO_STRAY: u64 = u64::MAX;

/// The CPU a thread that runs the arm's loop is pinned to, and the first other CPU it was seen on.
pub struct Slot {
    pinned: Option<usize>,
    stray: AtomicU64,
}

impl Slot {
    const fn new(pinned: usize) -> Self {
        Self {
            pinned: Some(pinned),
            stray: AtomicU64::new(NO_STRAY),
        }
    }

    /// A slot for a run that isn't pinned, which notes nothing.
    #[must_use]
    pub const fn inert() -> Self {
        Self {
            pinned: None,
            stray: AtomicU64::new(NO_STRAY),
        }
    }

    /// Note the CPU this thread is on, at the end of an iteration.
    pub fn note(&self) {
        if self.pinned.is_some() {
            self.record(sys::current_cpu());
        }
    }

    /// The first CPU other than the pinned one is kept, and nothing replaces it.
    fn record(&self, cpu: usize) {
        if self.pinned.is_some_and(|pinned| pinned != cpu) {
            let _ = self.stray.compare_exchange(
                NO_STRAY,
                cpu as u64,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    /// The pinned CPU and the first other CPU noted, when there was one.
    fn stray(&self) -> Option<(usize, usize)> {
        let pinned = self.pinned?;
        let cpu = self.stray.load(Ordering::Relaxed);
        (cpu != NO_STRAY).then(|| (pinned, usize::try_from(cpu).unwrap_or(usize::MAX)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose CPUs 0 and 1 share a core, and 2 and 3 another, with `siblings` as `/sys` reads.
    fn smt(cpu: usize) -> Vec<usize> {
        let lists = ["0-1", "0-1", "2-3", "2-3", "4", "5"];
        cpu_list(lists[cpu]).expect("a fake thread_siblings_list")
    }

    #[test]
    fn a_mask_needs_its_cpus_on_distinct_physical_cores_of_one_type() {
        let hybrid = CoreTypes::Hybrid(vec![0, 1, 2, 3]);
        let cases: [(&[usize], CoreTypes, Result<(), &str>); 11] = [
            (&[0, 2], CoreTypes::Uniform, Ok(())),
            (&[0], CoreTypes::Uniform, Ok(())),
            (&[0, 2, 4, 5], CoreTypes::Uniform, Ok(())),
            (&[0, 1], CoreTypes::Uniform, Err("cpus 0 and 1 share")),
            (&[1, 2, 3], CoreTypes::Uniform, Err("cpus 2 and 3 share")),
            (&[0, 2], hybrid.clone(), Ok(())),
            (&[0, 5], hybrid, Err("cpu 5 is outside")),
            (&[0, 2], CoreTypes::Unknown, Err("cpu_atom")),
            (&[], CoreTypes::Uniform, Err("empty")),
            (&[0, 2], CoreTypes::Hybrid(vec![0]), Err("cpu 2 is outside")),
            (&[4, 5], CoreTypes::Uniform, Ok(())),
        ];
        for (mask, types, want) in cases {
            let got = check_mask(mask, &types, smt);
            match want {
                Ok(()) => assert_eq!(got, Ok(()), "{mask:?} {types:?}"),
                Err(why) => {
                    let got = got.expect_err("a mask that can't carry a run");
                    assert!(got.contains(why), "{mask:?} {types:?}: {got}");
                }
            }
        }
    }

    #[test]
    fn a_wide_mask_narrows_to_one_cpu_per_physical_core_of_the_counted_type() {
        let p_cores = CoreTypes::Hybrid(vec![0, 1, 2, 3]);
        let cases: [(&[usize], &CoreTypes, &[usize]); 6] = [
            (&[0, 1, 2, 3], &p_cores, &[0, 2]),
            (&[0, 1, 2, 3, 4, 5], &p_cores, &[0, 2]),
            (&[1, 3, 4], &p_cores, &[1, 3]),
            (&[4, 5], &p_cores, &[]),
            (&[0, 1, 2, 3, 4, 5], &CoreTypes::Uniform, &[0, 2, 4, 5]),
            (&[1, 2, 3], &CoreTypes::Uniform, &[1, 2]),
        ];
        for (mask, types, want) in cases {
            let got = narrow(mask, types, smt);
            assert_eq!(got, want, "{mask:?} {types:?}");
            let checked = check_mask(&got, types, smt);
            assert_eq!(
                checked.is_ok(),
                !want.is_empty(),
                "{mask:?} {types:?}: {checked:?}"
            );
        }
    }

    #[test]
    fn the_core_types_come_from_the_cpu_core_list_and_the_cpu_atom_directory() {
        for (list, atom, want) in [
            (Some("0-7\n"), true, CoreTypes::Hybrid((0..8).collect())),
            (Some("0-7"), false, CoreTypes::Hybrid((0..8).collect())),
            (None, true, CoreTypes::Unknown),
            (None, false, CoreTypes::Uniform),
            (Some("junk"), false, CoreTypes::Unknown),
            (Some(""), true, CoreTypes::Unknown),
        ] {
            assert_eq!(core_types(list, atom), want, "{list:?} {atom}");
        }
    }

    #[test]
    fn a_slot_keeps_the_first_cpu_other_than_its_own() {
        let slot = Slot::new(3);
        assert_eq!(slot.stray(), None);
        slot.record(3);
        assert_eq!(slot.stray(), None);
        slot.record(5);
        slot.record(6);
        slot.record(3);
        assert_eq!(slot.stray(), Some((3, 5)));
        let inert = Slot::inert();
        inert.note();
        inert.record(9);
        assert_eq!(inert.stray(), None);
    }

    #[test]
    fn a_pin_is_one_cpu_and_anything_else_is_a_mismatch() {
        for (got, bad) in [
            (&[2][..], false),
            (&[2, 3][..], true),
            (&[3][..], true),
            (&[][..], true),
        ] {
            let found = affinity_problem("the driver", 2, got);
            assert_eq!(found.is_some(), bad, "{got:?}");
            if let Some(why) = found {
                assert!(why.contains("pinned to 2"), "{why}");
            }
        }
    }

    /// The real calls, on the first CPU this process may use: pin, read back, and where it is running.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_pins_to_a_cpu_and_reads_the_pin_back() {
        let first = sys::affinity(None).expect("an affinity mask")[0];
        sys::pin(None, first).expect("pin to an allowed CPU");
        assert_eq!(sys::affinity(None).expect("read back"), vec![first]);
        assert_eq!(sys::current_cpu(), first);
        assert!(sys::pin(None, usize::MAX).is_err());
    }

    /// A worker and a loop thread pin to the second CPU, the read-back passes, and a slot that saw
    /// another CPU fails the teardown check. Needs two CPUs in the mask.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_worker_hook_pins_registers_and_the_read_back_checks_it() {
        let allowed = sys::affinity(None).expect("an affinity mask");
        let [driver, worker, ..] = allowed[..] else {
            eprintln!("skipped: the mask holds one CPU");
            return;
        };
        sys::pin(None, driver).expect("pin the driver");
        *RUN.lock().expect("the run's pin state") = Some(Run {
            mask: vec![driver, worker],
            workers: Vec::new(),
            slots: vec![Arc::new(Slot::new(driver))],
            problems: Vec::new(),
        });
        assert_eq!(cpus(), vec![driver, worker]);
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            worker_started();
            let slot = loop_thread();
            slot.note();
            tx.send((slot, sys::current_tid()))
                .expect("the test is listening");
            done_rx.recv().ok();
        });
        let (slot, tid) = rx.recv().expect("the loop thread's slot");
        assert_eq!(readback(&[tid]), Ok(()), "driver {driver}, worker {worker}");
        assert_eq!(strays(), Ok(()));
        slot.record(driver);
        let why = strays().expect_err("a slot that saw another CPU");
        assert!(why.contains(&format!("pinned to cpu {worker}")), "{why}");
        done_tx.send(()).ok();
        thread.join().expect("the loop thread ends");
        *RUN.lock().expect("the run's pin state") = None;
        assert_eq!(readback(&[]), Ok(()));
    }

    /// A thread started after the driver's pin inherits the driver's CPU alone, so its own mask looks
    /// right. Only the registration tells it from a worker pinned to the second CPU.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_skipped_the_hooks_fails_the_read_back() {
        let allowed = sys::affinity(None).expect("an affinity mask");
        let [driver, worker, ..] = allowed[..] else {
            eprintln!("skipped: the mask holds one CPU");
            return;
        };
        sys::pin(None, driver).expect("pin the driver");
        *RUN.lock().expect("the run's pin state") = Some(Run {
            mask: vec![driver, worker],
            workers: Vec::new(),
            slots: vec![Arc::new(Slot::new(driver))],
            problems: Vec::new(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            tx.send(sys::current_tid()).expect("the test is listening");
            done_rx.recv().ok();
        });
        let tid = rx.recv().expect("the thread's id");
        assert_eq!(sys::affinity(Some(tid)).expect("its mask"), vec![driver]);
        let why = readback(&[tid]).expect_err("a thread that never registered");
        assert!(
            why.contains(&format!("thread {tid} runs the arm and never called")),
            "{why}"
        );
        assert_eq!(readback(&[]), Ok(()));
        done_tx.send(()).ok();
        thread.join().expect("the thread ends");
        *RUN.lock().expect("the run's pin state") = None;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_with_one_cpu_to_run_on_fails_the_read_back() {
        let only = sys::affinity(None).expect("an affinity mask")[0];
        *RUN.lock().expect("the run's pin state") = Some(Run {
            mask: vec![only],
            workers: Vec::new(),
            slots: Vec::new(),
            problems: Vec::new(),
        });
        worker_started();
        let why = readback(&[]).expect_err("a worker with no second CPU");
        assert!(why.contains("the mask holds one CPU"), "{why}");
        *RUN.lock().expect("the run's pin state") = None;
    }
}
