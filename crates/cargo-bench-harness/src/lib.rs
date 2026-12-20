// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/lib.rs
// Purpose:   The cargo bench-harness command's modules
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The `cargo bench-harness` command: build two revisions, measure their benches in ABBA blocks on
//! one pinned host, and judge every arm with [`bench_harness::verdict`].
//!
//! [`cli`] is the command line. [`parse`] reads the `BENCH_ROW` records a bench prints and the
//! `bench:` block, and [`run_record`] merges one side's records per arm. [`bundle`] builds two
//! revisions into a portable bundle and reads one back, through [`git`], [`cargo`] and [`runner`].

pub mod bundle;
pub mod cargo;
pub mod cli;
pub mod git;
pub mod parse;
pub mod run_record;
pub mod runner;
