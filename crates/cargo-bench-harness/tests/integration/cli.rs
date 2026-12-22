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

use cargo_bench_harness::bundle::open;
use cargo_bench_harness::lock::CHECKOUT_LOCK;
use serde_json::Value;

use crate::common::{
    self, MARK, MARKER_BUILD, Scratch, command_block, commit, fake_cargo, gungraun_block,
    harness_commit, init_repo, interrupt, json_of, leftovers, lock, marked, path_with, side_commit,
    succeeded, take, until, write,
};

/// The binary in `repo` with `args`, the host lock beside the repo.
fn binary(repo: &Path, args: &[&str]) -> Command {
    let mut command = common::binary(repo, &repo.with_extension("lock"), args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

/// `ab build` of HEAD against HEAD into `../bundle`, with `args` after.
fn ab_build(cwd: &Path, args: &[&str]) -> Command {
    let sides = ["ab", "build", "--before", "HEAD", "--out", "../bundle"];
    binary(cwd, &[&sides, args].concat())
}

const SAME: [&str; 2] = ["--after", "HEAD"];

/// A second command that builds in a held checkout waits, saying so, and past its wait exits 5 with
/// nothing built, so none swaps the first one's sources or benches.
#[test]
fn one_command_at_a_time_builds_in_a_checkout() {
    let scratch = Scratch::new("cli-held-checkout");
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let holder = take(&repo.join(".git").join(CHECKOUT_LOCK), Duration::ZERO).unwrap();
    let cases: [&[&str]; 3] = [
        &["ab", "--base", "HEAD"],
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
    let mut waiting = ab_build(&repo, &SAME).spawn().unwrap();
    let mut said = String::new();
    BufReader::new(waiting.stderr.as_mut().unwrap())
        .read_line(&mut said)
        .unwrap();
    assert!(said.contains("another run holds"), "{said}");
    assert!(!scratch.join("bundle").exists());
    drop(holder);
    succeeded(&waiting.wait_with_output().unwrap());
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
        let args = ["ab", "build", "--before", "HEAD", "--out", out];
        binary(&repo, &args).output().unwrap()
    };
    let exploratory = || {
        let args = ["ab", "--base", "HEAD", "--no-host-check", "--blocks", "1"];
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
        succeeded(&bundle(out));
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
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block("sleep 97")));
    let cases = [
        ab_build(&repo, &SAME),
        binary(
            &repo,
            &["micro", "ab", "example", "-p", "pkg", "--base", "HEAD"],
        ),
    ];
    for (at, mut command) in cases.into_iter().enumerate() {
        let mark = format!("{at}-{}", std::process::id());
        let child = command
            .env("PATH", path_with(&[cargo.parent().unwrap()]))
            .env(MARK, &mark)
            .spawn()
            .unwrap();
        let sleeping = |pid: &u32| {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name == "sleep\n")
        };
        assert!(
            until(10, || marked(&mark).iter().any(sleeping)),
            "{command:?}: the build never started"
        );
        interrupt(child);
        assert!(
            until(10, || marked(&mark).is_empty()),
            "{command:?} left running: {:?}",
            marked(&mark)
        );
        assert_eq!(leftovers(&repo), Vec::<String>::new(), "{command:?}");
        take(&repo.join(".git").join(CHECKOUT_LOCK), Duration::ZERO).unwrap();
    }
    assert!(!scratch.join("bundle/before").exists());
}

