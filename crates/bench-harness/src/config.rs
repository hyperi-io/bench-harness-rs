// Project:   bench-harness
// File:      crates/bench-harness/src/config.rs
// Purpose:   The parent process's config: allocator, memory cap, iteration override and Gungraun's home
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! [`config()`](crate::config()) runs once in the parent process. Gungraun clears the counted process's environment,
//! so everything that process needs crosses over as a variable this module sets.

use std::path::{Path, PathBuf};

use gungraun::LibraryBenchmarkConfig;

use crate::arm::Workload;
use crate::fixtures::{CORPUS_VAR, fixtures};
use crate::inventory::{declared, inventory, inventory_name, pending_summary, write_inventory};
use crate::row::ROWS_VAR;

pub const ALLOCATOR_VAR: &str = "BENCH_ALLOCATOR";
/// The `build_class` every row of a run has.
pub const CLASS_VAR: &str = "BENCH_BUILD_CLASS";

/// glibc's per-thread malloc cache size the measured runs use unless the bench names another.
pub const DEFAULT_TCACHE: u32 = 4096;

/// The glibc tcache count [`config()`](crate::config()) set, which the counted process asserts `GLIBC_TUNABLES` carries.
pub const TCACHE_VAR: &str = "BENCH_GLIBC_TCACHE";

/// The cap on the slices setup builds, in bytes, which `config()` resolves for the counted process.
pub const CAP_VAR: &str = "BENCH_SLICE_CAP";

/// Where the cap came from: `grant`, `cgroup` or `meminfo`.
pub const CAP_SOURCE_VAR: &str = "BENCH_SLICE_CAP_SOURCE";

/// The memory a runner grants the job, in MiB, which bounds the slice cap ahead of the cgroup and
/// `/proc/meminfo`. A remote runner or a CI job that admits the bench sets it.
pub const MEM_VAR: &str = "BENCH_HARNESS_MEM_MB";

/// The iteration count a diagnosis run gives every arm, read by [`config()`](crate::config()).
pub const N_VAR: &str = "BENCH_N";

/// The `GLIBC_TUNABLES` setting that raises glibc's tcache to `count` entries.
pub fn tcache_setting(count: u32) -> String {
    format!("glibc.malloc.tcache_count={count}")
}

/// `BENCH_N` as a count: none when it is unset or empty, an error when it isn't a positive integer.
pub fn n_override(raw: Option<&str>) -> Result<Option<usize>, String> {
    let Some(text) = raw.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    text.parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .map(Some)
        .ok_or_else(|| format!("{N_VAR}={text}: not a positive integer"))
}

/// `BENCH_N` as the process sees it, where bytes that aren't UTF-8 are as bad a value as any.
pub fn n_from_env() -> Result<Option<usize>, String> {
    n_of(std::env::var(N_VAR))
}

pub fn n_of(var: Result<String, std::env::VarError>) -> Result<Option<usize>, String> {
    match var {
        Ok(text) => n_override(Some(&text)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(raw)) => {
            Err(format!("{N_VAR}={}: not a positive integer", raw.display()))
        }
    }
}

/// The allocator the bench binary links, which decides whether glibc's tunable applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocator {
    /// glibc malloc: the counted process takes `glibc.malloc.tcache_count=<tcache>` and asserts it.
    Glibc {
        /// The per-thread cache's entries, [`DEFAULT_TCACHE`] from [`Allocator::glibc`].
        tcache: u32,
    },
    /// Any other, named for the row.
    Named(&'static str),
}

impl Allocator {
    /// glibc malloc with the tcache at [`DEFAULT_TCACHE`].
    #[must_use]
    pub const fn glibc() -> Self {
        Self::Glibc {
            tcache: DEFAULT_TCACHE,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Glibc { .. } => "glibc",
            Self::Named(name) => name,
        }
    }
}

/// The bound on the slices setup builds: a quarter of the run's memory, and where that came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cap {
    pub(crate) bytes: u64,
    pub(crate) source: String,
}

