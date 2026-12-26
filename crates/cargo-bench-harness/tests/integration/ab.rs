// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/ab.rs
// Purpose:   The exploratory A/B through the binary, on stand-in benches and on the harness's own
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The exploratory A/B through the binary: the paths each side runs from, a prebuilt pair of
//! stand-in benches read in ABBA order, a filter reading what its arms need, a cold arm reaching
//! the cap, and a bundle of the harness's own proof bench measured on this host.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use cargo_bench_harness::bundle::MANIFEST;
use cargo_bench_harness::bundle::sums::write_sums;
use serde_json::{Value, json};

use crate::common::{
    Scratch, a_cpu, binary, command_block, commit, gungraun_block, harness_commit, init_repo,
    json_of, names, package, script, side_commit, succeeded, temporary, write,
};

/// One stand-in arm: its id, key, one operation's count, the event counted, and extra inventory and
/// observed fields.
struct Arm {
    id: &'static str,
    key: &'static str,
    value: f64,
    event: &'static str,
    inventory: Value,
    observed: Value,
}

fn arm(id: &'static str, key: &'static str, value: f64) -> Arm {
    Arm {
        id,
        key,
        value,
        event: "instructions:u",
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

/// A stand-in gungraun bench: it writes its inventory to its home, an arm a file with no last
/// newline, and for each arm its filter matches, its observed row to `BENCH_ROWS_FILE` and its
/// summary to stdout. `calls` holds a line a run, with every path the run had.
fn fake_bench(dir: &Path, arms: &[Arm]) -> PathBuf {
    let spec = dir.join("spec");
    for part in ["inventory", "rows", "summary"] {
        fs::create_dir_all(spec.join(part)).unwrap();
    }
    for (at, arm) in arms.iter().enumerate() {
        let n = arm
            .inventory
            .get("n")
            .and_then(Value::as_u64)
            .unwrap_or(1000);
        let line = merged(
            json!({"record": "inventory", "id": arm.id, "kind": "W", "tool": "gungraun",
                   "build_class": "bench", "n": n, "b": 1, "unit": "record", "workload": "W1",
                   "bench_key": arm.key, "cold": false, "resettable": true}),
            &arm.inventory,
        );
        let inventory = spec.join("inventory").join(format!("{at}-inventory.jsonl"));
        fs::write(inventory, format!("BENCH_ROW {line}")).unwrap();
        let observed = merged(
            json!({"record": "observed", "id": arm.id, "tool": "gungraun", "build_class": "bench",
                   "n": n, "b": 1, "unit": "record", "fingerprint": "fp", "count": n, "expect": 7,
                   "digest_checked": true, "state_digest": "s", "end_state_digest": "e",
                   "warm_count": 10,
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
        let metrics = json!({arm.event: {"values": {"new": {"value": total}}}});
        let summary = json!({"module_path": path, "id": id, "profiles": [
            {"tool": "Perf", "data": {"parts": [{"metrics": metrics}]}}]});
        fs::write(spec.join("summary").join(arm.key), format!("{summary}\n")).unwrap();
    }
    let spec = spec.display();
    script(
        &dir.join("bench"),
        &format!(
            r#"echo "$0 $* $PATH $GUNGRAUN_RUNNER $BENCH_FIXTURES $BENCH_ROWS_FILE" >> "{spec}/calls"
while [ $# -gt 0 ]; do case "$1" in --home) home=$2 ;; esac; shift; done
cp "{spec}"/inventory/* "$home/"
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

/// A pair of stand-in benches, the harness proof's two arms (`burnt` within the tolerance of
/// `bare`) and a runner.
struct Pair {
    scratch: Scratch,
    base: PathBuf,
    head: PathBuf,
    proof: PathBuf,
}

impl Pair {
    fn new(test: &str, base: &[Arm], head: &[Arm]) -> Self {
        let scratch = Scratch::new(test);
        script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
        let once = |id, key, value| Arm {
            inventory: json!({"n": 1}),
            ..arm(id, key, value)
        };
        let proof = [
            once("P/bare", "proof::proof::setup_only::bare", 700.0),
            once("P/burnt", "proof::proof::setup_only::burnt", 710.0),
        ];
        Self {
            base: fake_bench(&scratch.join("base"), base),
            head: fake_bench(&scratch.join("candidate"), head),
            proof: fake_bench(&scratch.join("proof"), &proof),
            scratch,
        }
    }

    /// One block of the pair with no host check, plus `args`.
    fn run(&self, args: &[&str]) -> std::process::Output {
        let path = |name: &str| self.scratch.join(name);
        binary(&path("."), &path("lock"), &["ab", "--blocks", "1"])
            .arg("--no-host-check")
            .arg("--exe")
            .arg(&self.base)
            .arg("--against")
            .arg(&self.head)
            .arg("--runner")
            .arg(path("runner/gungraun-runner"))
            .arg("--out")
            .arg(path("out"))
            .args(args)
            .output()
            .expect("run the binary")
    }

    fn proved(&self, args: &[&str]) -> std::process::Output {
        self.run(&[&["--proof", self.proof.to_str().unwrap()], args].concat())
    }
}

/// Each row's id and `key`.
fn column(done: &Value, key: &str) -> Vec<(String, String)> {
    let rows = done["rows"].as_array().unwrap().iter();
    rows.map(|row| {
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
        (text("id"), text(key))
    })
    .collect()
}

fn owned(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(id, value)| ((*id).to_owned(), (*value).to_owned()))
        .collect()
}

/// What each run of a [`fake_bench`] was given.
fn calls(bench: &Path) -> Vec<String> {
    let spec = bench.parent().unwrap().join("spec").join("calls");
    let text = fs::read_to_string(spec).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

/// A result row of one operation, as a command source prints it.
fn result_row(id: &str) -> Value {
    json!({"id": id, "tool": "perf", "build_class": "release", "n": 1, "b": 1, "unit": "record",
           "metric": "instructions:u", "value": 5.0})
}

/// Every side runs in its own directory and reads its own fixtures at paths as long as every other
/// side's, because they sit on the counted process's stack and heap, and no copy outlives the run.
#[test]
fn every_side_runs_from_paths_of_one_length() {
    let scratch = Scratch::new("ab-paths");
    let repo = init_repo(&scratch.join("repo"));
    let seen = scratch.join("seen");
    // The run prints its row and notes the paths it has.
    let run = format!(
        "echo \"$PWD $BENCH_FIXTURES=$(cat \"$BENCH_FIXTURES/input.txt\")\" >> {}; cat rows",
        seen.display()
    );
    let build = format!(
        "echo 'BENCH_ROW {}' > \"$BENCH_OUT/rows\"",
        result_row("W1/a")
    );
    let block = command_block(&build).replace("[cat, rows]", &format!("[sh, -c, '{run}']"));
    side_commit(&repo, "one", Some(&block));
    side_commit(&repo, "two", Some(&block));
    let args = [
        "ab",
        "--base",
        "HEAD~1",
        "--head",
        "HEAD",
        "--build-floor",
        "--recheck",
        "--blocks",
        "1",
        "--no-host-check",
    ];
    let mut ran = binary(&repo, &scratch.join("lock"), &args);
    succeeded(&ran.output().unwrap());
    let text = fs::read_to_string(&seen).unwrap();
    let (paths, fixtures): (BTreeSet<&str>, Vec<&str>) = text
        .lines()
        .map(|line| line.split_once('=').unwrap())
        .unzip();
    let (one, two) = ("fixture one", "fixture two");
    // ABBA, then the base's two floor rebuilds.
    assert_eq!(fixtures, [one, two, two, one, one, one]);
    let lengths: BTreeSet<usize> = paths.iter().map(|path| path.len()).collect();
    assert_eq!((paths.len(), lengths.len()), (4, 1), "{paths:?}");
    let tmp = temporary(&scratch.join("lock"));
    assert!(paths.iter().all(|path| Path::new(path).starts_with(&tmp)));
    assert_eq!(names(&tmp), Vec::<String>::new());
}

/// A project in a folder of its repository compares as one at the top does, from any directory in it,
/// by `ab` or by a bundle, its lockfile its own and its `bench:` block and fixtures beside it, else
/// at the top. A revision from before the folder was a project fails by name.
#[test]
fn a_project_compares_at_the_top_of_its_repository_or_below_it() {
    let manifest = package("demo", "");
    let block = command_block("echo > \"$BENCH_OUT/built\"")
        .replace("[cat, rows]", "[sh, -c, 'cat \"$BENCH_FIXTURES/row\"']");
    let row = |value: f64| {
        let row = merged(result_row("W1/a"), &json!({"value": value}));
        format!("BENCH_ROW {row}\n")
    };
    let how = ["--blocks", "1", "--no-host-check"];
    for (project, block_in, from) in [
        (".", ".", "src"),
        ("tools/app", ".", "tools/app/src"),
        ("tools/app", "tools/app", "tools/app/src"),
        ("tools/app", "tools/app", "tools/app/member/src"),
    ] {
        let scratch = Scratch::new("ab-project");
        let repo = init_repo(&scratch.join("repo"));
        side_commit(&repo, "one", None);
        let (root, beside) = (repo.join(project), repo.join(block_in));
        if from.contains("member") {
            let workspace = "[workspace]\nmembers = [\"member\"]\nresolver = \"3\"\n";
            let member = [("member/Cargo.toml", &*manifest), ("member/src/lib.rs", "")];
            write(&root, &[("Cargo.toml", workspace)]);
            write(&root, &member);
        } else {
            write(&root, &[("Cargo.toml", &manifest), ("src/lib.rs", "")]);
        }
        // The top has a block of its own, which the project's wins over.
        if block_in != "." {
            let top = [(".hyperi-ci.yaml", &*block), ("fixtures/row", &*row(1.0))];
            write(&repo, &top);
        }
        let own = [(".hyperi-ci.yaml", &*block), ("fixtures/row", &*row(5.0))];
        commit(&beside, &own);
        write(&beside, &[("fixtures/row", &*row(6.0))]);
        // A linked TMPDIR: cargo names a workspace by its real path.
        let (lock, linked) = (scratch.join("lock"), scratch.join("linked"));
        std::os::unix::fs::symlink(temporary(&lock), &linked).unwrap();
        let run = |args: &[&str]| {
            let mut ran = binary(&repo.join(from), &lock, args);
            ran.env("TMPDIR", &linked).output().unwrap()
        };
        let bundle = scratch.join("bundle");
        let dir = bundle.to_str().unwrap();
        succeeded(&run(&["ab", "build", "--before", "HEAD", "--out", dir]));
        let built = succeeded(&run(&[&["ab", "run", dir][..], &how].concat()));
        let direct = succeeded(&run(&[&["ab", "--base", "HEAD"][..], &how].concat()));
        for report in [built, direct.clone()] {
            let row = &report["rows"][0];
            assert_eq!((&row["before"], &row["after"]), (&json!(5.0), &json!(6.0)));
        }
        let made = Path::new(direct["run_dir"].as_str().unwrap());
        assert!(made.starts_with(root.canonicalize().unwrap().join("target")));
        assert!(bundle.join("after/Cargo.lock").is_file(), "{from}");
        if project != "." {
            let gone = json_of(&run(&["ab", "--base", "HEAD~1"]))["message"].to_string();
            assert!(gone.contains("has no tools/app/Cargo.toml"), "{gone}");
        }
    }
}

/// A folder that had no manifest of its own, or was a member of the workspace above it, stops every
/// build of a revision by name, where cargo would build the package above or as that workspace says.
#[test]
fn a_revision_where_the_folder_was_no_project_of_its_own_fails_by_name() {
    let manifest = package("demo", "");
    let workspace = "[workspace]\nmembers = [\"tools/app\"]\nresolver = \"3\"\n";
    let member = [
        ("Cargo.toml", workspace),
        ("tools/app/Cargo.toml", &*manifest),
        ("tools/app/src/lib.rs", ""),
    ];
    // A lockfile left in the member, which cargo doesn't read.
    let left = [&member[..], &[("tools/app/Cargo.lock", "version = 4\n")]].concat();
    let in_workspace = "a member of a workspace above its folder";
    for (then, want) in [
        (vec![("tools/app/notes", "")], "has no tools/app/Cargo.toml"),
        (member.to_vec(), in_workspace),
        (left, in_workspace),
    ] {
        let scratch = Scratch::new("ab-then");
        let repo = init_repo(&scratch.join("repo"));
        let before = commit(&repo, &then);
        fs::remove_file(repo.join("Cargo.toml")).ok();
        let app = repo.join("tools/app");
        write(&app, &[("Cargo.toml", &manifest), ("src/lib.rs", "")]);
        commit(&app, &[]);
        let out = scratch.join("bundle");
        let out = out.to_str().unwrap();
        for args in [
            &["ab", "build", "--before", &before, "--out", out][..],
            &["ab", "--base", &before],
            &["micro", "ab", "demo", "--base", &before],
        ] {
            let mut ran = binary(&app, &scratch.join("lock"), args);
            let why = json_of(&ran.output().unwrap())["message"].to_string();
            assert!(why.contains(want), "{args:?}: {why}");
        }
    }
}

/// Two projects of one folder name don't share a bundle, and a manifest cargo can't load stops a
/// build rather than building the good project above it. A prebuilt pair needs no cargo there and
/// reads the nearest block up to the top, and a manifest above the repository is never read.
#[test]
fn a_project_is_never_taken_for_another_in_its_repository() {
    let manifest = package("demo", "");
    let block = command_block("echo > \"$BENCH_OUT/built\"");
    let scratch = Scratch::new("ab-two");
    let repo = init_repo(&scratch.join("repo"));
    let (one, two) = (repo.join("tools/app"), repo.join("libs/app"));
    for app in [&one, &two] {
        write(app, &[("Cargo.toml", &manifest), ("src/lib.rs", "")]);
        write(app, &[(".hyperi-ci.yaml", &block)]);
    }
    let top = [("Cargo.toml", &*manifest), ("src/lib.rs", "")];
    write(&repo, &top);
    commit(&repo, &[(".hyperi-ci.yaml", &block)]);
    let lock = scratch.join("lock");
    let out = scratch.join("bundle");
    let build = ["ab", "build", "--before", "HEAD", "--out"];
    let build = [&build[..], &[out.to_str().unwrap()]].concat();
    for (app, more, code) in [
        (&one, &[][..], 0),
        (&two, &[], 5),
        (&two, &["--force"], 0),
        (&one, &[], 5),
    ] {
        let mut ran = binary(app, &lock, &[&build[..], more].concat());
        let ran = ran.output().unwrap();
        assert_eq!(ran.status.code(), Some(code), "{app:?} {more:?}");
    }
    let (mid, broken) = (repo.join("mid"), repo.join("mid/broken"));
    write(&mid, &[(".hyperi-ci.yaml", &block), ("fixtures/row", "")]);
    write(&broken, &[("Cargo.toml", "[package\n")]);
    for args in [&build[..], &["ab", "--base", "HEAD"]] {
        let ran = binary(&broken, &lock, args).output().unwrap();
        assert_eq!(ran.status.code(), Some(1), "{args:?}");
        let why = json_of(&ran)["message"].to_string();
        assert!(why.contains("cargo locate-project failed"), "{why}");
    }
    let arms = [arm("W1/a", "instr::w1::a", 1000.0)];
    let pair = Pair::new("ab-broken", &arms, &arms);
    let mut ran = binary(&broken, &lock, &["ab", "--blocks", "1", "--no-host-check"]);
    ran.arg("--exe").arg(&pair.base);
    ran.arg("--against").arg(&pair.head);
    ran.arg("--runner")
        .arg(pair.scratch.join("runner/gungraun-runner"));
    let report = succeeded(&ran.output().unwrap());
    let made = Path::new(report["run_dir"].as_str().unwrap());
    let own = mid.canonicalize().unwrap().join("target");
    assert!(made.starts_with(own), "{}", made.display());
    write(&scratch.join("above"), &[("Cargo.toml", "[package\n")]);
    let plain = init_repo(&scratch.join("above/plain"));
    commit(&plain, &[(".hyperi-ci.yaml", &block)]);
    let out = scratch.join("plain-bundle");
    let mut ran = binary(&plain, &lock, &["ab", "build", "--before", "HEAD"]);
    succeeded(&ran.arg("--out").arg(out).output().unwrap());
}

/// What a bundle's manifests say built its sides differently is named on each judged row, with both
/// values in a warning. A manifest that says nothing of what it resolves can't be read.
#[test]
fn a_bundle_names_what_built_its_sides_differently() {
    let scratch = Scratch::new("ab-builds");
    let repo = init_repo(&scratch.join("repo"));
    let row = result_row("W1/a");
    let block = command_block(&format!("echo 'BENCH_ROW {row}' > \"$BENCH_OUT/rows\""));
    side_commit(&repo, "one", Some(&block));
    let (lock, out) = (scratch.join("lock"), scratch.join("bundle"));
    let dir = out.to_str().unwrap();
    let build = [
        "ab", "build", "--before", "HEAD", "--after", "HEAD", "--out", dir,
    ];
    let mut build = binary(&repo, &lock, &build);
    succeeded(&build.env_remove("RUSTFLAGS").output().unwrap());
    let after = out.join("after");
    let original = fs::read(after.join(MANIFEST)).unwrap();
    let measured = |change: &Value| {
        let manifest = merged(serde_json::from_slice(&original).unwrap(), change);
        fs::write(after.join(MANIFEST), manifest.to_string()).unwrap();
        write_sums(&after).unwrap();
        let args = ["ab", "run", dir, "--blocks", "1", "--no-host-check"];
        binary(&repo, &lock, &args).output().unwrap()
    };
    let unchecked = "unsettled pass (no committed digest on either side)";
    let native = json!({"rustflags": "-Ctarget-cpu=native", "profile": "bench"});
    let made_with: Value = serde_json::from_slice(&original).unwrap();
    let rustc = made_with["rustc"].as_str().unwrap();
    let host = rustc
        .lines()
        .find(|line| line.starts_with("host: "))
        .unwrap();
    let other = json!({"rustc": rustc.replace(host, "host: wasm32"), "gungraun": "0.21.0"});
    let another_host = format!("rustc: before {host:?}, after \"host: wasm32\"");
    for (change, label, warnings) in [
        (
            other,
            " (rustc and gungraun differ, owner's disposition)",
            &[&*another_host, "gungraun: before \"\", after \"0.21.0\""][..],
        ),
        (json!({}), "", &[]),
        (
            json!({"features": {"rows": ["serde std", "zmij "]}}),
            " (features differ, owner's disposition)",
            &["rows features: before \"\", after \"serde std; zmij \""],
        ),
        (
            native,
            " (RUSTFLAGS and profile differ, owner's disposition)",
            &[
                "RUSTFLAGS: before \"\", after \"-Ctarget-cpu=native\"",
                "profile: before \"release\", after \"bench\"",
            ],
        ),
    ] {
        let report = succeeded(&measured(&change));
        let want = format!("{unchecked}{label}");
        assert_eq!(column(&report, "verdict"), owned(&[("W1/a", &want)]));
        assert_eq!(report["run"]["warnings"], json!(warnings));
    }
    let failure = json_of(&measured(&json!({"features": null})));
    let message = &failure["message"];
    assert_eq!(message, "after: no readable manifest.json");
}

/// A prebuilt pair, `--exe` the base and `--against` the head as `w_ab.py` takes them, reads
/// before, after, after, before, judges each arm, records that the host check waited for nothing,
/// and writes its run. Without a proof bench every row is unconfirmed.
#[test]
fn a_prebuilt_pair_reads_abba_and_writes_its_run() {
    let arms = |slower: f64| {
        [
            arm("W1/same", "instr::w1::same", 1000.0),
            arm("W1/slower", "instr::w1::slower", slower),
        ]
    };
    let pair = Pair::new("ab-prebuilt", &arms(1000.0), &arms(1100.0));
    let cpu = a_cpu();
    let report = succeeded(&pair.proved(&["--cpus", &cpu.to_string()]));
    assert_eq!(
        column(&report, "verdict"),
        owned(&[("W1/same", "pass"), ("W1/slower", "rework")])
    );
    let read = [&pair.base, &pair.head, &pair.proof].map(|bench| calls(bench));
    assert_eq!(read.each_ref().map(Vec::len), [2, 2, 1]);
    // The two were given at paths of two lengths, and each ran from a copy at a path of one.
    let ran: BTreeSet<&String> = read[..2].iter().flatten().collect();
    let lengths: BTreeSet<usize> = ran.iter().map(|call| call.len()).collect();
    assert_eq!((ran.len(), lengths.len()), (2, 1), "{ran:?}");
    let run = &report["run"];
    let proof = json!({"state": "confirmed", "counter_floor": 700, "burnt_floor": 710});
    assert_eq!(
        (&run["mode"], &run["proof"]),
        (&json!("exploratory"), &proof)
    );
    let check = &run["host_check"];
    assert_eq!(
        (
            &check["cpus"],
            &check["load_ceiling"],
            &check["warm_seconds"]
        ),
        (&json!([cpu]), &Value::Null, &json!(0))
    );
    let dir = PathBuf::from(report["run_dir"].as_str().unwrap());
    let written = |name: &str| fs::read_to_string(dir.join(name)).expect(name);
    for name in ["run.json", "invocations.jsonl", "verdicts.jsonl"] {
        assert!(!written(name).is_empty(), "{name}");
    }
    assert!(written("table.md").contains("| W1/slower | rework |"));
    let reads: Value = serde_json::from_str(&written("reads.json")).unwrap();
    let order: Vec<(u64, &str)> = reads["reads"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|read| read["id"] == "W1/same")
        .map(|read| {
            (
                read["seq"].as_u64().unwrap(),
                read["side"].as_str().unwrap(),
            )
        })
        .collect();
    let abba = [(1, "before"), (2, "after"), (3, "after"), (4, "before")];
    assert_eq!(order, abba);
    let report = succeeded(&pair.run(&[]));
    for (id, verdict) in column(&report, "verdict") {
        assert!(
            verdict.starts_with("inconclusive (unconfirmed: no setup proof reading"),
            "{id}: {verdict}"
        );
    }
    assert_eq!(report["run"]["host_check"]["cpus"], json!([]));
}

/// A filter shows its arms and reads, in the same slot, each one's workload control under its own
/// escaped key.
#[test]
fn a_filter_reads_the_control_its_arms_need() {
    let arms = || {
        [
            arm("W1/out", "instr::w1::out", 1000.0),
            Arm {
                inventory: json!({"control": true}),
                ..arm("W1/control", "instr::control::w1", 500.0)
            },
            arm("W1/other", "instr::w1::other", 1000.0),
        ]
    };
    let pair = Pair::new("ab-filter", &arms(), &arms());
    let report = succeeded(&pair.proved(&["--filter", "instr::w1::out"]));
    assert_eq!(
        column(&report, "verdict"),
        owned(&[("W1/control", "pass"), ("W1/out", "pass")])
    );
    let notes = &report["rows"][0]["notes"];
    assert_eq!(notes[1], "read for a shown arm", "{notes}");
    let dir = PathBuf::from(report["run_dir"].as_str().unwrap());
    let invocations = fs::read_to_string(dir.join("invocations.jsonl")).unwrap();
    let filters: Vec<Value> = invocations
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["side"] == "before")
        .take(2)
        .map(|entry| entry["filter"].clone())
        .collect();
    assert_eq!(filters, ["instr::w1::out", "instr::control::w1"]);
    let none = pair.run(&["--filter", "nothing::*"]);
    assert_eq!(none.status.code(), Some(1));
    let message = json_of(&none)["message"].to_string();
    assert!(
        message.contains("matches no arm both sides list"),
        "{message}"
    );
}

/// A cold arm reads from processes of its own. Short of its ticks at 200 processes on the
/// candidate, it is below the floor: its earlier reads go, it has no verdict, and the run warns and
/// succeeds.
#[test]
fn a_cold_arm_reaching_the_cap_is_below_the_floor_and_the_run_succeeds() {
    let arms = || {
        [
            arm("W1/warm", "instr::w1::warm", 1000.0),
            Arm {
                inventory: json!({"cold": true, "n": 1}),
                observed: json!({"cold": true, "cpus": [{"cpu": 0, "sibling_cpu": null,
                                 "interval_ticks": 1, "sibling_busy_ticks": null}]}),
                ..arm("W1/cold", "instr::w1::cold", 5000.0)
            },
        ]
    };
    let pair = Pair::new("ab-cold", &arms(), &arms());
    let ran = pair.proved(&[]);
    let report = succeeded(&ran);
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(stderr.contains("W1/cold is below the floor"), "{stderr}");
    assert_eq!(
        column(&report, "verdict"),
        owned(&[("W1/cold", ""), ("W1/warm", "pass")])
    );
    assert_eq!(report["run"]["below_floor"], json!(["W1/cold"]));
    assert_eq!(report["run"]["processes"]["W1/cold"], 200);
}

/// A required arm the head lost fails its row, and the run exits 1 with every row in what it prints.
#[test]
fn a_required_arm_the_head_lost_fails_the_run_and_prints_it() {
    let steady = || arm("W1/a", "instr::w1::a", 1000.0);
    let lost = arm("W1/lost", "instr::w1::lost", 1000.0);
    let pair = Pair::new("ab-failed", &[steady(), lost], &[steady()]);
    let ran = pair.proved(&[]);
    assert_eq!(ran.status.code(), Some(1));
    let failure = json_of(&ran);
    assert_eq!(failure["error_type"], "failed");
    let rows = &failure["run"]["rows"];
    assert_eq!(
        (&rows[0]["verdict"], &rows[0]["failed"]),
        (&json!("pass"), &Value::Null)
    );
    assert_eq!(rows[1]["failed"], "a required arm, missing on after");
}

/// A head whose count is missing, 0, repeated or of other work stops the run before any verdict, as
/// does a `control_arm` neither side has where nothing else is a control.
#[test]
fn a_bench_that_measured_something_else_stops_the_run() {
    let steady = || arm("W1/a", "instr::w1::a", 1000.0);
    let none = "perf gave no instructions:u count";
    for (name, head, want) in [
        (
            "uncounted",
            vec![Arm {
                event: "cycles:u",
                ..steady()
            }],
            none,
        ),
        (
            "zero",
            vec![Arm {
                value: 0.0,
                ..steady()
            }],
            none,
        ),
        (
            "twin",
            vec![steady(), steady()],
            "W1/a has two inventory rows",
        ),
        (
            "shorter",
            vec![Arm {
                observed: json!({"n": 500, "count": 500}),
                ..steady()
            }],
            "and its inventory row says",
        ),
        (
            "unfinished",
            vec![Arm {
                observed: json!({"count": 999}),
                ..steady()
            }],
            "W1/a completed 999 records, not N x B, 1000 x 1",
        ),
        (
            "unlisted",
            vec![Arm {
                observed: json!({"id": "W1/b"}),
                ..steady()
            }],
            "W1/a was counted and its teardown wrote no row",
        ),
    ] {
        let pair = Pair::new("ab-other", &[steady()], &head);
        let ran = pair.proved(&[]);
        assert_eq!(ran.status.code(), Some(1), "{name}");
        let failure = json_of(&ran);
        let message = failure["message"].as_str().unwrap();
        assert!(message.contains(want), "{name}: {message}");
        assert_eq!(failure["run"], Value::Null, "{name}");
    }
    let pair = Pair::new("ab-control", &[steady()], &[steady()]);
    let block = gungraun_block("instr", "p", "instr") + "  control_arm: W1/typo\n";
    write(&pair.scratch.join("."), &[("bench-harness.yaml", &block)]);
    let failure = json_of(&pair.proved(&[]));
    let want = "the bench: block's control_arm \"W1/typo\" names no arm of either side";
    assert_eq!(failure["message"], want);
    // With a control in the inventory the drift check stands, so the name is only warned of.
    let flagged = || Arm {
        inventory: json!({"control": true}),
        ..arm("W1/control", "instr::w1::control", 1000.0)
    };
    let sides = [steady(), flagged()];
    let named = Pair::new("ab-named-control", &sides, &sides);
    write(&named.scratch.join("."), &[("bench-harness.yaml", &block)]);
    let report = succeeded(&named.proved(&[]));
    assert_eq!(report["run"]["warnings"], json!([want]));
    assert_eq!(report["rows"][0]["verdict"], "pass");
    // As gungraun-runner fails where perf may not count.
    script(
        &pair.head,
        "echo 'Access is limited, perf_event_paranoid is 4' >&2; exit 1\n",
    );
    let refused = pair.proved(&[]);
    assert_eq!(refused.status.code(), Some(4));
    assert_eq!(json_of(&refused)["error_type"], "permission");
}

/// The harness's own proof bench, built into a bundle from a project in a folder of its repository
/// and measured here pinned to one CPU.
#[test]
#[ignore = "builds the harness's proof bench from the local registry cache and counts it under \
            perf -- run: cargo nextest run -p cargo-bench-harness --run-ignored all \
            -E 'test(measures_the_harness_proof)'"]
fn ab_measures_the_harness_proof_bench_from_a_bundle() {
    let scratch = Scratch::new("ab-proof-bench");
    let project = init_repo(&scratch.join("repo")).join("below");
    harness_commit(&project);
    let cpu = a_cpu().to_string();
    let args = [
        "ab",
        "--base",
        "HEAD",
        "--head",
        "HEAD",
        "--blocks",
        "1",
        "--no-host-check",
        "--cpus",
        &cpu,
        "--filter",
        "*::plain::sum",
    ];
    let ran = binary(&project, &scratch.join("lock"), &args)
        .arg("--out")
        .arg(scratch.join("ab"))
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    let report = succeeded(&ran);
    assert_eq!(report["run"]["proof"]["state"], "confirmed", "{report}");
    let verdicts = column(&report, "verdict");
    let judged = |(id, verdict): &(String, String)| id.ends_with("/sum") && !verdict.is_empty();
    assert!(verdicts.iter().any(judged), "{verdicts:?}");
}
