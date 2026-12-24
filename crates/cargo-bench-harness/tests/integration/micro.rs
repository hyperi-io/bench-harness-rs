// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/micro.rs
// Purpose:   micro: bench_optimised.py's reading of counts and its sizing, and the binary's commands
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro`: perf stat's counts and the N sizing read as grippo's `bench_optimised.py` reads them, and
//! the binary's `count`, `list` and `ab` against a stand-in example, perf and cargo.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use cargo_bench_harness::micro::ab::{iterations, timing_spread};
use cargo_bench_harness::micro::perf_stat::{Measure, parse_perf};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::common::{
    Scratch, a_cpu, binary, commit, fake_cargo, init_repo, json_of, names, path_with, script,
    succeeded, take, temporary, write,
};

/// `bench_optimised.py`'s answers on its own inputs, made by running its `counts`, `iterations` and
/// `spread` with their runs replaced (grippo `scripts/bench_optimised.py` at a97ad6ce6).
#[derive(Deserialize)]
struct Vectors {
    perf: Vec<Perf>,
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

/// perf stat's lines read as `bench_optimised.py` reads them, and each it refused refused with its
/// message. Where `bench_optimised.py` adds events that share a word, each keeps its own count and
/// its own privilege, a 0 that isn't instructions is a count, and an event counted twice is an error.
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
    let own = [
        ("instructions:u", 900),
        ("instructions:k", 80),
        ("branch-instructions:u", 40),
        ("branch-misses:u", 0),
        ("cpu_core/slots/", 7),
    ];
    let lines = "900,,cpu_core/instructions/u,9,100.00,,\n80,,cpu_core/instructions/k,9,100.00,,\n\
                 40,,branch-instructions:u,9,100.00,,\n0,,branch-misses:u,9,100.00,,\n\
                 7,,cpu_core/slots/,9,100.00,,\n";
    let read = |events: &[&str], lines: &str| {
        let events: Vec<String> = events.iter().map(|event| (*event).to_owned()).collect();
        parse_perf(lines, &events).map_err(|why| why.lines().next().unwrap_or("").to_owned())
    };
    let counts = own.map(|(event, count)| (event.to_owned(), count)).to_vec();
    assert_eq!(read(&own.map(|(event, _)| event), lines), Ok(counts));
    let one = "900,,instructions:u,9,100.00,,\n";
    let cases: [(&[&str], usize, &str); 3] = [
        (&["instructions"], 1, "perf gave no instructions count:"),
        (&["instructions:k"], 1, "perf gave no instructions:k count:"),
        (
            &["instructions:u"; 2],
            2,
            "perf counted instructions:u twice:",
        ),
    ];
    for (events, times, want) in cases {
        assert_eq!(read(events, &one.repeat(times)), Err(want.to_owned()));
    }
    // A run is pinned to `cpu_core`, so its count never comes from the other core type alone.
    let atom = "900,,cpu_atom/instructions/u,9,100.00,,\n";
    let uncounted = "perf gave no instructions:u count:";
    for (lines, want) in [
        (
            "<not counted>,,cpu_core/instructions/u,0,0.00,,\n",
            uncounted,
        ),
        ("0,,cpu_core/instructions/u,9,100.00,,\n", uncounted),
        ("<not counted>,,instructions:u,0,0.00,,\n", uncounted),
        (
            "5,,instructions:u,9,nan,,\n",
            "perf printed a share that isn't a number:",
        ),
    ] {
        for lines in [lines.to_owned(), format!("{lines}{atom}")] {
            let got = read(&["instructions:u"], &lines);
            assert_eq!(got, Err(want.to_owned()), "{lines}");
        }
    }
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
        let got = timing_spread(&case.runs).expect(&case.name);
        assert!((got - case.want).abs() < 1e-9, "{}: {got}", case.name);
    }
    // bench_optimised.py calls these a spread of 0, which any change would pass.
    for runs in [&[][..], &[3.0], &[0.0; 2], &[0.0; 5]] {
        assert_eq!(timing_spread(runs), None, "{runs:?}");
    }
    let untimed = |_| panic!("a fixed N runs nothing");
    let fixed = iterations(untimed, Some(37), Measure::Instructions, 2.0);
    assert_eq!(fixed, Ok(37));
}

/// The stand-in example a stand-in cargo builds, which reads `slopes` in the tree it was built in
/// each time it runs, as a real one reads its corpus: `list` prints its arms, and `--slope <arm>`
/// the arm's cost an iteration and its setup cost.
const EXAMPLE: &str = r#"#!/bin/sh
slopes=$(cat '@TREE@/slopes') || exit 1
drift=@DRIFT@
echo '5,,instructions:u,1000,100.00,,' >&2
case "$1" in
  list)
    for s in $slopes; do printf '%s ' "${s%%:*}"; done
    echo ;;
  --slope)
    for s in $slopes; do
      arm=${s%%:*}; rest=${s#*:}
      if [ "$arm" = "$2" ]; then echo "$(( ${rest%%:*} + drift )) ${rest#*:}"; fi
    done ;;
esac
"#;

/// A built stand-in example in `dir` with `slopes`.
fn example(dir: &Path, slopes: &str) -> PathBuf {
    write(dir, &[("slopes", slopes)]);
    script(
        &dir.join("example"),
        &EXAMPLE
            .trim_start_matches("#!/bin/sh\n")
            .replace("@TREE@", &dir.display().to_string())
            .replace("@DRIFT@", "0"),
    )
}

/// A stand-in `perf` ahead of PATH, which runs the example, logs `<exe> <arm> <n>`, and writes the
/// count `setup + slope x n` to its `-o` file. The example prints a count of its own on stderr, which
/// isn't perf's. `FAKE_PERF=denied` refuses as a locked-down perf does, `FAKE_PERF=scaled` writes a
/// scaled count, and `FAKE_PERF=curved` makes each iteration cost more than the last.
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
            r##"[ "$1 $2 $3 $5" = "stat -x, -o -e" ] || exit 2
out=$4; events=$6; shift 7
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
curve=0
if [ "$FAKE_PERF" = curved ]; then curve=$(( n * n / 100 )); fi
echo "# started on Mon" > "$out"
for event in $(echo "$events" | tr ',' ' '); do
  printf '%s,,%s,1000,%s,,\n' "$(( $2 + $1 * n + curve ))" "$event" "$share" >> "$out"
done
"##,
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
/// of an arm, on the CPU it pins to. A locked-down perf exits 4, a scaled count 1, a held lock 5, and
/// a shared slot's timing is a usage error, exit 2.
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
    let listed = succeeded(&bench.run(&here, &["list", exe], &[]));
    assert_eq!(listed["arms"], json!(["fast", "slow"]));
    let holder = take(&bench.scratch.join("lock"), Duration::ZERO).unwrap();
    let held = bench.run(&here, &[&four[..], &["--lock-wait", "0"]].concat(), &[]);
    drop(holder);
    let faked = |how| bench.run(&here, &four, &[("FAKE_PERF", how)]);
    let timing = ["ab", "x", "--exe", exe, "--elapsed"];
    let shared = bench.run(&here, &timing, &[("HYPERI_AI_BENCH_CPU", &bench.pin)]);
    let past = "10000000000000000000";
    let long = ["ab", "x", "--exe", exe, "--n", past, "--pin", &bench.pin];
    let cases = [
        (
            "a slope whose 2N is past 64 bits",
            bench.run(&here, &long, &[]),
            2,
            "a slope needs 10 to 9223372036854775807",
        ),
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
    let [a, b] = [("a", "fast:10:1000"), ("candidate", "fast:12:1000")]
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
    assert_eq!(done["builds"], json!([a, b]));
    // Each ran from a copy in the run's own directory, at paths of one length.
    let tmp = temporary(&bench.scratch.join("lock"));
    let logged = bench.logged();
    let copy_of = |line: &String| {
        let exe = Path::new(line.split(' ').next().unwrap());
        assert!(exe.starts_with(&tmp), "{line}");
        exe.file_name().unwrap().to_str().unwrap().to_owned()
    };
    // A slope reads M then N.
    let order: String = logged.iter().map(copy_of).collect();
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
    let curved = |how: &[&str]| {
        let args = [&common[..], how].concat();
        succeeded(&bench.run(&here, &args, &[("FAKE_PERF", "curved")]))
    };
    let done = curved(&["--against", a, "--repeats", "1"]);
    assert_eq!(
        done["arms"][0]["compare"]["verdict"],
        "unsettled pass (its slope at 2N leaves the noise floor)"
    );
    let agrees = |done: &Value| done["arms"][0]["reread"]["agrees"].clone();
    assert_eq!(agrees(&curved(&["--repeats", "2"])), false);
    assert_eq!(agrees(&curved(&["--repeats", "1"])), Value::Null);
    let text = [&common[..], &["--repeats", "2", "-o", "text"]].concat();
    let ended = bench.run(&here, &text, &[("FAKE_PERF", "curved")]);
    let text = String::from_utf8(ended.stdout).unwrap();
    assert!(
        text.contains("| fast | 22.0 | 0.00%, unstable at 2N |"),
        "{text}"
    );
}

/// `micro ab` compares only arms both builds have, each once, whose work grows with N. Anything else
/// fails before a verdict, and a win it reports isn't a claimed one, because it reads no build floor.
#[test]
fn micro_ab_judges_only_arms_with_a_cost_in_both_builds() {
    let bench = Bench::new("micro-ab-arms");
    let here = bench.scratch.join(".");
    let at = |name: &str, slopes: &str| {
        let exe = example(&bench.scratch.join(name), slopes);
        exe.to_str().unwrap().to_owned()
    };
    let a = at("a", "fast:10:1000 slow:50:1000");
    let run = |b: &str, more: &[&str]| {
        let args = ["ab", "example", "--exe", &a, "--against", b, "--n", "1000"];
        let args = [&args[..], &["--repeats", "1", "--pin", &bench.pin], more].concat();
        bench.run(&here, &args, &[])
    };
    let faster = at("faster", "fast:8:1000 slow:50:1000");
    let done = succeeded(&run(&faster, &[]));
    let compared = |arm: usize| &done["arms"][arm]["compare"];
    assert_eq!(
        (&compared(0)["verdict"], &compared(1)["verdict"]),
        (
            &json!("pass, win unproven (no build floor)"),
            &json!("pass")
        )
    );
    assert_eq!(compared(0)["win"], false);
    let same = "fast:10:1000 slow:50:1000";
    let twice = ["--arms", "fast,fast"];
    let no_cost = "it has no cost an iteration";
    let cases: [(&str, &str, &[&str], &str); 6] = [
        ("empty", "", &[], "lists no arm"),
        ("fewer", "fast:10:1000", &[], "has no arm slow, it has fast"),
        (
            "twin",
            "fast:10:0 fast:10:0 slow:5:0",
            &[],
            "lists fast twice",
        ),
        ("flat", "fast:0:1000 slow:50:1000", &[], no_cost),
        ("falls", "fast:-1:9000 slow:50:1000", &[], no_cost),
        ("same", same, &twice, "--arms names fast twice"),
    ];
    for (name, slopes, more, want) in cases {
        let ended = run(&at(name, slopes), more);
        assert_eq!(ended.status.code(), Some(1), "{name}");
        let message = json_of(&ended)["message"].to_string();
        assert!(message.contains(want), "{name}: {message}");
    }
}

/// The real `cargo` builds a project in a folder of its repository there, in both trees, with the
/// crate beside it, from any directory in it, as it builds one at the top.
#[test]
fn micro_ab_builds_a_project_at_the_top_of_its_repository_or_below_it() {
    let example = "fn main() {\n    match std::env::args().nth(1).as_deref() {\n        \
                   Some(\"list\") => println!(\"fast\"),\n        \
                   Some(\"--slope\") => println!(\"{} 1000\", cost::COST),\n        _ => {}\n    }\n}\n";
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
    };
    let cost = |count: u64| format!("pub const COST: u64 = {count};\n");
    for (project, beside) in [(".", "cost"), ("tools/app", "../cost")] {
        let bench = Bench::new("micro-ab-project");
        let root = init_repo(&bench.scratch.join("repo")).join(project);
        let needs = format!("[dependencies]\ncost = {{ path = \"{beside}\" }}\n");
        let lib = format!("{beside}/src/lib.rs");
        let files = [
            ("Cargo.toml", package("demo") + &needs),
            ("src/lib.rs", String::new()),
            ("examples/instr_demo.rs", example.to_owned()),
            (&*format!("{beside}/Cargo.toml"), package("cost")),
            (&*lib, cost(10)),
        ];
        let files = files.each_ref().map(|(path, text)| (*path, &**text));
        commit(&root, &files);
        write(&root, &[(&*lib, &*cost(12))]);
        let run = |how: &[&str]| {
            let args = ["ab", "instr_demo", "--n", "1000", "--repeats", "1", "--pin"];
            let args = [&args[..], &[&*bench.pin], how].concat();
            succeeded(&bench.run(&root.join("src"), &args, &[]))
        };
        let compared = run(&["--base", "HEAD"]);
        assert_eq!(compared["arms"][0]["compare"]["median"], 20.0, "{project}");
        assert_eq!(run(&["--control"])["control"], true, "{project}");
        let tree = run(&["--raw"]);
        assert_eq!(tree["arms"][0]["builds"]["A"]["reads"], json!([12.0]));
    }
}

/// `--base` builds the revision and then the working tree at one path in the run's own directory,
/// the second build in the first's target directory. Each build reads its own tree at that path
/// while it's measured, and the directory is gone after. `--control` builds the tree twice there,
/// and a rebuild that moves voids the run.
#[test]
fn micro_ab_builds_at_one_path_and_each_build_reads_its_own_tree() {
    let bench = Bench::new("micro-ab-build");
    let control = bench.scratch.join("cargo");
    fake_cargo(&control);
    fs::write(control.join("example.sh"), EXAMPLE).unwrap();
    let repo = init_repo(&bench.scratch.join("repo"));
    let base = commit(&repo, &[("slopes", "fast:10:1000")]);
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
    let arm = &done["arms"][0];
    assert_eq!(arm["builds"]["A"]["reads"], json!([10.0, 10.0]));
    assert_eq!(arm["builds"]["B"]["reads"], json!([12.0, 12.0]));
    assert_eq!(arm["compare"]["median"], 20.0);
    assert_eq!(done["builds"][0], base);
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
    let dirs = fs::read_to_string(control.join("build-dirs")).unwrap();
    let builds: Vec<(&str, &str)> = dirs
        .lines()
        .map(|line| line.rsplit_once(' ').unwrap())
        .collect();
    let tmp = temporary(&bench.scratch.join("lock"));
    assert_eq!(builds.len(), 6, "{dirs}");
    for run in builds.chunks(2) {
        assert_eq!((run[0].1, run[1].1), ("fresh", "kept"), "{dirs}");
        assert_eq!(run[0].0, run[1].0, "{dirs}");
        assert!(Path::new(run[0].0).starts_with(&tmp), "{dirs}");
    }
    assert_eq!(names(&tmp), Vec::<String>::new());
}
