// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/compare.rs
// Purpose:   Exploratory judgement on reads built in memory: rows, net rows and run-wide rules
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Exploratory judgement on reads built in memory: whole and net rows, pending digests, missing
//! reads, one-sided arms, arms below the floor, the proof and control drift.

use std::collections::BTreeSet;

use cargo_bench_harness::run::compare::{Context, Outcome, compare};
use cargo_bench_harness::run::{ColdPlan, Proof, Reads, Selection, Taken};
use serde_json::{Map, Value, json};

/// An arm's record: a warm gungraun record arm of W1 with every field a comparison needs.
fn meta(extra: &Value) -> Map<String, Value> {
    let mut meta = json!({
        "source": "instr", "unit": "record", "n": 1000, "b": 1, "workload": "W1", "expect": 7,
        "state_digest": "s", "end_state_digest": "e", "static_cold": false, "resettable": true,
        "view_id": "none",
    });
    for (key, value) in extra.as_object().unwrap() {
        meta[key.as_str()] = value.clone();
    }
    meta.as_object().unwrap().clone()
}

/// A side's reads of `arms`: each id, its reads and its record's extra fields.
fn side(arms: &[(&str, &[f64], Value)]) -> Taken {
    let mut taken = Taken::default();
    for (id, values, extra) in arms {
        let id = (*id).to_owned();
        let reads = values.len();
        let cpu = json!([{"cpu": 0, "sibling_cpu": null, "interval_ticks": 500, "sibling_busy_ticks": null}]);
        let host = json!({"hostname": "h", "cpu_model": "m", "kernel": "k"});
        taken.values.insert(id.clone(), values.to_vec());
        taken
            .prints
            .insert(id.clone(), BTreeSet::from(["fp".to_owned()]));
        taken.meta.insert(id.clone(), meta(extra));
        taken.inventory.insert(id.clone());
        taken.observed.insert(id.clone());
        taken.ticks.insert(
            id.clone(),
            vec![Some(cpu.as_array().unwrap().clone()); reads],
        );
        taken.hosts.insert(
            id.clone(),
            vec![Some(host.as_object().unwrap().clone()); reads],
        );
        taken.warm.insert(id.clone(), vec![Some(10.0); reads]);
        taken.seq.insert(id, (1..=reads).collect());
    }
    taken
}

fn judged(before: Taken, after: Taken, plan: &ColdPlan, proof: &Proof) -> Outcome {
    let reads: Reads = [("before".to_owned(), before), ("after".to_owned(), after)].into();
    let ids: BTreeSet<String> = reads
        .values()
        .flat_map(|taken| taken.inventory.clone())
        .collect();
    let selection = Selection {
        shown: ids.clone(),
        measured: ids,
        uncontrolled: BTreeSet::new(),
    };
    let ctx = Context {
        floors: Vec::new(),
        blocks: 1,
        controls: reads["after"]
            .meta
            .iter()
            .filter(|(_, meta)| meta.get("control") == Some(&Value::Bool(true)))
            .map(|(id, _)| id.clone())
            .collect(),
        steady: BTreeSet::from(["instr".to_owned()]),
        gungraun: BTreeSet::from(["instr".to_owned()]),
    };
    compare(&reads, None, &ctx, &selection, (plan, proof))
}

/// Each row as (id, row kind, verdict, status).
fn rows(outcome: &Outcome) -> Vec<(String, String, String, String)> {
    outcome
        .lines
        .iter()
        .map(|line| {
            let kind = format!("{:?}", line.kind).to_lowercase();
            (
                line.id.clone(),
                kind,
                line.verdict.clone(),
                line.status.clone(),
            )
        })
        .collect()
}

fn stands() -> Proof {
    Proof::Inapplicable("not on the harness".to_owned())
}

