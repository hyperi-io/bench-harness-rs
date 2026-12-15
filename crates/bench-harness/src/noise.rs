// Project:   bench-harness
// File:      crates/bench-harness/src/noise.rs
// Purpose:   The noise a row records: CPU ticks over the run and the host it ran on
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Reads of `/proc/stat`, the CPU topology and `/proc/cpuinfo`, each split from its parse so the
//! parse is tested on fixed text.

use std::path::Path;

use serde_json::{Value, json};

use crate::row::ROWS_VAR;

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

/// A kernel CPU list such as `3`, `3,11` or `3-4`, as `Cpus_allowed_list` and
/// `thread_siblings_list` write it.
pub fn cpu_list(text: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for item in text.trim().split(',') {
        let (from, to) = item.split_once('-').unwrap_or((item, item));
        let (from, to): (usize, usize) = (from.parse().ok()?, to.parse().ok()?);
        cpus.extend(from..=to);
    }
    Some(cpus).filter(|cpus| !cpus.is_empty())
}

pub fn read_cpu_list(path: &Path) -> Option<Vec<usize>> {
    cpu_list(&std::fs::read_to_string(path).ok()?)
}

/// `cpu`'s SMT sibling, `None` without SMT.
pub fn sibling_of(cpu: usize) -> Option<usize> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    read_cpu_list(Path::new(&path))?
        .into_iter()
        .find(|&other| other != cpu)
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

/// The value of `key` in one `/proc/cpuinfo` entry.
pub fn cpuinfo_field<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    entry.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// The model of `cpu` in a `/proc/cpuinfo` text, read from that CPU's own entry because hybrid and
/// big.LITTLE cores differ: x86's `model name`, else arm64's four ID fields in a fixed order, and
/// "" when the entry or a field is missing.
pub fn cpu_model(cpuinfo: &str, cpu: usize) -> String {
    let wanted = cpu.to_string();
    let Some(entry) = cpuinfo
        .split("\n\n")
        .find(|entry| cpuinfo_field(entry, "processor") == Some(wanted.as_str()))
    else {
        return String::new();
    };
    if let Some(name) = cpuinfo_field(entry, "model name") {
        return name.to_owned();
    }
    let ids = ["implementer", "variant", "part", "revision"]
        .map(|id| cpuinfo_field(entry, &format!("CPU {id}")).map(|v| format!("{id} {v}")));
    ids.into_iter()
        .collect::<Option<Vec<String>>>()
        .map_or_else(String::new, |ids| ids.join(" "))
}

/// The row's `host` field from the host name, `/proc/cpuinfo`, the pinned CPU and the kernel
/// release. A part that can't be read is "", which makes the row inconclusive.
pub fn host_fields(
    hostname: Option<&str>,
    cpuinfo: Option<&str>,
    cpu: Option<usize>,
    kernel: Option<&str>,
) -> Value {
    let model = cpuinfo
        .zip(cpu)
        .map_or_else(String::new, |(text, cpu)| cpu_model(text, cpu));
    json!({"host": {
        "hostname": hostname.map_or("", str::trim),
        "cpu_model": model,
        "kernel": kernel.map_or("", str::trim),
    }})
}

/// This host's `host` field for a run pinned to `cpu`.
pub fn host(cpu: Option<usize>) -> Value {
    let read = |path| std::fs::read_to_string(path).ok();
    let hostname = read("/proc/sys/kernel/hostname");
    let cpuinfo = read("/proc/cpuinfo");
    let kernel = read("/proc/sys/kernel/osrelease");
    host_fields(
        hostname.as_deref(),
        cpuinfo.as_deref(),
        cpu,
        kernel.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::run;
    use crate::teardown::verify;
    use crate::testkit::{built, observed};

    #[test]
    fn a_cpu_list_reads_each_kernel_form() {
        for (text, want) in [
            ("3", Some(vec![3])),
            ("3,11\n", Some(vec![3, 11])),
            ("3-4", Some(vec![3, 4])),
            ("0-1,8-9", Some(vec![0, 1, 8, 9])),
            ("", None),
            ("3-x", None),
        ] {
            assert_eq!(cpu_list(text), want, "{text:?}");
        }
        let unreadable = std::env::temp_dir().join("bench-harness-no-such-cpu-list");
        assert_eq!(read_cpu_list(&unreadable), None);
    }

    #[test]
    fn the_host_field_names_the_pinned_cpu_and_is_empty_where_a_part_is_unreadable() {
        let hybrid =
            "processor\t: 0\nmodel name\t: Core P\n\nprocessor\t: 8\nmodel name\t: Core E\n";
        let arm = "processor\t: 0\nCPU implementer\t: 0x41\nCPU variant\t: 0x3\nCPU part\t: 0xd05\nCPU revision\t: 0\n\n\
                   processor\t: 4\nCPU implementer\t: 0x41\nCPU variant\t: 0x1\nCPU part\t: 0xd0c\nCPU revision\t: 1\n";
        let model = |cpuinfo, cpu| {
            host_fields(Some("bench\n"), cpuinfo, cpu, Some("7.0.0-48-generic\n"))["host"]
                ["cpu_model"]
                .clone()
        };
        let cases = [
            (Some(hybrid), Some(0), "Core P"),
            (Some(hybrid), Some(8), "Core E"),
            (
                Some(arm),
                Some(4),
                "implementer 0x41 variant 0x1 part 0xd0c revision 1",
            ),
            (
                Some(arm),
                Some(0),
                "implementer 0x41 variant 0x3 part 0xd05 revision 0",
            ),
            (Some(hybrid), Some(3), ""),
            (
                Some("processor\t: 0\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n"),
                Some(0),
                "",
            ),
            (None, Some(0), ""),
            (Some(hybrid), None, ""),
        ];
        for (cpuinfo, cpu, want) in cases {
            assert_eq!(model(cpuinfo, cpu), json!(want), "{cpuinfo:?} cpu {cpu:?}");
        }
        assert_eq!(
            host_fields(
                Some("bench\n"),
                Some(hybrid),
                Some(0),
                Some("7.0.0-48-generic\n")
            ),
            json!({"host": {"hostname": "bench", "cpu_model": "Core P", "kernel": "7.0.0-48-generic"}})
        );
        assert_eq!(
            host_fields(None, None, None, None),
            json!({"host": {"hostname": "", "cpu_model": "", "kernel": ""}})
        );
        let row = observed("tens", &[]).expect("a clean arm");
        assert_eq!(row["host"], host(None)["host"], "{row}");
    }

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
