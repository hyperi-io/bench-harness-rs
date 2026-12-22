// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/compare.rs
// Purpose:   Exploratory judgement on reads built in memory: rows and run-wide rules
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Exploratory judgement on reads built in memory: judged rows, pending digests, missing reads,
//! one-sided arms, arms below the floor, the proof and control drift.

use std::collections::{BTreeMap, BTreeSet};

use cargo_bench_harness::record::Arm;
use cargo_bench_harness::run::compare::{Context, Outcome, arms, compare, controls};
use cargo_bench_harness::run::proof::Proof;
use cargo_bench_harness::run::{ColdPlan, Read, Reads, Selection, Taken};
use serde_json::{Value, json};

/// One arm of a side: its id, its reads, and fields over a warm gungraun record arm's of W1.
type Given<'a> = (&'a str, &'a [f64], Value);

/// A side's reads of `arms`, each field going to both of an arm's records.
fn side(arms: &[Given<'_>]) -> BTreeMap<String, Taken> {
    let taken = |(id, values, extra): &Given<'_>| {
        let mut row = json!({
            "id": id, "unit": "record", "n": 1000, "b": 1, "workload": "W1", "resettable": true,
            "fingerprint": "fp", "expect": 7, "state_digest": "s", "end_state_digest": "e",
            "warm_count": 10, "host": {"hostname": "h", "cpu_model": "m", "kernel": "k"},
            "cpus": [{"cpu": 0, "sibling_cpu": null, "interval_ticks": 500, "sibling_busy_ticks": null}],
        });
        for (key, value) in extra.as_object().unwrap() {
            row[key.as_str()] = value.clone();
        }
        let arm = Arm {
            source: "instr".to_owned(),
            declared: Some(serde_json::from_value(row.clone()).expect("an inventory row")),
            observed: Some(serde_json::from_value(row).expect("an observed row")),
            ..Arm::default()
        };
        let read = |(index, value): (usize, &f64)| Read {
            seq: index + 1,
            value: *value,
            observed: arm.observed.clone(),
        };
        let taken = Taken {
            prints: arm.fingerprint().cloned().into_iter().collect(),
            reads: values.iter().enumerate().map(read).collect(),
            arm,
        };
        ((*id).to_owned(), taken)
    };
    arms.iter().map(taken).collect()
}

fn judged(before: &[Given<'_>], after: &[Given<'_>], plan: &ColdPlan, proof: &Proof) -> Outcome {
    let reads = Reads::from([
        ("before".to_owned(), side(before)),
        ("after".to_owned(), side(after)),
    ]);
    let arms = arms(&reads);
    let ids: BTreeSet<String> = arms.keys().cloned().collect();
    let selection = Selection {
        shown: ids.clone(),
        measured: ids,
        uncontrolled: BTreeSet::new(),
    };
    let ctx = Context {
        floors: Vec::new(),
        blocks: 1,
        controls: controls(&arms, ""),
        gungraun: BTreeSet::from(["instr".to_owned()]),
    };
    compare(&reads, None, &ctx, &selection, (plan, proof))
}

/// [`judged`] with no cold arm on a repo off the harness, whose rows stand.
fn stood(before: &[Given<'_>], after: &[Given<'_>]) -> Outcome {
    let note = "not on the harness".to_owned();
    judged(
        before,
        after,
        &ColdPlan::default(),
        &Proof::Inapplicable { note },
    )
}

fn verdicts(outcome: &Outcome) -> Vec<(&str, &str)> {
    let rows = outcome.rows.iter();
    rows.map(|row| (row.line.id.as_str(), row.line.verdict.as_str()))
        .collect()
}

fn statuses(outcome: &Outcome) -> Vec<(&str, &str)> {
    let rows = outcome.rows.iter();
    rows.map(|row| (row.line.id.as_str(), row.line.status.as_str()))
        .collect()
}

const SAME: [f64; 2] = [1000.0, 1000.0];