#[test]
fn a_whole_row_is_judged_and_an_arm_pending_its_digest_on_both_sides_is_provisional() {
    let same = [1000.0, 1000.0];
    let before = side(&[
        ("W1/steady", &same, json!({})),
        ("W1/slower", &same, json!({})),
        ("W1/pending", &same, json!({"expect": null})),
        ("W1/half", &same, json!({"expect": null})),
    ]);
    let after = side(&[
        ("W1/steady", &same, json!({})),
        ("W1/slower", &[1100.0, 1100.0], json!({})),
        ("W1/pending", &same, json!({"expect": null})),
        ("W1/half", &same, json!({})),
    ]);
    let outcome = judged(before, after, &ColdPlan::default(), &stands());
    let verdicts: Vec<(String, String)> = rows(&outcome)
        .into_iter()
        .map(|(id, _, verdict, _)| (id, verdict))
        .collect();
    assert_eq!(
        verdicts,
        [
            (
                "W1/half",
                "inconclusive (expected digest unknown on before)"
            ),
            (
                "W1/pending",
                "pass (provisional: no committed expected digest on either side)"
            ),
            ("W1/slower", "rework"),
            ("W1/steady", "pass"),
        ]
        .map(|(id, verdict)| (id.to_owned(), verdict.to_owned()))
    );
    assert_eq!(outcome.failed, 0);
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
    let insensitive = json!({"interference_sensitive": false});
    let cases = [
        (&insensitive, &insensitive, true),
        (&json!({}), &insensitive, false),
        (&insensitive, &json!({}), false),
    ];
    for (before, after, stands_up) in cases {
        let [before, after] = [before, after].map(|meta| {
            let mut taken = side(&[("W1/a", &[1000.0, 1000.0], meta.clone())]);
            for cpus in taken.ticks.values_mut().flatten().flatten() {
                cpus[0]["interval_ticks"] = json!(3);
            }
            taken
        });
        let outcome = judged(before, after, &ColdPlan::default(), &stands());
        let got = &rows(&outcome)[0];
        assert_eq!(got.2 == "pass", stands_up, "{got:?}");
    }
}

/// A net row needs the call schedule on both sides, alike, and an arm whose own work the replay
/// matches gets no net verdict, its whole row still judged.
#[test]
fn a_net_row_needs_both_schedules_and_more_work_than_the_replay() {
    let arm = |schedule: Value| json!({"sink_arm": "W1/out-sink", "schedule": schedule});
    let sink = json!({"schedule": "x"});
    let cases: [(&str, Value, Value, [f64; 2], [f64; 2], &str, &str); 5] = [
        (
            "judged",
            arm(json!("x")),
            arm(json!("x")),
            [1000.0, 1000.0],
            [400.0, 400.0],
            "pass",
            "pass",
        ),
        (
            "unscheduled",
            arm(Value::Null),
            arm(json!("x")),
            [1000.0, 1000.0],
            [400.0, 400.0],
            "pass",
            "incomparable (call schedule unknown on before: no net verdict)",
        ),
        (
            "rescheduled",
            arm(json!("x")),
            arm(json!("y")),
            [1000.0, 1000.0],
            [400.0, 400.0],
            "incomparable (call schedule differs): new baseline, owner's disposition",
            "incomparable (call schedule differs: no net verdict)",
        ),
        (
            "replay-costs-more",
            arm(json!("x")),
            arm(json!("x")),
            [1000.0, 1000.0],
            [1047.0, 1047.0],
            "pass",
            "incomparable (the sink-only arm W1/out-sink reads at or above the arm on before: \
             its replay costs as much as the arm's own work, no net verdict)",
        ),
        (
            "within-the-sink-floor",
            arm(json!("x")),
            arm(json!("x")),
            [1010.0, 1110.0],
            [1000.0, 1100.0],
            "pass",
            "incomparable (the net count is within the sink-only arm W1/out-sink's floor: no net \
             verdict)",
        ),
    ];
    for (name, before_arm, after_arm, arm_reads, sink_reads, whole, net) in cases {
        let before = side(&[
            ("W1/out", &arm_reads, before_arm),
            ("W1/out-sink", &sink_reads, sink.clone()),
        ]);
        let after = side(&[
            ("W1/out", &arm_reads, after_arm),
            ("W1/out-sink", &sink_reads, sink.clone()),
        ]);
        let outcome = judged(before, after, &ColdPlan::default(), &stands());
        let got = rows(&outcome);
        let verdict_of = |kind: &str| {
            got.iter()
                .find(|(id, row, _, _)| id == "W1/out" && row == kind)
                .map_or_else(
                    || panic!("{name}: no {kind} row in {got:?}"),
                    |(_, _, verdict, _)| verdict.clone(),
                )
        };
        assert_eq!(verdict_of("whole"), whole, "{name}");
        assert_eq!(verdict_of("net"), net, "{name}");
        assert_eq!(outcome.failed, 0, "{name}");
        assert!(
            got.iter()
                .any(|(id, row, _, _)| id == "W1/out-sink" && row == "sink"),
            "{name}"
        );
    }
}

