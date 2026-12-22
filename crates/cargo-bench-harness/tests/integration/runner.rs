// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/runner.rs
// Purpose:   The runner install, keyed by version, and cargo's own output read
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The runner install, locked and keyed by version, and the real `cargo`'s own output read.

use std::fs;
use std::process::Command;

use cargo_bench_harness::cargo::{Bench, Version};
use cargo_bench_harness::runner::{RUNNER, install, runner_path};

use crate::common::{Scratch, fake_cargo, script, tools, write};

/// Each runner version installs once, locked, under its own root, from the home directory, and is
/// copied into the bundle. A binary of another version is replaced.
#[test]
fn a_runner_installs_once_a_version_and_is_copied() {
    let version = Version::new(0, 20, 1);
    let cases: [(&str, Option<&str>, bool, usize); 4] = [
        ("missing", None, true, 1),
        ("another-version", Some("0.19.4"), true, 1),
        ("there", Some("0.20.1"), true, 0),
        ("install-fails", None, false, 1),
    ];
    for (name, installed, ok, installs) in cases {
        let scratch = Scratch::new(&format!("runner-{name}"));
        let control = scratch.join("cargo");
        let cargo = fake_cargo(&control);
        if !ok {
            fs::write(control.join("install-fails"), "").unwrap();
        }
        let (cargo_home, home) = (scratch.join("cargo-home"), scratch.join("home"));
        fs::create_dir_all(&home).unwrap();
        if let Some(installed) = installed {
            let body = format!("echo \"gungraun-runner {installed}\"\n");
            script(&runner_path(&cargo_home, &version), &body);
        }
        let mut tools = tools(Some(cargo), &cargo_home);
        tools.home.clone_from(&home);
        let beside = scratch.join("beside");
        let got = install(&tools, &version, &scratch.join("target"), &beside);
        assert_eq!(got.is_ok(), ok, "{name}: {got:?}");
        assert_eq!(beside.join(RUNNER).is_file(), ok, "{name}");
        let calls = fs::read_to_string(control.join("calls")).unwrap_or_default();
        let root = cargo_home.join(RUNNER).join("0.20.1");
        let want = format!(
            "install gungraun-runner --version 0.20.1 --locked --force --root {}",
            root.display()
        );
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            vec![want; installs],
            "{name}"
        );
        if installs == 1 {
            let ran_in = fs::read_to_string(control.join("install-pwd")).unwrap();
            assert_eq!(ran_in.trim(), home.display().to_string());
        }
    }
}

/// The real `cargo` builds an example or a bench where it's told, and of a bench and a program of
/// one name the bench is the one run. An example locks to the lockfile when the tree has one.
#[test]
fn an_example_and_a_bench_are_built_by_the_real_cargo() {
    let scratch = Scratch::new("real-example");
    let tree = scratch.join("tree");
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
                    [[bench]]\nname = \"demo\"\nharness = false\n";
    write(
        &tree,
        &[
            ("Cargo.toml", manifest),
            ("src/main.rs", "fn main() { print!(\"program\"); }\n"),
            ("benches/demo.rs", "fn main() { print!(\"bench\"); }\n"),
            ("examples/instr_demo.rs", "fn main() {}\n"),
        ],
    );
    let (tools, target) = (tools(None, &scratch.join("h")), scratch.join("target"));
    let cargo = tools.cargo_in(&tree, Some(&target));
    let example = || cargo.example_build(Some("demo"), "instr_demo", None);
    let exe = example().expect("an example");
    assert!(exe.is_file(), "{}", exe.display());
    assert!(exe.starts_with(&target), "{}", exe.display());
    assert!(!tree.join("target").exists());
    let bench = Bench {
        package: "demo",
        target: "demo",
        profile: "bench",
        features: &[],
    };
    // The build above wrote the lockfile this one locks to.
    let exe = cargo.bench_build(bench).expect("a bench");
    let ran = Command::new(exe).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "bench");
    write(
        &tree,
        &[("Cargo.toml", &manifest.replace("0.1.0", "0.2.0"))],
    );
    let why = example().expect_err("a stale lockfile").to_string();
    assert!(why.contains("--locked"), "{why}");
}
