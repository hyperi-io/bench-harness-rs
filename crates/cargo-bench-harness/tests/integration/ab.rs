// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/ab.rs
// Purpose:   The exploratory A/B through the binary, on stand-in benches and on the harness's own
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The exploratory A/B through the binary: the fixtures each side reads, a prebuilt pair of
//! stand-in benches read in ABBA order, a filter reading what its arms need, a cold arm reaching
//! the cap, and a bundle of the harness's own proof bench measured on this host.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

use crate::common::{
    MARKER_BUILD, Scratch, a_cpu, command_block, commit, init_repo, json_of, script, side_commit,
};

/// One stand-in arm: its id, key, workload, record values and extra inventory and observed fields.
struct Arm {
    id: &'static str,
    key: &'static str,
    value: f64,
    inventory: Value,
    observed: Value,
}

fn arm(id: &'static str, key: &'static str, value: f64) -> Arm {
    Arm {
        id,
        key,
        value,
        inventory: json!({}),
        observed: json!({}),
    }
}

fn merged(base: Value, extra: &Value) -> Value {
    let mut base = base;
    for (key, value) in extra.as_object().unwrap() {
        base[key.as_str()] = value.clone();
    }
    base
}

/// A stand-in gungraun bench: it writes the whole inventory to its home, and for each arm its
/// filter matches, its observed row to `BENCH_ROWS_FILE` and its summary to stdout. `calls`
/// counts its runs.
fn fake_bench(dir: &Path, arms: &[Arm]) -> PathBuf {
    let spec = dir.join("spec");
    fs::create_dir_all(spec.join("summary")).unwrap();
    fs::create_dir_all(spec.join("rows")).unwrap();
    let mut inventory = String::new();
    for arm in arms {
        let n = arm
            .inventory
            .get("n")
            .and_then(Value::as_u64)
            .unwrap_or(1000);
        let line = merged(
            json!({"record": "inventory", "id": arm.id, "kind": "W", "tool": "gungraun",
                   "build_class": "bench", "n": n, "b": 1, "unit": "record", "workload": "W1",
                   "bench_key": arm.key, "cold": false}),
            &arm.inventory,
        );
        inventory += "BENCH_ROW ";
        inventory += &line.to_string();
        inventory += "\n";
        let observed = merged(
            json!({"record": "observed", "id": arm.id, "fingerprint": "fp", "n": n, "expect": 7,
                   "state_digest": "s", "end_state_digest": "e", "resettable": true,
                   "view_id": "none", "warm_count": 10,
                   "cpus": [{"cpu": 0, "sibling_cpu": null, "interval_ticks": 500, "sibling_busy_ticks": null}],
                   "host": {"hostname": "h", "cpu_model": "m", "kernel": "k"}}),
            &arm.observed,
        );
        fs::write(
            spec.join("rows").join(arm.key),
            format!("BENCH_ROW {observed}\n"),
        )
        .unwrap();
        #[allow(clippy::cast_precision_loss, reason = "small test counts")]
        let total = arm.value * n as f64;
        let (path, id) = arm.key.rsplit_once("::").unwrap();
        let summary = json!({"module_path": path, "id": id, "profiles": [{"tool": "Perf", "data":
            {"parts": [{"metrics": {"instructions:u": {"values": {"new": {"value": total}}}}}]}}]});
        fs::write(spec.join("summary").join(arm.key), format!("{summary}\n")).unwrap();
    }
    fs::write(spec.join("inventory.jsonl"), inventory).unwrap();
    let spec = spec.display();
    script(
        &dir.join("bench"),
        &format!(
            r#"echo run >> "{spec}/calls"
while [ $# -gt 0 ]; do case "$1" in --home) home=$2 ;; esac; shift; done
cp "{spec}/inventory.jsonl" "$home/instr-inventory.jsonl"
for file in "{spec}"/summary/*; do
  key=$(basename "$file")
  if [ -n "$GUNGRAUN_FILTER" ]; then
    eval "case \"\$key\" in $GUNGRAUN_FILTER) ;; *) continue ;; esac"
  fi
  cat "{spec}/rows/$key" >> "$BENCH_ROWS_FILE"
  cat "$file"
done
"#
        ),
    )
}

/// The harness proof's two arms, `burnt` within the tolerance of `bare`.
fn fake_proof(dir: &Path) -> PathBuf {
    let one = json!({"n": 1});
    fake_bench(
        dir,
        &[
            Arm {
                inventory: one.clone(),
                ..arm("P/bare", "proof::proof::setup_only::bare", 700.0)
            },
            Arm {
                inventory: one,
                ..arm("P/burnt", "proof::proof::setup_only::burnt", 710.0)
            },
        ],
    )
}

fn ab(cwd: &Path, lock: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"))
        .current_dir(cwd)
        .args(["-o", "json", "ab"])
        .args(args)
        .env("BENCH_HARNESS_LOCK", lock)
        .output()
        .expect("run the binary")
}

fn verdicts(done: &Value) -> Vec<(String, String, String)> {
    done["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
            (text("id"), text("row_kind"), text("verdict"))
        })
        .collect()
}

fn calls(bench: &Path) -> usize {
    let spec = bench.parent().unwrap().join("spec").join("calls");
    fs::read_to_string(spec).map_or(0, |text| text.lines().count())
}

/// Every side reads its own fixtures at a path as long as every other side's, because the path sits
/// on the counted process's heap, and no copy outlives the run.
#[test]
fn every_side_reads_its_fixtures_at_a_path_of_one_length() {
    let scratch = Scratch::new("ab-fixtures");
    let repo = init_repo(&scratch.join("repo"));
    let seen = scratch.join("seen");
    let note = format!(
        "run: [sh, -c, 'echo \"$BENCH_FIXTURES=$(cat \"$BENCH_FIXTURES/input.txt\")\" >> {}']",
        seen.display()
    );
    let block = command_block(MARKER_BUILD).replace("run: [cat, rows]", &note);
    side_commit(&repo, "one", Some(&block));
    side_commit(&repo, "two", Some(&block));
    let ran = ab(
        &repo,
        &scratch.join("lock"),
        &[
            "--base",
            "HEAD~1",
            "--head",
            "HEAD",
            "--build-floor",
            "--recheck",
            "--blocks",
            "1",
            "--no-host-check",
        ],
    );
    assert_eq!(
        json_of(&ran)["message"],
        "the two sides list no arm in common"
    );
    let text = fs::read_to_string(&seen).unwrap();
    let reads: Vec<(&str, &str)> = text
        .lines()
        .map(|line| line.split_once('=').unwrap())
        .collect();
    let fixtures: Vec<&str> = reads.iter().map(|(_, fixture)| *fixture).collect();
    let (one, two) = ("fixture one", "fixture two");
    // ABBA, then the base's two floor rebuilds.
    assert_eq!(fixtures, [one, two, two, one, one, one]);
    let paths: BTreeSet<&str> = reads.iter().map(|(path, _)| *path).collect();
    let lengths: BTreeSet<usize> = paths.iter().map(|path| path.len()).collect();
    assert_eq!((paths.len(), lengths.len()), (4, 1), "{paths:?}");
    for path in paths {
        assert!(!Path::new(path).exists(), "{path} outlived the run");
    }
}

/// A prebuilt pair, `--exe` the base and `--against` the head as `w_ab.py` takes them, reads
/// before, after, after, before, judges each arm, records that the host check was skipped, and
/// writes its run. Without a proof bench every row is unconfirmed.
#[test]
fn a_prebuilt_pair_reads_abba_and_writes_its_run() {
    let scratch = Scratch::new("ab-prebuilt");
    let base = fake_bench(
        &scratch.join("base"),
        &[
            arm("W1/same", "instr::w1::same", 1000.0),
            arm("W1/slower", "instr::w1::slower", 1000.0),
        ],
    );
    let head = fake_bench(
        &scratch.join("head"),
        &[
            arm("W1/same", "instr::w1::same", 1000.0),
            arm("W1/slower", "instr::w1::slower", 1100.0),
        ],
    );
    let proof = fake_proof(&scratch.join("proof"));
    let lock = scratch.join("lock");
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let out = scratch.join("out");
    let common = [
        "--exe",
        base.to_str().unwrap(),
        "--against",
        head.to_str().unwrap(),
        "--runner",
        runner.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--blocks",
        "1",
        "--no-host-check",
    ];
    let cpu = a_cpu().to_string();
    let pinned = ["--proof", proof.to_str().unwrap(), "--cpus", &cpu];
    let proved = ab(&scratch.join("."), &lock, &[&common[..], &pinned].concat());
    let report = json_of(&proved);
    assert!(proved.status.success(), "{report}");
    assert_eq!(
        verdicts(&report),
        [
            ("W1/same", "whole", "pass"),
            ("W1/slower", "whole", "rework")
        ]
        .map(|(id, kind, verdict)| (id.to_owned(), kind.to_owned(), verdict.to_owned()))
    );
    assert_eq!((calls(&base), calls(&head), calls(&proof)), (2, 2, 1));
    let run = &report["run"];
    assert_eq!(run["mode"], "exploratory");
    assert_eq!(run["proof"], "confirmed");
    let skipped = "--no-host-check, allowed in exploratory mode only";
    assert_eq!(
        run["host_check"],
        json!({"skipped": skipped, "cpus": [a_cpu()]})
    );
    let dir = PathBuf::from(report["run_dir"].as_str().unwrap());
    for file in [
        "run.json",
        "reads.json",
        "invocations.jsonl",
        "verdicts.jsonl",
        "table.md",
    ] {
        assert!(dir.join(file).is_file(), "{file}");
    }
    let reads: Value = serde_json::from_slice(&fs::read(dir.join("reads.json")).unwrap()).unwrap();
    let order: Vec<(u64, String)> = reads["reads"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|read| read["id"] == "W1/same")
        .map(|read| {
            (
                read["seq"].as_u64().unwrap(),
                read["side"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        order,
        [(1, "before"), (2, "after"), (3, "after"), (4, "before")]
            .map(|(s, side)| (s, side.to_owned()))
    );
    assert!(
        fs::read_to_string(dir.join("table.md"))
            .unwrap()
            .contains("| W1/slower | whole | rework |")
    );
    let unproved = ab(&scratch.join("."), &lock, &common);
    assert!(
        unproved.status.success(),
        "{}",
        String::from_utf8_lossy(&unproved.stderr)
    );
    let report = json_of(&unproved);
    for (id, _, verdict) in verdicts(&report) {
        assert!(
            verdict.starts_with("inconclusive (unconfirmed: no setup proof reading"),
            "{id}: {verdict}"
        );
    }
    assert_eq!(
        report["run"]["host_check"],
        json!({"skipped": skipped, "cpus": []})
    );
}

/// A filter shows its arms and reads, in the same slot, each one's sink-only arm and workload
/// control under their own escaped keys.
#[test]
fn a_filter_reads_the_sink_and_control_its_arms_need() {
    let scratch = Scratch::new("ab-filter");
    let arms = |out_value: f64| {
        let schedule = json!({"schedule": "x"});
        vec![
            Arm {
                inventory: json!({"sink_arm": "W1/out-sink"}),
                observed: schedule.clone(),
                ..arm("W1/out", "instr::w1::out", out_value)
            },
            Arm {
                observed: schedule,
                ..arm("W1/out-sink", "instr::sinks::out_sink", 400.0)
            },
            Arm {
                inventory: json!({"control": true}),
                ..arm("W1/control", "instr::control::w1", 500.0)
            },
            arm("W1/other", "instr::w1::other", 1000.0),
        ]
    };
    let base = fake_bench(&scratch.join("base"), &arms(1000.0));
    let head = fake_bench(&scratch.join("head"), &arms(1000.0));
    let proof = fake_proof(&scratch.join("proof"));
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let out = scratch.join("out");
    let ran = ab(
        &scratch.join("."),
        &scratch.join("lock"),
        &[
            "--exe",
            base.to_str().unwrap(),
            "--against",
            head.to_str().unwrap(),
            "--runner",
            runner.to_str().unwrap(),
            "--proof",
            proof.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--blocks",
            "1",
            "--no-host-check",
            "--filter",
            "instr::w1::out",
        ],
    );
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let report = json_of(&ran);
    assert_eq!(
        verdicts(&report),
        [
            ("W1/control", "whole", "pass"),
            ("W1/out", "whole", "pass"),
            ("W1/out", "net", "pass"),
            ("W1/out-sink", "sink", "pass"),
        ]
        .map(|(id, kind, verdict)| (id.to_owned(), kind.to_owned(), verdict.to_owned()))
    );
    let dir = PathBuf::from(report["run_dir"].as_str().unwrap());
    let invocations = fs::read_to_string(dir.join("invocations.jsonl")).unwrap();
    let filters: Vec<String> = invocations
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["side"] == "before")
        .take(3)
        .map(|entry| entry["filter"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        filters,
        [
            "instr::w1::out",
            "instr::control::w1",
            "instr::sinks::out_sink"
        ]
    );
    let status = |id: &str| {
        report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap()["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        status("W1/out-sink").ends_with("(read for a shown arm)"),
        "{}",
        status("W1/out-sink")
    );
    let none = ab(
        &scratch.join("."),
        &scratch.join("lock"),
        &[
            "--exe",
            base.to_str().unwrap(),
            "--against",
            head.to_str().unwrap(),
            "--runner",
            runner.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--blocks",
            "1",
            "--no-host-check",
            "--filter",
            "nothing::*",
        ],
    );
    assert_eq!(none.status.code(), Some(1));
    assert!(
        json_of(&none)["message"]
            .as_str()
            .unwrap()
            .contains("matches no arm both sides list")
    );
}

/// A cold arm reads from processes of its own. Short of its ticks at 200 processes on the
/// candidate, it is below the floor: its earlier reads go, it has no verdict, and the run warns and
/// succeeds.
#[test]
fn a_cold_arm_reaching_the_cap_is_below_the_floor_and_the_run_succeeds() {
    let scratch = Scratch::new("ab-cold");
    let arms = || {
        vec![
            arm("W1/warm", "instr::w1::warm", 1000.0),
            Arm {
                inventory: json!({"cold": true, "n": 1}),
                observed: json!({"cold": true, "cpus": [{"cpu": 0, "sibling_cpu": null, "interval_ticks": 1, "sibling_busy_ticks": null}]}),
                ..arm("W1/cold", "instr::w1::cold", 5000.0)
            },
        ]
    };
    let base = fake_bench(&scratch.join("base"), &arms());
    let head = fake_bench(&scratch.join("head"), &arms());
    let proof = fake_proof(&scratch.join("proof"));
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let out = scratch.join("out");
    let ran = ab(
        &scratch.join("."),
        &scratch.join("lock"),
        &[
            "--exe",
            base.to_str().unwrap(),
            "--against",
            head.to_str().unwrap(),
            "--runner",
            runner.to_str().unwrap(),
            "--proof",
            proof.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--blocks",
            "1",
            "--no-host-check",
        ],
    );
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(stderr.contains("W1/cold is below the floor"), "{stderr}");
    let report = json_of(&ran);
    let rows: Vec<(String, String, String)> = verdicts(&report);
    assert_eq!(
        rows[0],
        ("W1/cold".to_owned(), "whole".to_owned(), String::new())
    );
    assert_eq!(rows[1].2, "pass");
    assert_eq!(report["run"]["below_floor"], json!(["W1/cold"]));
    assert_eq!(report["run"]["processes"]["W1/cold"], 200);
}

/// The harness's own proof bench, built into a bundle and measured here pinned to one CPU: the
/// replay pair `out` and `out-sink` under a filter that shows `out` alone. The replay walks its
/// call table on top of the sink calls `out` makes, so its net row is refused, and the whole rows
/// are judged.
#[test]
#[ignore = "builds the harness's proof bench from the local registry cache and counts it under \
            perf -- run: cargo nextest run -p cargo-bench-harness --run-ignored all \
            -E 'test(measures_the_harness_proof)'"]
fn ab_measures_the_harness_proof_bench_from_a_bundle() {
    let scratch = Scratch::new("ab-proof-bench");
    let repo = init_repo(&scratch.join("repo"));
    let harness = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../bench-harness")
        .canonicalize()
        .unwrap();
    let manifest = format!(
        "[package]\nname = \"measured\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n\
         [dependencies]\nbench-harness = {{ path = \"{}\" }}\n",
        harness.display()
    );
    let block = "bench:\n  version: 1\n  sources:\n    - kind: gungraun\n      name: proof-bench\n      \
                 package: bench-harness\n      target: proof\n";
    commit(
        &repo,
        &[
            ("Cargo.toml", &manifest),
            ("src/lib.rs", ""),
            (".hyperi-ci.yaml", block),
        ],
    );
    let out = scratch.join("ab");
    let ran = Command::new("taskset")
        .current_dir(&repo)
        .args([
            "-c",
            "0",
            env!("CARGO_BIN_EXE_cargo-bench-harness"),
            "-o",
            "json",
            "ab",
        ])
        .args([
            "--base",
            "HEAD",
            "--head",
            "HEAD",
            "--blocks",
            "1",
            "--no-host-check",
        ])
        .args(["--filter", "*::plain::out", "--out", out.to_str().unwrap()])
        .env("BENCH_HARNESS_LOCK", scratch.join("lock"))
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let report = json_of(&ran);
    assert_eq!(report["run"]["proof"], "confirmed", "{}", report["run"]);
    let rows = verdicts(&report);
    let verdict = |id_end: &str, kind: &str| {
        rows.iter()
            .find(|(id, row, _)| id.ends_with(id_end) && row == kind)
            .map_or_else(
                || panic!("no {kind} row for {id_end}: {rows:?}"),
                |(_, _, verdict)| verdict.clone(),
            )
    };
    assert!(
        verdict("/out", "net").starts_with("incomparable (the sink-only arm"),
        "{rows:?}"
    );
    assert_ne!(verdict("/out", "whole"), "");
    assert_ne!(verdict("/out_sink", "sink"), "");
}
