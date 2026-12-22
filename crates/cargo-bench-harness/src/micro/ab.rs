// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/ab.rs
// Purpose:   micro ab: an estimate an iteration for each arm of one build or two, judged as one verdict
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro ab`: an estimate an iteration for each arm of an example, from one build or two.
//!
//! An estimate is the slope `(C(N) - C(M)) / (N - M)` with `M = max(N / 5, 1)`, so a process's start
//! and the arm's setup drop out. N is `--n`, else sized from timed runs to fill `--seconds`. One
//! build reads `--repeats` estimates an arm. Two builds read `--repeats` ABBA blocks, two estimates
//! a side a block, judged by the shared verdict. The base's slope is read again at 2N, and a row
//! whose 2N read leaves its noise floor is unstable and ungated.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bench_harness::verdict::{
    self, Side, abba_deltas, abba_order, gate, judge, judged_noise, larger, spread_pct,
};
use serde_json::{Map, Value, json};

use super::perf_stat::{Counter, Measure, SIDE_EVENTS};
use super::{arms, chosen_arms, plan};
use crate::bundle::{SRC, Tools};
use crate::cargo::Cargo;
use crate::error::{Error, at as io_at};
use crate::git::Git;
use crate::group::Interrupt;
use crate::host::{CpuChoice, Session};
use crate::work::{self, TARGET};

/// Iterations the first probe of a sizing runs, and the least N it gives.
pub const MIN_N: u64 = 100;
/// The most N a sizing gives a count, which is exact well below it.
pub const INSTRUCTIONS_N: u64 = 100_000;
/// The most N a sizing gives a timing.
pub const MAX_N: u64 = 100_000_000;
/// Seconds a probe runs past the setup before it sizes N, so the process's start doesn't.
pub const PROBE_SECONDS: f64 = 0.25;
/// The least N a slope reads, so N is past M.
pub const MIN_SLOPE_N: u64 = 10;

/// N for an arm: `fixed` when given and not 0, else enough to run for `seconds`, from `timed`
/// runs of the arm.
///
/// The setup is the median of three runs at 0. The probe starts at [`MIN_N`] and grows eightfold
/// until its median of three runs past the setup by [`PROBE_SECONDS`] or reaches the cap,
/// [`INSTRUCTIONS_N`] for a count and [`MAX_N`] for a timing.
///
/// # Errors
///
/// A timed run fails.
pub fn iterations(
    mut timed: impl FnMut(u64) -> Result<f64, Error>,
    fixed: Option<u64>,
    measure: Measure,
    seconds: f64,
) -> Result<u64, Error> {
    if let Some(n) = fixed.filter(|n| *n > 0) {
        return Ok(n);
    }
    let mut median_of_three = |n: u64| -> Result<f64, Error> {
        let runs = [timed(n)?, timed(n)?, timed(n)?];
        Ok(verdict::median(&runs).unwrap_or_default())
    };
    let setup = median_of_three(0)?;
    let cap = if measure == Measure::Elapsed {
        MAX_N
    } else {
        INSTRUCTIONS_N
    };
    let mut probe = MIN_N;
    let mut took = median_of_three(probe)? - setup;
    while took < PROBE_SECONDS && probe < cap {
        probe = (probe * 8).min(cap);
        took = median_of_three(probe)? - setup;
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a positive float a cast saturates, then clamps"
    )]
    let sized = (seconds / (took / probe as f64).max(1e-9)) as u64;
    Ok(sized.clamp(MIN_N, cap))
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

/// The `at`th quartile of `sorted`, interpolated between the values either side of it.
#[allow(clippy::cast_precision_loss, reason = "weights of 0 to 4")]
fn quartile(sorted: &[f64], at: usize) -> f64 {
    let scaled = at * (sorted.len() - 1);
    let (j, weight) = (scaled / 4, (scaled % 4) as f64);
    let next = sorted.get(j + 1).unwrap_or(&sorted[j]);
    f64::mul_add(sorted[j], 4.0 - weight, next * weight) / 4.0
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

/// What a run reads, A first.
struct Built {
    /// Each build's commit, or the executable it was given.
    of: Vec<String>,
    exes: Vec<PathBuf>,
    /// The one path two revisions were built at.
    src: Option<PathBuf>,
    /// The build whose tree is at `src`.
    now: usize,
}

impl Built {
    const fn of_exes(of: Vec<String>, exes: Vec<PathBuf>) -> Self {
        Self {
            of,
            exes,
            src: None,
            now: 0,
        }
    }

    /// Build `at`'s executable, its own tree back at the path it was built in, because an example
    /// reads the paths compiled into it.
    fn show(&mut self, at: usize) -> Result<PathBuf, Error> {
        if let Some(src) = self.src.as_ref().filter(|_| at != self.now) {
            fs::rename(src, aside(src, self.now)).map_err(io_at(src))?;
            fs::rename(aside(src, at), src).map_err(io_at(src))?;
            self.now = at;
        }
        Ok(self.exes[at].clone())
    }
}

/// Where build `at`'s tree waits while the other's is at `src`.
fn aside(src: &Path, at: usize) -> PathBuf {
    src.with_extension(at.to_string())
}

/// Builds `ask.example` with `cargo` and copies it to `exe`.
fn build_with(cargo: Cargo<'_>, ask: &Ask, exe: PathBuf) -> Result<PathBuf, Error> {
    let (package, features) = (ask.package.as_deref(), ask.features.as_deref());
    let built = cargo.example_build(package, &ask.example, features)?;
    fs::copy(&built, &exe).map_err(io_at(&built))?;
    Ok(exe)
}

/// Builds what `ask.builds` names into the run's own directory `work`, A first. A revision and the
/// working tree, or the tree twice, build in turn at one path.
fn build(tools: &Tools, ask: &Ask, work: &Path, progress: &dyn Fn(&str)) -> Result<Built, Error> {
    let repo = &ask.repo;
    let git = Git::new(&tools.git, repo);
    let head = || git.snapshot(&work.join("index"), None);
    let commits = match &ask.builds {
        Builds::Prebuilt { exe, against } => {
            let exes: Vec<PathBuf> = std::iter::once(exe).chain(against).cloned().collect();
            let of = exes.iter().map(|exe| exe.display().to_string()).collect();
            return Ok(Built::of_exes(of, exes));
        }
        Builds::Tree => {
            progress(&format!("building {}", ask.example));
            let exe = build_with(tools.cargo_in(repo, None), ask, work.join("A"))?;
            return Ok(Built::of_exes(vec![repo.display().to_string()], vec![exe]));
        }
        Builds::Base(rev) => {
            let base = git.commit(rev).ok_or_else(|| {
                Error::NotFound(format!("{rev} is not a commit in {}", repo.display()))
            })?;
            [base, head()?.commit]
        }
        Builds::Control => {
            let commit = head()?.commit;
            [commit.clone(), commit]
        }
    };
    let (src, target) = (work.join(SRC), work.join(TARGET));
    let cargo = tools.cargo_in(&src, Some(&target));
    let mut exes = Vec::new();
    for (name, commit) in ["A", "B"].into_iter().zip(&commits) {
        if src.exists() {
            fs::rename(&src, aside(&src, 0)).map_err(io_at(&src))?;
        }
        progress(&format!("building {} at {commit} as {name}", ask.example));
        git.extract(commit, &src)?;
        exes.push(build_with(cargo, ask, work.join(name))?);
    }
    Ok(Built {
        of: commits.to_vec(),
        exes,
        src: Some(src),
        now: 1,
    })
}

/// One slope reading: `(C(n) - C(m)) / (n - m)`.
#[allow(clippy::cast_precision_loss, reason = "N is under 2^53")]
fn slope(
    measure: Measure,
    counter: &Counter<'_>,
    (exe, arm): (&Path, &str),
    n: u64,
) -> Result<f64, Error> {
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
fn figure(value: f64, measure: Measure) -> String {
    if measure == Measure::Elapsed {
        format!("{:.1} ns", value * 1e9)
    } else {
        format!("{value:.1}")
    }
}

/// The base's slope read again at 2N.
struct Reread {
    n: u64,
    slope: f64,
    agrees: bool,
}

/// One arm's reads and what they come to.
struct ArmReads {
    arm: String,
    n: u64,
    /// Each build's estimates, A's first.
    reads: Vec<Vec<f64>>,
    reread: Option<Reread>,
    side: Option<Map<String, Value>>,
}

/// Reads one arm of every build.
fn read_arm(
    ask: &Ask,
    built: &mut Built,
    arm: &str,
    counter: &Counter<'_>,
) -> Result<ArmReads, Error> {
    let first = built.show(0)?;
    let timed = |n| counter.elapsed(&first, arm, n);
    let n = iterations(timed, ask.n, ask.measure, ask.seconds)?;
    if n < MIN_SLOPE_N {
        return Err(Error::Usage(format!(
            "{arm}: N is {n}, and a slope needs at least {MIN_SLOPE_N}"
        )));
    }
    let mut reads = vec![Vec::new(); built.exes.len()];
    let order: Vec<usize> = if reads.len() == 1 {
        vec![0; ask.repeats]
    } else {
        abba_order(ask.repeats)
            .map(|side| usize::from(side == Side::After))
            .collect()
    };
    for at in order {
        let exe = built.show(at)?;
        reads[at].push(slope(ask.measure, counter, (&exe, arm), n)?);
    }
    built.show(0)?;
    let reread = if ask.raw || ask.measure == Measure::Elapsed {
        None
    } else {
        let slope = slope(ask.measure, counter, (&first, arm), 2 * n)?;
        let centre = verdict::median(&reads[0]).unwrap_or_default();
        let agrees = noise(ask.measure, &reads[0]).is_some_and(|floor| {
            (slope - centre).abs() <= centre.abs() * judged_noise(floor, true) / 100.0
        });
        let n = 2 * n;
        Some(Reread { n, slope, agrees })
    };
    let side = if ask.side && ask.measure == Measure::Instructions {
        Some(side_events(ask, &first, arm, counter)?)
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
) -> Result<Map<String, Value>, Error> {
    let timed = |n| counter.elapsed(exe, arm, n);
    let n = iterations(timed, ask.n, Measure::Elapsed, ask.seconds)?;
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
    let mut side = Map::from_iter([("n".to_owned(), Value::from(n))]);
    for (event, reads) in events.into_iter().zip(found) {
        let (median, spread) = (verdict::median(&reads), timing_spread(&reads));
        let read = json!({ "median": median, "spread": spread, "reads": reads });
        side.insert(event, read);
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
fn compare(arm: &ArmReads, measure: Measure) -> (Value, String, bool) {
    let (a, b) = (&arm.reads[0], &arm.reads[1]);
    let floor = larger(noise(measure, a), noise(measure, b))
        .map(|floor| judged_noise(floor, measure != Measure::Elapsed));
    let Ok(deltas) = abba_deltas(a, b, floor.unwrap_or_default()) else {
        let verdict = "inconclusive (a zero read)";
        let row = format!("| {} | | | | | {verdict} |", arm.arm);
        return (json!({ "verdict": verdict }), row, false);
    };
    let unstable = arm.reread.as_ref().is_some_and(|reread| !reread.agrees);
    let judged = judge(deltas.pairs(), floor, None).to_string();
    let gated = gate(floor, None).is_gated() && !unstable;
    let note = match (unstable, gated) {
        (true, _) => ", unstable at 2N: ungated",
        (false, false) => ", ungated",
        (false, true) => "",
    };
    let holds = floor.is_some_and(|floor| deltas.median().abs() <= floor);
    let centre = |reads: &[f64]| figure(verdict::median(reads).unwrap_or_default(), measure);
    let row = format!(
        "| {} | {} | {} | {:+.3}% | {} | {judged}{note} |",
        arm.arm,
        centre(a),
        centre(b),
        deltas.median(),
        floor.map_or_else(|| "none".to_owned(), |floor| format!("{floor:.3}%")),
    );
    let json = json!({
        "against": "A", "build": "B", "pairs": deltas.pairs(),
        "median": deltas.median(), "low": deltas.low(), "high": deltas.high(),
        "noise_floor": floor, "verdict": judged, "gated": gated, "unstable": unstable,
        "within_noise": holds,
    });
    (json, row, holds)
}

/// The tables and JSON of every arm's reads.
fn report(ask: &Ask, of: &[String], arms: &[ArmReads], host: &Value) -> Report {
    let measure = ask.measure;
    let mut text = String::new();
    let ns: Vec<String> = arms
        .iter()
        .map(|arm| format!("{} {}", arm.arm, arm.n))
        .collect();
    let _ = write!(
        text,
        "{}, {} repeats, {}, {}\nN: {}\n| Arm | {} an iteration | Spread over the repeats |\n\
         | --- | --- | --- |\n",
        ask.example,
        ask.repeats,
        host["hostname"].as_str().unwrap_or_default(),
        jiff::Timestamp::now().strftime("%Y-%m-%d"),
        ns.join(", "),
        measure.unit()
    );
    let mut rows = Vec::new();
    let mut compared = String::new();
    let mut held = true;
    for arm in arms {
        let mut builds = Map::new();
        for (label, reads) in ["A", "B"].iter().zip(&arm.reads) {
            let spread = noise(measure, reads);
            let estimate = verdict::median(reads);
            if *label == "A" {
                let _ = writeln!(
                    text,
                    "| {} | {} | {:.2}% |",
                    arm.arm,
                    figure(estimate.unwrap_or_default(), measure),
                    spread.unwrap_or_default()
                );
            }
            if ask.raw {
                let _ = writeln!(text, "# {} {label}: {reads:?}", arm.arm);
            }
            let build = json!({ "reads": reads, "estimate": estimate, "spread": spread });
            builds.insert((*label).to_owned(), build);
        }
        let comparison = if of.len() == 2 && !ask.raw {
            let (json, row, holds) = compare(arm, measure);
            let _ = writeln!(compared, "{row}");
            held &= holds;
            json
        } else {
            Value::Null
        };
        let reread = arm
            .reread
            .as_ref()
            .map(|again| json!({ "n": again.n, "slope": again.slope, "agrees": again.agrees }));
        rows.push(json!({
            "arm": arm.arm, "n": arm.n, "m": slope_base(arm.n), "builds": builds,
            "reread": reread, "side": arm.side, "compare": comparison,
        }));
    }
    side_table(&mut text, arms);
    if !compared.is_empty() {
        let heading = match &ask.builds {
            Builds::Control => "the same tree built again, against A, the first build".to_owned(),
            Builds::Base(rev) => format!("the working tree, against A, {rev}"),
            _ => format!("{}, against A, {}", of[1], of[0]),
        };
        let _ = write!(
            text,
            "\nB, {heading}:\n| Arm | A | B | Change | Noise floor | Verdict |\n\
             | --- | --- | --- | --- | --- | --- |\n{compared}"
        );
    }
    let control = ask.builds == Builds::Control && !ask.raw;
    let void = (control && !held)
        .then(|| "the control moved past its noise floor: the run is void".to_owned());
    let json = json!({
        "example": ask.example, "measure": measure.unit(), "repeats": ask.repeats,
        "builds": of, "arms": rows, "control": control.then_some(held),
    });
    Report { text, json, void }
}

/// The `--side` table, nothing without its reads.
fn side_table(text: &mut String, arms: &[ArmReads]) {
    if arms.iter().all(|arm| arm.side.is_none()) {
        return;
    }
    text.push_str(
        "\n| Arm | Instructions | Cycles | Spread | Branch misses | Spread | Cycles an instruction |\n\
         | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for arm in arms {
        let Some(side) = &arm.side else { continue };
        let read = |event: &str, key: &str| side[event][key].as_f64().unwrap_or_default();
        let instructions = verdict::median(&arm.reads[0]).unwrap_or_default();
        let [cycles, misses] = SIDE_EVENTS;
        let _ = writeln!(
            text,
            "| {} | {instructions:.1} | {:.1} | {:.2}% | {:.2} | {:.2}% | {:.3} |",
            arm.arm,
            read(cycles, "median"),
            read(cycles, "spread"),
            read(misses, "median"),
            read(misses, "spread"),
            read(cycles, "median") / instructions
        );
    }
}

/// Builds what `ask` names, then reads every arm under one host session. Returns the report and the
/// session's record.
///
/// # Errors
///
/// A build or a read fails, an arm asked for isn't listed, the lock is held, or a signal arrives.
pub fn run(tools: &Tools, ask: &Ask, progress: &dyn Fn(&str)) -> Result<(Report, Value), Error> {
    let interrupt: &Interrupt = &tools.interrupt;
    let work = work::fresh()?;
    let mut built = build(tools, ask, work.path(), progress)?;
    let first = built.show(0)?;
    let names = chosen_arms(&first, &arms(&first, interrupt)?, ask.arms.as_deref())?;
    let elapsed = ask.measure == Measure::Elapsed;
    let plan = plan(ask.cpus.clone(), elapsed);
    let session = Session::open(ask.lock_wait, &plan, interrupt, progress)?;
    let counter = Counter {
        tcache: ask.tcache,
        interrupt,
    };
    if elapsed && let Some(arm) = names.first() {
        let end = Instant::now() + Duration::from_secs_f64(ask.warmup);
        while Instant::now() < end {
            counter.elapsed(&first, arm, ask.n.filter(|n| *n > 0).unwrap_or(MIN_N))?;
        }
    }
    let mut read = Vec::with_capacity(names.len());
    for arm in &names {
        progress(&format!("reading {arm}"));
        read.push(read_arm(ask, &mut built, arm, &counter)?);
    }
    let report = report(ask, &built.of, &read, &session.check.host);
    Ok((report, session.close()))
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
