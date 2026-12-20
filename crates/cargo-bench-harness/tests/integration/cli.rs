// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/cli.rs
// Purpose:   `ab build` through the built binary: output, exit codes and the environment it builds in
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `ab build` through the built binary: its output, its exit codes, and the environment it builds
//! benches in.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use crate::common::{
    MARKER_BUILD, Scratch, command_block, commit, fake_cargo, init_repo, lock, metadata,
    side_commit,
};

fn ab_build(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"))
        .current_dir(cwd)
        .args(["bench-harness", "-o", "json", "ab", "build"])
        .args(args)
        .envs(env.iter().copied())
        .output()
        .expect("run the binary")
}

fn stdout_json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|why| {
        panic!(
            "{why}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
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
    let done = stdout_json(&out);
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
    let failure = stdout_json(&refused);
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
    let plan = stdout_json(&planned);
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
    let failure = stdout_json(&failed);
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
        (&Value::from("0.1.0"), &Value::from(""))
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
