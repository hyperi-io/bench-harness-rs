// Project:   bench-harness
// File:      crates/bench-harness/src/case.rs
// Purpose:   Setup, the warm iteration and the counted loop of one arm
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! [`case()`](crate::case()) builds the arm a bench id names, pins it and warms it. [`run`] is the only call Gungraun
//! counts.

use std::cell::{Cell, RefCell};
use std::hint::black_box;
use std::sync::Arc;

use xxhash_rust::xxh3::xxh3_64_with_seed;

use crate::arm::{Arm, BatchIteration, Body, Iteration, Meta, Warming};
use crate::config::{
    ALLOCATOR_VAR, CAP_SOURCE_VAR, CAP_VAR, CLASS_VAR, Cap, TCACHE_VAR, n_from_env, tcache_setting,
};
use crate::noise::{Ticks, noise_start};
use crate::pin::{self, Slot};
use crate::row::rows_recorded;
use crate::sink::{Replay, Sink};
use crate::sys;
use crate::threads::{Tasks, identities, tasks};

/// An arm after setup, passed to the counted call.
pub struct Case {
    pub(crate) meta: Meta,
    pub(crate) workload: String,
    pub(crate) body: Body,
    pub(crate) allocator: String,
    pub(crate) class: String,
    pub(crate) fingerprint: u64,
    pub(crate) tasks: Tasks,
    /// The `/proc/stat` ticks of each masked CPU at the end of setup, none for a run that isn't pinned.
    pub(crate) noise: Vec<Ticks>,
    /// One iteration's committed digest, none on a pending arm.
    pub(crate) expect: Option<u64>,
    /// The driver's record of the CPU it ran on.
    pub(crate) slot: Option<Arc<Slot>>,
    pub(crate) sink: Sink,
    /// The digest of the declared workload state, or of the selected inputs where none is declared.
    pub(crate) state: Box<dyn Fn() -> u64>,
    pub(crate) reset: Option<Box<dyn FnMut()>>,
    /// The state's digest as the counted interval starts.
    pub(crate) state_start: u64,
    pub(crate) warm: Warm,
    pub(crate) cap: Cap,
    /// The warm iteration's call schedule, on an arm with a sink-only arm and on that arm.
    pub(crate) schedule: Option<u64>,
}

/// What setup's warm read found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Warm {
    /// The warm iteration's instructions, none where no counter was read or the arm is cold.
    pub(crate) count: Option<u64>,
}

/// What the counted call returns: Gungraun drops it after counting stops, in [`teardown()`](crate::teardown()).
pub struct Done {
    pub(crate) case: Case,
    pub(crate) sum: u64,
    pub(crate) completed: u64,
    /// The bits any iteration's digest differed from the committed one in, zero when all matched.
    pub(crate) differ: u64,
}

/// What setup declares about the workload besides its inputs.
pub struct Declared {
    pub(crate) state: Option<Box<dyn Fn() -> u64>>,
    pub(crate) reset: Option<Box<dyn FnMut()>>,
    pub(crate) slices: u64,
    /// Setup ran a throwaway warm.
    pub(crate) throwaway: bool,
    /// The throwaway warm's instructions, where a counter was read.
    pub(crate) throwaway_count: Option<u64>,
}

impl Declared {
    const fn new() -> Self {
        Self {
            state: None,
            reset: None,
            slices: 0,
            throwaway: false,
            throwaway_count: None,
        }
    }
}

thread_local! {
    static FINGERPRINT: Cell<Option<u64>> = const { Cell::new(None) };
    static DECLARED: RefCell<Declared> = const { RefCell::new(Declared::new()) };
}

/// Fold one selected record into this setup's fingerprint, so the row names what the arm read, in order.
///
/// A setup that selects nothing fails [`case()`](crate::case()), because a row with no fingerprint can't show that two
/// sides read the same inputs.
pub fn select(record: &[u8]) {
    FINGERPRINT.set(Some(xxh3_64_with_seed(
        record,
        FINGERPRINT.get().unwrap_or(0),
    )));
}

/// The xxh3-64 digest of `bytes` from seed 0, for an arm's declared state.
#[must_use]
pub fn digest_of(bytes: &[u8]) -> u64 {
    xxh3_64_with_seed(bytes, 0)
}

/// [`select`] each of `records`, in order.
pub fn select_all<T: AsRef<[u8]>>(records: impl IntoIterator<Item = T>) {
    for record in records {
        select(record.as_ref());
    }
}

/// Declare the workload state the counted interval starts from, as a digest of its inputs and what
/// setup builds from them, never the code's own caches or allocator state.
///
/// The harness takes it after setup, again after the warm iteration's reset, and again at teardown.
/// An arm that declares none starts from the inputs it [`select`]ed.
pub fn declare_state(digest: impl Fn() -> u64 + 'static) {
    DECLARED.with_borrow_mut(|declared| declared.state = Some(Box::new(digest)));
}

