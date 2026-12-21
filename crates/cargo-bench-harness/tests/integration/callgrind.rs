// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/callgrind.rs
// Purpose:   Callgrind attribution: w_ab.py's tables on its own inputs, the build, and the binary
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `callgrind`: the out file read and the tables printed as grippo's `w_ab.py` prints them on the
//! same inputs, a build that gives the profile it builds line tables, and the binary running a
//! prebuilt pair, failing, being stopped, and reading the harness's own proof bench.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use cargo_bench_harness::bundle::sums::hex;
use cargo_bench_harness::bundle::{self, Request};
use cargo_bench_harness::callgrind::{self, ArmRun, Input, Run, Runs, Shown};
use cargo_bench_harness::host::CpuChoice;
use cargo_bench_harness::lock::{HostLock, LOCK_ENV};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::common::{
    MARK, Scratch, a_cpu, commit, fake_cargo, init_repo, leftovers, lock, marked, metadata, script,
    tools, within,
};

/// `w_ab.py`'s answers on its own inputs, made by running its `parse_callgrind` and
/// `report_callgrind` (grippo `scripts/w_ab.py` at 10f1b9f01).
fn vectors() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/callgrind.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// Every out file `w_ab.py` read parses to the same costs in the same order, and each it refused
/// is refused.
#[test]
fn an_out_file_parses_as_w_ab_parses_it() {
    for case in vectors()["parse"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let got = callgrind::parse(case["text"].as_str().unwrap());
        if case.get("error").is_some() {
            assert!(got.is_err(), "{name}: {got:?}");
            continue;
        }
        let costs = got.unwrap_or_else(|why| panic!("{name}: {why}"));
        let functions: Vec<Value> = costs
            .functions
            .entries()
            .iter()
            .map(|(function, cost)| json!([function, cost]))
            .collect();
        let lines: Vec<Value> = costs
            .lines
            .entries()
            .iter()
            .map(|((file, line), cost)| json!([file, line, cost]))
            .collect();
        assert_eq!(Value::from(functions), case["functions"], "{name}");
        assert_eq!(Value::from(lines), case["lines"], "{name}");
    }
}

/// A real out file of a grippo arm parses to `w_ab.py`'s costs, every function and line in its
/// order: the counts, the total, the first entries, and a digest of the whole.
#[test]
fn a_real_out_file_parses_as_w_ab_parses_it() {
    let vectors = vectors();
    let real = &vectors["real"];
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(real["file"].as_str().unwrap());
    let costs = callgrind::parse(&fs::read_to_string(path).unwrap()).unwrap();
    let functions: Vec<Value> = costs
        .functions
        .entries()
        .iter()
        .map(|(function, cost)| json!([function, cost]))
        .collect();
    let lines: Vec<Value> = costs
        .lines
        .entries()
        .iter()
        .map(|((file, line), cost)| json!([file, line, cost]))
        .collect();
    let total: i64 = costs.functions.entries().iter().map(|(_, cost)| cost).sum();
    assert_eq!(
        (functions.len(), lines.len(), total),
        (24, 459, real["total"].as_i64().unwrap())
    );
    assert_eq!(
        Value::from(functions[..3].to_vec()),
        real["first_functions"]
    );
    assert_eq!(Value::from(lines[..3].to_vec()), real["first_lines"]);
    let whole = json!([functions, lines]).to_string();
    assert_eq!(hex(&Sha256::digest(whole)), real["sha256"]);
}

/// A cost line with positions and no event costs 0, as Callgrind's format has it, where
/// `w_ab.py` stops.
#[test]
fn a_cost_line_with_no_event_costs_nothing() {
    let costs = callgrind::parse("positions: line\nfn=f\n4\n5 3\n").unwrap();
    assert_eq!(costs.functions.entries(), [("f".to_owned(), 3)]);
    assert_eq!(
        costs.lines.entries(),
        [((String::new(), 4), 0), ((String::new(), 5), 3)]
    );
}