/// The slice cap in bytes, a quarter of the run's memory, and its source, from the grant in MiB, the
/// text of the cgroup's `memory.max` (`max` holds no number) and the text of `/proc/meminfo`, in that
/// order.
pub fn slice_cap(
    grant: Option<&str>,
    memory_max: Option<&str>,
    meminfo: Option<&str>,
) -> Result<Cap, String> {
    let number = |text: Option<&str>| text.and_then(|t| t.trim().parse::<u64>().ok());
    let available = meminfo.and_then(|text| {
        let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib.saturating_mul(1024))
    });
    let (bytes, source) = if let Some(mib) = number(grant).filter(|&mib| mib > 0) {
        (mib.saturating_mul(1 << 20), "grant")
    } else if let Some(max) = number(memory_max).filter(|&max| max > 0) {
        (max, "cgroup")
    } else if let Some(bytes) = available {
        (bytes, "meminfo")
    } else {
        return Err(format!(
            "no memory reading for the slice cap: set {MEM_VAR}, or run where /proc/meminfo has MemAvailable"
        ));
    };
    Ok(Cap {
        bytes: bytes / 4,
        source: source.to_owned(),
    })
}

/// The cgroup v2 `memory.max` of this process, `None` outside one.
pub fn cgroup_memory_max() -> Option<String> {
    let own = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = own.lines().find_map(|line| line.strip_prefix("0::"))?;
    std::fs::read_to_string(format!("/sys/fs/cgroup{path}/memory.max")).ok()
}

/// This run's slice cap, read as `config()` runs.
pub fn slice_cap_now() -> Result<Cap, String> {
    let grant = std::env::var(MEM_VAR).ok();
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok();
    slice_cap(
        grant.as_deref(),
        cgroup_memory_max().as_deref(),
        meminfo.as_deref(),
    )
}

