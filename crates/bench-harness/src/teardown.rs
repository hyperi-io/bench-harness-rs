// Project:   bench-harness
// File:      crates/bench-harness/src/teardown.rs
// Purpose:   The checks after counting stops, and the observed row they write
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Gungraun drops a bench's result after the count, so [`teardown()`](crate::teardown()) costs the count nothing.

use std::fs::OpenOptions;
use std::path::Path;

use serde_json::{Value, json};

use crate::arm::Warming;
use crate::case::Done;
use crate::noise::{Ticks, noise_end, noise_fields};
use crate::pin;
use crate::row::{ROWS_UNSET, ROWS_VAR, append_row, line};
use crate::threads::{Tasks, identities, tasks};
use crate::topology::host;

pub fn verify(done: &Done, now: &Tasks, end: Option<&[Ticks]>) -> Result<String, String> {
    let Done {
        case,
        sum,
        completed,
        differ,
    } = done;
    let m = &case.meta;
    let want = (m.n * m.b) as u64;
    if *completed != want {
        return Err(format!(
            "{}: completed {completed}, expected N x B = {want}",
            m.name
        ));
    }
    if let Some(expect) = case.expect {
        let times_n = expect.wrapping_mul(m.n as u64);
        if *sum != times_n {
            return Err(format!(
                "{}: digest {sum}, fixture expects {expect} x N = {times_n}",
                m.name
            ));
        }
        if *differ != 0 {
            return Err(format!(
                "{}: the digests sum to {expect} x N, and an iteration still returned one other than {expect}",
                m.name
            ));
        }
    }
    let main = std::process::id();
    let mut threads: Vec<&str> = now
        .iter()
        .filter(|(t, _)| **t != main)
        .map(|(_, task)| task.name.as_str())
        .collect();
    threads.sort_unstable();
    if identities(now) != identities(&case.tasks) || threads != m.threads {
        let (then, declared) = (&case.tasks, &m.threads);
        return Err(format!(
            "{}: threads {now:?} at teardown, {then:?} at setup, {declared:?} declared",
            m.name
        ));
    }
    if !case.noise.is_empty() && end.is_none() {
        return Err(format!("{}: /proc/stat unreadable at teardown", m.name));
    }
    let mut extra = json!({
        "fingerprint": case.fingerprint, "count": completed, "digest": sum, "expect": case.expect,
        "digest_checked": case.expect.is_some(), "allocator": case.allocator, "threads": threads,
        "state_digest": case.state_start, "end_state_digest": (case.state)(),
        "warm_count": case.warm.count, "cold": case.meta.warming == Warming::Cold,
        "slice_cap": case.cap.bytes, "slice_cap_source": case.cap.source,
        "view_id": m.view_id,
    });
    if let (Some(extra), Some(schedule)) = (extra.as_object_mut(), case.schedule) {
        extra.insert("schedule".to_owned(), json!(schedule));
    }
    if let (Some(extra), Value::Object(noise), Value::Object(host)) = (
        extra.as_object_mut(),
        noise_fields(&case.noise, end.unwrap_or_default()),
        host(case.noise.first().map(|t| t.cpu)),
    ) {
        extra.extend(noise);
        extra.extend(host);
    }
    Ok(line(m, &case.workload, &case.class, "observed", extra))
}

