// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/micro.rs
// Purpose:   micro: bench_optimised.py's reading of counts and its sizing, and the binary's commands
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro`: perf stat's and Callgrind's counts and the N sizing read as grippo's
//! `bench_optimised.py` reads them, and the binary's `count`, `list` and `ab` against a stand-in
//! example, perf, Valgrind and cargo.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use cargo_bench_harness::micro::ab::{iterations, timing_spread};
use cargo_bench_harness::micro::perf_stat::{Measure, parse_callgrind, parse_perf};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::common::{
    Scratch, a_cpu, binary, commit, fake_cargo, init_repo, json_of, path_with, script, succeeded,
    take, write,
};

/// `bench_optimised.py`'s answers on its own inputs, made by running its `counts`, `callgrind`,
/// `iterations` and `spread` with their runs replaced (grippo `scripts/bench_optimised.py` at
/// a97ad6ce6).
#[derive(Deserialize)]
struct Vectors {
    perf: Vec<Perf>,
    callgrind: Vec<Callgrind>,
    sizing: Vec<Sizing>,
    spread: Vec<Spread>,
}

#[derive(Deserialize)]
struct Perf {
    name: String,
    events: Vec<String>,
    stderr: String,
    counts: Option<Map<String, Value>>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Callgrind {
    name: String,
    stderr: String,
    count: Option<u64>,
}

#[derive(Deserialize)]
struct Sizing {
    name: String,
    times: Vec<f64>,
    elapsed: bool,
    seconds: f64,
    n: u64,
    asked: Vec<u64>,
}

#[derive(Deserialize)]
struct Spread {
    name: String,
    runs: Vec<f64>,
    #[serde(rename = "spread")]
    want: f64,
}

fn vectors() -> Vectors {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/micro.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// perf stat's lines and Callgrind's count read as `bench_optimised.py` reads them, and each it
/// refused refused with its message. An event whose name is part of another's keeps its own count,
/// where `bench_optimised.py` adds the two.
#[test]
fn a_count_reads_as_bench_optimised_reads_it() {
    let vectors = vectors();
    for case in &vectors.perf {
        let got = parse_perf(&case.stderr, &case.events);
        if let Some(error) = &case.error {
            let why = got.expect_err(&case.name);
            assert_eq!(why.lines().next(), Some(error.as_str()), "{}", case.name);
        } else {
            let counts = got.unwrap_or_else(|why| panic!("{}: {why}", case.name));
            let counts: Map<String, Value> = counts
                .into_iter()
                .map(|(event, count)| (event, Value::from(count)))
                .collect();
            assert_eq!(Some(&counts), case.counts.as_ref(), "{}", case.name);
        }
    }
    for case in &vectors.callgrind {
        assert_eq!(parse_callgrind(&case.stderr), case.count, "{}", case.name);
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
    for case in &vectors.sizing {
        let mut times = case.times.iter();
        let mut asked = Vec::new();
        let measure = if case.elapsed {
            Measure::Elapsed
        } else {
            Measure::Instructions
        };
        let run = |n| {
            asked.push(n);
            Ok(*times.next().expect("a scripted time"))
        };
        let n = iterations(run, None, measure, case.seconds).unwrap();
        assert_eq!((n, &asked), (case.n, &case.asked), "{}", case.name);
    }
    for case in &vectors.spread {
        let got = timing_spread(&case.runs);
        assert!((got - case.want).abs() < 1e-9, "{}: {got}", case.name);
    }
    let untimed = |_| panic!("a fixed N runs nothing");
    let fixed = iterations(untimed, Some(37), Measure::Instructions, 2.0);
    assert_eq!(fixed, Ok(37));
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

/// A built stand-in example in `dir` with `slopes`, its tree holding a `corpus`.
fn example(dir: &Path, slopes: &str) -> PathBuf {
    write(dir, &[("corpus", ""), ("slopes", slopes)]);
    script(
        &dir.join("example"),
        &EXAMPLE
            .trim_start_matches("#!/bin/sh\n")
            .replace("@TREE@", &dir.display().to_string())
            .replace("@SLOPES@", slopes)
            .replace("@DRIFT@", "0"),
    )
}

/// Stand-in `perf` and `valgrind` ahead of PATH: each runs the example, logs `<exe> <arm> <n>`, and
/// counts `setup + slope x n`, plus 7 under Callgrind. `FAKE_PERF=denied` refuses as a locked-down
/// perf does, and `FAKE_PERF=scaled` prints a scaled count.
struct Bench {
    scratch: Scratch,
    path: String,
    pin: String,
}

impl Bench {
    fn new(test: &str) -> Self {
        let scratch = Scratch::new(test);
        script(
            &scratch.join("tools/perf"),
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
            &scratch.join("tools/valgrind"),
            r#"shift 2
exe=$1; arm=$2; n=$3
"$exe" "$arm" "$n" || exit 1
set -- $("$exe" --slope "$arm")
echo "==1== Collected : $(( $2 + $1 * n + 7 ))" >&2
"#,
        );
        let path = path_with(&[&scratch.join("cargo/bin"), &scratch.join("tools")]);
        Self {
            scratch,
            path,
            pin: a_cpu().to_string(),
        }
    }

    /// `micro` from `cwd` with `args` and `env` set.
    fn run(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        binary(
            cwd,
            &self.scratch.join("lock"),
            &[&["micro"], args].concat(),
        )
        .env("PATH", &self.path)
        .env("FAKE_LOG", self.scratch.join("log"))
        .env_remove("HYPERI_AI_BENCH_CPU")
        .envs(env.iter().copied())
        .output()
        .unwrap()
    }

    /// Each counted run's `<exe> <arm> <n>` since the last call.
    fn logged(&self) -> Vec<String> {
        let log = self.scratch.join("log");
        let text = fs::read_to_string(&log).unwrap_or_default();
        fs::remove_file(&log).ok();
        text.lines().map(str::to_owned).collect()
    }
}

/// `micro count` counts each N asked in turn in one session, as `success_table.py`'s four counts
/// of an arm, on the CPU it pins to, under perf or Callgrind. A locked-down perf exits 4, a scaled
/// count 1, a held lock 5, and a shared slot's timing is a usage error, exit 2.
#[test]
fn micro_count_counts_each_n_in_one_session() {
    let bench = Bench::new("micro-count");
    let here = bench.scratch.join(".");
    let exe = example(&bench.scratch.join("tree"), "fast:10:1000 slow:50:2000");
    let exe = exe.to_str().unwrap();
    let pin = ["--pin", bench.pin.as_str()];
    let four = [
        &["count", exe, "fast", "0", "100", "20", "100000"],
        &pin[..],
    ]
    .concat();
    let done = succeeded(&bench.run(&here, &four, &[]));
    let of = |n: u64, count: u64| json!({"n": n, "counts": {"instructions:u": count}});
    let want = [(0, 1000), (100, 2000), (20, 1200), (100_000, 1_001_000)];
    assert_eq!(done["counts"], json!(want.map(|(n, count)| of(n, count))));
    assert_eq!(done["host_check"]["cpus"], json!([a_cpu()]));
    assert!(done["lock"]["released_at"].is_string(), "{done}");
    let callgrind = [&["count", exe, "slow", "10", "--callgrind"], &pin[..]].concat();
    let done = succeeded(&bench.run(&here, &callgrind, &[]));
    assert_eq!(done["counts"], json!([{"n": 10, "counts": {"Ir": 2507}}]));
    let listed = succeeded(&bench.run(&here, &["list", exe], &[]));
    assert_eq!(listed["arms"], json!(["fast", "slow"]));
    let holder = take(&bench.scratch.join("lock"), Duration::ZERO).unwrap();
    let held = bench.run(&here, &[&four[..], &["--lock-wait", "0"]].concat(), &[]);
    drop(holder);
    let faked = |how| bench.run(&here, &four, &[("FAKE_PERF", how)]);
    let timing = ["ab", "x", "--exe", exe, "--elapsed"];
    let shared = bench.run(&here, &timing, &[("HYPERI_AI_BENCH_CPU", &bench.pin)]);
    let cases = [
        ("held", held, 5, "conflict"),
        ("denied", faked("denied"), 4, "perf_event_paranoid"),
        (
            "scaled",
            faked("scaled"),
            1,
            "perf scaled a count, so pin the run with --pin",
        ),
        (
            "shared slot timing",
            shared,
            2,
            "a shared bench slot counts instructions only",
        ),
    ];
    for (name, ended, code, says) in cases {
        assert_eq!(ended.status.code(), Some(code), "{name}");
        let failure = json_of(&ended).to_string();
        assert!(failure.contains(says), "{name}: {failure}");
    }
}

/// Two builds read in ABBA blocks, `--repeats` of them, two slopes a side a block, judged by the
/// shared verdict, the base read again at 2N. One build with `--raw` reads `--repeats` slopes and
/// judges nothing.
#[test]
fn micro_ab_reads_two_builds_in_abba_blocks_and_one_build_raw() {
    let bench = Bench::new("micro-ab");
    let here = bench.scratch.join(".");
    let [a, b] = [("a", "fast:10:1000"), ("b", "fast:12:1000")]
        .map(|(name, slopes)| example(&bench.scratch.join(name), slopes));
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
    let common = [
        "ab", "example", "--exe", a, "--n", "1000", "--pin", &bench.pin,
    ];
    let two = [&common[..], &["--against", b, "--repeats", "2"]].concat();
    let done = succeeded(&bench.run(&here, &two, &[]));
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
    let order: String = bench
        .logged()
        .iter()
        .map(|line| if line.starts_with(a) { 'A' } else { 'B' })
        .collect();
    // A slope reads M then N.
    assert_eq!(order, "AABBBBAA".repeat(2) + "AA");
    let raw = [&common[..], &["--repeats", "3", "--raw"]].concat();
    let done = succeeded(&bench.run(&here, &raw, &[]));
    let arm = &done["arms"][0];
    assert_eq!(arm["builds"]["A"]["reads"], json!([10.0, 10.0, 10.0]));
    assert_eq!(
        (&arm["compare"], &arm["reread"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(bench.logged().len(), 6);
}

/// `--base` builds the revision and then the working tree in one path under the repo, the second
/// build reusing the first's `target`, and that path holds the tree the examples read until
/// measuring ends and is gone after. `--control` builds the tree twice there, cleaning the package
/// between, and a rebuild that moves voids the run.
#[test]
fn micro_ab_builds_in_one_path_that_lives_through_measuring() {
    let bench = Bench::new("micro-ab-build");
    let control = bench.scratch.join("cargo");
    fake_cargo(&control);
    fs::write(control.join("example.sh"), EXAMPLE).unwrap();
    let repo = init_repo(&bench.scratch.join("repo"));
    commit(&repo, &[("corpus", ""), ("slopes", "fast:10:1000")]);
    write(&repo, &[("slopes", "fast:12:1000")]);
    let common = [
        "ab",
        "example",
        "-p",
        "pkg",
        "--n",
        "1000",
        "--repeats",
        "1",
    ];
    let run = |how: &[&str]| {
        let args = [&common[..], &["--pin", &bench.pin], how].concat();
        bench.run(&repo, &args, &[])
    };
    let done = succeeded(&run(&["--base", "HEAD"]));
    assert_eq!(done["arms"][0]["compare"]["median"], 20.0);
    for left in [".bench-src", ".bench-src-held"] {
        assert!(!repo.join(left).exists(), "{left} left behind");
    }
    assert_eq!(succeeded(&run(&["--control"]))["control"], true);
    fs::write(control.join("drift"), "").unwrap();
    let moved = run(&["--control"]);
    assert_eq!(moved.status.code(), Some(1));
    let failure = json_of(&moved);
    assert_eq!(
        failure["message"],
        "the control moved past its noise floor: the run is void"
    );
    assert_eq!(failure["run"]["control"], false);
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
