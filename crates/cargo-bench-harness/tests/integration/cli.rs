// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/cli.rs
// Purpose:   `ab build` through the built binary: output, exit codes and the environment it builds in
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `ab build` through the built binary: its output, its exit codes, and the environment it builds
//! benches in. And what every command that builds shares: it removes only what it made, a failure
//! leaves the next one free to run, and a signal ends the build.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use cargo_bench_harness::bundle::open;
use cargo_bench_harness::bundle::sums::check_sums;
use serde_json::Value;

use crate::common::{
    self, MARK, MARKER_BUILD, Scratch, command_block, commit, fake_cargo, gungraun_block,
    harness_commit, init_repo, interrupt, json_of, lock, marked, names, path_with, side_commit,
    succeeded, temporary, until, write,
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

/// Every command that builds removes what it made and nothing else: directories named as an earlier
/// version named its own stay, whether it builds, names a revision that isn't there or fails.
#[test]
fn a_run_removes_only_what_it_made() {
    let scratch = Scratch::new("cli-own-files");
    let cargo = fake_cargo(&scratch.join("cargo"));
    let example = "#!/bin/sh\nexit 1\n";
    fs::write(scratch.join("cargo/example.sh"), example).unwrap();
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let mine = [
        ".bench-src",
        ".bench-src-held",
        ".bench-src-floor-2",
        ".bench-src-floor-3",
        ".bench-src-recheck",
    ];
    for name in mine {
        write(&repo.join(name), &[("mine", name)]);
    }
    let build = ["ab", "build", "--before", "HEAD", "--out", "../bundle"];
    let floors = ["--build-floor", "--recheck"];
    let missing = ["ab", "build", "--before", "gone", "--out", "../none"];
    let cases: [(&[&str], i32); 5] = [
        (&[&build[..], &floors].concat(), 0),
        (&[&missing[..], &floors].concat(), 3),
        (&["ab", "--base", "gone"], 3),
        (&["micro", "ab", "example", "--base", "gone"], 3),
        // The stand-in example fails once it's built.
        (&["micro", "ab", "example", "--base", "HEAD"], 1),
    ];
    for (args, code) in cases {
        let ended = binary(&repo, args)
            .env("PATH", path_with(&[cargo.parent().unwrap()]))
            .output()
            .unwrap();
        assert_eq!(ended.status.code(), Some(code), "{args:?}: {ended:?}");
        for name in mine {
            let kept = fs::read_to_string(repo.join(name).join("mine"));
            assert_eq!(kept.ok().as_deref(), Some(name), "{args:?}");
        }
        let tmp = temporary(&repo.with_extension("lock"));
        assert_eq!(names(&tmp), Vec::<String>::new(), "{args:?}");
    }
    let beside = ["bundle", "cargo", "repo", "repo.tmp"];
    assert_eq!(names(&scratch.join(".")), beside);
}

/// A build that fails on either side leaves its `--out` and the default directory free for the next
/// one, with no `--force`, and leaves a bundle built before as it was.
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
    write(&repo, &[("broken", "")]);
    failed(&bundle("../base"));
    for side in ["before", "after"] {
        let side = scratch.join("base").join(side);
        assert_eq!(check_sums(&side), Vec::<String>::new(), "{side:?}");
    }
    fs::remove_file(repo.join("broken")).unwrap();
    // The stand-in source prints no arm, which only a run that got past the build says.
    let measured = json_of(&exploratory());
    let want = "before/rows: it printed no BENCH_ROW line";
    assert_eq!(measured["message"], want);
}

/// SIGTERM during a build kills what the build started, a source's command and cargo alike, and
/// exits 128 + 15 with the build's directories gone.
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
        let tmp = temporary(&repo.with_extension("lock"));
        assert_eq!(names(&tmp), Vec::<String>::new(), "{command:?}");
    }
    assert_eq!(names(&scratch.join(".")), ["cargo", "repo", "repo.tmp"]);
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
    for side in open::open(&scratch.join("bundle"), &scratch.join("work")).unwrap() {
        let baked = fs::read_to_string(side.root.join("bin/app")).unwrap();
        assert_eq!(baked, "unset", "{}", side.side);
        let runner = side.root.join("runner/gungraun-runner");
        assert!(runner.is_file(), "{}", side.side);
        let version = side.manifest.and_then(|manifest| manifest.gungraun);
        assert_eq!(version.map(|v| v.to_string()).as_deref(), Some("0.20.1"));
    }
}

