// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/compare.rs
// Purpose:   Judgement on reads built in memory: rows, holds and the rules of the whole run
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Judgement on reads built in memory: what makes two sides comparable, reads that can't be
//! trusted, arms missing from a side, floors and rechecks, and what a control, a proof or a warm
//! count does to a verdict.

use std::collections::{BTreeMap, BTreeSet};

use cargo_bench_harness::bundle::{FLOOR_SIDES, RECHECK_SIDES};
use cargo_bench_harness::record::Arm;
use cargo_bench_harness::run::compare::{Context, Outcome, Row, arms, compare};
use cargo_bench_harness::run::output::{table, verdict_line};
use cargo_bench_harness::run::proof::Proof;
use cargo_bench_harness::run::{ColdPlan, Reads, Selection, Taken};
use serde_json::{Value, json};

/// One arm of a side: its id, its reads, and fields over a warm gungraun record arm's of W1.
type Given<'a> = (&'a str, &'a [f64], Value);

/// One read of `id`, each field going to both of its records.
fn read(id: &str, value: f64, extra: &Value) -> Arm {
    let mut row = json!({
        "id": id, "unit": "record", "n": 1000, "b": 1, "workload": "W1", "resettable": true,
        "tool": "gungraun", "build_class": "bench", "fingerprint": "fp", "count": 1000,
        "expect": 7, "digest_checked": true, "state_digest": "s", "end_state_digest": "e",
        "warm_count": 10,
        "host": {"hostname": "h", "cpu_model": "m", "kernel": "k"},
        "cpus": [{"cpu": 0, "sibling_cpu": 1, "interval_ticks": 500, "sibling_busy_ticks": 5}],
        "metric": null, "value": value,
    });
    for (key, value) in extra.as_object().unwrap() {
        row[key.as_str()] = value.clone();
    }
    let measured = || serde_json::from_value(row.clone()).expect("a result row");
    Arm {
        source: "instr".to_owned(),
        measured: row["metric"].is_string().then(measured),
        declared: Some(serde_json::from_value(row.clone()).expect("an inventory row")),
        observed: Some(serde_json::from_value(row).expect("an observed row")),
        value: Some(value),
    }
}

/// A side's reads of `arms`.
fn side(arms: &[Given<'_>]) -> BTreeMap<String, Taken> {
    let taken = |(id, values, extra): &Given<'_>| {
        let mut taken = Taken {
            arm: Arm {
                value: None,
                ..read(id, 0.0, extra)
            },
            ..Taken::default()
        };
        for (seq, value) in values.iter().enumerate() {
            taken.add(seq, read(id, *value, extra));
        }
        ((*id).to_owned(), taken)
    };
    arms.iter().map(taken).collect()
}

/// A run of one ABBA block, confirmed unless it says otherwise.
struct Run {
    reads: Reads,
    recheck: Option<Reads>,
    ctx: Context,
    plan: ColdPlan,
    proof: Proof,
}

impl Run {
    fn new(before: &[Given<'_>], after: &[Given<'_>]) -> Self {
        Self {
            reads: Reads::from([
                ("before".to_owned(), side(before)),
                ("after".to_owned(), side(after)),
            ]),
            recheck: None,
            ctx: Context {
                blocks: 1,
                ..Context::default()
            },
            plan: ColdPlan::default(),
            proof: Proof::Confirmed {
                counter_floor: 700,
                burnt_floor: 700,
            },
        }
    }