/// Declare how the arm puts its workload back after the warm iteration, by rebuilding its input or
/// rewinding its cursor. The reset starts and ends no thread.
pub fn declare_reset(reset: impl FnMut() + 'static) {
    DECLARED.with_borrow_mut(|declared| declared.reset = Some(Box::new(reset)));
}

/// Declare the bytes of the per-iteration slices setup built, which must fit the run's cap.
pub fn declare_slices(bytes: u64) {
    DECLARED.with_borrow_mut(|declared| declared.slices = bytes);
}

/// Run `warm` under the warm instruction counters.
///
/// It warms the code and lazy statics of the arm's path on a spare value that doesn't consume its
/// workload, so the arm's own buffers still grow inside the interval. A non-resettable arm calls it
/// from setup and reports the count as its `warm_count`, and a [`Arm::cold`] arm doesn't call it.
///
/// # Panics
///
/// When the run records rows and a counter can't be opened or read, `warm` starts or ends a thread,
/// or setup already ran a throwaway warm.
pub fn warm_throwaway(warm: impl FnOnce()) {
    let count = throwaway(warm, &tasks, rows_recorded())
        .unwrap_or_else(|why| panic!("the throwaway warm: {why}"));
    record_throwaway(count);
}

/// Note that setup ran its throwaway warm, with the count the warm read.
pub fn record_throwaway(count: Option<u64>) {
    DECLARED.with_borrow_mut(|declared| {
        assert!(
            !declared.throwaway,
            "setup ran two throwaway warms, and the second would replace the first's count"
        );
        declared.throwaway = true;
        declared.throwaway_count = count;
    });
}

/// Run `warm`, counted when `rows`, and fail when it started or ended a thread, since the counters
/// cover the threads that ran when it began.
pub fn throwaway(
    warm: impl FnOnce(),
    now: &dyn Fn() -> Tasks,
    rows: bool,
) -> Result<Option<u64>, String> {
    let before = now();
    let count = if rows {
        let tids: Vec<u32> = before.keys().copied().collect();
        let counted = sys::count_instructions(&tids, sys::current_tid(), pmu_bits(), warm);
        Some(counted.map_err(|why| why.to_string())?)
    } else {
        warm();
        None
    };
    let after = now();
    if identities(&after) != identities(&before) {
        return Err(format!(
            "it changed the threads: {after:?} after it, {before:?} before"
        ));
    }
    Ok(count)
}

/// The config's high bits that name the pinned CPUs' PMU on a hybrid host, 0 elsewhere.
pub fn pmu_bits() -> u64 {
    let text = std::fs::read_to_string("/sys/bus/event_source/devices/cpu_core/type").ok();
    sys::pmu_config_bits(sys::pmu_type(text.as_deref()))
}

/// Build the arm `name` of workload `workload`'s `arms`, the setup a bench id names, then pin the
/// run, warm it and reset it.
///
/// # Panics
///
/// When `arms` has no arm `name`, the arm commits no [`Arm::expect`] digest, its setup [`select`]s no
/// record or declares more slice bytes than the cap, the run's config didn't set the allocator or the
/// cap, or under glibc malloc the run's `GLIBC_TUNABLES` lacks the tcache count the config set, so no count is taken
/// without them. Also when a pin read back wrong, the warm iteration or the reset changed the thread
/// set, or the reset left the declared state changed. With `BENCH_ROWS_FILE` set, also when the
/// affinity mask can't carry a measured run, `/proc/stat` can't be read or the warm counters can't be
/// opened.
#[must_use]
#[track_caller]
pub fn case(workload: &str, arms: &[Arm], name: &str) -> Case {
    let var = |name| std::env::var(name).unwrap_or_default();
    let (allocator, class) = (var(ALLOCATOR_VAR), var(CLASS_VAR));
    let (cap, source) = (var(CAP_VAR), var(CAP_SOURCE_VAR));
    let rows = rows_recorded();
    let slot = pin::start(rows);
    let mut case = build_case(
        workload,
        arms,
        name,
        [
            &allocator,
            &class,
            &var("GLIBC_TUNABLES"),
            &var(TCACHE_VAR),
            &cap,
            &source,
        ],
    );
    case.slot = slot;
    if let Some(n) = n_from_env().unwrap_or_else(|why| panic!("{why}")) {
        case.meta.diagnosis(n);
    }
    let counted: Vec<u32> = case
        .tasks
        .iter()
        .filter(|(_, task)| case.meta.threads.contains(&task.name))
        .map(|(tid, _)| *tid)
        .collect();
    if let Err(why) = pin::readback(&counted) {
        panic!("{name}: {why}");
    }
    let bits = if rows { pmu_bits() } else { 0 };
    warm_up(&mut case, rows, &tasks, bits).unwrap_or_else(|why| panic!("{why}"));
    case.noise = noise_start(&pin::cpus(), rows);
    case
}