/// A build host's `GUNGRAUN_RUNNER` never reaches a bench's compile, because gungraun bakes it in
/// and the bench would then run that path on the host that measures it.
#[test]
fn a_gungraun_build_never_bakes_in_the_build_hosts_runner() {
    let scratch = Scratch::new("cli-baked-runner");
    let cargo = fake_cargo(&scratch.join("cargo"));
    let repo = init_repo(&scratch.join("repo"));
    commit(
        &repo,
        &[
            ("Cargo.lock", &lock(&[("gungraun", "0.20.1")])),
            (".hyperi-ci.yaml", &gungraun_block("app", "p", "app")),
        ],
    );
    let out = ab_build(&repo, &SAME)
        .env("PATH", path_with(&[cargo.parent().unwrap()]))
        .env("CARGO_HOME", scratch.join("cargo-home"))
        .env("GUNGRAUN_RUNNER", "/build-host/gungraun-runner")
        .output()
        .unwrap();
    assert_eq!(succeeded(&out)["sides"].as_array().map(Vec::len), Some(2));
    for side in open::open(&scratch.join("bundle")).unwrap() {
        let baked = fs::read_to_string(&side.bins["app"]).unwrap();
        assert_eq!(baked, "unset", "{}", side.side);
        assert!(side.runner.is_file(), "{}", side.side);
        let version = side.manifest.and_then(|manifest| manifest.gungraun);
        assert_eq!(version.map(|v| v.to_string()).as_deref(), Some("0.20.1"));
    }
}

/// `--out` holding anything but this bundle is a conflict, exit 5, until `--force`. Rebuilding the
/// same revisions into it needs no `--force`.
#[test]
fn another_bundle_in_out_is_a_conflict_until_forced() {
    let scratch = Scratch::new("cli-conflict");
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let bundle = scratch.join("bundle");
    write(&bundle, &[("notes.txt", "keep me")]);
    let refused = ab_build(&repo, &SAME).output().unwrap();
    assert_eq!(refused.status.code(), Some(5));
    assert_eq!(json_of(&refused)["error_type"], "conflict");
    assert!(bundle.join("notes.txt").is_file());
    let forced = ab_build(&repo, &[&SAME[..], &["--force"]].concat());
    for mut command in [forced, ab_build(&repo, &SAME)] {
        succeeded(&command.output().unwrap());
    }
    let other = ab_build(&repo, &["--after", "worktree"]).output().unwrap();
    assert_eq!(other.status.code(), Some(5));
}

/// `-n` plans the sides and builds nothing, and outside a repository the build is a usage failure.
#[test]
fn a_dry_run_builds_nothing_and_no_repository_fails() {
    let scratch = Scratch::new("cli-dry-run");
    let repo = init_repo(&scratch.join("repo"));
    let head = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let plan = succeeded(&ab_build(&repo, &["--build-floor", "-n"]).output().unwrap());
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
    let failed = ab_build(&outside, &[])
        .env("GIT_CEILING_DIRECTORIES", scratch.join("."))
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(2));
    let failure = json_of(&failed);
    assert_eq!(
        (&failure["error_type"], &failure["command"]),
        (&Value::from("usage"), &Value::from("ab build"))
    );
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
    harness_commit(&repo);
    let built = ab_build(&repo, &SAME)
        .env("GUNGRAUN_RUNNER", "/build-host/gungraun-runner")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    succeeded(&built);
    fs::remove_dir_all(&repo).unwrap();
    let moved = scratch.join("measuring-host");
    fs::rename(scratch.join("bundle"), &moved).unwrap();
    let after = open::open(&moved).unwrap().remove(1);
    let manifest = after.manifest.as_ref().expect("a manifest");
    let harness = manifest.harness.as_ref().map(ToString::to_string);
    assert_eq!(harness.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(manifest.proof_error, None);
    let proof = after.proof.as_ref().expect("a proof bench");
    for (what, bench) in [
        ("bench", after.bench("own-proof")),
        ("proof", after.gungraun(proof, "proof")),
    ] {
        let (mut command, _) = bench.unwrap();
        command
            .env("GUNGRAUN_FILTER", "*::setup_only::*")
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
        let starved = command.env_remove("BENCH_FIXTURES").output().unwrap();
        let why = String::from_utf8_lossy(&starved.stderr);
        assert!(!starved.status.success(), "{what} ran with no fixtures");
        assert!(
            why.contains("no fixtures: set BENCH_FIXTURES"),
            "{what}: {why}"
        );
    }
}
