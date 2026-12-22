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
//! [`cli`] is the command line. [`bundle`] builds two revisions into a portable bundle and reads one
//! back, through [`git`], [`cargo`] and [`runner`], from the sources a repo's [`block`] names. [`ab`]
//! measures a bundle or a prebuilt pair through [`run`], under [`host`]'s check and [`lock`]'s lock,
//! and merges what each bench prints through [`record`]. [`micro`] counts and compares an example's
//! arms. [`work`] makes the directories a run removes again, [`group`] runs a child in a process
//! group a signal kills whole, and [`error`] is why any of them stopped.

pub mod ab;
pub mod block;
pub mod bundle;
pub mod cargo;
pub mod cli;
pub mod error;
pub mod git;
pub mod group;
pub mod host;
pub mod lock;
pub mod micro;
pub mod record;
pub mod run;
pub mod runner;
pub mod work;