/// The report's text is `w_ab.py`'s, byte for byte: totals an operation, the ranked function
/// table, the heaviest lines, an arm one build lacks, and the total that's off warned.
#[test]
fn a_report_prints_as_w_ab_prints_it() {
    let scratch = Scratch::new("callgrind-report");
    let vectors = vectors();
    let case = &vectors["report"];
    let mut runs: Runs = vec![
        ("base".to_owned(), Vec::new()),
        ("head".to_owned(), Vec::new()),
    ];
    for (at, file) in case["files"].as_array().unwrap().iter().enumerate() {
        let path = scratch.join(&format!("{at}.out"));
        fs::write(&path, file["text"].as_str().unwrap()).unwrap();
        let side = usize::from(file["tag"] == "head");
        runs[side].1.push((
            file["key"].as_str().unwrap().to_owned(),
            ArmRun {
                summary: file["summary"].clone(),
                file: path,
            },
        ));
    }
    let rows: HashMap<String, Map<String, Value>> = case["rows"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, row)| (key.clone(), row.as_object().unwrap().clone()))
        .collect();
    let shown = Shown {
        root: case["root"].as_str().unwrap(),
        top: 3,
        lines: 4,
    };
    let report = callgrind::report(&runs, &rows, &shown).unwrap();
    assert_eq!(report.text, case["stdout"].as_str().unwrap());
    let stderr: Vec<&str> = case["stderr"].as_str().unwrap().lines().collect();
    assert_eq!(report.warnings.len(), stderr.len(), "{:?}", report.warnings);
    for (warning, line) in report.warnings.iter().zip(stderr) {
        assert!(warning.ends_with(line), "{warning} against {line}");
    }
    let arms = report.json["arms"].as_array().unwrap();
    assert_eq!(
        arms[1],
        json!({"key": "instr::w1::added", "compared": false})
    );
    assert_eq!(arms[0]["change_pct"], -12.1008);
}

/// A tie in the rounded change and the largest cost is broken by name, so the functions shown at
/// the cut are the same on every run. `w_ab.py` leaves a tie in a set's hash order.
#[test]
fn a_tie_at_the_cut_is_broken_by_name() {
    let side = |costs: &[(&str, f64)]| {
        let mut tally = callgrind::Tally::default();
        for (name, cost) in costs {
            tally.add(&(*name).to_owned(), *cost);
        }
        tally
    };
    // zeta, beta and alpha all move 1.0 once rounded (alpha by 0.96) and peak at 3.0. eta moves
    // 1.0 and peaks at 4.0, and delta moves most.
    let base = side(&[
        ("zeta", 2.0),
        ("beta", 2.0),
        ("alpha", 2.04),
        ("eta", 3.0),
        ("delta", 1.0),
    ]);
    let head = side(&[
        ("zeta", 3.0),
        ("beta", 3.0),
        ("alpha", 3.0),
        ("eta", 4.0),
        ("delta", 9.0),
    ]);
    let sides = [base, head];
    for (top, want) in [
        (3, &["delta", "eta", "alpha"][..]),
        (4, &["delta", "eta", "alpha", "beta"]),
        (9, &["delta", "eta", "alpha", "beta", "zeta"]),
        (0, &[]),
    ] {
        assert_eq!(callgrind::ranked(&sides, top), want, "top {top}");
    }
}

