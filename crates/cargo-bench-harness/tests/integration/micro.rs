// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/micro.rs
// Purpose:   micro: bench_optimised.py's reading of counts and its sizing, and the binary's commands
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro`: perf stat's and Callgrind's counts and the N sizing read as grippo's
//! `bench_optimised.py` reads them, and the binary's `count`, `list`, `ab` and `pgo` against a
//! stand-in example, perf, Valgrind, cargo and llvm-bolt.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use cargo_bench_harness::lock::LOCK_ENV;
use cargo_bench_harness::micro::ab::{iterations, timing_spread};
use cargo_bench_harness::micro::perf_stat::{Measure, parse_callgrind, parse_perf};
use cargo_bench_harness::micro::pgo::{BASELINE, BOLT_FLAGS, RELOCS};
use serde_json::{Value, json};

use crate::common::{Scratch, a_cpu, commit, fake_cargo, init_repo, json_of, script, take, write};

/// `bench_optimised.py`'s answers on its own inputs, made by running its `counts`, `callgrind`,
/// `iterations` and `spread` with their runs replaced (grippo `scripts/bench_optimised.py` at
/// a97ad6ce6).
fn vectors() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/micro.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// perf stat's lines and Callgrind's count read as `bench_optimised.py` reads them, and each it
/// refused refused with its message. An event whose name is part of another's keeps its own count,
/// where `bench_optimised.py` adds the two.
#[test]
fn a_count_reads_as_bench_optimised_reads_it() {
    let vectors = vectors();
    for case in vectors["perf"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let events: Vec<String> = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event.as_str().unwrap().to_owned())
            .collect();
        let got = parse_perf(case["stderr"].as_str().unwrap(), &events);
        if let Some(error) = case.get("error") {
            let why = got.expect_err(name);
            assert_eq!(why.lines().next(), error.as_str(), "{name}");
        } else {
            let counts: serde_json::Map<String, Value> = got
                .unwrap_or_else(|why| panic!("{name}: {why}"))
                .into_iter()
                .map(|(event, count)| (event, Value::from(count)))
                .collect();
            assert_eq!(Value::Object(counts), case["counts"], "{name}");
        }
    }
    for case in vectors["callgrind"].as_array().unwrap() {
        let got = parse_callgrind(case["stderr"].as_str().unwrap());
        assert_eq!(got, case["count"].as_u64(), "{}", case["name"]);
    }
    let own = [
        ("instructions:u", 900),
        ("branch-instructions:u", 40),
        ("cpu_core/slots/", 7),
    ]
    .map(|(event, count)| (event.to_owned(), count));
    let stderr = "900,,cpu_core/instructions/u,9,100.00,,\n40,,branch-instructions:u,9,100.00,,\n\
                  7,,cpu_core/slots/,9,100.00,,\n";
    let events = own.clone().map(|(event, _)| event);
    assert_eq!(parse_perf(stderr, &events), Ok(own.to_vec()));
}

/// N is sized from the same timed runs to the same value, the runs asked for in the same order,
/// and a timing's spread matches.
#[test]
fn n_is_sized_and_a_timing_spread_as_bench_optimised_does() {
    let vectors = vectors();
    for case in vectors["sizing"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut times = case["times"]
            .as_array()
            .unwrap()
            .iter()
            .map(|time| time.as_f64().unwrap());
        let mut asked = Vec::new();
        let measure = if case["elapsed"] == true {
            Measure::Elapsed
        } else {
            Measure::Instructions
        };
        let n = iterations(
            |n| {
                asked.push(n);
                Ok(times.next().expect("a scripted time"))
            },
            None,
            measure,
            case["seconds"].as_f64().unwrap(),
        )
        .unwrap();
        assert_eq!(json!(n), case["n"], "{name}");
        assert_eq!(json!(asked), case["asked"], "{name}");
    }
    for case in vectors["spread"].as_array().unwrap() {
        let runs: Vec<f64> = case["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run.as_f64().unwrap())
            .collect();
        assert_eq!(
            json!(timing_spread(&runs)),
            case["spread"],
            "{}",
            case["name"]
        );
    }
    assert_eq!(
        iterations(
            |_| panic!("a fixed N runs nothing"),
            Some(37),
            Measure::Instructions,
            2.0
        )
        .unwrap(),
        37
    );
}

/// The stand-in example a stand-in cargo builds: `list` prints its arms, `--slope <arm>` the
/// arm's cost an iteration and its setup cost, as built, and `<arm> <n>` fails when the tree it
/// was built in has lost its `corpus`.
const EXAMPLE: &str = r#"#!/bin/sh
tree='@TREE@'
slopes='@SLOPES@'
drift=@DRIFT@
case "$1" in
  list)
    for s in $slopes; do printf '%s ' "${s%%:*}"; done
    echo ;;
  --slope)
    for s in $slopes; do
      arm=${s%%:*}; rest=${s#*:}
      if [ "$arm" = "$2" ]; then echo "$(( ${rest%%:*} + drift )) ${rest#*:}"; fi
    done ;;
  *)
    [ -f "$tree/corpus" ] || { echo "no corpus in $tree" >&2; exit 1; } ;;
esac
"#;

/// Stand-in `perf` and `valgrind` in `dir/bin`: each runs the example, logs `<exe> <arm> <n>` to
/// `$FAKE_LOG`, and counts `setup + slope x n`, plus 7 under Callgrind. `FAKE_PERF=denied` refuses
/// as a locked-down perf does, and `FAKE_PERF=scaled` prints a scaled count.
fn fake_tools(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    script(
        &bin.join("perf"),
        r#"shift 3; events=$1; shift 2
exe=$1; arm=$2; n=$3
echo "$exe $arm $n" >> "$FAKE_LOG"
if [ "$FAKE_PERF" = denied ]; then
  echo "Error: Access to performance monitoring is limited, perf_event_paranoid is 4" >&2
  exit 255
fi
"$exe" "$arm" "$n" || exit 1
set -- $("$exe" --slope "$arm")
share=100.00
if [ "$FAKE_PERF" = scaled ]; then share=60.00; fi
for event in $(echo "$events" | tr ',' ' '); do
  printf '%s,,%s,1000,%s,,\n' "$(( $2 + $1 * n ))" "$event" "$share" >&2
done
"#,
    );
    script(
        &bin.join("valgrind"),
        r#"shift 2
exe=$1; arm=$2; n=$3
echo "valgrind $exe $arm $n" >> "$FAKE_LOG"
"$exe" "$arm" "$n" || exit 1
set -- $("$exe" --slope "$arm")
echo "==1== Collected : $(( $2 + $1 * n + 7 ))" >&2
"#,
    );
    bin
}

/// A built stand-in example in `dir` with `slopes`, its tree holding a `corpus`.
fn example(dir: &Path, slopes: &str) -> PathBuf {
    write(dir, &[("corpus", ""), ("slopes", slopes)]);
    let exe = dir.join("example");
    script(
        &exe,
        &EXAMPLE
            .trim_start_matches("#!/bin/sh\n")
            .replace("@TREE@", &dir.display().to_string())
            .replace("@SLOPES@", slopes)
            .replace("@DRIFT@", "0"),
    );
    exe
}

/// The binary run from `cwd` with `bin` first on PATH, `log` as `$FAKE_LOG`, the host lock beside
/// it, and `env` set.
fn micro(cwd: &Path, bin: &Path, log: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"))
        .current_dir(cwd)
        .args(["-o", "json", "micro"])
        .args(args)
        .env("PATH", path)
        .env("FAKE_LOG", log)
        .env(LOCK_ENV, log.with_extension("lock"))
        .env_remove("HYPERI_AI_BENCH_CPU")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn logged(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// `micro count` counts each N asked in turn in one session, as `success_table.py`'s four counts
/// of an arm, on the CPU it pins to, under perf or Callgrind. A locked-down perf exits 4, a scaled
/// count 1, a held lock 5, and a shared slot's timing is a usage error, exit 2.
#[test]
fn micro_count_counts_each_n_in_one_session() {
    let scratch = Scratch::new("micro-count");
    let bin = fake_tools(&scratch.join("tools"));
    let exe = example(&scratch.join("tree"), "fast:10:1000 slow:50:2000");
    let log = scratch.join("log");
    let exe_arg = exe.to_str().unwrap();
    let cpu = a_cpu();
    let pin = cpu.to_string();
    let four = [
        "count",
        exe_arg,
        "fast",
        "0",
        "100",
        "20",
        "100000",
        "--pin",
        pin.as_str(),
    ];
    let ran = micro(&scratch.join("."), &bin, &log, &four, &[]);
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let done = json_of(&ran);
    let counts: Vec<(u64, u64)> = done["counts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|count| {
            (
                count["n"].as_u64().unwrap(),
                count["counts"]["instructions:u"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        counts,
        [(0, 1000), (100, 2000), (20, 1200), (100_000, 1_001_000)]
    );
    assert_eq!(done["host_check"]["cpus"], json!([cpu]));
    assert!(done["lock"]["released_at"].is_string(), "{done}");
    let callgrind = micro(
        &scratch.join("."),
        &bin,
        &log,
        &["count", exe_arg, "slow", "10", "--pin", &pin, "--callgrind"],
        &[],
    );
    assert_eq!(
        json_of(&callgrind)["counts"],
        json!([{"n": 10, "counts": {"Ir": 2507}}])
    );
    let holder = take(&log.with_extension("lock"), Duration::ZERO).unwrap();
    let held = micro(
        &scratch.join("."),
        &bin,
        &log,
        &[&four[..], &["--lock-wait", "0"]].concat(),
        &[],
    );
    drop(holder);
    let cases: [(&str, Output, i32, &str); 4] = [
        ("held", held, 5, "conflict"),
        (
            "denied",
            micro(
                &scratch.join("."),
                &bin,
                &log,
                &four,
                &[("FAKE_PERF", "denied")],
            ),
            4,
            "perf_event_paranoid",
        ),
        (
            "scaled",
            micro(
                &scratch.join("."),
                &bin,
                &log,
                &four,
                &[("FAKE_PERF", "scaled")],
            ),
            1,
            "perf scaled a count, so pin the run with --pin",
        ),
        (
            "shared slot timing",
            micro(
                &scratch.join("."),
                &bin,
                &log,
                &["ab", "x", "--exe", exe_arg, "--elapsed"],
                &[("HYPERI_AI_BENCH_CPU", &pin)],
            ),
            2,
            "a shared bench slot counts instructions only",
        ),
    ];
    for (name, ended, code, says) in cases {
        assert_eq!(ended.status.code(), Some(code), "{name}");
        assert!(
            json_of(&ended).to_string().contains(says),
            "{name}: {}",
            json_of(&ended)
        );
    }
    let listed = micro(&scratch.join("."), &bin, &log, &["list", exe_arg], &[]);
    assert_eq!(json_of(&listed)["arms"], json!(["fast", "slow"]));
}

/// Two builds read in ABBA blocks, `--repeats` of them, two slopes a side a block, judged by the
/// shared verdict, the base read again at 2N. One build with `--raw` reads `--repeats` slopes and
/// judges nothing.
#[test]
fn micro_ab_reads_two_builds_in_abba_blocks_and_one_build_raw() {
    let scratch = Scratch::new("micro-ab");
    let bin = fake_tools(&scratch.join("tools"));
    let a = example(&scratch.join("a"), "fast:10:1000");
    let b = example(&scratch.join("b"), "fast:12:1000");
    let log = scratch.join("log");
    let (a_arg, b_arg) = (a.to_str().unwrap(), b.to_str().unwrap());
    let pin = a_cpu().to_string();
    let ran = micro(
        &scratch.join("."),
        &bin,
        &log,
        &[
            "ab",
            "example",
            "--exe",
            a_arg,
            "--against",
            b_arg,
            "--n",
            "1000",
            "--repeats",
            "2",
            "--pin",
            &pin,
        ],
        &[],
    );
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let done = json_of(&ran);
    let arm = &done["arms"][0];
    assert_eq!(
        (&arm["arm"], &arm["n"], &arm["m"]),
        (&json!("fast"), &json!(1000), &json!(200))
    );
    assert_eq!(arm["builds"]["A"]["reads"], json!([10.0, 10.0, 10.0, 10.0]));
    assert_eq!(arm["builds"]["B"]["reads"], json!([12.0, 12.0, 12.0, 12.0]));
    assert_eq!(arm["compare"]["verdict"], "rework");
    assert_eq!(arm["compare"]["median"], 20.0);
    assert_eq!(
        arm["reread"],
        json!({"n": 2000, "slope": 10.0, "agrees": true})
    );
    let order: Vec<String> = logged(&log)
        .iter()
        .map(|line| {
            let exe = line.split(' ').next().unwrap();
            if exe == a_arg { "A" } else { "B" }.to_owned()
        })
        .collect();
    let block = ["A", "A", "B", "B", "B", "B", "A", "A"];
    let want: Vec<&str> = block
        .iter()
        .chain(&block)
        .chain(&["A", "A"])
        .copied()
        .collect();
    assert_eq!(order, want);
    fs::remove_file(&log).unwrap();
    let raw = micro(
        &scratch.join("."),
        &bin,
        &log,
        &[
            "ab",
            "example",
            "--exe",
            a_arg,
            "--n",
            "1000",
            "--repeats",
            "3",
            "--raw",
            "--pin",
            &pin,
        ],
        &[],
    );
    let done = json_of(&raw);
    let arm = &done["arms"][0];
    assert_eq!(arm["builds"]["A"]["reads"], json!([10.0, 10.0, 10.0]));
    assert_eq!(
        (&arm["compare"], &arm["reread"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(logged(&log).len(), 6);
}

/// `--base` builds the revision and then the working tree in one path under the repo, the second
/// build reusing the first's `target`, and that path holds the tree the examples read until
/// measuring ends and is gone after. `--control` builds the tree
/// twice there, cleaning the package between, and a rebuild that moves voids the run.
#[test]
fn micro_ab_builds_in_one_path_that_lives_through_measuring() {
    let scratch = Scratch::new("micro-ab-build");
    let bin = fake_tools(&scratch.join("tools"));
    let control = scratch.join("cargo");
    let cargo = fake_cargo(&control);
    fs::write(control.join("example.sh"), EXAMPLE).unwrap();
    let repo = init_repo(&scratch.join("repo"));
    commit(&repo, &[("corpus", ""), ("slopes", "fast:10:1000")]);
    write(&repo, &[("slopes", "fast:12:1000")]);
    let log = scratch.join("log");
    let tools_bin = format!("{}:{}", cargo.parent().unwrap().display(), bin.display());
    let pin = a_cpu().to_string();
    let base = micro(
        &repo,
        Path::new(&tools_bin),
        &log,
        &[
            "ab",
            "example",
            "-p",
            "pkg",
            "--base",
            "HEAD",
            "--n",
            "1000",
            "--repeats",
            "1",
            "--pin",
            &pin,
        ],
        &[],
    );
    assert!(
        base.status.success(),
        "{}",
        String::from_utf8_lossy(&base.stderr)
    );
    let done = json_of(&base);
    assert_eq!(done["arms"][0]["compare"]["median"], 20.0);
    for left in [".bench-src", ".bench-src-held"] {
        assert!(!repo.join(left).exists(), "{left} left behind");
    }
    let controlled = |drift: bool| {
        if drift {
            fs::write(control.join("drift"), "").unwrap();
        }
        micro(
            &repo,
            Path::new(&tools_bin),
            &log,
            &[
                "ab",
                "example",
                "-p",
                "pkg",
                "--control",
                "--n",
                "1000",
                "--repeats",
                "1",
                "--pin",
                &pin,
            ],
            &[],
        )
    };
    let held = controlled(false);
    assert!(
        held.status.success(),
        "{}",
        String::from_utf8_lossy(&held.stderr)
    );
    assert_eq!(json_of(&held)["control"], true);
    let moved = controlled(true);
    assert_eq!(moved.status.code(), Some(1));
    let failure = json_of(&moved);
    assert_eq!(
        failure["message"],
        "the control moved past its noise floor: the run is void"
    );
    assert_eq!(failure["input"]["control"], false);
    let calls = fs::read_to_string(control.join("calls")).unwrap();
    assert_eq!(
        calls.matches("clean --release -p pkg").count(),
        2,
        "{calls}"
    );
    let dirs = fs::read_to_string(control.join("build-dirs")).unwrap();
    let (paths, found): (Vec<&str>, Vec<&str>) = dirs
        .lines()
        .map(|line| line.rsplit_once(' ').unwrap())
        .unzip();
    assert!(
        paths.iter().all(|path| path.ends_with("/.bench-src")),
        "{dirs}"
    );
    assert_eq!(
        found,
        ["fresh", "kept", "fresh", "kept", "fresh", "kept"],
        "{dirs}"
    );
}

/// `micro pgo` trains, builds, finds the newest bench executable and BOLTs it, with the argv
/// `bench_optimised.py` gives each step.
#[test]
fn micro_pgo_builds_through_pgo_and_bolt_as_bench_optimised_does() {
    let scratch = Scratch::new("micro-pgo");
    let control = scratch.join("cargo");
    let cargo = fake_cargo(&control);
    let target = scratch.join("target");
    fs::write(
        control.join("metadata.json"),
        json!({"target_directory": target, "packages": []}).to_string(),
    )
    .unwrap();
    let deps = target.join("release/deps");
    let log = scratch.join("log");
    let bench = format!(
        "echo \"bench $(basename \"$0\") $*\" >> \"{}\"\n",
        log.display()
    );
    script(&deps.join("lines-aaa"), &bench);
    fs::write(deps.join("lines-aaa.d"), "").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    script(&deps.join("lines-bbb"), &bench);
    script(
        &scratch.join("tools/bin/llvm-bolt"),
        r#"echo "llvm-bolt $*" >> "$FAKE_LOG"
exe=$1; shift
while [ $# -gt 0 ]; do case "$1" in -o) out=$2 ;; esac; shift; done
cp "$exe" "$out"
"#,
    );
    let path = format!(
        "{}:{}",
        cargo.parent().unwrap().display(),
        scratch.join("tools/bin").display()
    );
    let built = micro(
        &scratch.join("."),
        Path::new(&path),
        &log,
        &[
            "pgo",
            "lines",
            "-p",
            "grippo",
            "--features",
            "format-ndjson",
            "--baseline",
            "--bolt",
            "--run",
        ],
        &[],
    );
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let exe = deps.join("lines-bbb.bolt");
    assert_eq!(json_of(&built)["exe"], json!(exe));
    let cargo_args =
        format!("-p grippo --bench lines --features format-ndjson --config {BASELINE}");
    let calls: Vec<String> = fs::read_to_string(control.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        calls,
        [
            format!("pgo bench -- {cargo_args} -- --profile-time 5"),
            format!("pgo optimize bench -- {cargo_args} --config {RELOCS} --no-run"),
            "metadata --format-version 1 --no-deps".to_owned(),
        ]
    );
    let original = deps.join("lines-bbb");
    let fdata = deps.join("lines-bbb.fdata");
    let inst = deps.join("lines-bbb.inst");
    assert_eq!(
        logged(&log),
        [
            format!(
                "llvm-bolt {} -instrument -o {} --instrumentation-file={}",
                original.display(),
                inst.display(),
                fdata.display()
            ),
            "bench lines-bbb.inst --bench --profile-time 5".to_owned(),
            format!(
                "llvm-bolt {} -o {} -data={} {}",
                original.display(),
                exe.display(),
                fdata.display(),
                BOLT_FLAGS.join(" ")
            ),
            "bench lines-bbb.bolt --bench".to_owned(),
        ]
    );
}
