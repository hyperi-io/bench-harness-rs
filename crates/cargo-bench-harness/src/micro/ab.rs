// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/ab.rs
// Purpose:   micro ab: an estimate an iteration for each arm of one build or two, judged as one verdict
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro ab`: an estimate an iteration for each arm of an example, from one build or two.
//!
//! An estimate is the standard's slope, `(C(N) - C(M)) / (N - M)` with `M = max(N / 5, 1)`, so a
//! process's start and the arm's setup drop out. N is `--n`, else sized from timed runs to fill
//! `--seconds`. One build reads `--repeats` estimates an arm. Two builds read `--repeats` ABBA
//! blocks, two estimates a side a block, judged by the shared verdict. The base's slope is read
//! again at 2N, and a row whose 2N read leaves its noise floor is unstable and ungated.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bench_harness::verdict::{
    self, Floor, Side, abba_deltas, abba_order, gate, judge, larger, spread_pct,
};
use serde_json::{Map, Value, json};

use super::perf_stat::{Counter, Measure, SIDE_EVENTS};
use super::{arms, chosen_arms, session};
use crate::ab::AbError;
use crate::bundle::{self, SRC_DIR, Tools};
use crate::callgrind::{commas, one_place};
use crate::cargo::{self, Cargo};
use crate::git::Git;
use crate::group::Interrupt;
use crate::host::CpuChoice;

/// Iterations the first probe of a sizing runs.
pub const PROBE_N: u64 = 100;
/// The least N a sizing gives.
pub const MIN_N: u64 = 100;
/// The most N a sizing gives a count, which is exact well below it.
pub const INSTRUCTIONS_N: u64 = 100_000;
/// The most N a sizing gives a timing.
pub const MAX_N: u64 = 100_000_000;
/// Seconds a probe runs past the setup before it sizes N, so the process's start doesn't.
pub const PROBE_SECONDS: f64 = 0.25;
/// The least N a slope reads, so N is past M.
pub const MIN_SLOPE_N: u64 = 10;
/// Percent. Two builds of one tree move a count this much from the allocator and hash seeds, so
/// a control's count is held to at least this.
pub const NOISE_FLOOR: f64 = 0.01;
/// Where a build's executables wait while the next build reuses the build path.
const HELD_DIR: &str = ".bench-src-held";

/// N for an arm: `fixed` when given and not 0, else enough to run for `seconds`, from `timed`
/// runs of the arm.
///
/// The setup is the median of three runs at 0. The probe starts at 100 and grows eightfold until
/// its median of three runs past the setup by 0.25 s or reaches the cap, 100,000 for a count and
/// 1e8 for a timing.
///
/// # Errors
///
/// A timed run fails.
pub fn iterations(
    mut timed: impl FnMut(u64) -> Result<f64, AbError>,
    fixed: Option<u64>,
    measure: Measure,
    seconds: f64,
) -> Result<u64, AbError> {
    if let Some(n) = fixed.filter(|n| *n > 0) {
        return Ok(n);
    }
    let mut median_of_three = |n: u64| -> Result<f64, AbError> {
        let runs = [timed(n)?, timed(n)?, timed(n)?];
        Ok(verdict::median(&runs).unwrap_or_default())
    };
    let setup = median_of_three(0)?;
    let cap = if measure == Measure::Elapsed {
        MAX_N
    } else {
        INSTRUCTIONS_N
    };
    let mut probe = PROBE_N;
    let took = loop {
        let took = median_of_three(probe)?;
        if took - setup >= PROBE_SECONDS || probe >= cap {
            break took;
        }
        probe = (probe * 8).min(cap);
    };
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Python's int() of a positive float, which N matches"
    )]
    let sized = (seconds / ((took - setup) / probe as f64).max(1e-9)) as u64;
    Ok(sized.min(cap).max(MIN_N))
}

/// M for a slope at `n`: `max(n / 5, 1)`.
#[must_use]
pub const fn slope_base(n: u64) -> u64 {
    if n / 5 > 1 { n / 5 } else { 1 }
}

/// A timing's spread over its repeats in percent of their median: the middle half at four or more
/// repeats, else the whole range, since one stall would otherwise set it. 0 for a zero median.
#[must_use]
pub fn timing_spread(runs: &[f64]) -> f64 {
    let Some(middle) = verdict::median(runs).filter(|middle| *middle != 0.0) else {
        return 0.0;
    };
    let mut sorted = runs.to_vec();
    sorted.sort_by(f64::total_cmp);
    let (low, high) = if sorted.len() >= 4 {
        (quartile(&sorted, 1), quartile(&sorted, 3))
    } else {
        (sorted[0], sorted[sorted.len() - 1])
    };
    100.0 * (high - low) / middle
}

/// The `at`th quartile of `sorted`, as Python's `statistics.quantiles(n=4, method="inclusive")`.
#[allow(
    clippy::cast_precision_loss,
    clippy::suboptimal_flops,
    reason = "Python's two products and a sum, rounded as it rounds them, with weights of 0 to 4"
)]
fn quartile(sorted: &[f64], at: usize) -> f64 {
    let scaled = at * (sorted.len() - 1);
    let (j, delta) = (scaled / 4, scaled % 4);
    (sorted[j] * (4 - delta) as f64 + sorted[j + 1] * delta as f64) / 4.0
}

/// What `micro ab` reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Builds {
    /// The working tree built in the checkout, alone.
    Tree,
    /// A revision as A and the working tree as B, built in turn in one path.
    Base(String),
    /// The working tree built twice in one path, B read against A.
    Control,
    /// Prebuilt examples: A, and B when given.
    Prebuilt {
        /// A.
        exe: PathBuf,
        /// B.
        against: Option<PathBuf>,
    },
}

/// A `micro ab` run.
#[derive(Clone, Debug)]
pub struct Ask {
    /// The example.
    pub example: String,
    /// Its package, else the one cargo finds.
    pub package: Option<String>,
    /// Its features, comma-separated.
    pub features: Option<String>,
    /// The arms, comma-separated, else all.
    pub arms: Option<String>,
    /// What is read.
    pub builds: Builds,
    /// How a read is made.
    pub measure: Measure,
    /// Cycles and branch misses of A as well.
    pub side: bool,
    /// N, else sized.
    pub n: Option<u64>,
    /// Estimates of one build, or ABBA blocks of two.
    pub repeats: usize,
    /// The time a sized N fills.
    pub seconds: f64,
    /// glibc's malloc cache count.
    pub tcache: u32,
    /// The CPUs.
    pub cpus: CpuChoice,
    /// Seconds of runs of A's first arm before timing.
    pub warmup: f64,
    /// Each repeat's figures and no verdict.
    pub raw: bool,
    /// How long to wait for the host lock.
    pub lock_wait: Duration,
    /// The checkout.
    pub repo: PathBuf,
}

/// The directories a build used, removed when the run ends, because an example reads paths
/// compiled into it from the tree it was built in.
#[derive(Debug, Default)]
struct Held(Vec<PathBuf>);

impl Drop for Held {
    fn drop(&mut self) {
        for dir in &self.0 {
            fs::remove_dir_all(dir).ok();
        }
    }
}

/// The builds read, A first, and the tree they hold.
struct Built {
    exes: Vec<PathBuf>,
    _held: Held,
}

fn failed(why: impl std::fmt::Display) -> AbError {
    AbError::Failed(why.to_string())
}

/// Builds `ask.example` with `cargo` and copies it to `copy`.
fn build_into(cargo: Cargo<'_>, ask: &Ask, copy: &Path) -> Result<PathBuf, AbError> {
    let exe = cargo
        .example_build(
            ask.package.as_deref(),
            &ask.example,
            ask.features.as_deref(),
        )
        .map_err(failed)?;
    if let Some(dir) = copy.parent() {
        fs::create_dir_all(dir).map_err(|why| failed(format!("{}: {why}", dir.display())))?;
    }
    fs::copy(&exe, copy).map_err(|why| failed(format!("{}: {why}", exe.display())))?;
    Ok(copy.to_path_buf())
}

/// Builds what `ask.builds` names. A revision and the working tree, or the tree twice, build in
/// turn in one path, which stays until the run ends.
fn build(tools: &Tools, ask: &Ask, progress: &dyn Fn(&str)) -> Result<Built, AbError> {
    let repo = &ask.repo;
    let rev = match &ask.builds {
        Builds::Prebuilt { exe, against } => {
            let mut exes = vec![exe.clone()];
            exes.extend(against.clone());
            return Ok(Built {
                exes,
                _held: Held::default(),
            });
        }
        Builds::Tree => {
            progress(&format!("building {}", ask.example));
            let exe = Cargo::new(&tools.cargo, repo)
                .example_build(
                    ask.package.as_deref(),
                    &ask.example,
                    ask.features.as_deref(),
                )
                .map_err(failed)?;
            return Ok(Built {
                exes: vec![exe],
                _held: Held::default(),
            });
        }
        Builds::Base(rev) => Some(rev.as_str()),
        Builds::Control => None,
    };
    let git = Git::new(&tools.git, repo);
    let snapshot = git
        .snapshot(&bundle::snapshot_excludes(&git, repo, repo))
        .map_err(failed)?;
    let base = match rev {
        Some(rev) => git.commit(rev).ok_or_else(|| {
            AbError::NotFound(format!("{rev} is not a commit in {}", repo.display()))
        })?,
        None => snapshot.commit.clone(),
    };
    let tree = repo.join(SRC_DIR);
    let held_dir = repo.join(HELD_DIR);
    let held = Held(vec![tree.clone(), held_dir.clone()]);
    progress(&format!(
        "building {} at {}",
        ask.example,
        &base[..12.min(base.len())]
    ));
    bundle::extract(&git, &base, &tree).map_err(failed)?;
    let cargo = Cargo::new(&tools.cargo, &tree);
    let a = build_into(cargo, ask, &held_dir.join(format!("{}.base", ask.example)))?;
    if rev.is_none() {
        let package = match &ask.package {
            Some(package) => package.clone(),
            None => cargo
                .metadata(&["--no-deps".to_owned()])
                .and_then(|metadata| {
                    cargo::example_package(
                        metadata["packages"]
                            .as_array()
                            .map_or(&[][..], Vec::as_slice),
                        &ask.example,
                    )
                })
                .ok_or_else(|| failed(format!("no package has example {}", ask.example)))?,
        };
        progress(&format!("cleaning {package} for the second build"));
        cargo.clean_release(&package).map_err(failed)?;
    } else {
        progress(&format!("building {} at the working tree", ask.example));
        // cargo's output stays across the swap, so the second build compiles only what changed.
        let (target, kept) = (tree.join("target"), held_dir.join("target"));
        let moved = |from: &Path, to: &Path| {
            fs::rename(from, to).map_err(|why| failed(format!("{}: {why}", from.display())))
        };
        if target.is_dir() {
            moved(&target, &kept)?;
        }
        bundle::extract(&git, &snapshot.commit, &tree).map_err(failed)?;
        if kept.is_dir() && !target.exists() {
            moved(&kept, &target)?;
        }
    }
    let b = build_into(cargo, ask, &held_dir.join(format!("{}.tree", ask.example)))?;
    Ok(Built {
        exes: vec![a, b],
        _held: held,
    })
}

/// One slope reading: `(C(n) - C(m)) / (n - m)`.
#[allow(
    clippy::cast_precision_loss,
    reason = "N is under 2^53, so it reads exactly"
)]
fn slope(
    measure: Measure,
    counter: &Counter<'_>,
    (exe, arm): (&Path, &str),
    n: u64,
) -> Result<f64, AbError> {
    let m = slope_base(n);
    let at_m = measure.read(counter, exe, arm, m)?;
    let at_n = measure.read(counter, exe, arm, n)?;
    Ok((at_n - at_m) / (n - m) as f64)
}

/// A side's noise floor: a count's range over its median, a timing's spread.
fn noise(measure: Measure, reads: &[f64]) -> Option<f64> {
    if measure == Measure::Elapsed {
        Some(timing_spread(reads))
    } else {
        spread_pct(reads)
    }
}

/// An estimate as a table shows it: ns for a timing, else a count.
fn shown(value: f64, measure: Measure) -> String {
    if measure == Measure::Elapsed {
        format!("{} ns", one_place(value * 1e9))
    } else {
        one_place(value)
    }
}

/// One arm's reads and what they come to.
struct ArmReads {
    arm: String,
    n: u64,
    reads: Vec<Vec<f64>>,
    reread: Option<(u64, f64, bool)>,
    side: Option<Map<String, Value>>,
}

/// Reads one arm of every build.
fn read_arm(
    ask: &Ask,
    exes: &[PathBuf],
    arm: &str,
    counter: &Counter<'_>,
) -> Result<ArmReads, AbError> {
    let first = exes[0].as_path();
    let n = iterations(
        |k| counter.elapsed(first, arm, k),
        ask.n,
        ask.measure,
        ask.seconds,
    )?;
    if n < MIN_SLOPE_N {
        return Err(failed(format!(
            "{arm}: N is {n}, and a slope needs at least {MIN_SLOPE_N}"
        )));
    }
    let mut reads = vec![Vec::new(); exes.len()];
    if exes.len() == 1 {
        for _ in 0..ask.repeats {
            reads[0].push(slope(ask.measure, counter, (first, arm), n)?);
        }
    } else {
        for side in abba_order(ask.repeats) {
            let at = usize::from(side == Side::After);
            reads[at].push(slope(ask.measure, counter, (&exes[at], arm), n)?);
        }
    }
    let reread = if ask.raw || ask.measure == Measure::Elapsed {
        None
    } else {
        let again = slope(ask.measure, counter, (first, arm), 2 * n)?;
        let centre = verdict::median(&reads[0]).unwrap_or_default();
        let agrees = noise(ask.measure, &reads[0])
            .is_some_and(|floor| (again - centre).abs() <= centre.abs() * floor / 100.0);
        Some((2 * n, again, agrees))
    };
    let side = if ask.side && ask.measure == Measure::Instructions {
        Some(side_events(ask, first, arm, counter)?)
    } else {
        None
    };
    Ok(ArmReads {
        arm: arm.to_owned(),
        n,
        reads,
        reread,
        side,
    })
}

/// Each `--side` event an iteration of `exe`, its N sized as a timing's: the median of the
/// repeats' slopes and their spread.
#[allow(clippy::cast_precision_loss, reason = "a count and N are under 2^53")]
fn side_events(
    ask: &Ask,
    exe: &Path,
    arm: &str,
    counter: &Counter<'_>,
) -> Result<Map<String, Value>, AbError> {
    let n = iterations(
        |k| counter.elapsed(exe, arm, k),
        ask.n,
        Measure::Elapsed,
        ask.seconds,
    )?;
    let m = slope_base(n);
    let events: Vec<String> = SIDE_EVENTS.map(str::to_owned).to_vec();
    let mut found: Vec<Vec<f64>> = vec![Vec::new(); events.len()];
    for _ in 0..ask.repeats {
        let at_m = counter.perf(exe, arm, m, &events)?;
        let at_n = counter.perf(exe, arm, n, &events)?;
        for ((slot, (_, low)), (_, high)) in found.iter_mut().zip(&at_m).zip(&at_n) {
            slot.push((*high as f64 - *low as f64) / (n - m) as f64);
        }
    }
    let mut side = Map::new();
    side.insert("n".to_owned(), Value::from(n));
    for (event, values) in events.iter().zip(&found) {
        side.insert(
            event.clone(),
            json!({
                "median": verdict::median(values),
                "spread": timing_spread(values),
                "reads": values,
            }),
        );
    }
    Ok(side)
}

/// What a run comes to: the text, the JSON, and why a control voided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The tables.
    pub text: String,
    /// The same as JSON.
    pub json: Value,
    /// Why the control voids the run, `None` when it holds or there's none.
    pub void: Option<String>,
}

/// One arm's comparison of B against A: the JSON, the table row, and whether a control holds.
fn compare(arm: &ArmReads, measure: Measure, labels: [&str; 2]) -> (Value, String, bool) {
    let (a, b) = (&arm.reads[0], &arm.reads[1]);
    let floor = larger(noise(measure, a), noise(measure, b));
    let Ok(deltas) = abba_deltas(a, b, floor.unwrap_or_default()) else {
        let row = format!("| {} | | | | | inconclusive (a zero read) |", arm.arm);
        return (
            json!({ "verdict": "inconclusive (a zero read)" }),
            row,
            false,
        );
    };
    let unstable = arm.reread.is_some_and(|(_, _, agrees)| !agrees);
    let judged = judge(deltas.pairs(), floor, None, Floor::Noise).to_string();
    let gated = gate(floor, None, None).is_gated() && !unstable;
    let text_verdict = if unstable {
        format!("{judged}, unstable at 2N: ungated")
    } else if gated {
        judged.clone()
    } else {
        format!("{judged}, ungated")
    };
    let least = if measure == Measure::Elapsed {
        0.0
    } else {
        NOISE_FLOOR
    };
    let holds = floor.is_some_and(|floor| deltas.median().abs() <= floor.max(least));
    let centre = |reads: &[f64]| verdict::median(reads).unwrap_or_default();
    let row = format!(
        "| {} | {} | {} | {:+.3}% | {} | {text_verdict} |",
        arm.arm,
        shown(centre(a), measure),
        shown(centre(b), measure),
        deltas.median(),
        floor.map_or_else(|| "none".to_owned(), |floor| format!("{floor:.3}%")),
    );
    let json = json!({
        "against": labels[0], "build": labels[1], "pairs": deltas.pairs(),
        "median": deltas.median(), "low": deltas.low(), "high": deltas.high(),
        "noise_floor": floor, "verdict": judged, "gated": gated, "unstable": unstable,
        "within_noise": holds,
    });
    (json, row, holds)
}

/// The tables and JSON of every arm's reads.
fn report(ask: &Ask, exes: &[PathBuf], arms: &[ArmReads], host: &Value) -> Report {
    let measure = ask.measure;
    let mut text = format!(
        "{}, {} repeats, {}, {}\n",
        ask.example,
        ask.repeats,
        host["hostname"].as_str().unwrap_or_default(),
        jiff::Timestamp::now().strftime("%Y-%m-%d")
    );
    let ns: Vec<String> = arms
        .iter()
        .map(|arm| format!("{} {}", arm.arm, commas(&arm.n.to_string())))
        .collect();
    let _ = writeln!(text, "N: {}", ns.join(", "));
    let _ = writeln!(
        text,
        "| Arm | {} an iteration | Spread over the repeats |",
        measure.unit()
    );
    text.push_str("| --- | --- | --- |\n");
    let labels: Vec<&str> = ["A", "B"].into_iter().take(exes.len()).collect();
    let mut rows = Vec::new();
    let mut compared = Vec::new();
    let mut held = true;
    for arm in arms {
        let first = &arm.reads[0];
        let spread = if measure == Measure::Elapsed {
            Some(timing_spread(first))
        } else {
            spread_pct(first)
        };
        let _ = writeln!(
            text,
            "| {} | {} | {:.2}% |",
            arm.arm,
            shown(verdict::median(first).unwrap_or_default(), measure),
            spread.unwrap_or_default()
        );
        if ask.raw {
            for (label, reads) in labels.iter().zip(&arm.reads) {
                let _ = writeln!(text, "# {} {label}: {reads:?}", arm.arm);
            }
        }
        let mut builds = Map::new();
        for (label, reads) in labels.iter().zip(&arm.reads) {
            builds.insert(
                (*label).to_owned(),
                json!({
                    "reads": reads, "estimate": verdict::median(reads),
                    "spread": noise(measure, reads),
                }),
            );
        }
        let comparison = if exes.len() == 2 && !ask.raw {
            let (json, row, holds) = compare(arm, measure, ["A", "B"]);
            compared.push(row);
            held &= holds;
            json
        } else {
            Value::Null
        };
        rows.push(json!({
            "arm": arm.arm, "n": arm.n, "m": slope_base(arm.n), "builds": builds,
            "reread": arm.reread.map(|(n, slope, agrees)| json!({"n": n, "slope": slope, "agrees": agrees})),
            "side": arm.side, "compare": comparison,
        }));
    }
    let sides: Vec<(&ArmReads, &Map<String, Value>)> = arms
        .iter()
        .filter_map(|arm| arm.side.as_ref().map(|side| (arm, side)))
        .collect();
    if !sides.is_empty() {
        text.push_str(
            "\n| Arm | Instructions | Cycles | Spread | Branch misses | Spread | Cycles an instruction |\n",
        );
        text.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
        for (arm, side) in sides {
            let instr = verdict::median(&arm.reads[0]).unwrap_or_default();
            let figure = |event: &str, key: &str| side[event][key].as_f64().unwrap_or_default();
            let cycles = figure(SIDE_EVENTS[0], "median");
            let _ = writeln!(
                text,
                "| {} | {} | {} | {:.2}% | {:.2} | {:.2}% | {:.3} |",
                arm.arm,
                one_place(instr),
                one_place(cycles),
                figure(SIDE_EVENTS[0], "spread"),
                figure(SIDE_EVENTS[1], "median"),
                figure(SIDE_EVENTS[1], "spread"),
                cycles / instr
            );
        }
    }
    if !compared.is_empty() {
        let heading = match &ask.builds {
            Builds::Control => "the same tree built a second time".to_owned(),
            Builds::Base(rev) => format!("working tree, built where {rev} was"),
            _ => exes[1].display().to_string(),
        };
        let _ = writeln!(text, "\nB, the {heading}, against A, the first:");
        text.push_str("| Arm | A | B | Change | Noise floor | Verdict |\n");
        text.push_str("| --- | --- | --- | --- | --- | --- |\n");
        for row in compared {
            let _ = writeln!(text, "{row}");
        }
    }
    let control = ask.builds == Builds::Control && exes.len() == 2 && !ask.raw;
    let void = (control && !held)
        .then(|| "the control moved past its noise floor: the run is void".to_owned());
    let json = json!({
        "example": ask.example, "measure": measure.unit(), "callgrind": measure == Measure::Callgrind,
        "repeats": ask.repeats, "builds": exes, "arms": rows,
        "control": control.then_some(held),
    });
    Report { text, json, void }
}

/// Builds what `ask` names, then reads every arm under one host session.
///
/// # Errors
///
/// A build or a read fails, an arm asked for isn't listed, the lock is held, or a signal arrives.
pub fn run(
    tools: &Tools,
    ask: &Ask,
    progress: &dyn Fn(&str),
    interrupt: &Interrupt,
) -> Result<(Report, Value), AbError> {
    let built = build(tools, ask, progress);
    if let Some(signal) = interrupt.signal() {
        return Err(AbError::Interrupted(signal));
    }
    let built = built?;
    let first = built.exes[0].clone();
    let listed = arms(&first, interrupt)?;
    let names = chosen_arms(&first, &listed, ask.arms.as_deref()).map_err(failed)?;
    let session = session(
        ask.cpus.clone(),
        ask.measure == Measure::Elapsed,
        ask.lock_wait,
        interrupt,
    )?;
    let counter = Counter {
        tcache: ask.tcache,
        interrupt,
    };
    if ask.measure == Measure::Elapsed
        && ask.warmup > 0.0
        && let Some(arm) = names.first()
    {
        let end = Instant::now() + Duration::from_secs_f64(ask.warmup);
        while Instant::now() < end {
            counter.elapsed(&first, arm, ask.n.filter(|n| *n > 0).unwrap_or(PROBE_N))?;
        }
    }
    let mut read = Vec::with_capacity(names.len());
    for arm in &names {
        progress(&format!("reading {arm}"));
        read.push(read_arm(ask, &built.exes, arm, &counter)?);
    }
    let host = session.check().host.clone();
    let record = session.close();
    let report = report(ask, &built.exes, &read, &host);
    Ok((report, record))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slope_base_is_a_fifth_of_n_and_at_least_1() {
        for (n, m) in [(10, 2), (100, 20), (4, 1), (1, 1), (0, 1), (99, 19)] {
            assert_eq!(slope_base(n), m, "{n}");
        }
    }
}
