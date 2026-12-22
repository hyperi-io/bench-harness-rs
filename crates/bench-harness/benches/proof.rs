// Project:   bench-harness
// File:      crates/bench-harness/benches/proof.rs
// Purpose:   The harness's own bench: teardown and setup outside the count, a declared thread set, the inventory
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `cargo bench -p bench-harness --bench proof -- --default-tool=perf --nocapture`.
//! `plain::sum` and `busy::sum` are one arm under two workloads, and `busy`'s teardown also burns a
//! known number of instructions, so equal counts show teardown is outside the count. `plain::threads`
//! starts two named threads in setup, the set `strace -f -e trace=clone,clone3` must show.
//! `setup_only::bare` and `setup_only::burnt` run one empty iteration in perf's direct mode, and
//! `burnt`'s setup burns `BURN` instructions. Two counts more than 256 apart mean setup leaked into
//! the interval, and a reader such as `hyperi-ci bench` leaves that run unconfirmed.

#![allow(missing_docs, reason = "the bench macros generate the items")]
#![allow(
    clippy::expect_used,
    reason = "a proof thread that fails to start is a bench bug"
)]
#![allow(
    clippy::significant_drop_tightening,
    reason = "Gungraun's library_benchmark macro holds a lock to its end"
)]

use std::hint::black_box;
use std::sync::mpsc;
use std::thread;

use bench_harness::gungraun;
use bench_harness::{
    Allocator, Arm, Case, Done, case, config, run, select, teardown, worker_started,
};
use gungraun::{
    LibraryBenchmarkConfig, Perf, PerfRunMode, library_benchmark, library_benchmark_group, main,
};

const N: usize = 100_000;
const BURN: u64 = 1_000_000;

/// Two threads that wait on their channel, named and started before setup returns.
fn parked_threads() -> Vec<mpsc::Sender<()>> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let senders: Vec<_> = ["proof-a", "proof-b"]
        .map(|name| {
            let (tx, rx) = mpsc::channel::<()>();
            let ready = ready_tx.clone();
            let started = thread::Builder::new().name(name.into()).spawn(move || {
                worker_started();
                ready.send(()).ok();
                rx.recv().ok();
            });
            started.expect("a proof thread");
            tx
        })
        .into();
    ready_rx.iter().take(2).for_each(drop);
    senders
}

/// Every iteration makes 3, the digest of one iteration, so N of them sum to 3 * N.
const DIGEST: u64 = 3;

fn sum_arm() -> Arm {
    Arm::new("sum", N, || {
        select(b"proof");
        Box::new(|_| DIGEST)
    })
    .expect(DIGEST)
    .control()
    .interference_sensitive(false)
}

fn arms() -> Vec<Arm> {
    vec![
        sum_arm(),
        Arm::new("threads", N, || {
            select(b"proof");
            let held = parked_threads();
            Box::new(move |_| {
                let _parked = &held;
                DIGEST
            })
        })
        .threads(["proof-a", "proof-b"])
        .expect(DIGEST),
    ]
}

/// One iteration of an empty body. `burnt` spends `BURN` instructions in setup and the control `bare` none.
fn setup_only_arms() -> Vec<Arm> {
    ["bare", "burnt"]
        .map(|name| {
            let arm = Arm::new(name, 1, move || {
                select(b"proof");
                if name == "burnt" {
                    let burnt = (0..BURN).fold(0_u64, |acc, x| black_box(acc ^ x));
                    println!("SETUP BURN {BURN} {burnt}");
                }
                Box::new(|_| DIGEST)
            })
            .expect(DIGEST)
            .interference_sensitive(false);
            if name == "bare" { arm.control() } else { arm }
        })
        .into()
}

fn prepare(name: &str) -> Case {
    case("P1", &arms(), name)
}

fn prepare_setup_only(name: &str) -> Case {
    case("P3", &setup_only_arms(), name)
}

fn prepare_busy(name: &str) -> Case {
    case("P2", &[sum_arm()], name)
}

fn busy_teardown(done: Done) {
    teardown(done);
    let burnt = (0..BURN).fold(0_u64, |acc, x| black_box(acc ^ x));
    println!("BURN {BURN} {burnt}");
}

#[library_benchmark(setup = prepare, teardown = teardown)]
#[bench::sum("sum")]
#[bench::threads("threads")]
fn plain(case: Case) -> Done {
    black_box(run(case))
}

#[library_benchmark(setup = prepare_busy, teardown = busy_teardown)]
#[bench::sum("sum")]
fn busy(case: Case) -> Done {
    black_box(run(case))
}

#[library_benchmark(
    config = LibraryBenchmarkConfig::default()
        .tool(Perf::default().run_mode(PerfRunMode::Direct)),
    setup = prepare_setup_only,
    teardown = teardown
)]
#[bench::bare("bare")]
#[bench::burnt("burnt")]
fn setup_only(case: Case) -> Done {
    black_box(run(case))
}

library_benchmark_group!(name = proof, benchmarks = [plain, busy, setup_only]);
main!(
    config = config(
        Allocator::glibc(),
        "proof::proof",
        &[
            ("P1", "plain", arms()),
            ("P2", "busy", vec![sum_arm()]),
            ("P3", "setup_only", setup_only_arms())
        ],
        // The proof reads no fixture, so the crate's own directory stands in for a corpus.
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
    ),
    library_benchmark_groups = proof
);