/// The digest an arm commits: its own, none for an arm on the pending list, and an error for any
/// other arm without one, so a new arm can't ship unchecked.
pub fn committed(name: &str, expect: Option<u64>, pending: bool) -> Result<Option<u64>, String> {
    match (expect, pending) {
        (Some(_), _) | (None, true) => Ok(expect),
        (None, false) => Err(format!(
            "{name}: no committed expected digest, and the arm isn't on the pending list: call .expect(d) with one iteration's digest, from an independent source"
        )),
    }
}

#[track_caller]
pub fn build_case(workload: &str, arms: &[Arm], name: &str, env: [&str; 6]) -> Case {
    let [allocator, class, tunables, tcache, cap, cap_source] = env;
    assert!(
        !allocator.is_empty(),
        "{ALLOCATOR_VAR} unset: main! must take config()"
    );
    if allocator == "glibc" {
        let Ok(count) = tcache.parse::<u32>() else {
            panic!("{TCACHE_VAR}={tcache:?}: main! must take config()");
        };
        let setting = tcache_setting(count);
        assert!(
            tunables.split(':').any(|tunable| tunable == setting),
            "GLIBC_TUNABLES lacks {setting}: {tunables:?}"
        );
    }
    let cap = cap
        .parse::<u64>()
        .ok()
        .filter(|_| !cap_source.is_empty())
        .map(|bytes| Cap {
            bytes,
            source: cap_source.to_owned(),
        });
    let Some(cap) = cap else {
        panic!("{CAP_VAR} unset: main! must take config()");
    };
    let Some(arm) = arms.iter().find(|arm| arm.meta.name == name) else {
        panic!("no arm {name}");
    };
    let expect = committed(name, arm.meta.expect, arm.meta.digest_pending)
        .unwrap_or_else(|why| panic!("{why}"));
    FINGERPRINT.set(None);
    DECLARED.with_borrow_mut(|declared| *declared = Declared::new());
    let body = match (&arm.setup, &arm.meta.replay_of) {
        (Some(setup), _) => setup(),
        (None, Some(source)) => replay(name, source, arms, expect),
        (None, None) => unreachable!("invariant: only Arm::replay builds an arm with no setup"),
    };
    let Some(fingerprint) = FINGERPRINT.get() else {
        panic!("{name}: setup selected no record, so the row has no fingerprint");
    };
    let declared =
        DECLARED.with_borrow_mut(|declared| std::mem::replace(declared, Declared::new()));
    assert!(
        declared.slices <= cap.bytes,
        "{name}: setup builds {} bytes of slices, over the {} byte cap from {}",
        declared.slices,
        cap.bytes,
        cap.source
    );
    assert!(
        declared.reset.is_none() || declared.state.is_some(),
        "{name}: setup declares a reset and no state, so nothing would check that the reset worked"
    );
    let setup_warms = arm.meta.warming == Warming::Setup;
    assert!(
        declared.throwaway == setup_warms,
        "{name}: {}",
        if setup_warms {
            "a non_resettable() arm's setup warms it with warm_throwaway(), or the arm is cold()"
        } else {
            "a resettable arm is warmed by its warm iteration, which would replace the throwaway's count, and a cold() arm runs none: call non_resettable() or drop the throwaway"
        }
    );
    let state: Box<dyn Fn() -> u64> = declared
        .state
        .unwrap_or_else(|| Box::new(move || fingerprint));
    Case {
        meta: arm.meta.clone(),
        workload: workload.to_owned(),
        body,
        allocator: allocator.to_owned(),
        class: class.to_owned(),
        fingerprint,
        tasks: tasks(),
        noise: Vec::new(),
        expect,
        slot: None,
        sink: Sink::new(name, expect),
        state_start: state(),
        state,
        reset: declared.reset,
        warm: Warm {
            count: declared.throwaway_count,
        },
        cap,
        schedule: None,
    }
}

/// A sink-only arm's iteration: `source`'s setup, one iteration of it into a sink that copies its
/// calls, outside any count, then a replay of those calls. The source's declarations are dropped,
/// because the replay consumes nothing and its only slices are the copy.
///
/// # Panics
///
/// When `arms` has no arm `source`, `source` is itself a replay or isn't a returned-path arm, or its
/// iteration's output isn't the committed digest.
fn replay(name: &str, source: &str, arms: &[Arm], expect: Option<u64>) -> Body {
    let Some(setup) = arms
        .iter()
        .find(|arm| arm.meta.name == source)
        .and_then(|arm| arm.setup.as_ref())
    else {
        panic!("{name} replays {source}, which isn't an arm with a setup of its own");
    };
    let Body::Sunk(mut one) = setup() else {
        panic!("{name} replays {source}, which puts nothing through the sink");
    };
    let mut sink = Sink::new(name, expect);
    sink.start_log(true);
    sink.begin_warm();
    one(0, &mut sink);
    sink.finish();
    let Some((_, Some(capture))) = sink.take_log() else {
        unreachable!("invariant: the log started with a copy")
    };
    let size = capture.size() as u64;
    DECLARED.with_borrow_mut(|declared| *declared = Declared::new());
    declare_slices(size);
    Body::Sunk(Replay::new(capture, one).iteration())
}

