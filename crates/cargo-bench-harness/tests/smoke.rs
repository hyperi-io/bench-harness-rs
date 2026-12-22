// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/smoke.rs
// Purpose:   The built command starts, as cargo starts it and by its own name
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The built command starts, as cargo starts it and by its own name.

use std::process::Command;

#[test]
fn the_command_starts_either_way_cargo_runs_it() {
    for args in [&["--version"][..], &["bench-harness", "--version"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"))
            .args(args)
            .output()
            .expect("start the command");
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{args:?}: {}", out.status);
        assert!(printed.contains(env!("CARGO_PKG_VERSION")), "{printed}");
    }
}
