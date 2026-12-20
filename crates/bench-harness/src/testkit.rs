// Project:   bench-harness
// File:      crates/bench-harness/src/testkit.rs
// Purpose:   The arms and helpers the unit tests share
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Run the tests under nextest. The warm tests compare the process's thread set, which libtest's
//! parallel threads change, and the pin tests share one `RUN`.

use std::cell::Cell;
use std::collections::BTreeMap;

use serde_json::Value;
use xxhash_rust::xxh3::xxh3_64_with_seed;

use crate::arm::Arm;
use crate::case::{Case, build_case, run, select, warm_up};
use crate::teardown::verify;
use crate::threads::{Task, Tasks};

/// `GLIBC_TUNABLES` as `config()` sets it under glibc with the default tcache.
pub const TUNABLES: &str = "glibc.malloc.tcache_count=4096";

/// The run's environment as `config()` sets it: glibc with its tunable, and a 1 MB slice cap.
pub const ENV: [&str; 6] = ["glibc", "bench", TUNABLES, "4096", "1000000", "meminfo"];

/// The digest a [`Sink`] holds after one record of `bytes`: its length as a little-endian u64,
/// then the bytes, each chained from the last.
pub fn folded(bytes: &[u8]) -> u64 {
    let digest = xxh3_64_with_seed(&(bytes.len() as u64).to_le_bytes(), 0);
    xxh3_64_with_seed(bytes, digest)
}

/// The digest of a record `ab` then a stream chunk `cde`, what `emits` puts through its sink.
pub fn emitted() -> u64 {
    xxh3_64_with_seed(b"cde", folded(b"ab"))
}

pub fn arms() -> Vec<Arm> {
    let emits = Arm::sunk("emits", 3, || {
        select(b"emits");
        Box::new(|_, sink| {
            sink.record(b"ab");
            sink.stream(b"cde");
        })
    })
    .expect(emitted())
    .view("bytes-v1")
    .sink_arm("emits-sink");
    let replay = Arm::replay("emits-sink", &emits);
    vec![
        Arm::new("tens", 4, || {
            select(b"tens");
            Box::new(|_| 15)
        })
        .expect(15),
        Arm::new("wrong", 4, || {
            select(b"wrong");
            Box::new(|_| 1)
        })
        .expect(5),
        Arm::batch("pairs", 3, 2, || {
            select(b"pairs");
            Box::new(|_| (1, 2))
        })
        .expect(1)
        .path("tier-2")
        .control(),
        Arm::new("short", 3, || {
            select(b"short");
            Box::new(|_| 1)
        })
        .expect(1)
        .prepare()
        .optional(),
        Arm::new("pooled", 1, || {
            select(b"pooled");
            Box::new(|_| 1)
        })
        .expect(1)
        .threads(["w-b", "w-a"]),
        Arm::new("blind", 1, || Box::new(|_| 1)).expect(1),
        Arm::new("bare", 1, || {
            select(b"bare");
            Box::new(|_| 1)
        }),
        Arm::new("drifting", 4, || {
            select(b"drifting");
            Box::new(|i| i as u64)
        })
        .expect(1),
        Arm::new("wide", 3, || {
            select(b"wide");
            Box::new(|_| u64::MAX)
        })
        .expect(u64::MAX),
        Arm::new("fixed", 1, || {
            select(b"fixed");
            Box::new(|_| 1)
        })
        .expect(1)
        .cold()
        .interference_sensitive(false),
        Arm::sunk("returned", 3, || {
            select(b"returned");
            Box::new(|_, sink| sink.record(b"ab"))
        })
        .expect(folded(b"ab")),
        Arm::sunk("changing", 3, || {
            select(b"changing");
            Box::new(|i, sink| sink.record(if i == 1 { b"xy" } else { b"ab" }))
        })
        .expect(folded(b"ab")),
        Arm::sunk("silent", 2, || {
            select(b"silent");
            Box::new(|_, _| {})
        })
        .expect(folded(b"ab")),
        Arm::new("listed", 3, || {
            select(b"listed");
            Box::new(|_| 5)
        })
        .digest_pending(),
        emits,
        replay,
    ]
}

pub fn task(name: &str, start: u64) -> Task {
    Task {
        name: name.to_owned(),
        start,
    }
}

/// The thread set of a process with nothing but its main thread.
pub fn main_only() -> Tasks {
    BTreeMap::from([(std::process::id(), task("main", 1))])
}

/// A case whose setup saw the main thread and `pool`, since the test harness starts and ends threads.
pub fn built(name: &str, pool: &[&str]) -> Case {
    let mut case = build_case("W1", &arms(), name, ENV);
    case.tasks = BTreeMap::from([(std::process::id(), task("main", 1))]);
    for (tid, name) in (1..).zip(pool) {
        case.tasks.insert(tid, task(name, u64::from(tid)));
    }
    case
}

pub fn observed(name: &str, pool: &[&str]) -> Result<Value, String> {
    let done = run(built(name, pool));
    let row = verify(&done, &done.case.tasks, None)?;
    Ok(serde_json::from_str(row.strip_prefix("BENCH_ROW ").expect("the prefix")).expect("JSON"))
}

/// `warm_up` over a thread set a test controls, since the test harness starts and ends threads.
pub fn warmed(case: &mut Case, then: &[Tasks]) -> Result<(), String> {
    let calls = Cell::new(0);
    let now = || {
        calls.set(calls.get() + 1);
        then[(calls.get() - 1).min(then.len() - 1)].clone()
    };
    warm_up(case, false, &now, 0)
}