/// A Callgrind build gives the profile it builds line tables, `CARGO_PROFILE_<PROFILE>_DEBUG`, as
/// the bench standard's own profile may not be the one built. With no base it builds the working
/// tree alone. A bundle for an A/B gets no such setting.
#[test]
fn a_callgrind_build_gives_the_profile_it_builds_line_tables() {
    let cases: [(&str, Option<&str>, bool, &[&str], &str); 3] = [
        (
            "tree",
            None,
            true,
            &["after"],
            "CARGO_PROFILE_RELEASE_DEBUG=line-tables-only",
        ),
        (
            "base",
            Some("fast-bench"),
            true,
            &["before", "after"],
            "CARGO_PROFILE_FAST_BENCH_DEBUG=line-tables-only",
        ),
        ("ab", None, false, &["before", "after"], ""),
    ];
    for (name, profile, line_tables, built, setting) in cases {
        let scratch = Scratch::new(&format!("callgrind-build-{name}"));
        let control = scratch.join("cargo");
        let cargo = fake_cargo(&control);
        fs::write(control.join("metadata.json"), metadata(&["0.20.1"], &[])).unwrap();
        let repo = init_repo(&scratch.join("repo"));
        let profile_line = profile.map_or_else(String::new, |p| format!("  profile: {p}\n"));
        let block = format!(
            "bench:\n  version: 1\n{profile_line}  sources:\n    - kind: gungraun\n      \
             name: app\n      package: p\n      target: app\n"
        );
        let files = [
            ("Cargo.lock", lock(&[("gungraun", "0.20.1")])),
            (".hyperi-ci.yaml", block),
        ];
        let first = commit(&repo, &files.each_ref().map(|(n, t)| (*n, t.as_str())));
        let out = scratch.join("out");
        let tools = tools(Some(cargo), &scratch.join("cargo-home"));
        if line_tables {
            let input = if name == "base" {
                Input::Base(first)
            } else {
                Input::Tree
            };
            let asked = Run {
                input,
                repo: repo.clone(),
                out: out.clone(),
                bench: None,
                filter: None,
                top: 12,
                lines: 20,
                cpus: CpuChoice::Auto,
                lock_wait: Duration::ZERO,
            };
            let sides = callgrind::build(&tools, &asked, &|_| {}).unwrap();
            let names: Vec<&str> = sides.iter().map(|side| side.name).collect();
            assert_eq!(names, built, "{name}");
        } else {
            let request = Request {
                repo: &repo,
                before: "HEAD",
                after: "HEAD",
                out: &out,
                build_floor: false,
                recheck: false,
            };
            bundle::build(&tools, &request, &|_| {}).unwrap();
        }
        assert_eq!(
            ["before", "after"].map(|side| out.join(side).is_dir()),
            ["before", "after"].map(|side| built.contains(&side)),
            "{name}"
        );
        let debug = fs::read_to_string(control.join("bench-debug")).unwrap();
        let builds: Vec<&str> = debug.lines().collect();
        assert_eq!(builds.len(), built.len(), "{name}: {debug}");
        for build in builds {
            if line_tables {
                assert_eq!(build, format!("app {setting}"), "{name}");
            } else {
                assert!(!build.contains("line-tables-only"), "{name}: {build}");
            }
        }
        for side in built {
            let manifest: Value =
                serde_json::from_slice(&fs::read(out.join(side).join("manifest.json")).unwrap())
                    .unwrap();
            let want = if line_tables {
                json!("line-tables-only")
            } else {
                Value::Null
            };
            assert_eq!(manifest["provenance"]["debug"], want, "{name} {side}");
        }
        assert_eq!(leftovers(&repo), Vec::<String>::new(), "{name}");
    }
}

/// One stand-in arm of a stand-in Callgrind bench: its key, the out file it saves, and the `Ir`
/// its summary reports.
#[derive(Clone, Copy)]
struct Arm {
    key: &'static str,
    out: &'static str,
    ir: u64,
}