/// `--out` holding anything this command didn't make is a conflict, exit 5, `--force` or not, and
/// stays as it was: a project's own directory, a file beside a bundle, a side changed since it was
/// built, and a link or a special file at any depth.
#[test]
fn an_out_this_command_did_not_make_is_never_touched() {
    let scratch = Scratch::new("cli-foreign-out");
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    // Named as a bundle names its own, and never one.
    write(&repo, &[("before/mine", "1"), ("runs/mine", "2")]);
    succeeded(&ab_build(&repo, &SAME).output().unwrap());
    let bundle = scratch.join("bundle");
    let same = ["--after", "HEAD", "--force"];
    let holds = |out: &str, what: &str| {
        let build = ["ab", "build", "--before", "HEAD", "--out", out];
        let cases = [
            [&build[..], &same].concat(),
            [&build[..], &["--dry-run"]].concat(),
            vec!["ab", "--base", "HEAD", "--out", out],
        ];
        for args in cases {
            let refused = binary(&repo, &args).output().unwrap();
            assert_eq!(refused.status.code(), Some(5), "{args:?}: {refused:?}");
            let failure = json_of(&refused);
            assert_eq!(failure["error_type"], "conflict", "{args:?}");
            let message = failure["message"].as_str().unwrap();
            assert!(message.contains(what), "{args:?}: {message}");
        }
    };
    holds(".", "this command didn't make");
    for (path, text) in [("before/mine", "1"), ("runs/mine", "2"), ("marker", "one")] {
        assert_eq!(fs::read_to_string(repo.join(path)).unwrap(), text, "{path}");
    }
    holds("marker", "isn't a directory");
    write(&bundle, &[("notes.txt", "keep me")]);
    holds("../bundle", "holds notes.txt");
    fs::remove_file(bundle.join("notes.txt")).unwrap();
    write(&bundle, &[("after/notes.txt", "keep me")]);
    holds("../bundle", "holds after");
    let kept = fs::read_to_string(bundle.join("after/notes.txt")).unwrap();
    assert_eq!(kept, "keep me");
    fs::remove_file(bundle.join("after/notes.txt")).unwrap();
    let nested = bundle.join("after/cmd/rows/link");
    for leads_to in ["rows", "nowhere", "../../../before"] {
        symlink(leads_to, &nested).unwrap();
        holds("../bundle", "holds after");
        fs::remove_file(&nested).unwrap();
    }
    let made = Command::new("mkfifo").arg(&nested).status().unwrap();
    assert!(made.success());
    holds("../bundle", "holds after");
    fs::remove_file(&nested).unwrap();
    let elsewhere = scratch.join("elsewhere");
    for name in ["after", "runs"] {
        let path = bundle.join(name);
        fs::rename(&path, &elsewhere)
            .or_else(|_| fs::create_dir_all(&elsewhere))
            .unwrap();
        symlink(&elsewhere, &path).unwrap();
        holds("../bundle", &format!("holds {name}"));
        assert!(path.is_symlink(), "{name}");
        fs::remove_file(&path).unwrap();
        fs::remove_dir_all(&elsewhere).unwrap();
    }
}

/// Another bundle in `--out` is a conflict until `--force`, which keeps the runs measured from it.
/// Rebuilding the same revisions into it needs no `--force`.
#[test]
fn another_bundle_in_out_is_a_conflict_until_forced() {
    let scratch = Scratch::new("cli-conflict");
    let repo = init_repo(&scratch.join("repo"));
    side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let bundle = scratch.join("bundle");
    succeeded(&ab_build(&repo, &["--build-floor"]).output().unwrap());
    write(&bundle, &[("runs/one/run.json", "{}")]);
    succeeded(&ab_build(&repo, &[]).output().unwrap());
    assert_eq!(names(&bundle), ["after", "before", "runs"]);
    write(&repo, &[("marker", "two")]);
    commit(&repo, &[]);
    let refused = ab_build(&repo, &SAME).output().unwrap();
    assert_eq!(refused.status.code(), Some(5));
    let message = json_of(&refused)["message"].to_string();
    assert!(message.contains("pass --force to replace it"), "{message}");
    let marker = |side: &str| fs::read_to_string(bundle.join(side).join("cmd/rows/rows")).unwrap();
    assert_eq!(marker("after"), "one");
    let forced = [&SAME[..], &["--force"]].concat();
    succeeded(&ab_build(&repo, &forced).output().unwrap());
    assert_eq!(marker("after"), "two");
    assert!(bundle.join("runs/one/run.json").is_file());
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
    // The parent of a link is the parent of what it leads to, as every other program has it.
    fs::create_dir_all(scratch.join("real/deep")).unwrap();
    symlink("real/deep", scratch.join("link")).unwrap();
    let out = |given: &str| {
        let args = ["ab", "build", "--before", "HEAD", "-n", "--out", given];
        succeeded(&binary(&repo, &args).output().unwrap())["out"].clone()
    };
    for (given, want) in [
        ("../link/../b", "real/b"),
        ("../gone/../b", "b"),
        ("../link/b", "link/b"),
    ] {
        assert_eq!(out(given), scratch.join(want).to_str().unwrap(), "{given}");
    }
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
    let after = open::open(&moved, &scratch.join("work")).unwrap().remove(1);
    let manifest = after.manifest.as_ref().expect("a manifest");
    let harness = manifest.harness.as_ref().map(ToString::to_string);
    assert_eq!(harness.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(manifest.proof_error, None);
    let proof = after.proof().expect("a proof bench");
    for (what, bench) in [
        ("bench", after.bench("own-proof")),
        ("proof", after.gungraun(&proof, "proof")),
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
