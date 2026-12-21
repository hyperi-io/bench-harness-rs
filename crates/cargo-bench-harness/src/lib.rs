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
//! [`host`] checks the host under [`lock`]'s host lock, and [`group`] runs a child in a process
//! group a timeout or a signal kills whole. [`ab`] measures a bundle or a prebuilt pair through
//! [`run`] and judges every arm with the verdict module. [`callgrind`] shows where an arm's cost
//! sits, by function and by source line. [`micro`] counts and compares an example's arms, and
//! builds a bench through PGO. [`remote`] runs any of them on a host from the hosts file.

pub mod ab;
pub mod bundle;
pub mod callgrind;
pub mod cargo;
pub mod cli;
pub mod git;
pub mod group;
pub mod host;
pub mod lock;
pub mod micro;
pub mod parse;
pub mod remote;
pub mod run;
pub mod run_record;
pub mod runner;
