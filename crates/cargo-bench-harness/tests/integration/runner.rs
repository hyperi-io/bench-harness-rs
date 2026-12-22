// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/runner.rs
// Purpose:   The runner install, keyed by version, and cargo's own output read
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The runner install, locked and keyed by version, and the real `cargo`'s own output read.

use std::fs;

use cargo_bench_harness::cargo::Version;
use cargo_bench_harness::group::Interrupt;
use cargo_bench_harness::runner::{Install, RUNNER, runner_path};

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
        let install = Install {
            cargo: &cargo,
            cargo_home: &cargo_home,
            home: &home,
            interrupt: &Interrupt::default(),
        };
        let beside = scratch.join("beside");
        let got = install.runner(&version, &beside);
        assert_eq!(got.is_ok(), ok, "{name}: {got:?}");
        assert_eq!(beside.join(RUNNER).is_file(), ok, "{name}");
        let calls = fs::read_to_string(control.join("calls")).unwrap_or_default();
        let root = cargo_home.join(RUNNER).join("0.20.1");
        let want = format!(
            "install gungraun-runner --version 0.20.1 --locked --root {}",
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

/// The real `cargo` names an example's package and the executable it built.
#[test]
fn an_example_is_found_and_built_by_the_real_cargo() {
    let scratch = Scratch::new("real-example");
    let tree = scratch.join("tree");
    write(
        &tree,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", ""),
            ("examples/instr_demo.rs", "fn main() {}\n"),
        ],
    );
    let tools = tools(None, &scratch.join("h"));
    let cargo = tools.cargo_in(&tree);
    assert_eq!(cargo.example_package("instr_demo"), Ok("demo".to_owned()));
    let why = cargo.example_package("demo").expect_err("a library");
    assert_eq!(why.to_string(), "no package has example demo");
    let exe = cargo
        .example_build(Some("demo"), "instr_demo", None)
        .expect("an example");
    assert!(exe.is_file(), "{}", exe.display());
}