/// Every arm both inventories list must be read in full on both sides, or the run fails, while an
/// arm one side alone lists is shown and never fails.
#[test]
fn a_common_arm_missing_a_read_fails_and_a_one_sided_arm_does_not() {
    let same = [1000.0, 1000.0];
    let mut before = side(&[
        ("W1/full", &same, json!({})),
        ("W1/short", &[1000.0], json!({})),
        ("W1/gone", &same, json!({})),
        ("W1/old", &same, json!({})),
    ]);
    let mut after = side(&[
        ("W1/full", &same, json!({})),
        ("W1/short", &same, json!({})),
        ("W1/gone", &same, json!({})),
        ("W1/new", &same, json!({})),
    ]);
    after.values.remove("W1/gone");
    before.observed.remove("W1/old");
    let outcome = judged(before, after, &ColdPlan::default(), &stands());
    let got: Vec<(String, String)> = rows(&outcome)
        .into_iter()
        .map(|(id, _, _, status)| (id, status))
        .collect();
    assert_eq!(
        got,
        [
            ("W1/full", "ok (sibling check skipped: no SMT sibling)"),
            ("W1/gone", "missing on after"),
            ("W1/short", "short reads on before (1 of 2)"),
            ("W1/old", "only in before's inventory"),
            ("W1/new", "only in after's inventory"),
        ]
        .map(|(id, status)| (id.to_owned(), status.to_owned()))
    );
    assert_eq!(outcome.failed, 2);
}

/// A cold arm the candidate leaves below the floor has no reading and no verdict, its earlier
/// reads discarded, and the run warns and succeeds.
#[test]
fn an_arm_below_the_floor_warns_and_has_no_verdict() {
    let same = [1000.0, 1000.0];
    let cold = json!({"static_cold": true, "n": 1});
    let before = side(&[
        ("W1/warm", &same, json!({})),
        ("W1/cold", &same, cold.clone()),
    ]);
    let after = side(&[("W1/warm", &same, json!({})), ("W1/cold", &[], cold)]);
    let plan = ColdPlan {
        below_floor: BTreeSet::from(["W1/cold".to_owned()]),
        ..ColdPlan::default()
    };
    let outcome = judged(before, after, &plan, &stands());
    let cold_row = rows(&outcome)
        .into_iter()
        .find(|(id, ..)| id == "W1/cold")
        .unwrap();
    assert_eq!(
        (cold_row.2.as_str(), cold_row.3.as_str()),
        ("", "below_floor")
    );
    assert_eq!(outcome.failed, 0);
    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
    assert!(
        outcome.warnings[0].starts_with("W1/cold is below the floor"),
        "{:?}",
        outcome.warnings
    );
}

/// No proof reading makes every verdict inconclusive, and a control that moved past its floor
/// makes every other verdict inconclusive.
#[test]
fn an_unconfirmed_run_and_a_drifted_control_leave_nothing_judged() {
    let same = [1000.0, 1000.0];
    let before = side(&[
        ("W1/a", &same, json!({})),
        ("W1/control", &same, json!({"control": true})),
    ]);
    let after = side(&[
        ("W1/a", &same, json!({})),
        ("W1/control", &same, json!({"control": true})),
    ]);
    let unconfirmed = Proof::Unconfirmed("no setup proof reading: no proof".to_owned());
    let outcome = judged(before.clone(), after, &ColdPlan::default(), &unconfirmed);
    for (id, _, verdict, _) in rows(&outcome) {
        assert_eq!(
            verdict, "inconclusive (unconfirmed: no setup proof reading: no proof)",
            "{id}"
        );
    }
    for (control, change, verdict) in [
        (1050.0, "5.000", "inconclusive (control W1/control drifted)"),
        // Two builds of one tree, which move a count this little.
        (1000.02, "0.002", "pass"),
    ] {
        let moved = side(&[
            ("W1/a", &same, json!({})),
            ("W1/control", &[control; 2], json!({"control": true})),
        ]);
        let outcome = judged(before.clone(), moved, &ColdPlan::default(), &stands());
        let got = rows(&outcome);
        assert_eq!(got[0].2, verdict, "{got:?}");
        assert_eq!(outcome.extras[0].control_id, "W1/control");
        assert_eq!(outcome.extras[0].control_delta_pct, change);
    }
}
