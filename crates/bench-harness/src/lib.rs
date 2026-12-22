// Project:   bench-harness
// File:      crates/bench-harness/src/lib.rs
// Purpose:   What every instruction bench shares: arms, the counted loop and the teardown checks
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A case's setup reads its fixture and builds its plans outside the counted
//! region, and returns an iteration the bench calls N times. Gungraun counts
//! only the bench call, and [`run`] hands the case back inside [`Done`], so
//! neither building nor freeing the setup reaches the count. Setup ends with one untimed warm
//! iteration, read by an instruction counter on every thread, and the arm's reset. [`teardown()`](crate::teardown()) runs
//! after counting stops: it checks the completion count, the run sum against the committed
//! one-iteration digest times N, the thread identities and the CPU slots, then appends one
//! `BENCH_ROW ` JSON line to `BENCH_ROWS_FILE` when the run sets one. Stdout carries no row. The row
//! has the `/proc/stat` ticks of each pinned CPU and its SMT sibling between setup and teardown,
//! the counted run's noise, and the host it ran on.
//!
//! Measured runs are Linux only. Elsewhere a run goes ahead unpinned and records no row.
//!
//! # Row format
//!
//! A row is one line: `BENCH_ROW ` and a JSON object. [`config()`](crate::config()) writes an `inventory` row for each
//! arm into `<target>-inventory.jsonl` before any arm runs, and [`teardown()`](crate::teardown()) appends an `observed`
//! row to `BENCH_ROWS_FILE`. This is row format 1. A later version only adds fields, and a field
//! removed or given a new meaning ships in a new major version of the crate. `hyperi-ci bench` is one
//! reader of it.
//!
//! Both kinds carry:
//!
//! - `record`: `inventory` or `observed`.
//! - `id`: `<workload>/<arm>`, the arm's name with `-` as `_` ([`row_id`]).
//! - `kind`: `w`. `tool`: `gungraun`. `build_class`: `BENCH_BUILD_CLASS`, else `bench`.
//! - `n`, `b`, `unit` (`record`, `batch` or `prepare`), `path_label`, `arm` and `workload`.
//! - `diagnosis_n`: `true`, only on a run whose `BENCH_N` replaced the declared `n`.
//!
//! An `inventory` row adds `required`, `control`, `threads` (the declared names), `bench_key`
//! (`<module>::<function>::<id>`, the key of the arm's Gungraun result), `resettable`, `cold`,
//! `interference_sensitive` and `view_id`.
//!
//! An `observed` row adds `fingerprint` (the selected records), `count` (completions), `digest` (the
//! run sum), `expect` (one iteration's committed digest, `null` on a pending arm), `digest_checked`,
//! `allocator`, `threads` (the threads found at teardown), `state_digest`, `end_state_digest`,
//! `warm_count` (the warm iteration's instructions, `null` where none was read), `cold`, `slice_cap`,
//! `slice_cap_source` (`grant`, `cgroup` or `meminfo`) and `view_id`. A pinned run adds `cpus`, one
//! `{cpu, sibling_cpu, interval_ticks, sibling_busy_ticks}` for each masked CPU, and every observed row adds
//! `host`, `{hostname, cpu_model, kernel}`.

#![allow(
    clippy::panic,
    clippy::expect_used,
    reason = "a failed bench check must stop the run"
)]

mod arm;
mod case;
mod config;
mod fixtures;
mod inventory;
mod noise;
mod pin;
mod row;
mod sink;
mod sys;
mod teardown;
mod threads;
mod topology;

#[cfg(test)]
mod testkit;

/// What the `cargo bench-harness` command shares with this crate. No version of the crate covers it:
/// anything here can change or go in a patch release.
#[doc(hidden)]
pub mod internal {
    pub use crate::config::CLASS_VAR;
    pub use crate::row::{ROW_PREFIX, ROWS_VAR};
    pub use crate::topology::{
        CoreTypes, check_mask, core_types, cpu_list, host, narrow, siblings_of,
    };
}

pub use gungraun;

pub use arm::{Arm, BatchIteration, Iteration, SunkIteration, Unit, Workload};
pub use case::{
    Case, Done, case, declare_reset, declare_slices, declare_state, digest_of, run, select,
    select_all, warm_throwaway,
};
pub use config::{Allocator, DEFAULT_TCACHE, MEM_VAR, config};
pub use fixtures::{CORPUS_VAR, corpus_root, fixture};
pub use pin::{Slot, loop_thread, worker_started};
pub use row::row_id;
pub use sink::Sink;
pub use teardown::teardown;
