// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/runner.rs
// Purpose:   The runner install follows what cargo metadata resolves, keyed by version
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The runner install follows what `cargo metadata` resolves, keyed by version.

use std::fs;

use cargo_bench_harness::group::Interrupt;
use cargo_bench_harness::runner::{Install, RUNNER, runner_path};

use crate::common::{Scratch, fake_cargo, metadata, script};

/// What a stand-in cargo answers, and what the install should do with it.
struct Case {
    name: &'static str,
    metadata: Option<String>,
    installed: Option<&'static str>,
    install_ok: bool,
    ok: bool,
    installs: usize,
}

#[test]
fn the_runner_installs_only_the_one_version_the_tree_resolves() {
    let case = |name, metadata, installed, install_ok, ok, installs| Case {
        name,
        metadata,
        installed,
        install_ok,
        ok,
        installs,
    };
    let one = || Some(metadata(&["0.20.1"], &[]));
    let cases = [
        case(
            "no-gungraun",
            Some(metadata(&[], &[])),
            None,
            true,
            false,
            0,
        ),
        case(
            "feature-off",
            Some(metadata(&[], &["0.20.1"])),
            None,
            true,
            false,
            0,
        ),
        case("missing-installs", one(), None, true, true, 1),
        case(
            "wrong-version-reinstalls",
            one(),
            Some("0.19.4"),
            true,
            true,
            1,
        ),
        case("match-skips-install", one(), Some("0.20.1"), true, true, 0),
        case("install-fails", one(), None, false, false, 1),
        case(
            "two-versions",
            Some(metadata(&["0.19.4", "0.20.1"], &[])),
            None,
            true,
            false,
            0,
        ),
        case("metadata-fails", None, None, true, false, 0),
    ];
    for case in cases {
        let scratch = Scratch::new(&format!("runner-{}", case.name));
        let control = scratch.join("cargo");
        let cargo = fake_cargo(&control);
        if let Some(text) = &case.metadata {
            fs::write(control.join("metadata.json"), text).unwrap();
        }
        if !case.install_ok {
            fs::write(control.join("install-fails"), "").unwrap();
        }
        let cargo_home = scratch.join("cargo-home");
        if let Some(version) = case.installed {
            let body = format!("echo \"gungraun-runner {version}\"\n");
            script(&runner_path(&cargo_home, "0.20.1"), &body);
        }
        let here = scratch.join(".");
        let install = Install {
            cargo: &cargo,
            cargo_home: &cargo_home,
            home: &here,
            interrupt: &Interrupt::default(),
        };
        let got = install.runner(&here, &[], None);
        assert_eq!(got.is_ok(), case.ok, "{}: {got:?}", case.name);
        if case.ok {
            assert_eq!(
                got.unwrap(),
                runner_path(&cargo_home, "0.20.1"),
                "{}",
                case.name
            );
        }
        let calls = fs::read_to_string(control.join("calls")).unwrap_or_default();
        let installs = calls
            .lines()
            .filter(|line| line.starts_with("install "))
            .count();
        assert_eq!(installs, case.installs, "{}: {calls}", case.name);
    }
}

/// The install is locked, keyed by version under `$CARGO_HOME`, runs from the home directory, sees
/// the bench features in `cargo metadata`, and copies the runner beside a bench on request.
#[test]
fn the_install_is_locked_keyed_by_version_and_copied() {
    let scratch = Scratch::new("runner-argv");
    let control = scratch.join("cargo");
    let cargo = fake_cargo(&control);
    fs::write(control.join("metadata.json"), metadata(&["0.20.1"], &[])).unwrap();
    let cargo_home = scratch.join("cargo-home");
    let home = scratch.join("home");
    fs::create_dir_all(&home).unwrap();
    let install = Install {
        cargo: &cargo,
        cargo_home: &cargo_home,
        home: &home,
        interrupt: &Interrupt::default(),
    };
    let features = ["--features".to_owned(), "bench".to_owned()];
    let beside = scratch.join("beside");
    install
        .runner(&scratch.join("."), &features, Some(&beside))
        .unwrap();
    let calls = fs::read_to_string(control.join("calls")).unwrap();
    let root = cargo_home.join(RUNNER).join("0.20.1");
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "metadata --format-version 1 --features bench".to_owned(),
            format!(
                "install gungraun-runner --version 0.20.1 --locked --root {}",
                root.display()
            ),
        ]
    );
    assert!(beside.join(RUNNER).is_file());
    let ran_in = fs::read_to_string(control.join("install-pwd")).unwrap();
    assert_eq!(ran_in.trim(), home.display().to_string());
}