#[test]
fn an_arm_is_judged_on_what_both_sides_report() {
    let none = || json!({});
    let pending = || json!({"expect": null});
    let cases = [
        ("steady", none(), none(), SAME, "pass"),
        ("slower", none(), none(), [1100.0; 2], "rework"),
        (
            "pending",
            pending(),
            pending(),
            SAME,
            "pass (provisional: no committed expected digest on either side)",
        ),
        (
            "half-pending",
            pending(),
            none(),
            SAME,
            "inconclusive (expected digest unknown on before)",
        ),
        (
            "rescheduled",
            none(),
            json!({"fingerprint": "other"}),
            SAME,
            "schedule changed: new baseline",
        ),
        (
            "another-output",
            none(),
            json!({"expect": 8, "state_digest": "t"}),
            SAME,
            "incomparable (expected digest differs, start state digest differs): new baseline, \
             owner's disposition",
        ),
        (
            "another-host",
            none(),
            json!({"host": {"hostname": "i", "cpu_model": "m", "kernel": "k"}}),
            SAME,
            "incomparable (host differs): new baseline, owner's disposition",
        ),
    ];
    for (name, before, after, reads, want) in cases {
        let outcome = stood(&[("W1/a", &SAME, before)], &[("W1/a", &reads, after)]);
        assert_eq!(verdicts(&outcome), [("W1/a", want)], "{name}");
        assert_eq!(outcome.failed, 0, "{name}");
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

/// Only an arm both sides declare insensitive to interference keeps its verdict through a short read.
#[test]
fn a_short_read_is_judged_only_when_both_sides_declare_the_arm_insensitive() {
    let short = |sensitive: Option<bool>| {
        json!({"interference_sensitive": sensitive,
               "cpus": [{"cpu": 0, "sibling_cpu": null, "interval_ticks": 3, "sibling_busy_ticks": null}]})
    };
    for (before, after, stands_up) in [
        (Some(false), Some(false), true),
        (None, Some(false), false),
        (Some(false), None, false),
        (Some(true), Some(false), false),
    ] {
        let outcome = stood(
            &[("W1/a", &SAME, short(before))],
            &[("W1/a", &SAME, short(after))],
        );
        let verdict = verdicts(&outcome)[0].1;
        assert_eq!(verdict == "pass", stands_up, "{verdict}");
    }
}

/// Every arm both inventories list must be read in full on both sides, or the run fails, while an
/// arm one side alone lists is shown and never fails.
#[test]
fn a_common_arm_missing_a_read_fails_and_a_one_sided_arm_does_not() {
    let none = || json!({});
    let outcome = stood(
        &[
            ("W1/full", &SAME, none()),
            ("W1/short", &[1000.0], none()),
            ("W1/gone", &SAME, none()),
            ("W1/old", &SAME, none()),
        ],
        &[
            ("W1/full", &SAME, none()),
            ("W1/short", &SAME, none()),
            ("W1/gone", &[], none()),
            ("W1/new", &SAME, none()),
        ],
    );
    assert_eq!(
        statuses(&outcome),
        [
            ("W1/full", "ok (sibling check skipped: no SMT sibling)"),
            ("W1/gone", "missing on after"),
            ("W1/short", "short reads on before (1 of 2)"),
            ("W1/new", "only in after's inventory"),
            ("W1/old", "only in before's inventory"),
        ]
    );
    assert_eq!(outcome.failed, 2);
}

/// A cold arm the candidate leaves below the floor has no reading and no verdict, its earlier
/// reads discarded, and the run warns and succeeds.
#[test]
fn an_arm_below_the_floor_warns_and_has_no_verdict() {
    let cold = || json!({"cold": true, "n": 1});
    let plan = ColdPlan {
        below_floor: BTreeSet::from(["W1/cold".to_owned()]),
        ..ColdPlan::default()
    };
    let note = "not on the harness".to_owned();
    let outcome = judged(
        &[("W1/warm", &SAME, json!({})), ("W1/cold", &SAME, cold())],
        &[("W1/warm", &SAME, json!({})), ("W1/cold", &[], cold())],
        &plan,
        &Proof::Inapplicable { note },
    );
    assert_eq!(statuses(&outcome)[0], ("W1/cold", "below_floor"));
    assert_eq!(verdicts(&outcome), [("W1/cold", ""), ("W1/warm", "pass")]);
    assert_eq!((outcome.failed, outcome.warnings.len()), (0, 1));
    let warning = &outcome.warnings[0];
    assert!(
        warning.starts_with("W1/cold is below the floor"),
        "{warning}"
    );
}

/// No proof reading makes every verdict inconclusive, and a control that moved past its floor
/// makes every other verdict inconclusive.
#[test]
fn an_unconfirmed_run_and_a_drifted_control_leave_nothing_judged() {
    let control = || json!({"control": true});
    let before = [
        ("W1/a", &SAME[..], json!({})),
        ("W1/control", &SAME, control()),
    ];
    let note = "no setup proof reading: no proof".to_owned();
    let unconfirmed = Proof::Unconfirmed { note };
    let outcome = judged(&before, &before, &ColdPlan::default(), &unconfirmed);
    for (id, verdict) in verdicts(&outcome) {
        assert_eq!(
            verdict, "inconclusive (unconfirmed: no setup proof reading: no proof)",
            "{id}"
        );
    }
    for (moved, change, verdict) in [
        (1050.0, "5.000", "inconclusive (control W1/control drifted)"),
        // Two builds of one tree, which move a count this little.
        (1000.02, "0.002", "pass"),
    ] {
        let after = [
            ("W1/a", &SAME[..], json!({})),
            ("W1/control", &[moved; 2], control()),
        ];
        let outcome = stood(&before, &after);
        assert_eq!(verdicts(&outcome)[0], ("W1/a", verdict));
        let row = &outcome.rows[0];
        assert_eq!(
            (row.control_id.as_str(), row.control_delta_pct.as_str()),
            ("W1/control", change)
        );
    }
}
