// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/count.rs
// Purpose:   micro count: raw counts of one arm at each N asked, in one host session
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro count`: raw counts of one arm at each N asked, in one host session, so a caller's sample
//! sequence (grippo's `success_table.py` reads 0, a probe, a warm N and N) shares one lock and one
//! pick.

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::perf_stat::Counter;
use super::session;
use crate::ab::AbError;
use crate::group::Interrupt;
use crate::host::CpuChoice;

/// The name a Callgrind count goes by.
pub const CALLGRIND_EVENT: &str = "Ir";

/// What `micro count` counts.
#[derive(Clone, Debug)]
pub struct Ask<'a> {
    /// The example.
    pub exe: &'a Path,
    /// Its arm.
    pub arm: &'a str,
    /// The iterations, each counted in turn.
    pub iterations: &'a [u64],
    /// perf's events, empty for Callgrind's count.
    pub events: Vec<String>,
    /// glibc's malloc cache count.
    pub tcache: u32,
    /// The CPUs.
    pub cpus: CpuChoice,
    /// How long to wait for the host lock.
    pub lock_wait: Duration,
}

/// One count: the iterations and each event's count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Counted {
    /// The iterations.
    pub n: u64,
    /// Each event's count, in the order asked.
    pub counts: Vec<(String, u64)>,
}

impl Counted {
    /// The count as JSON.
    #[must_use]
    pub fn json(&self) -> Value {
        let counts: Map<String, Value> = self
            .counts
            .iter()
            .map(|(event, count)| (event.clone(), Value::from(*count)))
            .collect();
        json!({ "n": self.n, "counts": counts })
    }
}

/// Counts `ask.arm` at each of `ask.iterations` under one host session. Returns the counts and the
/// session's record.
///
/// # Errors
///
/// The lock is held, the host check fails, a count fails, or a signal arrives.
pub fn run(
    ask: &Ask<'_>,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<(Vec<Counted>, Value), AbError> {
    let session = session(ask.cpus.clone(), false, ask.lock_wait, interrupt, progress)?;
    let counter = Counter {
        tcache: ask.tcache,
        interrupt,
    };
    let mut readings = Vec::with_capacity(ask.iterations.len());
    for &n in ask.iterations {
        let counts = if ask.events.is_empty() {
            vec![(
                CALLGRIND_EVENT.to_owned(),
                counter.callgrind(ask.exe, ask.arm, n)?,
            )]
        } else {
            counter.perf(ask.exe, ask.arm, n, &ask.events)?
        };
        readings.push(Counted { n, counts });
    }
    Ok((readings, session.close()))
}