/// One warm iteration of `body`, whose sink output is checked like any other iteration's. Returns the
/// sink's digest on a returned-path arm.
pub fn warm_once(body: &mut Body, sink: &mut Sink) -> Option<u64> {
    match body {
        Body::Record(one) => {
            black_box(one(black_box(0)));
            None
        }
        Body::Batch(one) => {
            black_box(one(black_box(0)));
            None
        }
        Body::Sunk(one) => {
            sink.begin_warm();
            one(black_box(0), sink);
            Some(black_box(sink.finish()))
        }
    }
}

/// Setup's last steps for a resettable arm: one untimed iteration under the warm counters, a check
/// that it started no thread, the arm's reset, and a check that the reset started none and left the
/// declared state as setup built it. A non-resettable arm runs none of it.
///
/// On an arm with a sink-only arm, and on that arm, the warm iteration notes the call schedule. Where
/// such an arm commits no digest, every counted iteration must then match the warm one's.
///
/// `now` reads the thread set, and `bits` is the counter config's PMU bits.
pub fn warm_up(
    case: &mut Case,
    rows: bool,
    now: &dyn Fn() -> Tasks,
    bits: u64,
) -> Result<(), String> {
    let name = case.meta.name.clone();
    case.state_start = (case.state)();
    if case.meta.warming != Warming::Iteration {
        return Ok(());
    }
    let before = case.state_start;
    let tids: Vec<u32> = case.tasks.keys().copied().collect();
    let paired = case.meta.sink_arm.is_some() || case.meta.replay_of.is_some();
    if paired {
        case.sink.start_log(false);
    }
    let mut digest = None;
    case.warm.count = if rows {
        let warm = || digest = warm_once(&mut case.body, &mut case.sink);
        let counted = sys::count_instructions(&tids, sys::current_tid(), bits, warm)
            .map_err(|why| format!("{name}: the warm read: {why}"))?;
        Some(counted)
    } else {
        digest = warm_once(&mut case.body, &mut case.sink);
        None
    };
    if paired {
        case.schedule = case.sink.take_log().map(|(log, _)| log.schedule());
        if let (None, Some(digest)) = (case.expect, digest) {
            case.sink.expect_each(digest);
        }
    }
    let after = now();
    if identities(&after) != identities(&case.tasks) {
        return Err(format!(
            "{name}: the warm iteration changed the threads: {after:?} after it, {:?} at setup",
            case.tasks
        ));
    }
    if let Some(reset) = case.reset.as_mut() {
        reset();
    }
    let reset = now();
    if identities(&reset) != identities(&after) {
        return Err(format!(
            "{name}: the reset started or ended a thread: {after:?} before it, {reset:?} after"
        ));
    }
    case.state_start = (case.state)();
    if case.state_start != before {
        return Err(format!(
            "{name}: the reset left the declared state at digest {}, and setup built {before}",
            case.state_start
        ));
    }
    Ok(())
}

/// Run the case's iteration `n` times and return the sum, so nothing is optimised away.
///
/// The case comes back inside [`Done`]: Gungraun drops a bench's result after the count
/// stops, so the setup data the iteration holds is freed outside the count.
///
/// # Panics
///
/// When a returned-path arm's iteration leaves a digest in its [`Sink`] other than the arm's
/// committed one, naming the iteration.
#[must_use]
pub fn run(mut case: Case) -> Done {
    let n = case.meta.n;
    let slot = case.slot.as_deref();
    let expect = case.expect;
    let (sum, completed, differ) = match (&mut case.body, expect) {
        (Body::Record(one), Some(d)) => records::<true>(one, n, d, slot),
        (Body::Record(one), None) => records::<false>(one, n, 0, slot),
        (Body::Batch(one), Some(d)) => batches::<true>(one, n, d, slot),
        (Body::Batch(one), None) => batches::<false>(one, n, 0, slot),
        (Body::Sunk(one), _) => {
            let sink = &mut case.sink;
            let mut sum = 0_u64;
            for i in 0..n {
                sink.begin();
                one(black_box(i), sink);
                sum = sum.wrapping_add(black_box(sink.finish()));
                note(slot);
            }
            (sum, n as u64, 0)
        }
    };
    Done {
        case,
        sum,
        completed,
        differ,
    }
}

#[allow(
    clippy::inline_always,
    reason = "an outlined loop costs the arm's whole-arm count a few instructions an iteration"
)]
#[inline(always)]
pub fn note(slot: Option<&Slot>) {
    if let Some(slot) = slot {
        slot.note();
    }
}

