// Project:   bench-harness
// File:      crates/bench-harness/src/topology.rs
// Purpose:   The host's CPU topology from /sys: CPU lists, SMT siblings and core types
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The CPU topology a pinned run reads from `/sys`, and the host a row names.
//!
//! Each parse is split from its read, so it is tested on fixed text. A run measures on one logical
//! CPU of each physical core, and on a hybrid host only on the CPUs of `/sys/devices/cpu_core/cpus`.

#![deny(clippy::panic, clippy::expect_used)]

use std::path::Path;

use serde_json::{Value, json};

/// What `/sys` says about core types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreTypes {
    /// One core type, so every CPU qualifies.
    Uniform,
    /// A hybrid host, where only the CPUs of `/sys/devices/cpu_core/cpus` qualify.
    Hybrid(Vec<usize>),
    /// `/sys/devices/cpu_atom` without a `cpu_core` list, so the cores can't be told apart.
    Unknown,
}

/// The most CPUs a Linux kernel is built for.
const MOST_CPUS: usize = 8192;

/// A kernel CPU list such as `3`, `3,11` or `3-4`, as `Cpus_allowed_list` and
/// `thread_siblings_list` write it. `None` for an empty or malformed list, or a CPU no kernel has.
#[must_use]
pub fn cpu_list(text: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for item in text.trim().split(',') {
        let (from, to) = item.split_once('-').unwrap_or((item, item));
        let (from, to): (usize, usize) = (from.parse().ok()?, to.parse().ok()?);
        if from > to || to >= MOST_CPUS {
            return None;
        }
        cpus.extend(from..=to);
    }
    Some(cpus)
}

/// The CPU list in the file at `path`, `None` when it can't be read or parsed.
#[must_use]
pub fn read_cpu_list(path: &Path) -> Option<Vec<usize>> {
    cpu_list(&std::fs::read_to_string(path).ok()?)
}

/// A CPU's `thread_siblings_list`, itself included, empty where it can't be read.
#[must_use]
pub fn siblings_of(cpu: usize) -> Vec<usize> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    read_cpu_list(Path::new(&path)).unwrap_or_default()
}

/// `cpu`'s SMT sibling, `None` without SMT.
#[must_use]
pub fn sibling_of(cpu: usize) -> Option<usize> {
    siblings_of(cpu).into_iter().find(|&other| other != cpu)
}

/// The host's core types from the text of `/sys/devices/cpu_core/cpus` and whether
/// `/sys/devices/cpu_atom` exists.
#[must_use]
pub fn core_types(cpu_core: Option<&str>, has_cpu_atom: bool) -> CoreTypes {
    match cpu_core {
        Some(text) => cpu_list(text).map_or(CoreTypes::Unknown, CoreTypes::Hybrid),
        None if has_cpu_atom => CoreTypes::Unknown,
        None => CoreTypes::Uniform,
    }
}

/// Why `mask` can't carry a measured run.
///
/// It names two CPUs of one physical core, or on a hybrid host a CPU outside `cpu_core`, or the
/// host's core types are unknown. `siblings` is a CPU's `thread_siblings_list`, itself included.
///
/// # Errors
///
/// The first reason the mask fails, in the words a run prints.
pub fn check_mask(
    mask: &[usize],
    types: &CoreTypes,
    siblings: impl Fn(usize) -> Vec<usize>,
) -> Result<(), String> {
    if mask.is_empty() {
        return Err("the affinity mask is empty".to_owned());
    }
    match types {
        CoreTypes::Unknown => {
            return Err(
                "/sys/devices/cpu_atom exists without /sys/devices/cpu_core/cpus, so the cores can't be told apart"
                    .to_owned(),
            );
        }
        CoreTypes::Hybrid(core) => {
            if let Some(cpu) = mask.iter().find(|cpu| !core.contains(cpu)) {
                return Err(format!("cpu {cpu} is outside /sys/devices/cpu_core/cpus"));
            }
        }
        CoreTypes::Uniform => {}
    }
    for &cpu in mask {
        let twin = siblings(cpu)
            .into_iter()
            .find(|&other| other != cpu && mask.contains(&other));
        if let Some(other) = twin {
            return Err(format!("cpus {cpu} and {other} share a physical core"));
        }
    }
    Ok(())
}

/// `mask` cut to its lowest CPU on each physical core, and on a hybrid host to `cpu_core` CPUs. A
/// runner such as Gungraun's hands over every P-core thread under `taskset`, siblings included.
#[must_use]
pub fn narrow(
    mask: &[usize],
    types: &CoreTypes,
    siblings: impl Fn(usize) -> Vec<usize>,
) -> Vec<usize> {
    let mut kept: Vec<usize> = Vec::new();
    for &cpu in mask {
        let wrong_type = matches!(types, CoreTypes::Hybrid(core) if !core.contains(&cpu));
        if !wrong_type && !siblings(cpu).iter().any(|other| kept.contains(other)) {
            kept.push(cpu);
        }
    }
    kept
}