/// A bench's `teardown`, run after counting stops.
///
/// It reads `/proc/stat` first, then checks that no thread that ran the loop left its CPU, the
/// completion count against N x B, the run sum against the committed digest times N, and the thread
/// identities against setup's and the arm's declared names, then appends the arm's observed
/// `BENCH_ROW ` line to `BENCH_ROWS_FILE`, because Gungraun captures a perf run's stdout. Stdout
/// carries no row, so a run with that variable unset or empty records none and says so once in each
/// process.
///
/// # Panics
///
/// When a check fails, or the rows file can't be appended to, which fails the run.
#[allow(
    clippy::needless_pass_by_value,
    reason = "Gungraun passes the bench's result by value"
)]
pub fn teardown(done: Done) {
    let end = noise_end(&done.case.noise);
    if let Err(why) = pin::strays() {
        panic!("{}: {why}", done.case.meta.name);
    }
    match verify(&done, &tasks(), end.as_deref()) {
        Ok(row) => match std::env::var_os(ROWS_VAR).filter(|path| !path.is_empty()) {
            Some(path) => OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| append_row(&mut file, &row))
                .unwrap_or_else(|e| panic!("{}: {e}", Path::new(&path).display())),
            None => ROWS_UNSET.call_once(|| eprintln!("{ROWS_VAR} unset: rows not recorded")),
        },
        Err(why) => panic!("{why}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::panic::AssertUnwindSafe;

    use super::*;
    use crate::arm::Arm;
    use crate::case::{build_case, run, select};
    use crate::row::append_row;
    use crate::testkit::{ENV, arms, built, emitted, main_only, observed, task, warmed};

    #[test]
    fn checks_the_count_the_digest_and_the_threads() {
        let row = observed("tens", &[]).expect("a clean arm");
        let fields = [
            "record",
            "id",
            "kind",
            "tool",
            "build_class",
            "count",
            "digest",
            "threads",
        ];
        let want = [
            json!("observed"),
            json!("W1/tens"),
            json!("w"),
            json!("gungraun"),
            json!("bench"),
        ];
        assert!(fields.iter().zip(want).all(|(f, w)| row[*f] == w));
        assert_eq!(
            (&row["count"], &row["digest"], &row["threads"]),
            (&json!(4), &json!(60), &json!([]))
        );
        assert_eq!(
            (&row["n"], &row["expect"], &row["digest_checked"]),
            (&json!(4), &json!(15), &json!(true))
        );
        assert_eq!(
            observed("pairs", &[]).expect("a clean batch")["count"],
            json!(6)
        );
        assert_eq!(
            observed("pooled", &["w-a", "w-b"]).expect("the declared pool")["threads"],
            json!(["w-a", "w-b"])
        );
        for (name, pool, why) in [
            ("wrong", &[][..], "digest 4, fixture expects 5 x N = 20"),
            ("drifting", &[][..], "digest 6, fixture expects 1 x N = 4"),
            ("pooled", &["w-a"][..], "declared"),
            ("tens", &["extra"][..], "declared"),
        ] {
            assert!(
                observed(name, pool).is_err_and(|e| e.contains(why)),
                "{name}"
            );
        }
        let done = run(built("tens", &[]));
        let now = BTreeMap::from([(std::process::id(), task("main", 1)), (1, task("late", 1))]);
        assert!(verify(&done, &now, None).is_err_and(|e| e.contains("at teardown")));
        let mut done = run(built("short", &[]));
        done.completed -= 1;
        assert!(
            verify(&done, &done.case.tasks, None).is_err_and(|e| e.contains("expected N x B = 3"))
        );
        let mut rows_file: Vec<u8> = Vec::new();
        for name in ["tens", "pairs"] {
            let done = run(built(name, &[]));
            let row = verify(&done, &done.case.tasks, None).expect("a clean arm");
            append_row(&mut rows_file, &row).expect("an in-memory write");
        }
        let text = String::from_utf8(rows_file).expect("UTF-8 rows");
        let ids: Vec<String> = text
            .lines()
            .map(|l| {
                let row: Value =
                    serde_json::from_str(l.strip_prefix("BENCH_ROW ").expect("the prefix"))
                        .expect("JSON");
                row["id"].as_str().expect("an id").to_owned()
            })
            .collect();
        assert!(
            text.ends_with('\n') && ids == ["W1/tens", "W1/pairs"],
            "{text}"
        );
    }

    #[test]
    fn the_run_sum_is_one_iterations_digest_times_n_and_a_setup_without_one_stops() {
        for (name, sum) in [
            ("tens", 60),
            ("pairs", 3),
            ("wide", u64::MAX.wrapping_mul(3)),
        ] {
            let done = run(built(name, &[]));
            assert_eq!(done.sum, sum, "{name}");
            verify(&done, &done.case.tasks, None).expect(name);
        }
        let stopped = std::panic::catch_unwind(|| build_case("W1", &arms(), "bare", ENV))
            .map(|_| ())
            .expect_err("a setup with no committed digest");
        let message = stopped.downcast_ref::<String>().expect("a formatted panic");
        assert!(
            message.contains("bare") && message.contains("expected digest"),
            "{message}"
        );
    }

    /// Digests that cancel across iterations, or differ only in the top bit under an even N, leave
    /// the sum at `d x N`. The per-iteration fold is what fails them.
    #[test]
    fn digests_that_cancel_or_differ_in_a_high_bit_fail_though_their_sum_passes() {
        let arms = vec![
            Arm::new("cancel", 4, || {
                select(b"cancel");
                Box::new(|i| match i {
                    0 => 16,
                    1 => 14,
                    _ => 15,
                })
            })
            .expect(15),
            Arm::new("high", 2, || {
                select(b"high");
                Box::new(|_| 15 ^ (1 << 63))
            })
            .expect(15),
            Arm::new("steady", 4, || {
                select(b"steady");
                Box::new(|_| 15)
            })
            .expect(15),
            Arm::new("varies", 4, || {
                select(b"varies");
                Box::new(|i| i as u64)
            })
            .digest_pending(),
        ];
        for (name, clean) in [
            ("cancel", false),
            ("high", false),
            ("steady", true),
            ("varies", true),
        ] {
            let mut case = build_case("W1", &arms, name, ENV);
            case.tasks = main_only();
            let done = run(case);
            let (n, expect) = (done.case.meta.n as u64, done.case.expect);
            if let Some(expect) = expect {
                assert_eq!(done.sum, expect.wrapping_mul(n), "{name}: the sum passes");
            }
            let got = verify(&done, &done.case.tasks, None);
            assert_eq!(got.is_ok(), clean, "{name}: {got:?}");
            if let Err(why) = got {
                assert!(why.contains("still returned one other than 15"), "{why}");
            }
        }
    }

    /// A cold row runs one iteration a process, so teardown checks the count and `d` at N = 1.
    #[test]
    fn a_cold_arm_of_one_iteration_is_checked_at_n_1() {
        let cold = |digest: u64| {
            Arm::new("cold-one", 1, move || {
                select(b"cold-one");
                Box::new(move |_| digest)
            })
            .expect(7)
            .cold()
        };
        let check = |digest: u64| {
            let mut case = build_case("W1", &[cold(digest)], "cold-one", ENV);
            case.tasks = main_only();
            let done = run(case);
            verify(&done, &done.case.tasks, None)
        };
        let clean = check(7).expect("a clean cold arm");
        let row: Value = serde_json::from_str(&clean["BENCH_ROW ".len()..]).expect("JSON");
        assert_eq!(
            (&row["n"], &row["count"], &row["digest"], &row["expect"]),
            (&json!(1), &json!(1), &json!(7), &json!(7))
        );
        assert_eq!(row["cold"], json!(true));
        let why = check(8).expect_err("a digest other than d at N = 1");
        assert!(why.contains("fixture expects 7 x N = 7"), "{why}");
    }

    /// The observed row of the arm `name` in `arms`, after its warm iteration.
    fn warm_row(arms: &[Arm], name: &str) -> Value {
        let mut case = build_case("W1", arms, name, ENV);
        case.tasks = main_only();
        let then = [case.tasks.clone()];
        warmed(&mut case, &then).expect("a warm iteration");
        let done = run(case);
        let row = verify(&done, &done.case.tasks, None).expect("a clean arm");
        serde_json::from_str(&row["BENCH_ROW ".len()..]).expect("JSON")
    }

    /// An arm and its replay report the same call schedule, output and view, and an arm with no
    /// sink-only arm reports no schedule and its declared view.
    #[test]
    fn an_arm_and_its_replay_report_one_schedule() {
        let (arm, replay) = (warm_row(&arms(), "emits"), warm_row(&arms(), "emits-sink"));
        for key in [
            "schedule",
            "expect",
            "digest",
            "count",
            "n",
            "view_id",
            "fingerprint",
        ] {
            assert_eq!(arm[key], replay[key], "{key}");
        }
        assert!(arm["schedule"].is_u64(), "{arm}");
        assert_eq!(
            (&arm["view_id"], &replay["id"], &arm["expect"]),
            (
                &json!("bytes-v1"),
                &json!("W1/emits_sink"),
                &json!(emitted())
            )
        );
        let plain = warm_row(&arms(), "tens");
        assert_eq!(
            (plain.get("schedule"), &plain["view_id"]),
            (None, &json!("none"))
        );
    }

    thread_local! {
        static SETUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// A source whose second setup splits its output elsewhere gives a replay of other calls. Neither
    /// commits a digest, so only the schedule shows it, and a reader withholds the net verdict.
    #[test]
    fn a_replay_of_other_calls_reports_another_schedule() {
        let source = Arm::sunk("varies", 2, || {
            select(b"varies");
            let split = if SETUPS.replace(SETUPS.get() + 1) == 0 {
                2
            } else {
                3
            };
            Box::new(move |_, sink| {
                sink.record(&b"abcde"[..split]);
                sink.stream(&b"abcde"[split..]);
            })
        })
        .digest_pending()
        .sink_arm("varies-sink");
        let replay = Arm::replay("varies-sink", &source);
        let arms = [source, replay];
        let (arm, replayed) = (warm_row(&arms, "varies"), warm_row(&arms, "varies-sink"));
        assert!(arm["schedule"] != replayed["schedule"], "{arm} {replayed}");
        assert_eq!(arm["expect"], json!(null));
    }

    /// An arm with a sink-only arm and no committed digest has every counted iteration checked
    /// against its warm one, so the replay's calls are the arm's measured calls.
    #[test]
    fn a_counted_iteration_unlike_the_warm_one_stops_an_arm_with_a_sink_arm() {
        let source = Arm::sunk("drifts", 3, || {
            select(b"drifts");
            Box::new(|i, sink| sink.record(if i == 1 { b"xy" } else { b"ab" }))
        })
        .digest_pending()
        .sink_arm("drifts-sink");
        let replay = Arm::replay("drifts-sink", &source);
        let arms = [source, replay];
        // The panic stops the test's run of the arm, and nothing reads the arms' state after it.
        let stopped = std::panic::catch_unwind(AssertUnwindSafe(|| warm_row(&arms, "drifts")))
            .map(|_| ())
            .expect_err("a counted iteration unlike the warm one");
        let message = stopped.downcast_ref::<String>().expect("a formatted panic");
        assert!(message.contains("drifts: iteration 2:"), "{message}");
        assert!(warm_row(&arms, "drifts-sink")["schedule"].is_u64());
    }

    #[test]
    fn an_arm_whose_output_varies_by_record_graduates_as_one_pass_over_its_records() {
        let pass = |name: &'static str, outputs: [u64; 3]| {
            Arm::batch(name, 4, 3, move || {
                select(name.as_bytes());
                Box::new(move |_| (outputs.iter().sum(), 3))
            })
            .expect(12)
        };
        let arms = [pass("right", [3, 5, 4]), pass("wrong", [3, 5, 9])];
        for (name, clean) in [("right", true), ("wrong", false)] {
            let mut case = build_case("W1", &arms, name, ENV);
            case.tasks = main_only();
            let done = run(case);
            let got = verify(&done, &done.case.tasks, None);
            assert_eq!(got.is_ok(), clean, "{name}: {got:?}");
        }
    }
}