/// A stand-in gungraun bench run under Callgrind: it writes the inventory to its home and, for
/// each arm its filter matches, saves the out file under its tag's baseline and prints its
/// summary. `calls` holds each run's arguments. `fail` makes it fail, and `hang` makes it sleep.
fn fake_callgrind(dir: &Path, arms: &[Arm]) -> PathBuf {
    let spec = dir.join("spec");
    let mut inventory = String::new();
    for (at, arm) in arms.iter().enumerate() {
        let (module, id) = arm.key.rsplit_once("::").unwrap();
        let (_, function) = module.rsplit_once("::").unwrap();
        let arm_dir = spec.join("arms").join(at.to_string());
        fs::create_dir_all(&arm_dir).unwrap();
        let summary = json!({"module_path": module, "id": id, "function_name": function,
            "project_root": "@HOME@", "output_dir": module.replace("::", "/"),
            "profiles": [{"tool": "Callgrind", "data": {"parts": [{"metrics":
                {"Ir": {"values": {"new": arm.ir}}}}]}}]});
        for (file, text) in [
            ("key", arm.key.to_owned()),
            ("dir", module.replace("::", "/")),
            ("name", format!("callgrind.{function}.{id}.out.base")),
            ("out", arm.out.to_owned()),
            ("summary", summary.to_string()),
        ] {
            fs::write(arm_dir.join(file), text).unwrap();
        }
        let row = json!({"bench_key": arm.key, "id": format!("W1/{id}"), "unit": "record",
            "n": 10, "b": 1});
        writeln!(inventory, "BENCH_ROW {row}").unwrap();
    }
    fs::write(spec.join("inventory.jsonl"), inventory).unwrap();
    let spec = spec.display();
    script(
        &dir.join("bench"),
        &format!(
            r#"echo "$*" >> "{spec}/calls"
grep Cpus_allowed_list /proc/$$/status | cut -f2 >> "{spec}/cpus"
while [ $# -gt 0 ]; do
  case "$1" in --home) home=$2 ;; --save-baseline=*) tag=${{1#--save-baseline=}} ;; esac
  shift
done
if [ -f "{spec}/fail" ]; then echo "the bench failed" >&2; exit 1; fi
if [ -f "{spec}/hang" ]; then sleep 60; fi
cp "{spec}/inventory.jsonl" "$home/instr-inventory.jsonl"
for arm in "{spec}"/arms/*; do
  key=$(cat "$arm/key")
  if [ -n "$GUNGRAUN_FILTER" ]; then
    eval "case \"\$key\" in $GUNGRAUN_FILTER) ;; *) continue ;; esac"
  fi
  mkdir -p "$home/$(cat "$arm/dir")"
  cp "$arm/out" "$home/$(cat "$arm/dir")/$(cat "$arm/name")@$tag"
  sed "s|@HOME@|$home|" "$arm/summary"
  echo
done
"#
        ),
    )
}

fn callgrind_binary(cwd: &Path, lock: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"));
    command
        .current_dir(cwd)
        .args(["-o", "json", "callgrind"])
        .args(args)
        .env(LOCK_ENV, lock)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|why| {
        panic!(
            "{why}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// A prebuilt pair, `--exe` the base and `--against` the head, runs each under Callgrind, the base
/// saved as `base` and the head as `head` against it, and reports each arm both ran. A failed
/// bench, a held lock and a missing runner each fail with their own exit.
#[test]
fn a_prebuilt_pair_runs_under_callgrind_and_reports() {
    let scratch = Scratch::new("callgrind-prebuilt");
    let unlined = Arm {
        key: "instr::w1::d",
        out: "fl=???\nfn=d\n0 10\n",
        ir: 10,
    };
    let base = fake_callgrind(
        &scratch.join("base"),
        &[
            Arm {
                key: "instr::w1::a",
                out: "fl=/r/a.rs\nfn=f\n1 400\nfn=g\n2 100\n",
                ir: 500,
            },
            unlined,
        ],
    );
    let head = fake_callgrind(
        &scratch.join("head"),
        &[
            Arm {
                key: "instr::w1::a",
                out: "fl=/r/a.rs\nfn=f\n1 300\nfn=g\n2 100\n",
                ir: 400,
            },
            unlined,
            Arm {
                key: "instr::w1::b",
                out: "fl=/r/b.rs\nfn=h\n3 50\n",
                ir: 50,
            },
            Arm {
                key: "instr::w2::c",
                out: "fl=/r/c.rs\nfn=k\n4 50\n",
                ir: 50,
            },
        ],
    );
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let lock = scratch.join("lock");
    let out = scratch.join("out");
    let cpu = a_cpu();
    let pinned = cpu.to_string();
    let pair = [
        "--exe",
        base.to_str().unwrap(),
        "--against",
        head.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--filter",
        "instr::w1::*",
        "--cpus",
        pinned.as_str(),
    ];
    let with_runner = [&pair[..], &["--runner", runner.to_str().unwrap()]].concat();
    let ran = callgrind_binary(&scratch.join("."), &lock, &with_runner)
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let report = json_of(&ran);
    assert_eq!(report["tags"], json!(["base", "head"]));
    // Both sides ran pinned to the CPUs the report records, so two runs compare.
    assert_eq!(report["cpus"], json!([cpu]));
    assert_eq!(report["host_check"]["cpus"], json!([cpu]));
    for bench in [&base, &head] {
        let cpus = fs::read_to_string(bench.parent().unwrap().join("spec/cpus")).unwrap();
        assert_eq!(
            cpus.lines().collect::<Vec<_>>(),
            [pinned.as_str()],
            "{}",
            bench.display()
        );
    }
    assert_eq!(
        report["warnings"],
        json!([
            "instr::w1::d: head's out file has no line of Rust the build compiled, so it has no \
             line tables"
        ])
    );
    let arms = report["arms"].as_array().unwrap();
    assert_eq!(arms.len(), 3, "{arms:?}");
    assert_eq!(arms[0]["id"], "W1/a");
    assert_eq!(arms[0]["totals"], json!({"base": 50.0, "head": 40.0}));
    assert_eq!(
        arms[0]["functions"][0],
        json!({"name": "f", "costs": {"base": 40.0, "head": 30.0}, "change": -10.0})
    );
    assert_eq!(arms[2], json!({"key": "instr::w1::b", "compared": false}));
    let calls = |bench: &Path| {
        fs::read_to_string(bench.parent().unwrap().join("spec/calls")).unwrap_or_default()
    };
    assert!(calls(&base).contains("--default-tool=callgrind"));
    assert!(
        calls(&base).contains("--save-baseline=base") && !calls(&base).contains("--baseline=base")
    );
    assert!(calls(&head).contains("--save-baseline=head --baseline=base"));
    fs::write(scratch.join("head/spec/fail"), "").unwrap();
    let holder = HostLock::acquire(&lock, Duration::ZERO).unwrap();
    let wait = [&with_runner[..], &["--lock-wait", "0"]].concat();
    let refused = callgrind_binary(&scratch.join("."), &lock, &wait)
        .output()
        .unwrap();
    drop(holder);
    let no_runner = callgrind_binary(&scratch.join("."), &lock, &pair)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let failed = callgrind_binary(&scratch.join("."), &lock, &with_runner)
        .output()
        .unwrap();
    for (name, ended, code, says) in [
        ("held", refused, 5, "conflict"),
        ("no-runner", no_runner, 1, "no gungraun-runner"),
        ("failed", failed, 1, "the bench failed"),
    ] {
        assert_eq!(ended.status.code(), Some(code), "{name}");
        let failure = json_of(&ended);
        assert!(failure.to_string().contains(says), "{name}: {failure}");
    }
}

/// SIGTERM while a side runs kills the bench's whole process group and exits 128 + 15, the lock
/// freed.
#[test]
fn an_interrupted_callgrind_kills_its_bench_and_exits_143() {
    let scratch = Scratch::new("callgrind-interrupted");
    let arm = Arm {
        key: "instr::w1::a",
        out: "fn=f\n1 1\n",
        ir: 1,
    };
    let base = fake_callgrind(&scratch.join("base"), &[arm]);
    fs::write(scratch.join("base/spec/hang"), "").unwrap();
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let lock = scratch.join("lock");
    let mark = format!("callgrind-interrupted-{}", std::process::id());
    let pinned = a_cpu().to_string();
    let child = callgrind_binary(
        &scratch.join("."),
        &lock,
        &[
            "--exe",
            base.to_str().unwrap(),
            "--against",
            base.to_str().unwrap(),
            "--runner",
            runner.to_str().unwrap(),
            "--cpus",
            pinned.as_str(),
            "--out",
            scratch.join("out").to_str().unwrap(),
        ],
    )
    .env(MARK, &mark)
    .spawn()
    .unwrap();
    assert!(
        within(|| marked(&mark).len() > 2),
        "the bench never started"
    );
    let pid = i32::try_from(child.id())
        .ok()
        .and_then(Pid::from_raw)
        .unwrap();
    kill_process(pid, Signal::TERM).unwrap();
    let ended = child.wait_with_output().unwrap();
    assert_eq!(
        ended.status.code(),
        Some(143),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    assert_eq!(json_of(&ended)["error_type"], "interrupted");
    assert!(
        within(|| marked(&mark).is_empty()),
        "left running: {:?}",
        marked(&mark)
    );
    HostLock::acquire(&lock, Duration::ZERO).unwrap();
}

/// The harness's own proof bench, built with line tables against itself and run under Callgrind:
/// each side's out file totals within 0.5% of Gungraun's `Ir`, and a line of a crate the build
/// compiled has its number, which the standard library's own line tables can't give.
#[test]
#[ignore = "builds the harness's proof bench from the local registry cache and runs it under \
            Valgrind -- run: cargo nextest run -p cargo-bench-harness --run-ignored all \
            -E 'test(reads_the_harness_proof_bench)'"]
fn callgrind_reads_the_harness_proof_bench_by_function_and_line() {
    let scratch = Scratch::new("callgrind-proof-bench");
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
    let out = scratch.join("callgrind");
    let ran = callgrind_binary(
        &repo,
        &scratch.join("lock"),
        &[
            "--base",
            "HEAD",
            "--filter",
            "*::plain::out",
            "--lines",
            "1000",
            "--out",
            out.to_str().unwrap(),
        ],
    )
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
    assert_eq!(report["warnings"], json!([]), "{report}");
    let arm = &report["arms"][0];
    assert_eq!(arm["compared"], true, "{report}");
    for tag in ["base", "head"] {
        let counts = &arm["counts"][tag];
        let (file, gungraun) = (
            counts["out_file"].as_f64().unwrap(),
            counts["gungraun_ir"].as_f64().unwrap(),
        );
        assert!(
            (file - gungraun).abs() <= 0.005 * gungraun,
            "{tag}: {counts}"
        );
    }
    let compiled = arm["lines"].as_array().unwrap().iter().find(|line| {
        let file = line["file"].as_str().unwrap();
        Path::new(file).extension().is_some_and(|ext| ext == "rs")
            && !file.starts_with("library/")
            && !file.contains("/rustlib/src/rust/")
            && line["line"].as_i64() > Some(0)
    });
    assert!(compiled.is_some(), "{}", arm["lines"]);
}
