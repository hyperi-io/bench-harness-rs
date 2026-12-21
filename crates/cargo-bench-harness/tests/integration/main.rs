// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/main.rs
// Purpose:   The bundle build against real git repos, stand-in and real cargo, and the binary
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The bundle build against real git repos, stand-in and real cargo, and the built binary.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test fails by panicking, helpers included"
)]

mod ab;
mod bundle;
mod callgrind;
mod cli;
mod common;
mod compare;
mod extract;
mod host;
mod micro;
mod remote;
mod runner;