    /// With each floor rebuild read once an arm.
    fn floors(mut self, floors: [&[Given<'_>]; 2]) -> Self {
        for (name, arms) in FLOOR_SIDES.into_iter().zip(floors) {
            self.reads.insert(name.to_owned(), side(arms));
            self.ctx.floors.push(name.to_owned());
        }
        self
    }

    /// With both rebuilds of a recheck.
    fn recheck(mut self, rebuilt: [&[Given<'_>]; 2]) -> Self {
        let sides = RECHECK_SIDES.into_iter().zip(rebuilt);
        self.recheck = Some(
            sides
                .map(|(name, arms)| (name.to_owned(), side(arms)))
                .collect(),
        );
        self
    }

    fn compare(&self) -> Outcome {
        let ids: BTreeSet<String> = arms(&self.reads).into_keys().collect();
        let selection = Selection {
            shown: ids.clone(),
            measured: ids,
        };
        let beside = (&self.plan, &self.proof);
        compare(
            &self.reads,
            self.recheck.as_ref(),
            &self.ctx,
            &selection,
            beside,
        )
    }
}

/// Each row's id, and its verdict or failure.
fn outcomes(outcome: &Outcome) -> Vec<(String, String)> {
    let rows = outcome.rows.iter();
    rows.map(|row| (row.id.clone(), row.outcome())).collect()
}

/// The one row of an arm read as `before` and `after`, with no control and no rebuilds.
fn one(before: (&[f64], Value), after: (&[f64], Value)) -> Row {
    let sides = [("W1/a", before.0, before.1), ("W1/a", after.0, after.1)];
    let [before, after] = sides.map(|given| [given]);
    let mut outcome = Run::new(&before, &after).compare();
    assert_eq!(outcome.rows.len(), 1);
    outcome.rows.remove(0)
}

fn owned(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    let rows = rows.iter();
    rows.map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
        .collect()
}

const SAME: [f64; 2] = [1000.0, 1000.0];

/// A side's `W1/control`, its reads and its fields, `None` for a side without it.
type Beside<'a> = Option<(&'a [f64], &'a Value)>;

/// `W1/a` read as `values`, and `control` beside it.
fn beside<'a>(values: &'a [f64], control: Beside<'a>) -> Vec<Given<'a>> {
    let control = control.map(|(reads, extra)| ("W1/control", reads, extra.clone()));
    let own = ("W1/a", values, json!({}));
    std::iter::once(own).chain(control).collect()
}

#[test]
fn an_arm_is_judged_on_what_both_sides_report() {
    let none = || json!({});
    let pending = || json!({"expect": null});
    for (name, before, after, reads, want) in [
        ("steady", none(), none(), SAME, "pass"),
        ("slower", none(), none(), [1100.0; 2], "rework"),
        (
            "faster",
            none(),
            none(),
            [900.0; 2],
            "pass, win unproven (no build floor)",
        ),
        (
            "pending",
            pending(),
            pending(),
            SAME,
            "unsettled pass (no committed digest on either side)",
        ),
        (
            "half pending",
            pending(),
            none(),
            SAME,
            "inconclusive (expected digest unknown on before)",
        ),
        (
            "no reset",
            json!({"resettable": false}),
            json!({"resettable": false}),
            [1015.0; 2],
            "unsettled pass (non-resettable at +1.500%, owner's call)",
        ),
    ] {
        let row = one((&SAME, before), (&reads, after));
        assert_eq!((row.outcome().as_str(), row.failed), (want, None), "{name}");
    }
}

/// Anything the two sides did differently makes the after side a new baseline, never a change.
#[test]
fn a_side_that_did_other_work_is_a_new_baseline() {
    for (change, want) in [
        (json!({"n": 2000}), "N 1000 -> 2000"),
        (json!({"b": 4}), "B 1 -> 4"),
        (json!({"unit": "batch"}), "unit record -> batch"),
        (json!({"tool": "perf"}), "tool gungraun -> perf"),
        (json!({"fingerprint": "gp"}), "input fingerprint fp -> gp"),
        (json!({"expect": 8}), "expected digest 7 -> 8"),
        (json!({"state_digest": "t"}), "start state s -> t"),
        (json!({"end_state_digest": "t"}), "end state e -> t"),
        (
            json!({"resettable": false}),
            "resettable flag true -> false",
        ),
        (
            json!({"host": {"hostname": "i", "cpu_model": "m", "kernel": "k"}}),
            "host h / m / k -> i / m / k",
        ),
    ] {
        let row = one((&SAME, json!({})), (&[900.0; 2], change));
        let want = format!("incomparable, a new baseline (differs in {want})");
        assert_eq!(row.outcome(), want);
        assert_eq!((&row.deltas, &row.failed), (&None, &None));
        assert_eq!(verdict_line(&row)["win"], false);
    }
    // A command source's rows name no digest, and their metric is their own.
    let arm = [("W1/a", &SAME[..], json!({}))];
    let mut run = Run::new(&arm, &arm);
    for (side, class, metric) in [
        ("before", "release", "instructions"),
        ("after", "pgo", "cycles"),
    ] {
        let row = json!({"id": "W1/a", "unit": "record", "n": 1, "b": 1, "tool": "perf",
                         "build_class": class, "metric": metric, "value": 5.0});
        let measured = Some(serde_json::from_value(row).expect("a result row"));
        let mut taken = Taken::default();
        for seq in [1, 2] {
            let (measured, value) = (measured.clone(), Some(5.0));
            taken.add(
                seq,
                Arm {
                    measured,
                    value,
                    ..Arm::default()
                },
            );
        }
        run.reads.insert(
            side.to_owned(),
            BTreeMap::from([("W1/a".to_owned(), taken)]),
        );
    }
    let want = "incomparable, a new baseline (differs in build class release -> pgo, metric \
                instructions -> cycles)";
    assert_eq!(outcomes(&run.compare()), owned(&[("W1/a", want)]));
    let before = run.reads["before"].clone();
    run.reads.insert("after".to_owned(), before);
    let want = "unsettled pass (no committed digest on either side)";
    assert_eq!(outcomes(&run.compare()), owned(&[("W1/a", want)]));
}

/// A verdict on two builds that differ in more than their source goes to the owner with each fact
/// named, and is no win. A row of another source, or with no verdict, names none.
#[test]
fn a_build_that_differs_sends_its_verdict_to_the_owner() {
    let arm = |values: &'static [f64], extra: &Value| [("W1/a", values, extra.clone())];
    let (none, longer, warmer) = (json!({}), json!({"n": 2000}), json!({"warm_count": 5011}));
    let (faster, slower, split): (&[f64], &[f64], &[f64]) =
        (&[900.0; 2], &[1100.0; 2], &[1000.0, 1100.0]);
    for (source, facts, after, extra, want) in [
        ("instr", &[][..], faster, &none, "win"),
        ("other", &["rustc"], faster, &none, "win"),
        (
            "instr",
            &["rustc"],
            faster,
            &none,
            "win (rustc differs, owner's disposition)",
        ),
        (
            "instr",
            &["RUSTFLAGS"],
            &SAME,
            &none,
            "pass (RUSTFLAGS differ, owner's disposition)",
        ),
        (
            "instr",
            &["profile"],
            slower,
            &none,
            "rework (profile differs, owner's disposition)",
        ),
        (
            "instr",
            &["rustc", "features"],
            faster,
            &warmer,
            "unsettled win (the warm iteration rose by 5001, over 5% of the 100000 saved, owner's \
             call) (rustc and features differ, owner's disposition)",
        ),
        (
            "instr",
            &["features"],
            split,
            &none,
            "inconclusive (halves split, rerun)",
        ),
        (
            "instr",
            &["features"],
            faster,
            &longer,
            "incomparable, a new baseline (differs in N 1000 -> 2000)",
        ),
    ] {
        let floor = arm(&SAME[..1], &none);
        let mut run = Run::new(&arm(&SAME, &none), &arm(after, extra)).floors([&floor, &floor]);
        run.ctx.builds = BTreeMap::from([(source.to_owned(), facts.to_vec())]);
        let line = verdict_line(&run.compare().rows[0]);
        assert_eq!(line["verdict"], want, "{source} {facts:?}");
        assert_eq!(line["win"], want == "win", "{source} {facts:?}");
    }
    // A row its recheck left neutral was judged as well.
    let mut run = Run::new(&arm(&SAME, &none), &arm(&[993.0; 2], &none))
        .floors([&arm(&[1002.0], &none), &arm(&[1005.0], &none)])
        .recheck([&arm(&SAME, &none), &arm(&SAME, &none)]);
    run.ctx.builds = BTreeMap::from([("instr".to_owned(), vec!["features"])]);
    let want = "neutral (the recheck is inside the larger floor) (features differ, owner's \
                disposition)";
    assert_eq!(outcomes(&run.compare()), owned(&[("W1/a", want)]));
}

/// A read the host may have disturbed leaves its row inconclusive. An instruction count that both
/// sides declare interference can't move stands, and its CPU time is void.
#[test]
fn a_disturbed_read_settles_nothing() {
    let on = |ticks: u64, sibling: Value, busy: Value| {
        let mut cpu = json!({"cpu": 0, "sibling_cpu": sibling, "interval_ticks": ticks});
        cpu["sibling_busy_ticks"] = busy;
        json!([cpu])
    };
    let (short, busy) = (on(199, json!(1), json!(0)), on(500, json!(1), json!(6)));
    let quiet = "pass";
    for (cpus, want) in [
        (on(200, json!(1), json!(2)), quiet),
        (on(200, Value::Null, Value::Null), quiet),
        (
            short,
            "inconclusive (a read under 200 ticks on after, raise N)",
        ),
        (
            busy,
            "inconclusive (an SMT sibling was busy on after, rerun)",
        ),
        (json!([]), "inconclusive (no pinned CPU recorded on after)"),
    ] {
        let row = one((&SAME, json!({})), (&SAME, json!({ "cpus": cpus })));
        assert_eq!(row.outcome(), want, "{cpus}");
    }
    let unread = json!({"host": {"hostname": "h", "cpu_model": "", "kernel": "k"}});
    let row = one((&SAME, json!({})), (&SAME, unread));
    assert_eq!(row.outcome(), "inconclusive (host unknown on after)");
    let (free, unsaid, time) = (json!(false), Value::Null, json!("task-clock"));
    let both = on(199, json!(1), json!(6));
    for (before, after, metric, judged) in [
        (&free, &free, &unsaid, true),
        (&free, &free, &json!("instructions:u"), true),
        (&unsaid, &free, &unsaid, false),
        (&free, &unsaid, &unsaid, false),
        (&json!(true), &free, &unsaid, false),
        (&free, &free, &time, false),
    ] {
        let given = |sensitive: &Value| {
            let mut extra = json!({"cpus": both, "metric": metric});
            extra["interference_sensitive"] = sensitive.clone();
            extra
        };
        let row = one((&SAME, given(before)), (&SAME, given(after)));
        let void = row.notes.contains(&"short read: CPU-time void".to_owned());
        assert_eq!(row.outcome() == "pass", judged, "{metric} {row:?}");
        assert_eq!(void, judged, "{metric} {row:?}");
    }
}

/// Every arm the base's inventory requires must be read in full on both sides, or the run fails. An
/// optional one may go and a new one may come, and neither has a verdict.
#[test]
fn a_required_arm_missing_a_read_fails_the_run() {
    let none = || json!({});
    let outcome = Run::new(
        &[
            ("W1/full", &SAME, none()),
            ("W1/gone", &SAME, none()),
            ("W1/optional", &SAME, json!({"required": false})),
            ("W1/short", &[1000.0], none()),
            ("W1/unread", &SAME, none()),
        ],
        &[
            ("W1/full", &SAME, none()),
            ("W1/new", &SAME, none()),
            ("W1/short", &SAME, none()),
            ("W1/unread", &[], none()),
        ],
    )
    .compare();
    assert_eq!(
        outcomes(&outcome),
        owned(&[
            ("W1/full", "pass"),
            ("W1/gone", "failed: a required arm, missing on after"),
            ("W1/new", "no verdict"),
            ("W1/optional", "no verdict"),
            ("W1/short", "failed: 1 of 2 reads on before"),
            ("W1/unread", "failed: 0 of 2 reads on after"),
        ])
    );
    assert_eq!(outcome.failed(), 3);
    let notes = |at: usize| outcome.rows[at].notes[0].as_str();
    assert_eq!((notes(2), notes(3)), ("new on after", "only on before"));
    let mut unsteady = Run::new(&[("W1/a", &SAME, none())], &[("W1/a", &[1000.0], none())]);
    let after = unsteady.reads.get_mut("after").unwrap();
    let moved = read("W1/a", 1000.0, &json!({"expect": 8, "fingerprint": "gp"}));
    after.get_mut("W1/a").unwrap().add(3, moved);
    let want = "failed: expected digest, input fingerprint changes between reads on after";
    assert_eq!(outcomes(&unsteady.compare()), owned(&[("W1/a", want)]));
}

/// A floor over 1%, from either side's own reads, leaves a row unsettled whichever way it moved.
#[test]
fn the_wider_of_both_sides_spreads_is_the_floor() {
    let steady = [1000.0; 2];
    let noisy = [1100.0, 1120.0];
    let row = one((&noisy, json!({})), (&steady, json!({})));
    let want = "unsettled pass, win unproven (no build floor) (a floor of 1.802% is over 1%)";
    assert_eq!(row.outcome(), want);
    let row = one((&steady, json!({})), (&steady, json!({})));
    let floor = row.floors.expect("floors").noise;
    assert_eq!(floor.to_bits(), 0.01_f64.to_bits());
}

/// Two rebuilds of the base give the build floor. A change past it is a win, one near it waits for
/// a recheck, and a rebuild that read something else fails the row.
#[test]
fn a_win_clears_the_build_floor_and_a_near_one_needs_a_recheck() {
    let at = |value: f64, count: usize, extra: Value| (vec![value; count], extra);
    let judged = |after: f64, floor: Value, again: Option<f64>| {
        let given = |of: &(Vec<f64>, Value)| ("W1/a", of.0.clone(), of.1.clone());
        let sides = [
            at(1000.0, 2, json!({})),
            at(after, 2, json!({})),
            at(1002.0, 1, floor),
            at(1005.0, 1, json!({})),
            at(1001.0, 2, json!({})),
            at(again.unwrap_or(1.0), 2, json!({})),
        ];
        let owned = sides.each_ref().map(given);
        let [before, after, floor_2, floor_3, first, second] = owned
            .each_ref()
            .map(|(id, values, extra)| [(*id, values.as_slice(), extra.clone())]);
        let mut run = Run::new(&before, &after).floors([&floor_2, &floor_3]);
        if again.is_some() {
            run = run.recheck([&first, &second]);
        }
        run.compare().rows.remove(0)
    };
    let none = || json!({});
    let near = "unsettled win (near its build floor, needs a recheck)";
    for (after, again, want, win) in [
        (980.0, None, "win", true),
        (993.0, None, near, false),
        (993.0, Some(990.0), "win", true),
        (
            993.0,
            Some(1000.0),
            "neutral (the recheck is inside the larger floor)",
            false,
        ),
        (
            993.0,
            Some(1020.0),
            "inconclusive (the recheck moved the other way, read the build floor again)",
            false,
        ),
        (996.0, None, "pass", false),
    ] {
        let row = judged(after, none(), again);
        assert_eq!(row.outcome(), want, "{after} {again:?}");
        assert_eq!(verdict_line(&row)["win"], win, "{after} {again:?}");
        assert_eq!(row.needs_recheck(), want == near, "{after} {again:?}");
        assert_eq!(row.recheck.is_some(), again.is_some());
    }
    let row = judged(980.0, json!({"n": 500, "fingerprint": "gp"}), None);
    let want = "failed: floor-2 rebuilds before and differs in input fingerprint, N";
    assert_eq!(row.outcome(), want);
}

/// Work moved into the warm iteration leaves the count without being saved, so it holds a win.
#[test]
fn a_warm_count_that_rose_holds_a_win() {
    // 1,000 operations saving 100 each is 100,000, and 5% of it is 5,000.
    let warm = |count: Value| json!({ "warm_count": count });
    for (count, want) in [
        (json!(5010), "pass, win unproven (no build floor)"),
        (
            json!(5011),
            "unsettled pass, win unproven (no build floor) (the warm iteration rose by 5001, over \
             5% of the 100000 saved, owner's call)",
        ),
        (
            Value::Null,
            "unsettled pass, win unproven (no build floor) (warm count unknown, owner's call)",
        ),
    ] {
        let row = one((&SAME, warm(json!(10))), (&[900.0; 2], warm(count)));
        assert_eq!(row.outcome(), want);
    }
    let row = one((&SAME, warm(json!(10))), (&SAME, warm(json!(900_000))));
    assert_eq!(row.outcome(), "pass");
    assert_eq!(row.notes[0], "warm count up 899990");
}

/// A cold arm the candidate leaves below the floor has no reading and no verdict, its earlier
/// reads discarded, and the run warns and doesn't fail.
#[test]
fn an_arm_below_the_floor_warns_and_has_no_verdict() {
    let cold = || json!({"cold": true, "n": 1});
    let mut run = Run::new(
        &[("W1/warm", &SAME, json!({})), ("W1/cold", &SAME, cold())],
        &[("W1/warm", &SAME, json!({})), ("W1/cold", &[], cold())],
    );
    run.plan.below_floor.insert("W1/cold".to_owned());
    let outcome = run.compare();
    let want = [("W1/cold", "no verdict"), ("W1/warm", "pass")];
    assert_eq!(outcomes(&outcome), owned(&want));
    assert_eq!((outcome.failed(), outcome.warnings.len()), (0, 1));
    let warning = &outcome.warnings[0];
    assert!(
        warning.starts_with("W1/cold is below the floor"),
        "{warning}"
    );
}

/// No proof reading, or a control that moved or has no change of its own, leaves nothing judged,
/// and it does so before anything is printed.
#[test]
fn an_unconfirmed_run_and_a_moved_control_leave_nothing_judged() {
    let control = || json!({"control": true});
    let before = [
        ("W1/a", &SAME[..], json!({})),
        ("W1/control", &SAME, control()),
    ];
    let mut run = Run::new(&before, &before);
    let note = "no setup proof reading: no proof".to_owned();
    run.proof = Proof::Unconfirmed { note };
    let outcome = run.compare();
    let want = "inconclusive (unconfirmed: no setup proof reading: no proof)";
    assert_eq!(
        outcomes(&outcome),
        owned(&[("W1/a", want), ("W1/control", want)])
    );
    assert_eq!(outcome.warnings.len(), 1);
    let drifted = "inconclusive (control W1/control moved +5.000%)";
    let blind = "inconclusive (control W1/control has no change: incomparable, a new baseline \
                 (differs in N 1000 -> 9))";
    let moved = [1050.0; 2];
    let little = [1000.02; 2];
    for (reads, extra, want) in [
        (&moved, json!({}), drifted),
        // Two builds of one tree, which move a count this little.
        (&little, json!({}), "pass, win unproven (no build floor)"),
        (&SAME, json!({"n": 9}), blind),
    ] {
        let mut given = control();
        given
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let after = [
            ("W1/a", &[900.0; 2][..], json!({})),
            ("W1/control", reads, given),
        ];
        let outcome = Run::new(&before, &after).compare();
        let row = &outcome.rows[0];
        assert_eq!(row.outcome(), want);
        assert_eq!(verdict_line(row)["win"], false);
        let shown = row.control.as_ref().expect("its control");
        assert_eq!(shown.id, "W1/control");
        let text = table(&outcome.rows);
        assert!(text.contains(&format!("| W1/a | {want} |")), "{text}");
        assert!(text.contains("no verdict here gates a change"), "{text}");
    }
}

/// A win stands only beside a control that's the same arm on both sides, by its flag or by the
/// block's `control_arm`, and whose own row settles inside its floor.
#[test]
fn a_control_is_trusted_or_nothing_is_judged() {
    let (is, isnt) = (json!({"control": true}), json!({}));
    let unpinned = json!({"control": true, "cpus": []});
    let spread: &[f64] = &[1000.0, 1020.0];
    let (flagged, plain): (Beside<'_>, Beside<'_>) = (Some((&SAME, &is)), Some((&SAME, &isnt)));
    let (neither, both) = ([""; 2], ["W1/control"; 2]);
    let on_before = "W1/control is a control on before alone";
    let on_after = "W1/control is a control on after alone";
    // The control on each side, each block's `control_arm`, and why nothing is judged.
    let cases = [
        (flagged, flagged, neither, ""),
        (plain, plain, both, ""),
        // Its inventory names it on one side and the block on the other.
        (flagged, plain, ["", "W1/control"], ""),
        // No arm is a control, which a note says.
        (plain, plain, neither, ""),
        (flagged, plain, neither, on_before),
        (flagged, None, neither, on_before),
        (plain, flagged, neither, on_after),
        (None, flagged, neither, on_after),
        (plain, plain, ["W1/control", ""], on_before),
        (
            plain,
            plain,
            ["W1/control", "W1/a"],
            "W1/a is a control on after alone",
        ),
        (
            flagged,
            Some((&SAME[..1], &is)),
            neither,
            "control W1/control has no change: failed: 1 of 2 reads on after",
        ),
        (
            flagged,
            Some((spread, &is)),
            neither,
            "control W1/control has no change: inconclusive (halves split, rerun)",
        ),
        (
            flagged,
            Some((&SAME, &unpinned)),
            neither,
            "control W1/control has no change: inconclusive (no pinned CPU recorded on after)",
        ),
        (
            Some((spread, &is)),
            Some((spread, &is)),
            neither,
            "control W1/control is unsettled pass (a floor of 1.980% is over 1%)",
        ),
    ];
    for (before, after, control_arms, why) in cases {
        let mut run = Run::new(&beside(&SAME, before), &beside(&[900.0; 2], after));
        run.ctx.control_arms = control_arms.map(str::to_owned);
        let outcome = run.compare();
        let want = if why.is_empty() {
            "pass, win unproven (no build floor)".to_owned()
        } else {
            assert_eq!(outcome.warnings, [format!("no row is judged, {why}")]);
            format!("inconclusive ({why})")
        };
        assert_eq!(outcome.rows[0].outcome(), want);
    }
    // One side alone has all of the second workload, so its control has nothing to vouch for.
    let before = beside(&SAME, flagged);
    let mut after = beside(&[900.0; 2], flagged);
    for (id, control) in [("W2/a", false), ("W2/control", true)] {
        after.push((id, &SAME, json!({"workload": "W2", "control": control})));
    }
    let outcome = Run::new(&before, &after).compare();
    let want = [
        ("W1/a", "pass, win unproven (no build floor)"),
        ("W1/control", "pass"),
        ("W2/a", "no verdict"),
        ("W2/control", "no verdict"),
    ];
    assert_eq!(outcomes(&outcome), owned(&want));
}

/// A recheck confirms a win only with a control of its own to trust, whole reads, and a spread and
/// halves of its own that settle.
#[test]
fn a_recheck_settles_a_row_by_the_rules_of_the_first_reads() {
    let is = json!({"control": true});
    let steady: Beside<'_> = Some((&SAME, &is));
    let floors = [&[1002.0][..], &[1005.0]].map(|reads| beside(reads, Some((&SAME[..1], &is))));
    for (before, after, control, want) in [
        (&SAME[..], &[990.0; 2][..], steady, "win"),
        (
            &SAME,
            &[990.0; 2],
            Some((&[1050.0; 2], &is)),
            "inconclusive (recheck: control W1/control moved +5.000%)",
        ),
        (
            &SAME,
            &[990.0; 2],
            None,
            "inconclusive (recheck: W1/control is a control on recheck-before alone)",
        ),
        (
            &SAME,
            &[990.0],
            steady,
            "inconclusive (recheck: 1 of 2 reads on recheck-after)",
        ),
        (
            &[1000.0, 1020.0],
            &[990.0, 1009.8],
            steady,
            "inconclusive (recheck: a floor of 1.980% is over 1%)",
        ),
        (
            &SAME,
            &[990.0, 996.0],
            steady,
            "inconclusive (recheck halves split, rerun)",
        ),
    ] {
        let run = Run::new(&beside(&SAME, steady), &beside(&[993.0; 2], steady))
            .floors(floors.each_ref().map(Vec::as_slice))
            .recheck([&beside(before, steady), &beside(after, control)]);
        assert_eq!(run.compare().rows[0].outcome(), want);
    }
}

/// A count an operation written to JSON and read back is the count to the bit, which `serde_json`'s
/// `float_roundtrip` gives this command.
#[test]
fn a_count_read_back_from_json_is_the_count() {
    for value in [100_000_000.0_f64 / 53.0, 102_000_000.0 / 53.0] {
        let row: Value = serde_json::from_str(&json!({ "value": value }).to_string()).unwrap();
        let read = row["value"].as_f64().unwrap();
        assert_eq!(read.to_bits(), value.to_bits(), "{value}");
    }
}