/// The value of `key` in one `/proc/cpuinfo` entry.
#[must_use]
pub fn cpuinfo_field<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    entry.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// The model of `cpu` in a `/proc/cpuinfo` text.
///
/// It's read from that CPU's own entry because hybrid and big.LITTLE cores differ: x86's
/// `model name`, else arm64's four ID fields in a fixed order, and "" when the entry or a field is
/// missing.
#[must_use]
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
#[must_use]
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
#[must_use]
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
    use crate::testkit::observed;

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

    /// A host whose CPUs 0 and 1 share a core, and 2 and 3 another, with `siblings` as `/sys` reads.
    fn smt(cpu: usize) -> Vec<usize> {
        let lists = ["0-1", "0-1", "2-3", "2-3", "4", "5"];
        cpu_list(lists[cpu]).expect("a fake thread_siblings_list")
    }

    #[test]
    fn a_cpu_list_reads_each_kernel_form() {
        for (text, want) in [
            ("3", Some(vec![3])),
            ("3,11\n", Some(vec![3, 11])),
            ("3-4", Some(vec![3, 4])),
            ("0-1,8-9", Some(vec![0, 1, 8, 9])),
            ("", None),
            ("3-x", None),
            ("4-3", None),
            ("0-8191", Some((0..8192).collect())),
            ("0-18446744073709551615", None),
        ] {
            assert_eq!(cpu_list(text), want, "{text:?}");
        }
        let unreadable = std::env::temp_dir().join("bench-harness-no-such-cpu-list");
        assert_eq!(read_cpu_list(&unreadable), None);
    }

    #[test]
    fn a_mask_needs_its_cpus_on_distinct_physical_cores_of_one_type() {
        let hybrid = CoreTypes::Hybrid(vec![0, 1, 2, 3]);
        let cases: [(&[usize], CoreTypes, Result<(), &str>); 11] = [
            (&[0, 2], CoreTypes::Uniform, Ok(())),
            (&[0], CoreTypes::Uniform, Ok(())),
            (&[0, 2, 4, 5], CoreTypes::Uniform, Ok(())),
            (&[0, 1], CoreTypes::Uniform, Err("cpus 0 and 1 share")),
            (&[1, 2, 3], CoreTypes::Uniform, Err("cpus 2 and 3 share")),
            (&[0, 2], hybrid.clone(), Ok(())),
            (&[0, 5], hybrid, Err("cpu 5 is outside")),
            (&[0, 2], CoreTypes::Unknown, Err("cpu_atom")),
            (&[], CoreTypes::Uniform, Err("empty")),
            (&[0, 2], CoreTypes::Hybrid(vec![0]), Err("cpu 2 is outside")),
            (&[4, 5], CoreTypes::Uniform, Ok(())),
        ];
        for (mask, types, want) in cases {
            let got = check_mask(mask, &types, smt);
            match want {
                Ok(()) => assert_eq!(got, Ok(()), "{mask:?} {types:?}"),
                Err(why) => {
                    let got = got.expect_err("a mask that can't carry a run");
                    assert!(got.contains(why), "{mask:?} {types:?}: {got}");
                }
            }
        }
    }

    #[test]
    fn a_wide_mask_narrows_to_one_cpu_per_physical_core_of_the_counted_type() {
        let p_cores = CoreTypes::Hybrid(vec![0, 1, 2, 3]);
        let cases: [(&[usize], &CoreTypes, &[usize]); 6] = [
            (&[0, 1, 2, 3], &p_cores, &[0, 2]),
            (&[0, 1, 2, 3, 4, 5], &p_cores, &[0, 2]),
            (&[1, 3, 4], &p_cores, &[1, 3]),
            (&[4, 5], &p_cores, &[]),
            (&[0, 1, 2, 3, 4, 5], &CoreTypes::Uniform, &[0, 2, 4, 5]),
            (&[1, 2, 3], &CoreTypes::Uniform, &[1, 2]),
        ];
        for (mask, types, want) in cases {
            let got = narrow(mask, types, smt);
            assert_eq!(got, want, "{mask:?} {types:?}");
            let checked = check_mask(&got, types, smt);
            assert_eq!(
                checked.is_ok(),
                !want.is_empty(),
                "{mask:?} {types:?}: {checked:?}"
            );
        }
    }

    #[test]
    fn the_core_types_come_from_the_cpu_core_list_and_the_cpu_atom_directory() {
        for (list, atom, want) in [
            (Some("0-7\n"), true, CoreTypes::Hybrid((0..8).collect())),
            (Some("0-7"), false, CoreTypes::Hybrid((0..8).collect())),
            (None, true, CoreTypes::Unknown),
            (None, false, CoreTypes::Uniform),
            (Some("junk"), false, CoreTypes::Unknown),
            (Some(""), true, CoreTypes::Unknown),
        ] {
            assert_eq!(core_types(list, atom), want, "{list:?} {atom}");
        }
    }
}