/// The counted loop of a record or prepare arm. With `CHECK`, each iteration's digest is folded
/// against the committed one without a branch, because a sum alone passes digests that cancel.
#[allow(
    clippy::inline_always,
    reason = "an outlined loop costs the arm's whole-arm count a few instructions an iteration"
)]
#[inline(always)]
pub fn records<const CHECK: bool>(
    one: &mut Iteration,
    n: usize,
    want: u64,
    slot: Option<&Slot>,
) -> (u64, u64, u64) {
    let (mut sum, mut differ) = (0_u64, 0_u64);
    for i in 0..n {
        let digest = black_box(one(black_box(i)));
        sum = sum.wrapping_add(digest);
        if CHECK {
            differ |= digest ^ want;
        }
        note(slot);
    }
    (sum, n as u64, differ)
}

/// The counted loop of a batch arm, folded like [`records`].
#[allow(
    clippy::inline_always,
    reason = "an outlined loop costs the arm's whole-arm count a few instructions an iteration"
)]
#[inline(always)]
pub fn batches<const CHECK: bool>(
    one: &mut BatchIteration,
    n: usize,
    want: u64,
    slot: Option<&Slot>,
) -> (u64, u64, u64) {
    let (mut sum, mut completed, mut differ) = (0_u64, 0_u64, 0_u64);
    for i in 0..n {
        let (digest, done) = black_box(one(black_box(i)));
        sum = sum.wrapping_add(digest);
        completed += done;
        if CHECK {
            differ |= digest ^ want;
        }
        note(slot);
    }
    (sum, completed, differ)
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use serde_json::{Value, json};

    use super::*;
    use crate::inventory::{declared, pending_summary};
    use crate::noise::noise_end;
    use crate::pin::worker_started;
    use crate::row::row_id;
    use crate::teardown::verify;
    use crate::testkit::{ENV, TUNABLES, arms, built, folded, main_only, observed, task, warmed};

    /// The warm iteration is numbered 0, so a mismatch in the second counted iteration says 2.
    #[test]
    fn the_warm_iteration_leaves_the_counted_iteration_numbers_alone() {
        let stopped = std::panic::catch_unwind(|| {
            let mut case = built("changing", &[]);
            let then = [case.tasks.clone()];
            warmed(&mut case, &then).expect("a warm iteration");
            run(case)
        })
        .map(|_| ())
        .expect_err("a sink that changes in the second counted iteration");
        let message = stopped.downcast_ref::<String>().expect("a formatted panic");
        assert!(message.contains("iteration 2:"), "{message}");
    }

    /// A reset with no declared state checks nothing, and a throwaway warm must match the arm's
    /// declaration: a resettable arm's warm iteration would replace its count, a cold arm declared it
    /// runs none, and a non-resettable arm without one would count cold undeclared.
    #[test]
    fn a_reset_without_state_and_a_throwaway_the_arm_doesnt_declare_stop_setup() {
        fn arm(name: &'static str, warm: bool) -> Arm {
            Arm::new(name, 1, move || {
                select(name.as_bytes());
                if warm {
                    warm_throwaway(|| {});
                }
                Box::new(|_| 1)
            })
            .expect(1)
        }
        let reset_only = || {
            Arm::new("reset-only", 1, || {
                select(b"reset-only");
                declare_reset(|| {});
                Box::new(|_| 1)
            })
            .expect(1)
        };
        let throwaway = || arm("throwaway", true);
        let cold_warmed = || arm("cold-warmed", true).cold();
        let unwarmed = || arm("unwarmed", false).non_resettable();
        for (make, name, why) in [
            (
                reset_only as fn() -> Arm,
                "reset-only",
                "a reset and no state",
            ),
            (throwaway, "throwaway", "resettable arm is warmed"),
            (cold_warmed, "cold-warmed", "cold() arm runs none"),
            (unwarmed, "unwarmed", "or the arm is cold()"),
        ] {
            let stopped = std::panic::catch_unwind(|| build_case("W1", &[make()], name, ENV))
                .map(|_| ())
                .expect_err(name);
            let message = stopped.downcast_ref::<String>().expect("a formatted panic");
            assert!(message.contains(name) && message.contains(why), "{message}");
        }
    }

    #[test]
    fn a_pending_arm_runs_unchecked_and_any_other_arm_without_a_digest_stops() {
        let row = observed("listed", &[]).expect("a pending arm");
        assert_eq!(
            (&row["expect"], &row["digest_checked"], &row["digest"]),
            (&Value::Null, &json!(false), &json!(15))
        );
        let checked = observed("tens", &[]).expect("a digested arm");
        assert_eq!(checked["digest_checked"], json!(true));
        assert!(
            observed("wrong", &[]).is_err_and(|e| e.contains("fixture expects 5")),
            "a digested arm's mismatch fails even on a pending list"
        );
        for (expect, pending, want) in [
            (Some(7), false, Ok(Some(7))),
            (Some(7), true, Ok(Some(7))),
            (None, true, Ok(None)),
        ] {
            assert_eq!(
                committed("arm", expect, pending),
                want,
                "{expect:?} {pending}"
            );
        }
        let why = committed("new-arm", None, false).expect_err("an arm that can't ship unchecked");
        assert!(
            why.contains("new-arm") && why.contains("pending list"),
            "{why}"
        );
        let stopped = std::panic::catch_unwind(|| build_case("W1", &arms(), "bare", ENV))
            .map(|_| ())
            .expect_err("an arm off the list");
        let message = stopped.downcast_ref::<String>().expect("a formatted panic");
        assert!(message.contains("bare"), "{message}");
        let stale = vec![(
            "W1",
            "f",
            vec![
                Arm::new("old", 1, || Box::new(|_| 1))
                    .expect(1)
                    .digest_pending()
                    .control(),
            ],
        )];
        let why = declared("m", &stale).expect_err("a digest and a pending flag");
        assert!(
            why.contains("W1/old") && why.contains("pending list"),
            "{why}"
        );
        let summary = pending_summary(&[("W1", "f", arms())]).expect("two arms unchecked");
        assert!(
            summary.starts_with("digest_checked false: 2 arms")
                && summary.ends_with("W1/bare W1/listed"),
            "{summary}"
        );
        assert_eq!(pending_summary(&stale), None);
        assert_eq!(row_id("W2", "flat15-count"), "W2/flat15_count");
        assert_eq!(digest_of(b"ab"), xxh3_64_with_seed(b"ab", 0));
    }

    #[test]
    fn a_returned_value_reaches_the_sink_and_a_different_one_fails_naming_the_iteration() {
        let row = observed("returned", &[]).expect("an arm that sinks what it makes");
        assert_eq!(row["digest"], json!(folded(b"ab").wrapping_mul(3)));
        assert_eq!(row["expect"], json!(folded(b"ab")));
        assert_ne!(folded(b"ab"), folded(b"abx"));
        assert_ne!(folded(b"ab"), folded(b"a"));
        for (name, iteration) in [("changing", "iteration 2"), ("silent", "iteration 1")] {
            let stopped = std::panic::catch_unwind(|| run(built(name, &[])))
                .map(|_| ())
                .expect_err(name);
            let message = stopped.downcast_ref::<String>().expect("a formatted panic");
            assert!(
                message.contains(name) && message.contains(iteration),
                "{message}"
            );
        }
    }

    #[test]
    fn the_warm_iteration_runs_once_and_the_reset_restores_the_declared_state() {
        let cursor = Rc::new(Cell::new(0_u64));
        let walker = |reset: bool| {
            let cursor = Rc::clone(&cursor);
            Arm::new("walker", 3, move || {
                select(b"walker");
                let (body, view, rewind) = (cursor.clone(), cursor.clone(), cursor.clone());
                declare_state(move || view.get());
                if reset {
                    declare_reset(move || rewind.set(0));
                }
                Box::new(move |_| {
                    body.set(body.get() + 1);
                    7
                })
            })
            .expect(7)
        };
        let prep = |arm: Arm| {
            let mut case = build_case("W1", &[arm], "walker", ENV);
            case.tasks = main_only();
            case
        };
        let same = vec![main_only()];
        let mut with_reset = prep(walker(true));
        assert_eq!(warmed(&mut with_reset, &same), Ok(()));
        assert_eq!((cursor.get(), with_reset.state_start), (0, 0));
        let done = run(with_reset);
        assert_eq!(cursor.get(), 3);
        let row = verify(&done, &done.case.tasks, None).expect("a clean walker");
        let row: Value = serde_json::from_str(&row["BENCH_ROW ".len()..]).expect("JSON");
        assert_eq!(
            (
                &row["state_digest"],
                &row["end_state_digest"],
                &row["warm_count"]
            ),
            (&json!(0), &json!(3), &Value::Null)
        );
        assert_eq!(
            (&row["cold"], &row["slice_cap"], &row["slice_cap_source"]),
            (&json!(false), &json!(1_000_000), &json!("meminfo"))
        );
        assert!(row.get("schedule").is_none(), "no sink-only arm: {row}");
        cursor.set(0);
        let why = warmed(&mut prep(walker(false)), &same).expect_err("no reset");
        assert!(
            why.contains("walker")
                && why.contains("left the declared state at digest 1, and setup built 0"),
            "{why}"
        );
        let mut grown = main_only();
        grown.insert(std::process::id() + 1, task("late", 5));
        for (then, why) in [
            (
                vec![grown.clone()],
                "the warm iteration changed the threads",
            ),
            (
                vec![same[0].clone(), grown],
                "the reset started or ended a thread",
            ),
        ] {
            cursor.set(0);
            let got = warmed(&mut prep(walker(true)), &then).expect_err(why);
            assert!(got.contains(why), "{got}");
        }
    }

    #[test]
    fn a_non_resettable_arm_runs_no_warm_iteration_and_a_cold_arm_no_throwaway() {
        let ran = Rc::new(Cell::new(0_u32));
        let arm = |cold: bool| {
            let ran = Rc::clone(&ran);
            let arm = Arm::new("once", 1, move || {
                select(b"once");
                let body = Rc::clone(&ran);
                if !cold {
                    let warm = Rc::clone(&ran);
                    warm_throwaway(move || warm.set(warm.get() + 10));
                }
                Box::new(move |_| {
                    body.set(body.get() + 1);
                    1
                })
            })
            .expect(1);
            if cold {
                arm.cold()
            } else {
                arm.non_resettable()
            }
        };
        for (cold, warmed_by_setup) in [(true, 0), (false, 10)] {
            ran.set(0);
            let mut case = build_case("W1", &[arm(cold)], "once", ENV);
            case.tasks = main_only();
            let then = [case.tasks.clone()];
            assert_eq!(warmed(&mut case, &then), Ok(()));
            assert_eq!(ran.get(), warmed_by_setup, "no warm iteration ran");
            assert_eq!(case.warm.count, None, "{cold}");
        }
        let inert = observed("fixed", &[]).expect("a cold arm");
        assert_eq!(inert["cold"], json!(true));
        let sunk = observed("returned", &[]).expect("a resettable arm");
        assert_eq!(sunk["cold"], json!(false));
    }

    #[test]
    fn the_warm_counter_config_carries_the_pmu_type_and_counts_a_threads_work() {
        for (text, want) in [
            (Some("4\n"), Some(4)),
            (Some("10"), Some(10)),
            (Some("cpu"), None),
            (Some(""), None),
            (None, None),
        ] {
            assert_eq!(sys::pmu_type(text), want, "{text:?}");
        }
        assert_eq!(sys::pmu_config_bits(Some(4)), 4 << 32);
        assert_eq!(sys::pmu_config_bits(None), 0);
        let tids: Vec<u32> = tasks().keys().copied().collect();
        let work = || {
            black_box((0..100_000_u64).fold(0, |acc, x| black_box(acc ^ x)));
        };
        match sys::count_instructions(&tids, sys::current_tid(), pmu_bits(), work) {
            Ok(count) => assert!(
                count >= 100_000,
                "{count} instructions for 100,000 iterations"
            ),
            Err(why) => eprintln!("no warm count on this host: {why}"),
        }
    }

    /// The whole setup path on a real host: the mask check, the pins, the warm read under counters,
    /// the reset and the noise samples of every masked CPU.
    #[test]
    #[ignore = "needs a pinned run and the config's environment -- run: env BENCH_ALLOCATOR=glibc BENCH_BUILD_CLASS=bench GLIBC_TUNABLES=glibc.malloc.tcache_count=4096 BENCH_GLIBC_TCACHE=4096 BENCH_SLICE_CAP=1000000 BENCH_SLICE_CAP_SOURCE=meminfo BENCH_ROWS_FILE=target/bench-rows.jsonl taskset -c 0,2 cargo nextest run -p bench-harness --run-ignored all -E 'test(a_pinned_run_pins_warms_and_reads_each_masked_cpu)'"]
    fn a_pinned_run_pins_warms_and_reads_each_masked_cpu() {
        let mask = sys::affinity(None).expect("an affinity mask");
        let mut case = case("W1", &arms(), "tens");
        assert_eq!(pin::cpus(), mask);
        assert_eq!(
            case.noise.iter().map(|t| t.cpu).collect::<Vec<_>>(),
            mask,
            "one noise entry for each masked CPU"
        );
        let warm = case.warm.count.expect("a warm count");
        assert!(warm > 0, "the warm iteration retired {warm} instructions");
        assert_eq!(sys::affinity(None).expect("the pin"), vec![mask[0]]);
        case.tasks = main_only();
        let done = run(case);
        let end = noise_end(&done.case.noise).expect("a second /proc/stat read");
        pin::strays().expect("the driver stayed on its CPU");
        let row = verify(&done, &main_only(), Some(&end)).expect("a clean pinned row");
        let row: Value = serde_json::from_str(&row["BENCH_ROW ".len()..]).expect("JSON");
        let cpus = row["cpus"].as_array().expect("the cpus field");
        assert_eq!(cpus.len(), mask.len(), "{row}");
        assert_eq!(row["warm_count"], json!(warm));
        assert_eq!(row["cold"], json!(false));
        assert_ne!(row["host"]["cpu_model"], json!(""), "{row}");
        eprintln!("{row}");
        let slot = done.case.slot.as_deref().expect("the driver's slot");
        let tid = sys::current_tid();
        let calls = 100_000_u64;
        let counted = sys::count_instructions(&[tid], tid, 0, || {
            for _ in 0..calls {
                slot.note();
            }
        });
        eprintln!(
            "slot note: {:?} instructions a call",
            counted.map(|n| n / calls)
        );
    }

    /// The warm counters over threads that never run in the window: two named threads parked in setup.
    #[test]
    #[ignore = "needs a pinned run and the config's environment -- run: env BENCH_ALLOCATOR=glibc BENCH_BUILD_CLASS=bench GLIBC_TUNABLES=glibc.malloc.tcache_count=4096 BENCH_GLIBC_TCACHE=4096 BENCH_SLICE_CAP=1000000 BENCH_SLICE_CAP_SOURCE=meminfo BENCH_ROWS_FILE=target/bench-rows.jsonl taskset -c 0,2 cargo nextest run -p bench-harness --run-ignored all -E 'test(a_warm_read_counts_parked_threads_too)'"]
    fn a_warm_read_counts_parked_threads_too() {
        if sys::affinity(None).is_ok_and(|mask| mask.len() < 2) {
            eprintln!("skipped: a counted thread needs a second CPU in the mask");
            return;
        }
        let parked = Arm::new("parked", 2, || {
            select(b"parked");
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let held: Vec<_> = ["pk-a", "pk-b"]
                .map(|name| {
                    let (tx, rx) = std::sync::mpsc::channel::<()>();
                    let ready = ready_tx.clone();
                    let started = std::thread::Builder::new()
                        .name(name.into())
                        .spawn(move || {
                            worker_started();
                            ready.send(()).ok();
                            rx.recv().ok();
                        });
                    started.expect("a parked thread");
                    tx
                })
                .into();
            ready_rx.iter().take(2).for_each(drop);
            Box::new(move |_| {
                let _parked = &held;
                3
            })
        })
        .expect(3)
        .threads(["pk-a", "pk-b"]);
        let case = case("W1", &[parked], "parked");
        let warm = case.warm.count.expect("a warm count over three threads");
        assert!(warm > 0, "{warm}");
        assert!(case.tasks.len() >= 3, "{:?}", case.tasks);
    }

    #[test]
    fn a_missing_arm_or_tunable_stops_the_run() {
        for (name, env) in [
            ("nope", ENV),
            ("tens", ["glibc", "bench", "", "4096", "1000000", "meminfo"]),
            (
                "tens",
                ["", "bench", TUNABLES, "4096", "1000000", "meminfo"],
            ),
            (
                "tens",
                ["glibc", "bench", TUNABLES, "", "1000000", "meminfo"],
            ),
            (
                "tens",
                ["glibc", "bench", TUNABLES, "409", "1000000", "meminfo"],
            ),
            ("tens", ["glibc", "bench", TUNABLES, "4096", "", "meminfo"]),
            (
                "tens",
                ["glibc", "bench", TUNABLES, "4096", "lots", "meminfo"],
            ),
            ("tens", ["glibc", "bench", TUNABLES, "4096", "1000000", ""]),
        ] {
            let stopped = std::panic::catch_unwind(|| build_case("W1", &arms(), name, env));
            assert!(stopped.is_err(), "{name} {env:?}");
        }
        let _ = build_case(
            "W1",
            &arms(),
            "tens",
            ["jemalloc", "bench", "", "", "1000000", "meminfo"],
        );
        let _ = build_case(
            "W1",
            &arms(),
            "tens",
            [
                "glibc",
                "bench",
                "glibc.malloc.check=0:glibc.malloc.tcache_count=512",
                "512",
                "1000000",
                "meminfo",
            ],
        );
    }

    #[test]
    fn the_fingerprint_follows_the_records_in_order() {
        let fingerprint = |records: &[&[u8]]| {
            FINGERPRINT.set(None);
            select_all(records);
            FINGERPRINT.get()
        };
        let (ab, ba) = (fingerprint(&[b"a", b"b"]), fingerprint(&[b"b", b"a"]));
        assert!(ab.is_some() && ab != ba && ab == fingerprint(&[b"a", b"b"]));
        assert!(fingerprint(&[]).is_none());
    }

    #[test]
    fn every_row_has_a_fingerprint_and_a_blind_setup_stops_the_run() {
        let tens = observed("tens", &[]).expect("a clean arm");
        let pairs = observed("pairs", &[]).expect("a clean batch");
        assert!(tens["fingerprint"].is_u64() && tens["fingerprint"] != pairs["fingerprint"]);
        assert_eq!(tens["view_id"], "none");
        let stopped = std::panic::catch_unwind(|| build_case("W1", &arms(), "blind", ENV));
        assert!(stopped.is_err());
    }

    #[test]
    fn a_second_throwaway_warm_in_one_setup_stops_it() {
        DECLARED.with_borrow_mut(|declared| *declared = Declared::new());
        record_throwaway(Some(5));
        let stopped = std::panic::catch_unwind(|| record_throwaway(Some(7)));
        assert!(
            stopped.is_err(),
            "the second warm replaced the first's count"
        );
        assert_eq!(
            DECLARED.with_borrow(|declared| declared.throwaway_count),
            Some(5)
        );
    }

    #[test]
    fn a_throwaway_warm_that_changes_the_threads_stops_setup() {
        let reads = std::cell::Cell::new(0);
        let spawns = || {
            reads.set(reads.get() + 1);
            let mut tasks = main_only();
            if reads.get() > 1 {
                tasks.insert(7, task("spawned", 9));
            }
            tasks
        };
        let why = throwaway(|| {}, &spawns, false).expect_err("a thread started");
        assert!(why.contains("changed the threads"), "{why}");
        assert_eq!(throwaway(|| {}, &main_only, false), Ok(None));
    }
}
