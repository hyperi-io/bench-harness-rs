// Project:   bench-harness
// File:      crates/bench-harness/src/noise.rs
// Purpose:   The noise a row records: CPU ticks over the run and the host it ran on
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Reads of `/proc/stat`, each split from its parse so the parse is tested on fixed text. The
//! topology and host fields they pair with are in [`crate::topology`].

use serde_json::{Value, json};

use crate::row::ROWS_VAR;
use crate::topology::sibling_of;

/// The CPU a pinned run counts on, its SMT sibling, and their `/proc/stat` ticks at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticks {
    pub(crate) cpu: usize,
    pub(crate) sibling: Option<usize>,
    /// The CPU's busy and idle ticks, guest time left out because user time holds it.
    pub(crate) total: u64,
    /// The sibling's ticks outside idle and iowait, 0 without a sibling.
    pub(crate) sibling_busy: u64,
}

/// `cpu`'s total and busy ticks in a `/proc/stat` text: user, nice, system, idle, iowait, irq,
/// softirq and steal, busy being all but idle and iowait.
pub fn stat_ticks(stat: &str, cpu: usize) -> Option<(u64, u64)> {
    let name = format!("cpu{cpu}");
    let line = stat
        .lines()
        .find(|line| line.split_whitespace().next() == Some(name.as_str()))?;
    let ticks: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let [user, nice, system, idle, iowait, irq, softirq, steal] = ticks[..] else {
        return None;
    };
    let busy = user + nice + system + irq + softirq + steal;
    Some((busy + idle + iowait, busy))
}

/// The ticks of `cpu` and `sibling` now, `None` when `/proc/stat` can't be read.
pub fn sample(cpu: usize, sibling: Option<usize>) -> Option<Ticks> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let (total, _) = stat_ticks(&stat, cpu)?;
    let sibling_busy = match sibling {
        Some(other) => stat_ticks(&stat, other)?.1,
        None => 0,
    };
    Some(Ticks {
        cpu,
        sibling,
        total,
        sibling_busy,
    })
}

/// The ticks of each masked CPU at the end of setup. A run that records rows must read `/proc/stat`,
/// and any other run goes ahead with no noise fields.
pub fn noise_start(cpus: &[usize], records_rows: bool) -> Vec<Ticks> {
    let start: Option<Vec<Ticks>> = cpus
        .iter()
        .map(|&cpu| sample(cpu, sibling_of(cpu)))
        .collect();
    start.unwrap_or_else(|| {
        assert!(
            !records_rows,
            "{ROWS_VAR} is set, so the run must read /proc/stat"
        );
        Vec::new()
    })
}

/// The ticks of the CPUs `start` sampled, now.
pub fn noise_end(start: &[Ticks]) -> Option<Vec<Ticks>> {
    start.iter().map(|s| sample(s.cpu, s.sibling)).collect()
}

/// The row's `cpus` field from the setup and teardown samples, one entry for each masked CPU, and
/// no field where a sample is missing, which only a run that records no rows has.
pub fn noise_fields(start: &[Ticks], end: &[Ticks]) -> Value {
    if start.is_empty() || start.len() != end.len() {
        return json!({});
    }
    let cpus: Vec<Value> = start
        .iter()
        .zip(end)
        .map(|(s, e)| {
            json!({
                "cpu": s.cpu,
                "sibling_cpu": s.sibling,
                "interval_ticks": e.total.saturating_sub(s.total),
                "sibling_busy_ticks": s.sibling.map(|_| e.sibling_busy.saturating_sub(s.sibling_busy)),
            })
        })
        .collect();
    json!({ "cpus": cpus })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::run;
    use crate::teardown::verify;
    use crate::testkit::{built, observed};

    #[test]
    fn the_noise_fields_are_the_tick_deltas_and_absent_without_a_sample() {
        let stat = "cpu  9 9 9 9 9 9 9 9 0 0\ncpu3 100 5 50 1000 20 3 2 1 7 0\ncpu11 10 0 5 400 4 1 0 0 0 0\n";
        assert_eq!(stat_ticks(stat, 3), Some((1181, 161)));
        assert_eq!(stat_ticks(stat, 11), Some((420, 16)));
        assert_eq!(stat_ticks(stat, 4), None);
        assert_eq!(stat_ticks("cpu3 1 2\n", 3), None);
        let at = |total, sibling_busy, sibling| Ticks {
            cpu: 3,
            sibling,
            total,
            sibling_busy,
        };
        let fields = noise_fields(&[at(1000, 50, Some(11))], &[at(1400, 80, Some(11))]);
        assert_eq!(
            fields,
            json!({"cpus": [{"cpu": 3, "sibling_cpu": 11, "interval_ticks": 400, "sibling_busy_ticks": 30}]})
        );
        let alone = noise_fields(&[at(1000, 0, None)], &[at(1200, 0, None)]);
        assert_eq!(
            alone,
            json!({"cpus": [{"cpu": 3, "sibling_cpu": null, "interval_ticks": 200, "sibling_busy_ticks": null}]})
        );
        let other = |total| Ticks {
            cpu: 5,
            sibling: Some(13),
            total,
            sibling_busy: 0,
        };
        let two = noise_fields(
            &[at(1000, 0, None), other(10)],
            &[at(1200, 0, None), other(70)],
        );
        assert_eq!(
            two,
            json!({"cpus": [
                {"cpu": 3, "sibling_cpu": null, "interval_ticks": 200, "sibling_busy_ticks": null},
                {"cpu": 5, "sibling_cpu": 13, "interval_ticks": 60, "sibling_busy_ticks": 0},
            ]})
        );
        assert_eq!(noise_fields(&[], &[]), json!({}));
        assert_eq!(noise_fields(&[at(1000, 0, None)], &[]), json!({}));
        assert_eq!(
            noise_fields(&[at(1000, 0, None), other(1)], &[at(1200, 0, None)]),
            json!({})
        );
        let row = observed("tens", &[]).expect("a clean arm");
        assert!(row.get("cpus").is_none(), "{row}");
        let mut case = built("tens", &[]);
        case.noise = vec![at(1000, 0, None)];
        let done = run(case);
        let why = verify(&done, &done.case.tasks, None).expect_err("no teardown sample");
        assert!(why.contains("/proc/stat"), "{why}");
    }
}
