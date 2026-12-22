// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/cli.rs
// Purpose:   `ab build` through the built binary: output, exit codes and the environment it builds in
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `ab build` through the built binary: its output, its exit codes, and the environment it builds
//! benches in. And what every command that builds shares: one at a time in a checkout, a failure
//! that leaves the next one free to run, and a signal that ends the build.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use cargo_bench_harness::lock::{CHECKOUT_LOCK, LOCK_ENV};
use serde_json::Value;

use crate::common::{
    MARK, MARKER_BUILD, Scratch, command_block, commit, fake_cargo, init_repo, interrupt, json_of,
    leftovers, lock, marked, metadata, side_commit, take, until, write,
};

/// The binary in `repo` with `args`, the host lock beside the repo.
fn binary(repo: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"));
    command
        .current_dir(repo)
        .args(["bench-harness", "-o", "json"])
        .args(args)
        .env(LOCK_ENV, repo.with_extension("lock"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn ab_build(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    binary(cwd, &[&["ab", "build"], args].concat())
        .envs(env.iter().copied())
        .output()
        .expect("run the binary")
}

/// A second command that builds in a held checkout waits, saying so, and past its wait exits 5 with
/// nothing built, so none swaps the first one's sources or benches.
#[test]
fn one_command_at_a_time_builds_in_a_checkout() {
    let scratch = Scratch::new("cli-held-checkout");
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let holder = take(&repo.join(".git").join(CHECKOUT_LOCK), Duration::ZERO).unwrap();
    let cases: [&[&str]; 5] = [
        &["ab", "--base", "HEAD"],
        &["callgrind"],
        &["callgrind", "--base", "HEAD"],
        &["micro", "ab", "example", "--base", "HEAD"],
        &["micro", "ab", "example", "--control"],
    ];
    for args in cases {
        let refused = binary(&repo, &[args, &["--lock-wait", "0"]].concat())
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(5), "{args:?}");
        assert_eq!(json_of(&refused)["error_type"], "conflict", "{args:?}");
        assert!(!repo.join("target").exists(), "{args:?} built");
    }
    let build = [
        "ab",
        "build",
        "--before",
        "HEAD",
        "--after",
        "HEAD",
        "--out",
        "../bundle",
    ];
    let mut waiting = binary(&repo, &build).spawn().unwrap();
    let mut said = String::new();
    BufReader::new(waiting.stderr.as_mut().unwrap())
        .read_line(&mut said)
        .unwrap();
    assert!(said.contains("another run holds"), "{said}");
    assert!(!scratch.join("bundle").exists());
    drop(holder);
    let ended = waiting.wait_with_output().unwrap();
    assert!(
        ended.status.success(),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
}

/// A build that fails on either side leaves its `--out` and the default directory free for the next
/// one, with no `--force`.
#[test]
fn a_failed_build_never_stops_the_next_one() {
    let scratch = Scratch::new("cli-failed-build");
    let repo = init_repo(&scratch.join("repo"));
    let recipe = format!("[ ! -f broken ] && {MARKER_BUILD}");
    write(&repo, &[("broken", "")]);
    side_commit(&repo, "one", Some(&command_block(&recipe)));
    let bundle = |out: &str| {
        let sides = ["--before", "HEAD", "--after", "worktree", "--out", out];
        ab_build(&repo, &sides, &[])
    };
    let exploratory = || {
        let args = [
            "ab",
            "--base",
            "HEAD",
            "--no-host-check",
            "--blocks",
            "1",
            "--lock-wait",
            "0",
        ];
        binary(&repo, &args).output().unwrap()
    };
    let failed = |out: &Output| {
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let message = json_of(out)["message"].to_string();
        assert!(message.contains("rows: build failed"), "{message}");
    };
    // The base fails, so neither side is there.
    failed(&bundle("../base"));
    failed(&exploratory());
    fs::remove_file(repo.join("broken")).unwrap();
    commit(&repo, &[]);
    // The head fails, so the base is there alone.
    write(&repo, &[("broken", "")]);
    failed(&bundle("../head"));
    fs::remove_file(repo.join("broken")).unwrap();
    for out in ["../base", "../head"] {
        let built = bundle(out);
        assert!(
            built.status.success(),
            "{out}: {}",
            String::from_utf8_lossy(&built.stderr)
        );
    }
    // The stand-in source prints no arm, which only a run that got past the build says.
    let measured = json_of(&exploratory());
    assert_eq!(measured["message"], "the two sides list no arm in common");
}

/// SIGTERM during a build kills what the build started, a source's command and cargo alike, and
/// exits 128 + 15 with the build directories gone and the checkout free.
#[test]
fn a_signal_ends_a_build_and_what_it_started() {
    let scratch = Scratch::new("cli-interrupted-build");
    let cargo = fake_cargo(&scratch.join("cargo"));
    fs::write(scratch.join("cargo/hangs"), "").unwrap();
    let path = format!(
        "{}:{}",
        cargo.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block("sleep 97")));
    let cases: [&[&str]; 2] = [
        &[
            "ab",
            "build",
            "--before",
            "HEAD",
            "--after",
            "HEAD",
            "--out",
            "../bundle",
        ],
        &["micro", "ab", "example", "-p", "pkg", "--base", "HEAD"],
    ];
    for args in cases {
        let mark = format!("{}-{}", args[0], std::process::id());
        let child = binary(&repo, args)
            .env("PATH", &path)
            .env(MARK, &mark)
            .spawn()
            .unwrap();
        let sleeping = |pid: &u32| {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name == "sleep\n")
        };
        assert!(
            until(10, || marked(&mark).iter().any(sleeping)),
            "{args:?}: the build never started"
        );
        interrupt(child);
        assert!(
            until(10, || marked(&mark).is_empty()),
            "{args:?} left running: {:?}",
            marked(&mark)
        );
        assert_eq!(leftovers(&repo), Vec::<String>::new(), "{args:?}");
        take(&repo.join(".git").join(CHECKOUT_LOCK), Duration::ZERO).unwrap();
    }
    assert!(!scratch.join("bundle/before").exists());
}

/// A build host's `GUNGRAUN_RUNNER` never reaches a bench's compile, because gungraun bakes it in
/// and the bench would then run that path on the host that measures it.
#[test]
fn a_gungraun_build_never_bakes_in_the_build_hosts_runner() {
    let scratch = Scratch::new("cli-baked-runner");
    let control = scratch.join("cargo");
    let cargo = fake_cargo(&control);
    fs::write(control.join("metadata.json"), metadata(&["0.20.1"], &[])).unwrap();
    let repo = init_repo(&scratch.join("repo"));
    let block = "bench:\n  version: 1\n  sources:\n    - kind: gungraun\n      name: app\n      \
                 package: p\n      target: app\n";
    commit(
        &repo,
        &[
            ("Cargo.lock", &lock(&[("gungraun", "0.20.1")])),
            (".hyperi-ci.yaml", block),
        ],
    );
    let path = format!(
        "{}:{}",
        cargo.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let cargo_home = scratch.join("cargo-home");
    let out = ab_build(
        &repo,
        &["--before", "HEAD", "--after", "HEAD", "--out", "../bundle"],
        &[
            ("PATH", &path),
            ("CARGO_HOME", &cargo_home.display().to_string()),
            ("GUNGRAUN_RUNNER", "/build-host/gungraun-runner"),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for side in ["before", "after"] {
        let baked = fs::read_to_string(scratch.join("bundle").join(side).join("bin/app")).unwrap();
        assert_eq!(baked, "unset", "{side}");
        let manifest: Value = serde_json::from_slice(
            &fs::read(scratch.join("bundle").join(side).join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["runner"], "0.20.1", "{side}");
    }
    let done = json_of(&out);
    assert_eq!(done["sides"].as_array().map(Vec::len), Some(2));
}

/// `--out` holding anything but this bundle is a conflict, exit 5, until `--force`. Rebuilding the
/// same revisions into it needs no `--force`.
#[test]
fn another_bundle_in_out_is_a_conflict_until_forced() {
    let scratch = Scratch::new("cli-conflict");
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let bundle = scratch.join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(bundle.join("notes.txt"), "keep me").unwrap();
    let args = ["--before", "HEAD", "--after", "HEAD", "--out", "../bundle"];
    let refused = ab_build(&repo, &args, &[]);
    assert_eq!(refused.status.code(), Some(5));
    let failure = json_of(&refused);
    assert_eq!(failure["error_type"], "conflict");
    assert!(bundle.join("notes.txt").is_file());
    let forced = ab_build(&repo, &[&args[..], &["--force"]].concat(), &[]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let again = ab_build(&repo, &args, &[]);
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    let other = ab_build(
        &repo,
        &[
            "--before",
            "HEAD",
            "--after",
            "worktree",
            "--out",
            "../bundle",
        ],
        &[],
    );
    assert_eq!(other.status.code(), Some(5));
}

/// `-n` plans the sides and builds nothing, and outside a repository the build fails as data.
#[test]
fn a_dry_run_builds_nothing_and_no_repository_fails() {
    let scratch = Scratch::new("cli-dry-run");
    let repo = init_repo(&scratch.join("repo"));
    let head = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let planned = ab_build(
        &repo,
        &[
            "--before",
            "HEAD",
            "--out",
            "../bundle",
            "--build-floor",
            "-n",
        ],
        &[],
    );
    assert!(
        planned.status.success(),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    let plan = json_of(&planned);
    assert_eq!(plan["dry_run"], true);
    let names: Vec<&str> = plan["sides"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|side| side["name"].as_str())
        .collect();
    assert_eq!(names, ["before", "after", "floor-2", "floor-3"]);
    assert_eq!(plan["sides"][0]["commit"], head.as_str());
    assert_eq!(plan["sides"][1]["rev"], "worktree");
    assert!(!scratch.join("bundle").exists());
    let outside = scratch.join("not-a-repo");
    fs::create_dir_all(&outside).unwrap();
    let failed = ab_build(
        &outside,
        &["--before", "HEAD", "--out", "b"],
        &[(
            "GIT_CEILING_DIRECTORIES",
            &scratch.join(".").display().to_string(),
        )],
    );
    assert_eq!(failed.status.code(), Some(1));
    let failure = json_of(&failed);
    assert_eq!(failure["error_type"], "failed");
    let message = failure["message"].as_str().unwrap();
    assert!(
        message.ends_with("isn't inside a git repository"),
        "{message}"
    );
}

/// The real thing: a repo on this harness, built with a build host's `GUNGRAUN_RUNNER` that names
/// nothing, then moved away with its repo gone. Its bench and its proof both run there under
/// perf, on the bundle's runner from PATH and with no `BENCH_FIXTURES` around them, because the
/// side supplies an empty corpus. Without it, the harness stops for want of fixtures.
#[test]
#[ignore = "builds gungraun benches with cargo from the local registry cache and runs them under \
            perf -- run: cargo nextest run -p cargo-bench-harness --run-ignored all \
            -E 'test(runs_its_benches_elsewhere)'"]
fn a_bundle_built_beside_a_missing_runner_runs_its_benches_elsewhere() {
    let scratch = Scratch::new("cli-relocated");
    let repo = init_repo(&scratch.join("repo"));
    let harness = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../bench-harness")
        .canonicalize()
        .unwrap();
    let manifest_text = format!(
        "[package]\nname = \"relocated\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n\
         [dependencies]\nbench-harness = {{ path = \"{}\" }}\n",
        harness.display()
    );
    let block = "bench:\n  version: 1\n  sources:\n    - kind: gungraun\n      name: own-proof\n      \
                 package: bench-harness\n      target: proof\n";
    commit(
        &repo,
        &[
            ("Cargo.toml", &manifest_text),
            ("src/lib.rs", ""),
            (".hyperi-ci.yaml", block),
        ],
    );
    let built = ab_build(
        &repo,
        &["--before", "HEAD", "--after", "HEAD", "--out", "../bundle"],
        &[
            ("GUNGRAUN_RUNNER", "/build-host/gungraun-runner"),
            ("CARGO_NET_OFFLINE", "true"),
        ],
    );
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    fs::remove_dir_all(&repo).unwrap();
    let moved = scratch.join("measuring-host");
    fs::rename(scratch.join("bundle"), &moved).unwrap();
    let sides = cargo_bench_harness::bundle::open::open(&moved).unwrap();
    let after = &sides[1];
    assert_eq!(
        (&after.manifest["proof"], &after.manifest["proof_error"]),
        (&Value::from(env!("CARGO_PKG_VERSION")), &Value::from(""))
    );
    let filter = ("GUNGRAUN_FILTER", "*::setup_only::*");
    for (what, command) in [
        ("bench", after.bench("own-proof").unwrap()),
        ("proof", after.proof().unwrap()),
    ] {
        let mut command = command;
        command
            .env(filter.0, filter.1)
            .env_remove("BENCH_ROWS_FILE");
        let ran = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&ran.stdout);
        assert!(
            ran.status.success(),
            "{what}: {stdout}\n{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        let read: Vec<String> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|summary| summary["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(read, ["bare", "burnt"], "{what}: {stdout}");
        command.env_remove("BENCH_FIXTURES");
        let starved = command.output().unwrap();
        let why = String::from_utf8_lossy(&starved.stderr);
        assert!(!starved.status.success(), "{what} ran with no fixtures");
        assert!(
            why.contains("no fixtures: set BENCH_FIXTURES"),
            "{what}: {why}"
        );
    }
}