/// The config every group's `main!` takes.
///
/// It runs in the parent process only, so it also writes `<target>-inventory.jsonl`, one `BENCH_ROW `
/// line an arm of `workloads`, into the run's output directory. That is Gungraun's home, which a
/// saved executable run outside cargo must be given with `--home`. The file is written whole by a
/// rename, so a reader never sees half of it.
///
/// `module` is the bench target and its group as Gungraun prints them (`instr::app`). Each line's
/// `bench_key` is `<module>::<function>::<id>`, the key of that arm's Gungraun result, so a count
/// finds the row it belongs to.
///
/// It resolves the fixtures once and hands the counted process that path as `BENCH_FIXTURES`. That's
/// `BENCH_FIXTURES` if set, else the `corpus` bundle beside the executable, else `checkout` (the
/// bench crate's corpus, from `env!("CARGO_MANIFEST_DIR")`) when cargo started the bench.
///
/// Under glibc malloc it sets `GLIBC_TUNABLES` to the allocator's tcache count, which the counted
/// process asserts.
///
/// It also hands over the cap on the slices an arm's setup may build, a quarter of the run's memory,
/// as `BENCH_SLICE_CAP` in bytes and `BENCH_SLICE_CAP_SOURCE` (`grant`, `cgroup` or `meminfo`).
///
/// `BENCH_N`, when set, replaces every arm's iteration count for a diagnosis run of one arm, and unset
/// leaves each arm's count alone.
///
/// # Panics
///
/// When a workload doesn't have exactly one control arm, two arms share a row id or a bench key, no
/// fixtures, home or memory reading can be found, `BENCH_N` isn't a positive integer, or the output
/// directory or the inventory can't be written, so no run starts without a complete inventory.
#[must_use]
pub fn config(
    allocator: Allocator,
    module: &str,
    workloads: &[Workload<'_>],
    checkout: &Path,
) -> LibraryBenchmarkConfig {
    if let Err(why) = declared(module, workloads) {
        panic!("{why}");
    }
    if let Some(note) = pending_summary(workloads) {
        eprintln!("{note}");
    }
    let class = std::env::var(CLASS_VAR).unwrap_or_else(|_| "bench".into());
    let mut config = LibraryBenchmarkConfig::default();
    config.env(ALLOCATOR_VAR, allocator.label());
    config.env(CLASS_VAR, &class);
    if let Allocator::Glibc { tcache } = allocator {
        config.env("GLIBC_TUNABLES", tcache_setting(tcache));
        config.env(TCACHE_VAR, tcache.to_string());
    }
    config.env(
        CORPUS_VAR,
        fixtures(checkout).unwrap_or_else(|why| panic!("{why}")),
    );
    if let Some(rows) = std::env::var_os(ROWS_VAR).filter(|rows| !rows.is_empty()) {
        let rows = std::path::absolute(&rows).unwrap_or_else(|e| panic!("{ROWS_VAR}: {e}"));
        config.env(ROWS_VAR, rows);
    }
    let cap = slice_cap_now().unwrap_or_else(|why| panic!("{why}"));
    config.env(CAP_VAR, cap.bytes.to_string());
    config.env(CAP_SOURCE_VAR, cap.source);
    let n = n_from_env().unwrap_or_else(|why| panic!("{why}"));
    if let Some(n) = n {
        config.env(N_VAR, n.to_string());
        eprintln!(
            "{N_VAR}={n}: every arm but a cold one counts {n} iterations, so this run is no gate result"
        );
    }
    let args: Vec<String> = std::env::args().collect();
    let path = home(&args).join(inventory_name(module));
    let text = inventory(&class, module, workloads, n).unwrap_or_else(|why| panic!("{why}"));
    write_inventory(&path, &text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    config
}

/// Gungraun's home, found as the runner finds it: `--home`, `GUNGRAUN_HOME`, then `CARGO_TARGET_DIR`,
/// then the target directory cargo names for a bench through `CARGO_TARGET_TMPDIR`.
pub fn home(args: &[String]) -> PathBuf {
    let flag = args.iter().enumerate().find_map(|(i, arg)| {
        let next = || {
            args.get(i + 1)
                .filter(|_| arg == "--home")
                .map(String::as_str)
        };
        arg.strip_prefix("--home=").or_else(next)
    });
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    flag.map(PathBuf::from)
        .or_else(|| var("GUNGRAUN_HOME"))
        .or_else(|| var("CARGO_TARGET_DIR").map(|dir| dir.join("gungraun")))
        .or_else(|| var("CARGO_TARGET_TMPDIR").map(|dir| dir.with_file_name("gungraun")))
        .expect("no --home, GUNGRAUN_HOME or cargo bench environment: pass --home <dir> to a saved executable")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::arm::Arm;
    use crate::case::{build_case, declare_slices, run, select};
    use crate::inventory::inventory;
    use crate::teardown::verify;
    use crate::testkit::{ENV, arms, built, observed};

    #[test]
    fn the_slice_cap_is_a_quarter_of_the_grant_then_the_cgroup_then_meminfo() {
        let mem = "MemTotal:  999 kB\nMemAvailable:    4096 kB\nMemFree: 1 kB\n";
        let cap = |bytes: u64, source: &str| {
            Ok(Cap {
                bytes,
                source: source.to_owned(),
            })
        };
        let cases = [
            (Some("8"), Some("1000000"), Some(mem), cap(2 << 20, "grant")),
            (None, Some("4000000\n"), Some(mem), cap(1_000_000, "cgroup")),
            (None, Some("max\n"), Some(mem), cap(1 << 20, "meminfo")),
            (Some("junk"), None, Some(mem), cap(1 << 20, "meminfo")),
            (Some("0"), Some("0"), Some(mem), cap(1 << 20, "meminfo")),
            (None, None, Some(mem), cap(1 << 20, "meminfo")),
        ];
        for (grant, memory_max, meminfo, want) in cases {
            assert_eq!(
                slice_cap(grant, memory_max, meminfo),
                want,
                "{grant:?} {memory_max:?}"
            );
        }
        for meminfo in [
            None,
            Some("MemTotal: 1 kB\n"),
            Some("MemAvailable: lots kB\n"),
        ] {
            let why = slice_cap(None, Some("max"), meminfo).expect_err("no reading");
            assert!(
                why.contains(MEM_VAR) && why.contains("MemAvailable"),
                "{why}"
            );
        }
        let slices = |bytes: u64| {
            Arm::new("sliced", 1, move || {
                select(b"sliced");
                declare_slices(bytes);
                Box::new(|_| 1)
            })
            .expect(1)
        };
        build_case("W1", &[slices(1_000_000)], "sliced", ENV);
        let stopped =
            std::panic::catch_unwind(|| build_case("W1", &[slices(1_000_001)], "sliced", ENV))
                .map(|_| ())
                .expect_err("slices over the cap");
        let message = stopped.downcast_ref::<String>().expect("a formatted panic");
        assert!(
            message.contains("sliced")
                && message.contains("over the 1000000 byte cap from meminfo"),
            "{message}"
        );
    }

    #[test]
    fn home_reads_the_flag_in_either_form() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(home(&args(&["x", "--home", "/h"])), PathBuf::from("/h"));
        assert_eq!(home(&args(&["x", "--home=/h"])), PathBuf::from("/h"));
    }

    #[test]
    fn bench_n_replaces_every_count_only_when_it_is_set() {
        for unset in [None, Some("")] {
            assert_eq!(n_override(unset), Ok(None), "{unset:?}");
        }
        assert_eq!(n_override(Some("5000")), Ok(Some(5000)));
        assert_eq!(n_of(Err(std::env::VarError::NotPresent)), Ok(None));
        assert_eq!(n_of(Ok("12".to_owned())), Ok(Some(12)));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw = std::ffi::OsString::from_vec(vec![0xff, 0xfe]);
            let why = n_of(Err(std::env::VarError::NotUnicode(raw))).expect_err("not UTF-8");
            assert!(why.contains(N_VAR), "{why}");
        }
        for bad in ["0", "-1", "x", "1e6", " 5"] {
            let why = n_override(Some(bad)).expect_err(bad);
            assert!(why.contains(N_VAR) && why.contains(bad), "{why}");
        }
        let rows = |n| -> Vec<Value> {
            inventory("bench", "m::g", &[("W1", "f", arms())], n)
                .expect("declarations")
                .lines()
                .map(|l| {
                    let row = l.strip_prefix("BENCH_ROW ").expect("the prefix");
                    serde_json::from_str::<Value>(row).expect("JSON")
                })
                .collect()
        };
        let declared: Vec<Value> = arms().iter().map(|arm| json!(arm.meta.n)).collect();
        let gate = rows(None);
        let counts: Vec<Value> = gate.iter().map(|row| row["n"].clone()).collect();
        assert_eq!(counts, declared, "unset, the gate's counts stand");
        assert!(
            gate.iter().all(|row| row.get("diagnosis_n").is_none()),
            "unset, no inventory line is marked"
        );
        assert!(
            rows(Some(7))
                .iter()
                .all(|row| if row["cold"] == json!(true) {
                    row["n"] == json!(1) && row.get("diagnosis_n").is_none()
                } else {
                    row["n"] == json!(7) && row["diagnosis_n"] == json!(true)
                }),
            "set, every inventory line but the cold one has the count and the mark"
        );
        let mut case = built("tens", &[]);
        case.meta.diagnosis(3);
        let done = run(case);
        let row = verify(&done, &done.case.tasks, None).expect("a clean diagnosis run");
        let row: Value = serde_json::from_str(row.strip_prefix("BENCH_ROW ").expect("the prefix"))
            .expect("JSON");
        assert_eq!((&row["n"], &row["diagnosis_n"]), (&json!(3), &json!(true)));
        let gate = observed("tens", &[]).expect("a clean arm");
        assert!(gate.get("diagnosis_n").is_none(), "{gate}");
    }
}
