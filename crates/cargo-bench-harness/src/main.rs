// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/main.rs
// Purpose:   Entry point of the cargo bench-harness command
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `cargo bench-harness`, also run as `cargo-bench-harness`. `--help` lists the subcommands.

use std::process::ExitCode;

fn main() -> ExitCode {
    cargo_bench_harness::cli::main(std::env::args_os())
}
