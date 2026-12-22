// Project:   bench-harness
// File:      crates/bench-harness/src/verdict.rs
// Purpose:   The bench rule's verdict on one A/B comparison, shared by every caller
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The bench rule's verdict on one A/B comparison.
//!
//! Pair changes from ABBA reads, the regression and win bands, the gate, net rows and floors, and
//! the tick, host, control, near-floor and warm-count rules that qualify a verdict. An exploratory
//! A/B, CI's gate and [`report`](crate::report) all decide here, so one set of reads gets one
//! answer. The verdict text is hyperi-ci's `bench table --reuse` text. Two rules go past that
//! command's: an instruction count is judged on at least [`COUNT_FLOOR`], and an arm interference
//! can't move keeps its verdict through a short read ([`TickCheck::insensitive`]).
//!
//! # Precision
//!
//! A pair's change is `100 x (after - before) / before` over each read's count an operation
//! ([`change`]), the operations hyperi-ci does in the same order, so the two agree to the bit. The
//! band, the split, the gate and the floors decide on those full-precision values. A row prints
//! deltas and floors to three places ([`pct`]) and medians to one ([`median_text`]), and the
//! non-resettable, control-drift, near-floor and warm-count rules decide on that printed text, as
//! hyperi-ci's do. Gungraun's own percentage divides the raw counts in another order and differs in
//! the fourth place, so a check against Gungraun compares its counts, never its percentage.
//!
//! # Reads
//!
//! Each side's reads are in run order, and reads `2k` and `2k + 1` come from ABBA block `k`
//! ([`abba_order`]). A sampler that runs each side once a repeat has an odd count at three repeats,
//! which [`abba_deltas`] refuses, so a repeat there is one ABBA block.
//!
//! # Order
//!
//! hyperi-ci applies the rules in this order, and a caller that wants its answers does too. Each
//! row: [`Line::judge`], the caller's unknown-field and floor-rise checks, [`Line::dispositions`],
//! then [`Line::apply_ticks`] unless the row failed or is a new baseline. Then over every row:
//! [`control_drift`], the caller's proof check, [`Line::near_floor`] with [`Line::mark_near`] or
//! [`Line::recheck`], [`floor_raises`] after any recheck, and [`Line::warm_check`] on each row
//! that isn't cold.

#![deny(clippy::panic, clippy::expect_used)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

/// A max change under this percent passes.
pub const PASS_BELOW: f64 = 2.0;
/// A min change at or over this percent is reworked or goes opt-in.
pub const REWORK_FROM: f64 = 5.0;
/// A floor over this percent leaves a row ungated.
pub const GATE_FLOOR: f64 = 1.0;
/// The least noise floor in percent an instruction count is judged against. Two builds of one tree
/// move a count about this much through allocator and hash seeds.
pub const COUNT_FLOOR: f64 = 0.01;
/// A non-resettable arm whose printed median is at or over this percent goes to the owner.
pub const NON_RESETTABLE_FROM: f64 = 1.0;
/// A read spanning fewer ticks than this is inconclusive.
pub const MIN_TICKS: u64 = 200;
/// A pinned CPU's sibling may be busy for this share of the read's ticks, or [`SIBLING_TICKS`].
pub const SIBLING_SHARE: f64 = 0.01;
/// The busy ticks a sibling may always have.
pub const SIBLING_TICKS: f64 = 2.0;
/// A win waits on the owner when the warm count rose by more than this share of the saving.
pub const WARM_RISE_SHARE: f64 = 0.05;

/// The verdict of a row whose ABBA halves split.
pub const SPLIT: &str = "inconclusive (halves split, rerun)";
/// What wraps the verdict of a row near its build floor with no recheck rebuilds to settle it.
pub const NEAR_FLOOR: &str = "near build floor: recheck";
/// A recheck inside the larger floor.
pub const RECHECK_NEUTRAL: &str = "neutral (recheck inside the larger floor)";
/// A recheck that cleared the larger floor the other way.
pub const RECHECK_REVERSED: &str = "inconclusive (recheck reversed, remeasure the build floor)";
/// Why a reversed recheck raised a build floor.
pub const FLOOR_RAISED: &str = "remeasured after opposite-direction recheck";
/// How a new baseline's verdict starts when a comparable field differs.
pub const INCOMPARABLE: &str = "incomparable";
/// A new baseline's verdict when only the record schedule changed.
pub const RESCHEDULED: &str = "schedule changed: new baseline";
/// What a net row's verdict gains when its sink-only arm read short with its sibling busy.
pub const PROVISIONAL: &str = " (provisional: a sink arm read under 200 ticks with its sibling \
                               busy, rerun the arm once, then owner's disposition)";

/// The two revisions a comparison reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    /// The base.
    Before,
    /// The candidate.
    After,
}

impl Side {
    /// The side's name, as the verdict text writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One ABBA block's run order, which gives each side two reads.
pub const ABBA: [Side; 4] = [Side::Before, Side::After, Side::After, Side::Before];

/// The run order of `blocks` ABBA blocks: the order [`abba_deltas`] pairs reads in.
pub fn abba_order(blocks: usize) -> impl Iterator<Item = Side> {
    ABBA.into_iter()
        .cycle()
        .take(blocks.saturating_mul(ABBA.len()))
}

/// The reads a build side takes in `blocks` blocks: two a block for `before` and `after` and their
/// recheck rebuilds, one for a floor rebuild.
#[must_use]
pub fn expected_reads(side: &str, blocks: usize) -> usize {
    match side.strip_prefix("recheck-").unwrap_or(side) {
        "before" | "after" => blocks.saturating_mul(2),
        _ => blocks,
    }
}

/// Why one arm's reads can't be paired.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unpaired {
    /// The sides differ in read count, or the count is odd.
    Counts {
        /// Reads on the before side.
        before: usize,
        /// Reads on the after side.
        after: usize,
    },
    /// A before read is zero, so its change has no value.
    ZeroBefore,
    /// Neither side has a read.
    Empty,
}

impl fmt::Display for Unpaired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Counts { before, after } => write!(f, "{before} before and {after} after reads"),
            Self::ZeroBefore => f.write_str("a before read is zero"),
            Self::Empty => f.write_str("no median for empty data"),
        }
    }
}

impl std::error::Error for Unpaired {}

/// Why a sink-only arm can't be taken off its arm.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetError {
    /// The sink-only arm is the workload's control, which is never subtracted.
    Control {
        /// The sink-only arm's id.
        sink: String,
    },
    /// The sink-only arm read a different number of times on a side.
    Reads {
        /// The sink-only arm's id.
        sink: String,
        /// The side.
        side: String,
        /// Its reads there.
        got: usize,
        /// The arm's reads there.
        want: usize,
    },
    /// A read is at or below the sink-only arm's read from the same run.
    AtOrBelow {
        /// The sink-only arm's id.
        sink: String,
        /// The side.
        side: String,
    },
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control { sink } => write!(f, "sink arm {sink} is the workload's control"),
            Self::Reads {
                sink,
                side,
                got,
                want,
            } => write!(f, "sink arm {sink} has {got} of {want} reads on {side}"),
            Self::AtOrBelow { sink, side } => {
                write!(f, "{side} reads at or below sink arm {sink}")
            }
        }
    }
}

impl std::error::Error for NetError {}

/// The median, the mean of the middle two for an even count, `None` for no values.
///
/// The middle two are summed and halved as Python's `statistics.median` does: `f64::midpoint`
/// differs near the ends of the range, and a tie at three places then prints differently.
#[must_use]
pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    // A stable sort that keeps equal values in place, as Python's does, so -0.0 and 0.0 keep order.
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let half = sorted.len() / 2;
    let upper = *sorted.get(half)?;
    if sorted.len().is_multiple_of(2) {
        let lower = *sorted.get(half.checked_sub(1)?)?;
        #[allow(
            clippy::manual_midpoint,
            reason = "Python's median sums and halves, and the medians must agree to the bit"
        )]
        Some((lower + upper) / 2.0)
    } else {
        Some(upper)
    }
}

/// The first least and first greatest of `values`, as Python's `min` and `max` pick them.
fn range(values: &[f64]) -> Option<(f64, f64)> {
    let (&first, rest) = values.split_first()?;
    Some(rest.iter().fold((first, first), |(low, high), &value| {
        (
            if value < low { value } else { low },
            if value > high { value } else { high },
        )
    }))
}

/// `100 x (max - min) / median` in percent: a noise floor over same-binary reads, or a build floor
/// over the medians of rebuilds. `None` for no values or a zero median.
#[must_use]
pub fn spread_pct(values: &[f64]) -> Option<f64> {
    let middle = median(values)?;
    if middle == 0.0 {
        return None;
    }
    let (low, high) = range(values)?;
    Some(100.0 * (high - low) / middle)
}

/// The larger of two floors, `None` only when both are.
#[must_use]
pub fn larger(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b > a { b } else { a }),
        (a, b) => a.or(b),
    }
}

/// The noise floor a row is judged against: at least [`COUNT_FLOOR`] for an instruction count, as
/// measured for any other metric.
#[must_use]
pub const fn judged_noise(noise: f64, counts: bool) -> f64 {
    if counts {
        noise.max(COUNT_FLOOR)
    } else {
        noise
    }
}

/// One pair's change in percent: `100 x (after - before) / before`.
///
/// # Errors
///
/// [`Unpaired::ZeroBefore`] for a zero before read.
pub fn change(before: f64, after: f64) -> Result<f64, Unpaired> {
    if before == 0.0 {
        return Err(Unpaired::ZeroBefore);
    }
    Ok(100.0 * (after - before) / before)
}

/// Whether the pairs' halves split.
///
/// The median of the first pair of each block and that of the second differ by more than `noise`.
/// A steady drift and interference on one read a block both move the halves apart, and the reads
/// can't tell which.
#[must_use]
pub fn split(pairs: &[f64], noise: f64) -> bool {
    let first: Vec<f64> = pairs.iter().copied().step_by(2).collect();
    let second: Vec<f64> = pairs.iter().copied().skip(1).step_by(2).collect();
    match (median(&first), median(&second)) {
        (Some(first), Some(second)) => (first - second).abs() > noise,
        _ => false,
    }
}

/// One arm's pair changes from its ABBA reads, in percent.
#[derive(Clone, Debug, PartialEq)]
pub struct Deltas {
    pairs: Vec<f64>,
    median: f64,
    low: f64,
    high: f64,
    split: bool,
}

impl Deltas {
    /// The pair changes in run order, two a block.
    #[must_use]
    pub fn pairs(&self) -> &[f64] {
        &self.pairs
    }

    /// The median change.
    #[must_use]
    pub const fn median(&self) -> f64 {
        self.median
    }

    /// The least change.
    #[must_use]
    pub const fn low(&self) -> f64 {
        self.low
    }

    /// The greatest change.
    #[must_use]
    pub const fn high(&self) -> f64 {
        self.high
    }

    /// Whether the halves split against the noise floor the pairs were made with.
    #[must_use]
    pub const fn split(&self) -> bool {
        self.split
    }
}

/// One arm's pair changes from reads taken in ABBA blocks, the halves judged against `noise`.
///
/// # Errors
///
/// The sides differ in read count, the count is odd or zero, or a before read is zero.
pub fn abba_deltas(before: &[f64], after: &[f64], noise: f64) -> Result<Deltas, Unpaired> {
    if before.len() != after.len() || !before.len().is_multiple_of(2) {
        return Err(Unpaired::Counts {
            before: before.len(),
            after: after.len(),
        });
    }
    let pairs = before
        .iter()
        .zip(after)
        .map(|(&before, &after)| change(before, after))
        .collect::<Result<Vec<f64>, Unpaired>>()?;
    let (Some(median), Some((low, high))) = (median(&pairs), range(&pairs)) else {
        return Err(Unpaired::Empty);
    };
    let split = split(&pairs, noise);
    Ok(Deltas {
        pairs,
        median,
        low,
        high,
        split,
    })
}

/// The regression and win bands' verdict on one row's pair changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Band {
    /// The whole range sits below zero by more than the larger of the noise and build floors.
    Win,
    /// The range clears the noise floor downward, but with no build floor no win is claimed.
    WinUnproven,
    /// The max change is under +2%.
    Pass,
    /// The min change is at or over +5%: reworked or opt-in.
    Rework,
    /// The min change is at or over +2%.
    OwnersCall,
    /// The range crosses a threshold.
    Inconclusive,
}

impl fmt::Display for Band {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Win => "win",
            Self::WinUnproven => "pass, win unproven (no build floor)",
            Self::Pass => "pass",
            Self::Rework => "rework",
            Self::OwnersCall => "owner's call",
            Self::Inconclusive => "inconclusive",
        })
    }
}

/// The band of `pairs` against the noise floor and the build floor, if one was measured. No pairs is
/// inconclusive.
#[must_use]
pub fn band(pairs: &[f64], noise: f64, build: Option<f64>) -> Band {
    let Some((low, high)) = range(pairs) else {
        return Band::Inconclusive;
    };
    if high < -noise.max(build.unwrap_or(0.0)) {
        return if build.is_some() {
            Band::Win
        } else {
            Band::WinUnproven
        };
    }
    if high < PASS_BELOW {
        Band::Pass
    } else if low >= REWORK_FROM {
        Band::Rework
    } else if low >= PASS_BELOW {
        Band::OwnersCall
    } else {
        Band::Inconclusive
    }
}

/// The floor a row is judged against: an arm's noise floor, or a net row's net floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Floor {
    /// A whole or sink row's noise floor.
    Noise,
    /// A net row's net floor.
    Net,
}

impl fmt::Display for Floor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Noise => "noise floor",
            Self::Net => "net floor",
        })
    }
}

/// A row's judgement before any rule qualifies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Judgement {
    /// The band.
    Band(Band),
    /// The halves split, so the row reruns.
    Split,
    /// No floor was measured, so the split and the win can't be judged. A missing floor is never 0.
    FloorMissing(Floor),
}

impl fmt::Display for Judgement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Band(band) => band.fmt(f),
            Self::Split => f.write_str(SPLIT),
            Self::FloorMissing(floor) => write!(f, "inconclusive ({floor} missing)"),
        }
    }
}

/// The judgement of `pairs`: no floor, then the split, then the band.
#[must_use]
pub fn judge(pairs: &[f64], noise: Option<f64>, build: Option<f64>, floor: Floor) -> Judgement {
    let Some(noise) = noise else {
        return Judgement::FloorMissing(floor);
    };
    if split(pairs, noise) {
        Judgement::Split
    } else {
        Judgement::Band(band(pairs, noise, build))
    }
}

/// Whether a row is gated, and the floors that ungate it.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Gate {
    /// Gated.
    Gated,
    /// Gated, with no build floor measured.
    GatedNoBuildFloor,
    /// A floor over [`GATE_FLOOR`]: each one over it, `None` for one at or under it.
    Ungated {
        /// The noise floor, when over the line.
        noise: Option<f64>,
        /// The build floor, when over the line.
        build: Option<f64>,
    },
    /// No noise floor was measured.
    UngatedNoNoiseFloor,
    /// A net row's net floor over [`GATE_FLOOR`].
    UngatedNet(f64),
}

impl Gate {
    /// Whether the row is gated.
    #[must_use]
    pub const fn is_gated(&self) -> bool {
        matches!(self, Self::Gated | Self::GatedNoBuildFloor)
    }
}

impl fmt::Display for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gated => f.write_str("gated"),
            Self::GatedNoBuildFloor => f.write_str("gated (no build floor)"),
            Self::Ungated { noise, build } => {
                let over: Vec<String> = [("noise", noise), ("build", build)]
                    .into_iter()
                    .filter_map(|(name, floor)| floor.map(|v| format!("{name} floor {v:.3}%")))
                    .collect();
                write!(f, "ungated ({} over {GATE_FLOOR}%)", over.join(" and "))
            }
            Self::UngatedNoNoiseFloor => f.write_str("ungated (no noise floor)"),
            Self::UngatedNet(net) => write!(f, "ungated (net floor {net:.3}% over {GATE_FLOOR}%)"),
        }
    }
}

/// The gate on a row's full-precision floors. A net row is gated on its net floor alone.
#[must_use]
pub fn gate(noise: Option<f64>, build: Option<f64>, net: Option<f64>) -> Gate {
    let gated = if build.is_some() {
        Gate::Gated
    } else {
        Gate::GatedNoBuildFloor
    };
    if let Some(net) = net {
        return if net > GATE_FLOOR {
            Gate::UngatedNet(net)
        } else {
            gated
        };
    }
    let over = |floor: Option<f64>| floor.filter(|&value| value > GATE_FLOOR);
    let (noise_over, build_over) = (over(noise), over(build));
    if noise_over.is_some() || build_over.is_some() {
        Gate::Ungated {
            noise: noise_over,
            build: build_over,
        }
    } else if noise.is_none() {
        Gate::UngatedNoNoiseFloor
    } else {
        gated
    }
}

/// Whether a row's metric counts instructions, which alone get net rows. No metric, or an empty one,
/// is instructions.
#[must_use]
pub fn counts_instructions(metric: Option<&str>) -> bool {
    metric
        .filter(|metric| !metric.is_empty())
        .unwrap_or("instructions")
        .contains("instructions")
}

/// Each side's reads less the sink-only arm's read from the same run, so a fixed sink cost doesn't
/// shrink the percentage. A side the arm didn't read stays empty.
///
/// # Errors
///
/// The sink-only arm is the workload's control, read a different number of times on a side, or
/// reads at or above the arm. The first failing side, in the order given, is named.
pub fn net_reads(
    sink: &str,
    sink_is_control: bool,
    sides: &[(&str, &[f64], &[f64])],
) -> Result<Vec<Vec<f64>>, NetError> {
    if sink_is_control {
        return Err(NetError::Control {
            sink: sink.to_owned(),
        });
    }
    sides
        .iter()
        .map(|&(side, arm, sunk)| {
            if arm.is_empty() {
                return Ok(Vec::new());
            }
            if sunk.len() != arm.len() {
                return Err(NetError::Reads {
                    sink: sink.to_owned(),
                    side: side.to_owned(),
                    got: sunk.len(),
                    want: arm.len(),
                });
            }
            let net: Vec<f64> = arm.iter().zip(sunk).map(|(a, s)| a - s).collect();
            if net.iter().any(|&value| value <= 0.0) {
                return Err(NetError::AtOrBelow {
                    sink: sink.to_owned(),
                    side: side.to_owned(),
                });
            }
            Ok(net)
        })
        .collect()
}

/// One row's floors, in percent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Floors {
    /// The spread of this run's after reads.
    pub measured: Option<f64>,
    /// The noise floor the baseline committed.
    pub committed: Option<f64>,
    /// The larger of the two, which gates and judges the row.
    pub gate: Option<f64>,
    /// The spread of the medians of the before build and each floor rebuild.
    pub build: Option<f64>,
}

impl Floors {
    /// The floors of an arm from its after reads, the baseline's committed floor and its build paths:
    /// the before build first, then each floor rebuild, each with the reads it should have. The build
    /// floor needs at least one rebuild and every path read in full.
    #[must_use]
    pub fn new(after: &[f64], committed: Option<f64>, builds: &[(&[f64], usize)]) -> Self {
        let measured = spread_pct(after);
        let full = builds.len() > 1 && builds.iter().all(|(reads, want)| reads.len() == *want);
        let build = if full {
            let medians: Option<Vec<f64>> = builds.iter().map(|(reads, _)| median(reads)).collect();
            medians.as_deref().and_then(spread_pct)
        } else {
            None
        };
        Self {
            measured,
            committed,
            gate: larger(measured, committed),
            build,
        }
    }

    /// The larger of the gate floor and the build floor.
    #[must_use]
    pub fn larger(&self) -> Option<f64> {
        larger(self.gate, self.build)
    }
}

/// A net row's floor in percent of the net count, `None` when either arm has no floor.
///
/// Each arm's larger floor is turned into instructions and the two summed, a worst-case bound. A
/// 200-instruction arm and a 100-instruction sink, each at 0.5%, give 1.5 on a net of 100, a 1.5%
/// floor.
#[must_use]
#[allow(
    clippy::suboptimal_flops,
    reason = "mul_add rounds once where hyperi-ci rounds twice, and the floors must agree to the bit"
)]
pub fn net_floor(
    arm: &Floors,
    sink: &Floors,
    arm_count: f64,
    sink_count: f64,
    net_count: f64,
) -> Option<f64> {
    Some((arm.larger()? * arm_count + sink.larger()? * sink_count) / net_count)
}

/// A percent to three places, as a row prints a delta or a floor, empty for none.
#[must_use]
pub fn pct(value: Option<f64>) -> String {
    value.map_or_else(String::new, |value| format!("{value:.3}"))
}

/// The median of `values` to one place, as a row prints its before and after, empty for none.
#[must_use]
pub fn median_text(values: &[f64]) -> String {
    median(values).map_or_else(String::new, |value| format!("{value:.1}"))
}

/// A number a row printed, NaN for empty text, which every rule's comparison then fails.
fn printed(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

/// Whether a verdict makes a new baseline, which no later rule qualifies.
#[must_use]
pub fn new_baseline(verdict: &str) -> bool {
    verdict.starts_with(INCOMPARABLE) || verdict.starts_with(RESCHEDULED)
}

/// Whether a verdict claims a win, alone or qualified.
#[must_use]
pub fn is_win(verdict: &str) -> bool {
    verdict.starts_with("win") || verdict.contains("(win")
}

/// What a row is: an arm's whole count, the count less its sink-only arm, or a sink-only arm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RowKind {
    /// The arm's whole count.
    #[default]
    Whole,
    /// The arm's count less its sink-only arm's.
    Net,
    /// A sink-only arm's count.
    Sink,
}

impl RowKind {
    /// The kind as a table writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Whole => "whole",
            Self::Net => "net",
            Self::Sink => "sink",
        }
    }
}

/// A pinned CPU an observed row recorded, with its ticks over the counted interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cpu {
    /// The pinned CPU.
    pub cpu: usize,
    /// Its SMT sibling, `None` without SMT.
    pub sibling_cpu: Option<usize>,
    /// The pinned CPU's ticks over the interval.
    pub interval_ticks: u64,
    /// The sibling's busy ticks over it, `None` without a sibling.
    pub sibling_busy_ticks: Option<u64>,
}

impl Cpu {
    /// A pinned CPU's reading.
    #[must_use]
    pub const fn new(
        cpu: usize,
        sibling_cpu: Option<usize>,
        interval_ticks: u64,
        sibling_busy_ticks: Option<u64>,
    ) -> Self {
        Self {
            cpu,
            sibling_cpu,
            interval_ticks,
            sibling_busy_ticks,
        }
    }
}

/// One read's pinned CPUs: `None` for a read with no observed row, empty for an observed row that
/// recorded none.
pub type ReadCpus = Option<Vec<Cpu>>;

/// A read's host, each part by name. An empty part is unreadable.
pub type Host = BTreeMap<String, String>;

/// The busy ticks a sibling may have over a read: 1% of its ticks, at least 2.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "tick counts sit far below 2^53, where u64 to f64 is exact"
)]
pub fn sibling_limit(interval_ticks: u64) -> f64 {
    (SIBLING_SHARE * interval_ticks as f64).max(SIBLING_TICKS)
}

/// What one arm's reads show on their pinned CPUs, as the sides they show it on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TickCheck {
    /// A read has no observed row, so the rules don't apply to it.
    pub unread: Vec<Side>,
    /// An observed row recorded no pinned CPU.
    pub unsampled: Vec<Side>,
    /// A read spans under [`MIN_TICKS`].
    pub short: Vec<Side>,
    /// A sibling was busy past [`sibling_limit`].
    pub busy: Vec<Side>,
    /// A short read's sibling was busy, within its limit.
    pub light: Vec<Side>,
    /// A pinned CPU has no SMT sibling, so its check was skipped.
    pub no_sibling: bool,
    /// A read too short for its CPU time on an arm [`TickCheck::insensitive`] exempts.
    pub void: Vec<Side>,
}

impl TickCheck {
    /// The check on an instruction count that interference can't move: a short read voids the CPU
    /// time alone, and a busy sibling voids nothing.
    #[must_use]
    pub fn insensitive(self) -> Self {
        Self {
            unread: self.unread,
            unsampled: self.unsampled,
            no_sibling: self.no_sibling,
            void: self.short,
            ..Self::default()
        }
    }
}

/// What each side's reads show on their pinned CPUs.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "tick counts sit far below 2^53, where u64 to f64 is exact"
)]
pub fn check_ticks(reads: &[(Side, &[ReadCpus])]) -> TickCheck {
    let mut found = TickCheck::default();
    for &(side, side_reads) in reads {
        let mut flags = [false; 5];
        for cpus in side_reads {
            let Some(cpus) = cpus else {
                flags[0] = true;
                continue;
            };
            if cpus.is_empty() {
                flags[1] = true;
                continue;
            }
            let short = cpus.iter().any(|cpu| cpu.interval_ticks < MIN_TICKS);
            flags[2] |= short;
            for cpu in cpus {
                if cpu.sibling_cpu.is_none() {
                    found.no_sibling = true;
                    continue;
                }
                let busy = cpu.sibling_busy_ticks.unwrap_or(0);
                if busy as f64 > sibling_limit(cpu.interval_ticks) {
                    flags[3] = true;
                } else if busy > 0 && short {
                    flags[4] = true;
                }
            }
        }
        let lists = [
            &mut found.unread,
            &mut found.unsampled,
            &mut found.short,
            &mut found.busy,
            &mut found.light,
        ];
        for (flag, list) in flags.into_iter().zip(lists) {
            if flag {
                list.push(side);
            }
        }
    }
    found
}

/// Whether a side observed rows and none recorded a pinned CPU. A harness that writes `cpus` writes
/// them on every observed row, so such a side was built with an older harness.
pub fn predates_cpus<'a>(reads: impl IntoIterator<Item = &'a ReadCpus>) -> bool {
    let mut observed = false;
    for cpus in reads.into_iter().flatten() {
        if !cpus.is_empty() {
            return false;
        }
        observed = true;
    }
    observed
}

fn sides(sides: &[Side]) -> String {
    sides
        .iter()
        .map(|side| side.as_str())
        .collect::<Vec<&str>>()
        .join(" and ")
}

/// What the tick rules make of an arm.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TickRules {
    /// The verdict that replaces the row's, when its reads can't be trusted.
    pub reason: Option<String>,
    /// What the row's verdict gains when it stands but stays provisional, else empty.
    pub provisional: &'static str,
    /// Notes for the row's status.
    pub notes: Vec<String>,
}

/// The tick rules on an arm's reads, with its sink-only arm's where a net row is judged. A sink-only
/// arm's short read doesn't make it inconclusive.
#[must_use]
pub fn tick_rules(own: &TickCheck, replay: Option<&TickCheck>, sink_only: bool) -> TickRules {
    let mut reasons: Vec<String> = Vec::new();
    if !own.unsampled.is_empty() {
        reasons.push(format!(
            "an observed row without cpus on {}",
            sides(&own.unsampled)
        ));
    }
    if !own.short.is_empty() && !sink_only {
        reasons.push(format!(
            "a read under {MIN_TICKS} ticks on {}, raise N to span {}",
            sides(&own.short),
            2 * MIN_TICKS
        ));
    }
    if !own.busy.is_empty() {
        reasons.push(format!("sibling busy on {}", sides(&own.busy)));
    }
    let mut provisional = "";
    let mut no_sibling = own.no_sibling;
    if let Some(replay) = replay {
        no_sibling |= replay.no_sibling;
        if !replay.unsampled.is_empty() {
            reasons.push(format!(
                "a sink arm observed row without cpus on {}",
                sides(&replay.unsampled)
            ));
        }
        if !replay.busy.is_empty() {
            reasons.push(format!("sink arm sibling busy on {}", sides(&replay.busy)));
        }
        if !replay.light.is_empty() && replay.busy.is_empty() {
            provisional = PROVISIONAL;
        }
    }
    let mut notes = Vec::new();
    if !own.unread.is_empty() {
        notes.push(format!(
            "tick rules not applied on {}: no observed row",
            sides(&own.unread)
        ));
    }
    if no_sibling {
        notes.push("sibling check skipped: no SMT sibling".to_owned());
    }
    if !own.void.is_empty() {
        notes.push("short read: CPU-time void".to_owned());
    }
    TickRules {
        reason: (!reasons.is_empty())
            .then(|| format!("inconclusive ({}, rerun)", reasons.join("; "))),
        provisional,
        notes,
    }
}

/// One side's reads of an arm, side by side in run order: each read's pinned CPUs and host.
#[derive(Clone, Copy, Debug)]
pub struct SideReads<'a> {
    /// The side.
    pub side: Side,
    /// Each read's pinned CPUs.
    pub cpus: &'a [ReadCpus],
    /// Each read's host, `None` where its observed row has none.
    pub hosts: &'a [Option<Host>],
}

/// Why an arm's hosts make it inconclusive, empty when they don't: an unreadable part, or an
/// observed row with `cpus` and no host. A read with neither ran on the job's host.
#[must_use]
pub fn host_rules(reads: &[SideReads<'_>]) -> Vec<String> {
    let mut unreadable: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut missing: Vec<Side> = Vec::new();
    for read in reads {
        for (cpus, host) in read.cpus.iter().zip(read.hosts) {
            if let Some(host) = host {
                let parts = unreadable.entry(read.side.as_str()).or_default();
                for (part, got) in host {
                    if got.is_empty() && !parts.contains(&part.as_str()) {
                        parts.push(part);
                    }
                }
            } else if cpus.as_ref().is_some_and(|cpus| !cpus.is_empty())
                && !missing.contains(&read.side)
            {
                missing.push(read.side);
            }
        }
    }
    let mut reasons: Vec<String> = unreadable
        .into_iter()
        .filter(|(_, parts)| !parts.is_empty())
        .map(|(side, mut parts)| {
            parts.sort_unstable();
            format!("host unreadable ({}) on {side}", parts.join(", "))
        })
        .collect();
    if !missing.is_empty() {
        missing.sort_by_key(|side| side.as_str());
        reasons.push(format!(
            "an observed row with cpus but no host on {}",
            sides(&missing)
        ));
    }
    reasons
}

/// What [`Line::apply_ticks`] reads of one arm.
#[derive(Clone, Copy, Debug)]
pub struct ArmTicks<'a> {
    /// The compared sides: before and after, or after alone on a first baseline.
    pub sides: &'a [SideReads<'a>],
    /// The sink-only arm's pinned CPUs on those sides, where the row is a net row.
    pub replay: Option<&'a [(Side, &'a [ReadCpus])]>,
    /// The sides where no observed row of any arm recorded `cpus`.
    pub predating: &'a [Side],
    /// The arm is another arm's sink-only arm.
    pub sink_only: bool,
}

/// What a comparison table holds of one row, each number as the text it prints.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Line {
    /// The arm's id.
    pub id: String,
    /// What the row is.
    pub kind: RowKind,
    /// What happened to the arm, and the notes the rules add.
    pub status: String,
    /// The verdict.
    pub verdict: String,
    /// The row counts instructions, so a whole or sink row's noise floor reads as at least
    /// [`COUNT_FLOOR`] wherever a rule compares with it.
    pub counts: bool,
    /// Both sides declare the arm `interference_sensitive: false`, so [`TickCheck::insensitive`]
    /// holds for its instruction count.
    pub insensitive: bool,
    /// The arm's iterations.
    pub n: String,
    /// The before reads' median, to one place.
    pub before: String,
    /// The after reads' median, to one place.
    pub after: String,
    /// The median pair change, to three places.
    pub delta_pct: String,
    /// The least pair change.
    pub delta_min: String,
    /// The greatest pair change.
    pub delta_max: String,
    /// Each pair change in run order, comma-separated.
    pub pairs: String,
    /// The recheck's median pair change.
    pub recheck_delta_pct: String,
    /// The sink-only arm a net row subtracts.
    pub sink_arm: String,
    /// The gate floor, to three places.
    pub noise_floor: String,
    /// The build floor.
    pub build_floor: String,
    /// A net row's net floor.
    pub net_floor: String,
    /// The before side's view id.
    pub view_id_before: String,
    /// The after side's view id.
    pub view_id_after: String,
}

impl Line {
    /// A row of `kind` for the arm `id`, with `status` so far.
    #[must_use]
    pub fn new(id: &str, kind: RowKind, status: &str) -> Self {
        Self {
            id: id.to_owned(),
            kind,
            status: status.to_owned(),
            ..Self::default()
        }
    }

    /// Judge the before and after reads into the row: its verdict, before median and delta columns.
    ///
    /// A net row passes [`Floor::Net`] and its net floor as `noise`, and as `build` too where the arm
    /// has a build floor, as hyperi-ci judges it.
    ///
    /// # Errors
    ///
    /// The reads don't pair ([`abba_deltas`]), and the row is left as it was.
    pub fn judge(
        &mut self,
        before: &[f64],
        after: &[f64],
        noise: Option<f64>,
        build: Option<f64>,
        floor: Floor,
    ) -> Result<Judgement, Unpaired> {
        let deltas = abba_deltas(before, after, noise.unwrap_or(0.0))?;
        let judgement = judge(deltas.pairs(), noise, build, floor);
        self.verdict = judgement.to_string();
        self.before = median_text(before);
        self.delta_pct = pct(Some(deltas.median()));
        self.delta_min = pct(Some(deltas.low()));
        self.delta_max = pct(Some(deltas.high()));
        self.pairs = deltas
            .pairs()
            .iter()
            .map(|&pair| pct(Some(pair)))
            .collect::<Vec<String>>()
            .join(",");
        Ok(judgement)
    }

    /// The owner's dispositions a judged row takes. View ids that differ leave a net row's verdict
    /// standing and a whole row not judged. Otherwise a non-resettable arm whose printed median is at
    /// or over +1% goes to the owner, because a sink can dilute a regression under the bands.
    /// `resettable` is the arm's reported flag, and only `Some(false)` counts.
    pub fn dispositions(&mut self, resettable: Option<bool>) {
        if self.view_id_before != self.view_id_after {
            let shown = if self.kind == RowKind::Net {
                self.verdict.as_str()
            } else {
                "not judged"
            };
            self.verdict = format!("{shown} (view ids differ, owner's disposition)");
        } else if resettable == Some(false) {
            let median = printed(&self.delta_pct);
            if median >= NON_RESETTABLE_FROM {
                self.verdict = format!(
                    "{} (non-resettable, median {median:+.3}% at or over +{NON_RESETTABLE_FROM}%, \
                     owner's disposition)",
                    self.verdict
                );
            }
        }
    }

    /// What `reads` show on their pinned CPUs, as the row's arm and metric take it.
    fn ticks_of(&self, reads: &[(Side, &[ReadCpus])]) -> TickCheck {
        let found = check_ticks(reads);
        if self.insensitive && self.counts {
            found.insensitive()
        } else {
            found
        }
    }

    /// The tick and host rules on the row. A side whose harness predates `cpus` is left out of the
    /// tick checks, and a row read there that doesn't count instructions isn't judged. An unreadable
    /// or missing host makes the row inconclusive whatever the ticks show. Returns whether the
    /// verdict was left provisional.
    pub fn apply_ticks(&mut self, ticks: &ArmTicks<'_>) -> bool {
        let hosts = host_rules(ticks.sides);
        let old: Vec<Side> = ticks
            .sides
            .iter()
            .map(|read| read.side)
            .filter(|side| ticks.predating.contains(side))
            .collect();
        let own: Vec<(Side, &[ReadCpus])> = ticks
            .sides
            .iter()
            .filter(|read| !old.contains(&read.side))
            .map(|read| (read.side, read.cpus))
            .collect();
        let replay = ticks.replay.map(|replay| {
            let kept: Vec<(Side, &[ReadCpus])> = replay
                .iter()
                .filter(|(side, _)| !old.contains(side))
                .copied()
                .collect();
            self.ticks_of(&kept)
        });
        let mut rules = tick_rules(&self.ticks_of(&own), replay.as_ref(), ticks.sink_only);
        if !old.is_empty() {
            rules.notes.insert(
                0,
                format!("no tick data: harness predates cpus on {}", sides(&old)),
            );
        }
        if !rules.notes.is_empty() {
            self.status = format!("{} ({})", self.status, rules.notes.join("; "));
        }
        let mut left = false;
        if let Some(reason) = rules.reason {
            self.verdict = reason;
        } else if !rules.provisional.is_empty() && !self.verdict.is_empty() {
            self.verdict.push_str(rules.provisional);
            left = true;
        }
        if !old.is_empty() && !self.counts {
            "not judged (no tick data: harness predates cpus)".clone_into(&mut self.verdict);
            left = false;
        }
        if !hosts.is_empty() {
            self.verdict = format!("inconclusive ({})", hosts.join("; "));
            left = false;
        }
        left
    }

    /// The larger floor a judged row's printed median is near, else `None`: past its larger floor
    /// (noise or build) and under twice its build floor. A net row reads its net floor for both. A row
    /// with no build floor, or no floor it is gated on, is never near.
    #[must_use]
    pub fn near_floor(&self) -> Option<f64> {
        if self.delta_pct.is_empty() || self.build_floor.is_empty() {
            return None;
        }
        if self.verdict.starts_with("inconclusive")
            || self.verdict.starts_with("not judged")
            || new_baseline(&self.verdict)
        {
            return None;
        }
        let (floor, build, counts) = if self.kind == RowKind::Net {
            (&self.net_floor, &self.net_floor, false)
        } else {
            (&self.noise_floor, &self.build_floor, self.counts)
        };
        if floor.is_empty() {
            return None;
        }
        let build = printed(build);
        let larger = judged_noise(printed(floor), counts).max(build);
        let median = printed(&self.delta_pct).abs();
        (larger < median && median < 2.0 * build).then_some(larger)
    }

    /// Mark a row near its build floor when there are no recheck rebuilds to settle it.
    pub fn mark_near(&mut self) {
        self.verdict = format!("{NEAR_FLOOR} ({})", self.verdict);
    }

    /// Settle a row near its build floor from one more ABBA pass on fresh rebuilds, the halves judged
    /// against `larger`, the floor [`Line::near_floor`] returned.
    pub fn recheck(&mut self, reads: &Recheck<'_>, larger: f64) {
        let paired = match reads.sink {
            Some((sink_before, sink_after)) => net_reads(
                &self.sink_arm,
                false,
                &[
                    ("before", reads.before, sink_before),
                    ("after", reads.after, sink_after),
                ],
            )
            .map_err(|why| why.to_string())
            .and_then(|net| match net.as_slice() {
                [before, after] => {
                    abba_deltas(before, after, larger).map_err(|why| why.to_string())
                }
                _ => Err("a recheck reads two sides".to_owned()),
            }),
            None => abba_deltas(reads.before, reads.after, larger).map_err(|why| why.to_string()),
        };
        let deltas = match paired {
            Ok(deltas) => deltas,
            Err(why) => {
                self.verdict = format!("inconclusive (recheck: {why})");
                return;
            }
        };
        self.recheck_delta_pct = pct(Some(deltas.median()));
        let own = self.ticks_of(&[(Side::Before, reads.cpus[0]), (Side::After, reads.cpus[1])]);
        let sink = reads
            .sink_cpus
            .map(|[before, after]| self.ticks_of(&[(Side::Before, before), (Side::After, after)]));
        let rules = tick_rules(&own, sink.as_ref(), self.kind == RowKind::Sink);
        if let Some(reason) = rules.reason {
            self.verdict = reason.replacen("inconclusive (", "inconclusive (recheck: ", 1);
        } else if deltas.split() {
            "inconclusive (recheck halves split, rerun)".clone_into(&mut self.verdict);
        } else {
            self.verdict = recheck_verdict(
                printed(&self.delta_pct),
                deltas.median(),
                larger,
                &self.verdict,
            );
        }
    }

    /// Print a row's warm-count rise, and hold a win the rise could have bought: one past
    /// [`WARM_RISE_SHARE`] of the counted saving (the divisor times the printed per-operation change),
    /// or a harness arm's unknown warm count. `rise` is [`warm_rise`]'s.
    pub fn warm_check(&mut self, rise: Option<f64>, harness: bool) {
        let win = is_win(&self.verdict);
        let Some(rise) = rise else {
            if win && harness {
                self.verdict
                    .push_str(" (warm count unknown, owner's disposition)");
            }
            return;
        };
        if rise <= 0.0 {
            return;
        }
        self.status = format!("{} (warm-count rise {rise:+.0})", self.status);
        if !win {
            return;
        }
        let saving = printed(&self.n) * printed(&self.before) * -printed(&self.delta_pct) / 100.0;
        if rise > WARM_RISE_SHARE * saving {
            self.verdict = format!(
                "{} (warm-count rise over {:.0}% of the {saving:.0} saved, owner's disposition)",
                self.verdict,
                WARM_RISE_SHARE * 100.0
            );
        }
    }
}

/// The reads one more ABBA pass took on fresh rebuilds of both revisions, for [`Line::recheck`].
#[derive(Clone, Copy, Debug)]
pub struct Recheck<'a> {
    /// The arm's before reads.
    pub before: &'a [f64],
    /// The arm's after reads.
    pub after: &'a [f64],
    /// A net row's sink-only arm's before and after reads.
    pub sink: Option<(&'a [f64], &'a [f64])>,
    /// The arm's pinned CPUs on each read, before then after.
    pub cpus: [&'a [ReadCpus]; 2],
    /// A net row's sink-only arm's pinned CPUs, before then after.
    pub sink_cpus: Option<[&'a [ReadCpus]; 2]>,
}

/// A near-floor row's verdict from its recheck: inside the larger floor is neutral, clearing it the
/// way `first` went keeps `verdict`, and clearing it the other way is inconclusive. There's no
/// second recheck.
#[must_use]
pub fn recheck_verdict(first: f64, second: f64, larger: f64, verdict: &str) -> String {
    if second.abs() <= larger {
        RECHECK_NEUTRAL.to_owned()
    } else if (second > 0.0) == (first > 0.0) {
        verdict.to_owned()
    } else {
        RECHECK_REVERSED.to_owned()
    }
}

/// A build floor a reversed recheck raised.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FloorRaise {
    /// The arm.
    pub arm: String,
    /// Its row: whole, or sink for a sink-only arm.
    pub kind: RowKind,
    /// The floor before, to three places, empty when it had none.
    pub from: String,
    /// The floor now.
    pub to: String,
    /// [`FLOOR_RAISED`].
    pub reason: &'static str,
}

/// Remeasure the build floor of every arm a reversed recheck read, and return one raise an arm
/// whose floor rose.
///
/// A whole or sink row read its own arm, and a net row its arm and its sink-only arm. `paths` gives
/// an arm's reads on each before build the run read (the before side, each floor rebuild, the
/// recheck's before), and the floor is their medians' spread. Each arm's floor becomes the larger of
/// its own and that, never lower, and each reversed row's status says which. `sinks` are the
/// sink-only arms.
pub fn floor_raises(
    lines: &mut [Line],
    paths: impl Fn(&str) -> Vec<Vec<f64>>,
    sinks: &[&str],
) -> Vec<FloorRaise> {
    let mut used: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, line) in lines.iter().enumerate() {
        if line.verdict != RECHECK_REVERSED {
            continue;
        }
        used.entry(line.id.clone()).or_default().push(index);
        if line.kind == RowKind::Net && !line.sink_arm.is_empty() {
            used.entry(line.sink_arm.clone()).or_default().push(index);
        }
    }
    let current: HashMap<&str, &str> = lines
        .iter()
        .filter(|line| line.kind != RowKind::Net && !line.build_floor.is_empty())
        .map(|line| (line.id.as_str(), line.build_floor.as_str()))
        .collect();
    let mut raises = Vec::new();
    let mut notes: Vec<(usize, String)> = Vec::new();
    for (arm, rows) in used {
        // A path with no reads has no median, so the remeasure needs every path read.
        let medians: Option<Vec<f64>> = paths(&arm).iter().map(|path| median(path)).collect();
        let note = medians.as_deref().and_then(spread_pct).map_or_else(
            || format!("build floor of {arm} not remeasured (a build path has no reads)"),
            |remeasured| {
                let old = current.get(arm.as_str()).map(|text| printed(text));
                let new = larger(old, Some(remeasured));
                let outcome = if old.is_none() || new > old {
                    raises.push(FloorRaise {
                        arm: arm.clone(),
                        kind: if sinks.contains(&arm.as_str()) {
                            RowKind::Sink
                        } else {
                            RowKind::Whole
                        },
                        from: pct(old),
                        to: pct(new),
                        reason: FLOOR_RAISED,
                    });
                    format!("raised to {}%", pct(new))
                } else {
                    format!("kept at {}%", pct(old))
                };
                format!(
                    "build floor of {arm} remeasured {}%, {outcome}",
                    pct(Some(remeasured))
                )
            },
        );
        notes.extend(rows.into_iter().map(|row| (row, note.clone())));
    }
    for (row, note) in notes {
        if let Some(line) = lines.get_mut(row) {
            line.status = format!("{} ({note})", line.status);
        }
    }
    raises
}

/// Whether a control's printed change moved past its printed noise floor, an empty floor read as 0.
///
/// A count's floor is read as [`judged_noise`] reads it, because two builds of one tree move a
/// count a little while each build's own reads agree exactly.
#[must_use]
pub fn control_drifted(delta_pct: &str, noise_floor: &str, counts: bool) -> bool {
    let floor = if noise_floor.is_empty() {
        0.0
    } else {
        printed(noise_floor)
    };
    !delta_pct.is_empty() && printed(delta_pct).abs() > judged_noise(floor, counts)
}

/// Make every judged verdict but a new baseline's inconclusive when a control row drifted, and
/// return the first control that did.
///
/// A control is a drift check, never subtracted, so a moved control marks the whole comparison.
pub fn control_drift(lines: &mut [Line], controls: &[&str]) -> Option<String> {
    let drifted = lines
        .iter()
        .find(|line| {
            controls.contains(&line.id.as_str())
                && control_drifted(&line.delta_pct, &line.noise_floor, line.counts)
        })?
        .id
        .clone();
    for line in lines {
        if !line.verdict.is_empty() && !new_baseline(&line.verdict) {
            line.verdict = format!("inconclusive (control {drifted} drifted)");
        }
    }
    Some(drifted)
}

/// The warm iteration's count after less before, each side's median, `None` when a read lacks one.
#[must_use]
pub fn warm_rise(before: &[Option<f64>], after: &[Option<f64>]) -> Option<f64> {
    let side = |counts: &[Option<f64>]| -> Option<f64> {
        let known: Option<Vec<f64>> = counts.iter().copied().collect();
        median(&known?)
    };
    Some(side(after)? - side(before)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line judged from `value` reads against 100s, with no build floor and a zero noise floor.
    fn judged(before: &[f64], after: &[f64], noise: Option<f64>, build: Option<f64>) -> Line {
        let mut line = Line::new("W1/a", RowKind::Whole, "ok");
        line.judge(before, after, noise, build, Floor::Noise)
            .expect("paired reads");
        line
    }

    #[test]
    fn a_median_sums_and_halves_the_middle_two_and_keeps_equal_values_in_place() {
        for (values, want) in [
            (&[][..], None),
            (&[3.0][..], Some(3.0)),
            (&[4.0, 1.0][..], Some(2.5)),
            (&[3.0, 1.0, 2.0][..], Some(2.0)),
            (&[0.0, -0.0, 1.0][..], Some(-0.0)),
            (&[-0.0, 0.0, 1.0][..], Some(0.0)),
            (&[f64::MAX, f64::MAX][..], Some(f64::INFINITY)),
        ] {
            assert_eq!(
                median(values).map(f64::to_bits),
                want.map(f64::to_bits),
                "{values:?}"
            );
        }
        for (values, want) in [
            (&[100.0, 102.0, 100.0][..], Some(2.0)),
            (&[0.0, 1.0][..], Some(200.0)),
            (&[-1.0, 1.0][..], None),
            (&[][..], None),
        ] {
            assert_eq!(spread_pct(values), want, "{values:?}");
        }
    }

    #[test]
    fn pairs_come_from_abba_reads_and_halves_past_the_floor_split() {
        let rising = [101.0, 102.0, 103.0, 104.0, 105.0, 106.0];
        let drift = [100.0, 104.0, 100.0, 104.0, 100.0, 104.0];
        let interference = [103.0, 100.0, 103.0, 100.0, 103.0, 100.0];
        // One arm of identical code built twice, perf stat's estimates an iteration on a live host.
        let (built, rebuilt) = (
            [3_467.167_525, 3_467.175_937_5],
            [3_467.173_237_5, 3_467.171_675],
        );
        let spread = larger(spread_pct(&built), spread_pct(&rebuilt)).expect("a spread");
        let floor = |counts| judged_noise(spread, counts);
        let cases: [(&[f64], &[f64], f64, &str, bool, &str); 7] = [
            (&[100.0; 6], &rising, 1.5, "3.500", false, "inconclusive"),
            (&[100.0; 6], &rising, 1.0, "3.500", false, "inconclusive"),
            (&drift, &[102.0; 6], 0.5, "0.038", true, SPLIT),
            (&interference, &[100.0; 6], 0.5, "-1.456", true, SPLIT),
            // Halves 0.10004 apart split on 0.1, though both print 0.100.
            (
                &[100.0; 4],
                &[100.0, 100.10004, 100.0, 100.10004],
                0.1,
                "0.050",
                true,
                SPLIT,
            ),
            // Its 0.00024% spread splits the halves as a timing's floor, but a count's is 0.01%.
            (&built, &rebuilt, floor(false), "0.000", true, SPLIT),
            (&built, &rebuilt, floor(true), "0.000", false, "pass"),
        ];
        for (before, after, noise, median, split, verdict) in cases {
            let deltas = abba_deltas(before, after, noise).expect("paired reads");
            let got = (
                pct(Some(deltas.median())),
                deltas.split(),
                deltas.pairs().len(),
            );
            assert_eq!(got, (median.to_owned(), split, before.len()), "{after:?}");
            assert_eq!(
                judged(before, after, Some(noise), Some(0.1)).verdict,
                verdict
            );
        }
    }

    #[test]
    fn a_missing_floor_is_inconclusive_never_zero() {
        for (noise, floor, verdict) in [
            (None, Floor::Noise, "inconclusive (noise floor missing)"),
            (None, Floor::Net, "inconclusive (net floor missing)"),
            (Some(0.0), Floor::Noise, "win"),
        ] {
            let mut line = Line::default();
            line.judge(&[100.0; 4], &[98.0; 4], noise, Some(0.1), floor)
                .expect("paired reads");
            assert_eq!(
                (line.verdict.as_str(), line.delta_pct.as_str()),
                (verdict, "-2.000")
            );
        }
    }

    #[test]
    fn reads_that_dont_pair_fail_and_leave_the_row() {
        let cases: [(&[f64], &[f64], &str); 4] = [
            (
                &[1.0, 2.0, 3.0],
                &[1.0, 2.0, 3.0],
                "3 before and 3 after reads",
            ),
            (
                &[1.0, 2.0],
                &[1.0, 2.0, 3.0, 4.0],
                "2 before and 4 after reads",
            ),
            (&[0.0, 2.0], &[1.0, 2.0], "a before read is zero"),
            (&[], &[], "no median for empty data"),
        ];
        for (before, after, want) in cases {
            let why = abba_deltas(before, after, 0.0).expect_err("unpaired reads");
            assert_eq!(why.to_string(), want);
            let mut line = Line::new("W1/a", RowKind::Whole, "ok");
            assert!(
                line.judge(before, after, Some(0.0), None, Floor::Noise)
                    .is_err()
            );
            assert_eq!(line, Line::new("W1/a", RowKind::Whole, "ok"));
        }
    }

    #[test]
    fn the_bands_decide_on_full_precision() {
        let cases: [(&[f64], f64, Option<f64>, &str); 15] = [
            (&[1.0, 1.9], 0.1, Some(0.1), "pass"),
            (&[2.0, 4.0], 0.1, Some(0.1), "owner's call"),
            (&[5.1, 9.0], 0.1, Some(0.1), "rework"),
            (&[5.0, 9.0], 0.1, Some(0.1), "rework"),
            (&[2.0, 6.0], 0.1, Some(0.1), "owner's call"),
            (&[4.99, 5.0], 0.1, Some(0.1), "owner's call"),
            (&[1.0, 6.0], 0.1, Some(0.1), "inconclusive"),
            (&[1.99, 2.0], 0.1, Some(0.1), "inconclusive"),
            (&[-3.0, -2.0], 0.5, Some(1.0), "win"),
            (&[-3.0, -0.8], 0.5, Some(1.0), "pass"),
            (&[-3.0, 0.5], 0.1, Some(0.1), "pass"),
            // No floor rebuilds: a win stays unproven.
            (
                &[-10.0, -10.0],
                0.0,
                None,
                "pass, win unproven (no build floor)",
            ),
            // 1.9996 prints 2.000 and still passes.
            (&[1.9996, 1.9996], 0.1, Some(0.1), "pass"),
            (&[2.000_000_000_000_004; 2], 0.0, None, "owner's call"),
            (&[], 0.0, None, "inconclusive"),
        ];
        for (pairs, noise, build, want) in cases {
            assert_eq!(band(pairs, noise, build).to_string(), want, "{pairs:?}");
        }
    }

    #[test]
    fn a_row_is_gated_on_full_precision_floors_and_a_net_row_on_its_net_floor() {
        let cases: [(Option<f64>, Option<f64>, Option<f64>, &str); 12] = [
            (Some(0.5), Some(0.5), None, "gated"),
            (Some(1.0), Some(1.0), None, "gated"),
            (
                Some(1.5),
                Some(0.2),
                None,
                "ungated (noise floor 1.500% over 1%)",
            ),
            (
                Some(0.2),
                Some(1.2),
                None,
                "ungated (build floor 1.200% over 1%)",
            ),
            (
                Some(1.5),
                Some(1.2),
                None,
                "ungated (noise floor 1.500% and build floor 1.200% over 1%)",
            ),
            (Some(0.5), None, None, "gated (no build floor)"),
            (
                Some(1.5),
                None,
                None,
                "ungated (noise floor 1.500% over 1%)",
            ),
            (None, Some(0.5), None, "ungated (no noise floor)"),
            (Some(2.0), Some(2.0), Some(0.8), "gated"),
            (
                Some(0.1),
                Some(0.1),
                Some(1.5),
                "ungated (net floor 1.500% over 1%)",
            ),
            (Some(0.1), None, Some(0.8), "gated (no build floor)"),
            // 1.0004 prints 1.000 and still ungates.
            (
                Some(1.0004),
                Some(0.5),
                None,
                "ungated (noise floor 1.000% over 1%)",
            ),
        ];
        for (noise, build, net, want) in cases {
            let got = gate(noise, build, net);
            assert_eq!(got.to_string(), want, "{noise:?} {build:?} {net:?}");
            assert_eq!(got.is_gated(), want.starts_with("gated"), "{want}");
        }
    }

    #[test]
    fn the_gate_floor_is_the_larger_of_the_measured_and_the_committed() {
        for (committed, noise, want) in [
            (None, "0.000", "gated (no build floor)"),
            (Some(0.5), "0.500", "gated (no build floor)"),
            (Some(1.5), "1.500", "ungated (noise floor 1.500% over 1%)"),
        ] {
            let floors = Floors::new(&[101.0; 2], committed, &[]);
            assert_eq!(
                (pct(floors.measured), pct(floors.gate), floors.build),
                ("0.000".to_owned(), noise.to_owned(), None)
            );
            assert_eq!(gate(floors.gate, floors.build, None).to_string(), want);
        }
    }

    #[test]
    fn a_build_floor_needs_every_rebuild_read_in_full() {
        let before = [100.0; 2];
        let cases: [(&[(&[f64], usize)], Option<&str>); 4] = [
            (&[(&before, 2), (&[102.0], 1), (&[100.0], 1)], Some("2.000")),
            (
                &[(&[300.0; 2], 2), (&[302.0], 1), (&[300.0], 1)],
                Some("0.667"),
            ),
            (&[(&before, 2), (&[102.0], 1), (&[], 1)], None),
            (&[(&before, 2)], None),
        ];
        for (builds, want) in cases {
            let floors = Floors::new(&[103.0; 2], None, builds);
            assert_eq!(floors.build.map(|build| pct(Some(build))).as_deref(), want);
        }
        for (side, blocks, want) in [
            ("before", 3, 6),
            ("after", 3, 6),
            ("recheck-before", 3, 6),
            ("floor-2", 3, 3),
            ("recheck-floor-2", 1, 1),
        ] {
            assert_eq!(expected_reads(side, blocks), want, "{side}");
        }
    }

    #[test]
    fn a_net_row_takes_each_arms_larger_floor() {
        let floors = |gate, build| Floors {
            gate,
            build,
            ..Floors::default()
        };
        let counts = (200.0, 100.0, 100.0);
        let cases = [
            (
                floors(Some(0.5), None),
                floors(Some(0.5), None),
                counts,
                Some(1.5),
            ),
            (
                floors(Some(0.2), Some(0.5)),
                floors(Some(0.5), Some(0.1)),
                counts,
                Some(1.5),
            ),
            (
                floors(Some(0.0), Some(0.0)),
                floors(Some(0.0), Some(0.0)),
                counts,
                Some(0.0),
            ),
            (
                floors(Some(0.5), Some(0.1)),
                floors(Some(0.0), Some(0.0)),
                (1000.0, 990.0, 10.0),
                Some(50.0),
            ),
            (
                floors(None, None),
                floors(Some(0.5), Some(0.5)),
                counts,
                None,
            ),
            (
                floors(Some(0.5), Some(0.5)),
                floors(None, None),
                counts,
                None,
            ),
        ];
        for (arm, sink, (a, s, n), want) in cases {
            assert_eq!(net_floor(&arm, &sink, a, s, n), want, "{arm:?} {sink:?}");
        }
        // The arm at 303 with a 0.667% build floor and a still sink give the net of 103 1.961%.
        let arm = Floors::new(
            &[303.0; 2],
            None,
            &[(&[300.0; 2], 2), (&[302.0], 1), (&[300.0], 1)],
        );
        let sink = Floors::new(
            &[200.0; 2],
            None,
            &[(&[200.0; 2], 2), (&[200.0], 1), (&[200.0], 1)],
        );
        assert_eq!(pct(net_floor(&arm, &sink, 303.0, 200.0, 103.0)), "1.961");
    }

    #[test]
    fn a_net_row_is_the_arm_less_its_sink_and_fails_when_that_cant_be_taken() {
        let (arm, sink) = ([300.0; 2], [200.0; 2]);
        let net = net_reads(
            "W1/sink",
            false,
            &[("before", &arm, &sink), ("after", &[250.0; 2], &[210.0; 2])],
        )
        .expect("a sink below the arm");
        assert_eq!(net, [vec![100.0; 2], vec![40.0; 2]]);
        let mut line = Line::new("W1/a", RowKind::Net, "ok");
        line.judge(&net[0], &net[1], Some(0.0), None, Floor::Net)
            .expect("paired");
        assert_eq!(line.delta_pct, "-60.000");
        assert_eq!(
            judged(&arm, &[250.0; 2], Some(0.0), None).delta_pct,
            "-16.667"
        );
        let cases: [(bool, &[f64], &str); 3] = [
            (false, &[], "sink arm W1/sink has 0 of 2 reads on before"),
            (
                false,
                &[300.0; 2],
                "before reads at or below sink arm W1/sink",
            ),
            (
                true,
                &[200.0; 2],
                "sink arm W1/sink is the workload's control",
            ),
        ];
        for (control, sunk, want) in cases {
            let why = net_reads("W1/sink", control, &[("before", &arm, sunk)]).expect_err("no net");
            assert_eq!(why.to_string(), want);
        }
        let skipped = net_reads("W1/sink", false, &[("before", &[], &[])]);
        assert_eq!(skipped, Ok(vec![Vec::new()]));
        for (metric, want) in [
            (None, true),
            (Some(""), true),
            (Some("instructions:u"), true),
            (Some("task-clock"), false),
        ] {
            assert_eq!(counts_instructions(metric), want, "{metric:?}");
        }
    }

    #[test]
    fn view_ids_and_a_non_resettable_arm_go_to_the_owner() {
        let non_resettable =
            "pass (non-resettable, median +1.100% at or over +1%, owner's disposition)";
        let cases: [(f64, Option<bool>, RowKind, &str, &str); 7] = [
            (303.3, Some(false), RowKind::Whole, "none", non_resettable),
            (302.7, Some(false), RowKind::Whole, "none", "pass"),
            (303.3, Some(true), RowKind::Whole, "none", "pass"),
            (303.3, None, RowKind::Whole, "none", "pass"),
            (
                303.3,
                Some(false),
                RowKind::Whole,
                "v2",
                "not judged (view ids differ, owner's disposition)",
            ),
            (
                303.3,
                Some(false),
                RowKind::Net,
                "v2",
                "pass (view ids differ, owner's disposition)",
            ),
            // 0.9996 prints 1.000, which the rule reads.
            (
                300.0 * 1.009_996,
                Some(false),
                RowKind::Whole,
                "none",
                "pass (non-resettable, median +1.000% at or over +1%, owner's disposition)",
            ),
        ];
        for (after, resettable, kind, view, want) in cases {
            let mut line = judged(&[300.0; 2], &[after; 2], Some(0.0), None);
            line.kind = kind;
            line.view_id_before = "none".to_owned();
            line.view_id_after = view.to_owned();
            line.dispositions(resettable);
            assert_eq!(line.verdict, want, "{after} {resettable:?} {kind:?} {view}");
        }
    }

    /// A read whose observed row pinned one CPU.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "a read's CPUs are optional, and this builds the observed case"
    )]
    fn cpu(ticks: u64, busy: Option<u64>, sibling: Option<usize>) -> ReadCpus {
        Some(vec![Cpu::new(0, sibling, ticks, busy)])
    }

    fn quiet() -> ReadCpus {
        cpu(412, Some(0), Some(1))
    }

    const SKIPPED: &str = "sibling check skipped: no SMT sibling";

    /// One tick-rules case: the arm's reads on each side, its sink-only arm's, and what the rules say.
    struct TickCase {
        before: Vec<ReadCpus>,
        after: Vec<ReadCpus>,
        replay: Option<[Vec<ReadCpus>; 2]>,
        sink_only: bool,
        want: (Option<&'static str>, &'static str, Vec<&'static str>),
    }

    fn tick(before: Vec<ReadCpus>, after: Vec<ReadCpus>, reason: Option<&'static str>) -> TickCase {
        TickCase {
            before,
            after,
            replay: None,
            sink_only: false,
            want: (reason, "", Vec::new()),
        }
    }

    fn replay(sink: [Vec<ReadCpus>; 2], reason: Option<&'static str>) -> TickCase {
        TickCase {
            replay: Some(sink),
            ..tick(vec![quiet()], vec![quiet()], reason)
        }
    }

    fn check_tick_cases(cases: Vec<TickCase>) {
        for case in cases {
            let own = check_ticks(&[(Side::Before, &case.before), (Side::After, &case.after)]);
            let sink = case
                .replay
                .as_ref()
                .map(|[b, a]| check_ticks(&[(Side::Before, b), (Side::After, a)]));
            let got = tick_rules(&own, sink.as_ref(), case.sink_only);
            let (reason, provisional, notes) = &case.want;
            assert_eq!(
                (
                    got.reason.as_deref(),
                    got.provisional,
                    got.notes.iter().map(String::as_str).collect::<Vec<&str>>()
                ),
                (*reason, *provisional, notes.clone()),
                "{:?} {:?} {:?}",
                case.before,
                case.after,
                case.replay
            );
        }
    }

    #[test]
    fn each_reads_ticks_set_the_verdict() {
        let short = "inconclusive (a read under 200 ticks on after, raise N to span 400, rerun)";
        check_tick_cases(vec![
            TickCase {
                want: (
                    None,
                    "",
                    vec!["tick rules not applied on before and after: no observed row"],
                ),
                ..tick(vec![None], vec![None], None)
            },
            TickCase {
                want: (
                    None,
                    "",
                    vec!["tick rules not applied on before: no observed row"],
                ),
                ..tick(vec![quiet(), None], vec![quiet(), quiet()], None)
            },
            tick(
                vec![quiet()],
                vec![quiet(), Some(Vec::new())],
                Some("inconclusive (an observed row without cpus on after, rerun)"),
            ),
            tick(vec![quiet()], vec![quiet()], None),
            tick(vec![quiet()], vec![cpu(199, Some(0), Some(1))], Some(short)),
            tick(vec![cpu(200, Some(0), Some(1))], vec![quiet()], None),
            TickCase {
                sink_only: true,
                ..tick(
                    vec![cpu(150, Some(0), Some(1))],
                    vec![cpu(150, Some(0), Some(1))],
                    None,
                )
            },
            tick(
                vec![cpu(412, Some(5), Some(1))],
                vec![quiet()],
                Some("inconclusive (sibling busy on before, rerun)"),
            ),
            tick(vec![cpu(412, Some(4), Some(1))], vec![quiet()], None),
            tick(
                vec![cpu(200, Some(2), Some(1))],
                vec![cpu(200, Some(3), Some(1))],
                Some("inconclusive (sibling busy on after, rerun)"),
            ),
            TickCase {
                sink_only: true,
                ..tick(
                    vec![cpu(150, Some(3), Some(1))],
                    vec![quiet()],
                    Some("inconclusive (sibling busy on before, rerun)"),
                )
            },
            TickCase {
                want: (None, "", vec![SKIPPED]),
                ..tick(vec![cpu(412, None, None)], vec![quiet()], None)
            },
        ]);
    }

    #[test]
    fn a_sink_only_arms_ticks_qualify_its_net_row() {
        check_tick_cases(vec![
            replay(
                [vec![Some(Vec::new())], vec![quiet()]],
                Some("inconclusive (a sink arm observed row without cpus on before, rerun)"),
            ),
            TickCase {
                want: (None, PROVISIONAL, Vec::new()),
                ..replay(
                    [
                        vec![cpu(150, Some(1), Some(1))],
                        vec![cpu(150, Some(0), Some(1))],
                    ],
                    None,
                )
            },
            replay(
                [
                    vec![cpu(150, Some(0), Some(1))],
                    vec![cpu(150, Some(0), Some(1))],
                ],
                None,
            ),
            replay([vec![cpu(412, Some(1), Some(1))], vec![quiet()]], None),
            replay(
                [vec![quiet()], vec![cpu(150, Some(3), Some(1))]],
                Some("inconclusive (sink arm sibling busy on after, rerun)"),
            ),
            TickCase {
                want: (None, "", vec![SKIPPED]),
                ..replay([vec![cpu(150, None, None)], vec![quiet()]], None)
            },
        ]);
    }

    #[test]
    fn a_side_predates_cpus_only_when_no_observed_row_has_them() {
        let empty = || Some(Vec::new());
        let cases: [(Vec<ReadCpus>, bool); 5] = [
            (vec![], false),
            (vec![None, None], false),
            (vec![empty(), empty(), None], true),
            (vec![empty(), quiet()], false),
            (vec![empty(), quiet(), None], false),
        ];
        for (reads, want) in cases {
            assert_eq!(predates_cpus(&reads), want, "{reads:?}");
        }
    }

    /// An observed row's host, the parts in `blank` unreadable.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "a read's host is optional, and this builds the reported case"
    )]
    fn host(blank: &[&str]) -> Option<Host> {
        let parts = ["hostname", "cpu_model", "kernel"];
        Some(
            parts
                .into_iter()
                .map(|part| {
                    let got = if blank.contains(&part) { "" } else { "x" };
                    (part.to_owned(), got.to_owned())
                })
                .collect(),
        )
    }

    #[test]
    fn an_unreadable_or_missing_host_makes_the_row_inconclusive() {
        type Reads = Vec<(ReadCpus, Option<Host>)>;
        let both = || (quiet(), host(&[]));
        let cases: [(Reads, Reads, &[&str]); 7] = [
            (vec![(None, None)], vec![(None, None)], &[]),
            (
                vec![(Some(Vec::new()), None)],
                vec![(Some(Vec::new()), None)],
                &[],
            ),
            (vec![both()], vec![both()], &[]),
            (
                vec![both()],
                vec![both(), (quiet(), None)],
                &["an observed row with cpus but no host on after"],
            ),
            (
                vec![(quiet(), host(&["kernel"]))],
                vec![both()],
                &["host unreadable (kernel) on before"],
            ),
            (
                vec![
                    (quiet(), host(&["kernel"])),
                    (quiet(), host(&["cpu_model"])),
                ],
                vec![(quiet(), host(&["hostname"]))],
                &[
                    "host unreadable (hostname) on after",
                    "host unreadable (cpu_model, kernel) on before",
                ],
            ),
            (
                vec![(quiet(), host(&["hostname"]))],
                vec![(quiet(), None)],
                &[
                    "host unreadable (hostname) on before",
                    "an observed row with cpus but no host on after",
                ],
            ),
        ];
        for (before, after, want) in cases {
            let split = |reads: &Reads| -> (Vec<ReadCpus>, Vec<Option<Host>>) {
                reads.iter().cloned().unzip()
            };
            let ((bc, bh), (ac, ah)) = (split(&before), split(&after));
            let reads = [
                SideReads {
                    side: Side::Before,
                    cpus: &bc,
                    hosts: &bh,
                },
                SideReads {
                    side: Side::After,
                    cpus: &ac,
                    hosts: &ah,
                },
            ];
            assert_eq!(host_rules(&reads), want, "{before:?} {after:?}");
        }
    }

    /// Each side's reads, the sides predating cpus, whether the metric counts instructions, whether
    /// the sink-only arm read short and busy, and the status, verdict and provisional flag after.
    type TickedCase<'a> = (
        Vec<ReadCpus>,
        Vec<ReadCpus>,
        &'a [Side],
        bool,
        bool,
        (&'a str, &'a str, bool),
    );

    #[test]
    fn the_tick_rules_qualify_a_judged_row_and_an_older_harness_skips_them() {
        let old_before = "ok (no tick data: harness predates cpus on before)";
        let not_judged = "not judged (no tick data: harness predates cpus)";
        let short = "inconclusive (a read under 200 ticks on after, raise N to span 400, rerun)";
        let sink_light = [cpu(150, Some(1), Some(1))];
        let none: [Option<Host>; 1] = [None];
        let hosted = [host(&[])];
        let cases: [TickedCase<'_>; 6] = [
            (
                vec![None],
                vec![quiet()],
                &[Side::Before],
                true,
                false,
                (old_before, "pass", false),
            ),
            (
                vec![None],
                vec![quiet()],
                &[Side::Before],
                false,
                false,
                (old_before, not_judged, false),
            ),
            (
                vec![None],
                vec![cpu(150, Some(0), Some(1))],
                &[Side::Before],
                true,
                false,
                (old_before, short, false),
            ),
            (
                vec![quiet()],
                vec![Some(Vec::new())],
                &[],
                true,
                false,
                (
                    "ok",
                    "inconclusive (an observed row without cpus on after, rerun)",
                    false,
                ),
            ),
            (
                vec![quiet()],
                vec![quiet()],
                &[],
                true,
                true,
                ("ok", &format!("pass{PROVISIONAL}"), true),
            ),
            (
                vec![quiet()],
                vec![quiet()],
                &[Side::Before],
                true,
                true,
                (old_before, "pass", false),
            ),
        ];
        for (before, after, predating, counts, light, (status, verdict, left)) in cases {
            let hosts = |reads: &[ReadCpus]| {
                if reads[0].as_ref().is_some_and(|c| !c.is_empty()) {
                    &hosted[..]
                } else {
                    &none[..]
                }
            };
            let sides = [
                SideReads {
                    side: Side::Before,
                    cpus: &before,
                    hosts: hosts(&before),
                },
                SideReads {
                    side: Side::After,
                    cpus: &after,
                    hosts: hosts(&after),
                },
            ];
            let replay: [(Side, &[ReadCpus]); 2] =
                [(Side::Before, &sink_light), (Side::After, &[quiet()])];
            let ticks = ArmTicks {
                sides: &sides,
                replay: light.then_some(&replay[..]),
                predating,
                sink_only: false,
            };
            let mut line = judged(&[100.0; 2], &[100.0; 2], Some(0.0), None);
            line.counts = counts;
            let got_left = line.apply_ticks(&ticks);
            assert_eq!(
                (line.status.as_str(), line.verdict.as_str(), got_left),
                (status, verdict, left)
            );
        }
        let unhosted = [cpu(412, Some(0), Some(1))];
        let blank = [host(&["kernel"])];
        let sides = [SideReads {
            side: Side::After,
            cpus: &unhosted,
            hosts: &blank,
        }];
        let mut line = judged(&[100.0; 2], &[100.0; 2], Some(0.0), None);
        let ticks = ArmTicks {
            sides: &sides,
            replay: None,
            predating: &[],
            sink_only: false,
        };
        assert!(!line.apply_ticks(&ticks));
        assert_eq!(
            line.verdict,
            "inconclusive (host unreadable (kernel) on after)"
        );
    }

    /// An arm interference can't move keeps its count's verdict through a short read and a busy
    /// sibling, its sink-only arm's included. Its timing doesn't.
    #[test]
    fn a_short_or_busy_read_leaves_an_insensitive_arms_count_judged() {
        let (disturbed, still) = ([cpu(150, Some(9), Some(1))], [quiet()]);
        let hosts = [host(&[])];
        let sides = [Side::Before, Side::After].map(|side| SideReads {
            side,
            cpus: &disturbed,
            hosts: &hosts,
        });
        let replay: [(Side, &[ReadCpus]); 2] = [(Side::Before, &disturbed), (Side::After, &still)];
        let ticks = ArmTicks {
            sides: &sides,
            replay: Some(&replay),
            predating: &[],
            sink_only: false,
        };
        let void = "inconclusive (a read under 200 ticks on before and after, raise N to span 400; \
                    sibling busy on before and after; sink arm sibling busy on before, rerun)";
        for (insensitive, counts, status, verdict) in [
            (true, true, "ok (short read: CPU-time void)", "pass"),
            (true, false, "ok", void),
            (false, true, "ok", void),
        ] {
            let mut line = Line {
                counts,
                insensitive,
                ..judged(&[100.0; 2], &[100.0; 2], Some(0.0), None)
            };
            assert!(!line.apply_ticks(&ticks));
            assert_eq!(
                (line.status.as_str(), line.verdict.as_str()),
                (status, verdict)
            );
        }
    }

    #[test]
    fn a_row_is_near_the_build_floor_between_its_floors_on_its_printed_text() {
        let line =
            |kind: RowKind, delta: &str, noise: &str, build: &str, net: &str, verdict: &str| Line {
                kind,
                verdict: verdict.to_owned(),
                delta_pct: delta.to_owned(),
                noise_floor: noise.to_owned(),
                build_floor: build.to_owned(),
                net_floor: net.to_owned(),
                ..Line::default()
            };
        let call = "owner's call";
        let cases = [
            (
                line(RowKind::Whole, "3.0", "0.5", "2.0", "", call),
                Some(2.0),
            ),
            (
                line(RowKind::Whole, "-1.5", "1.0", "0.8", "", call),
                Some(1.0),
            ),
            (line(RowKind::Whole, "1.5", "0.5", "2.0", "", call), None),
            (line(RowKind::Whole, "4.0", "0.5", "2.0", "", call), None),
            (line(RowKind::Whole, "3.0", "0.5", "", "", call), None),
            (line(RowKind::Whole, "3.0", "", "2.0", "", call), None),
            (line(RowKind::Whole, "3.0", "0.5", "2.0", "", SPLIT), None),
            (
                line(RowKind::Net, "3.0", "0.1", "0.1", "2.0", call),
                Some(2.0),
            ),
            (line(RowKind::Net, "3.0", "0.1", "0.1", "", call), None),
            (
                line(RowKind::Whole, "3.0", "0.5", "2.0", "", RESCHEDULED),
                None,
            ),
            // 2.0003 under twice 1.0004 at full precision, but 2.000 is not under twice 1.000.
            (
                line(
                    RowKind::Whole,
                    &pct(Some(2.0003)),
                    "0.500",
                    &pct(Some(1.0004)),
                    "",
                    call,
                ),
                None,
            ),
        ];
        for (line, want) in cases {
            assert_eq!(line.near_floor(), want, "{line:?}");
        }
        // A count inside its 0.01% floor is never near a build floor smaller than that.
        for (counts, want) in [(false, Some(0.006)), (true, None)] {
            let line = Line {
                counts,
                ..line(RowKind::Whole, "0.008", "0.000", "0.006", "", "pass")
            };
            assert_eq!(line.near_floor(), want, "{counts}");
        }
    }

    #[test]
    fn a_delta_near_the_build_floor_is_rechecked_once() {
        let near = || {
            let mut line = judged(&[100.0; 2], &[103.0; 2], Some(0.0), None);
            line.noise_floor = "0.000".to_owned();
            line.build_floor = "2.000".to_owned();
            line
        };
        let mut label = near();
        assert_eq!(label.near_floor(), Some(2.0));
        label.mark_near();
        assert_eq!(label.verdict, "near build floor: recheck (owner's call)");
        let unread: [ReadCpus; 2] = [None, None];
        for (after, verdict, delta) in [
            (103.0, "owner's call", "3.000"),
            (101.0, RECHECK_NEUTRAL, "1.000"),
            (97.0, RECHECK_REVERSED, "-3.000"),
        ] {
            let mut line = near();
            let reads = Recheck {
                before: &[100.0; 2],
                after: &[after; 2],
                sink: None,
                cpus: [&unread, &unread],
                sink_cpus: None,
            };
            line.recheck(&reads, 2.0);
            assert_eq!(
                (line.verdict.as_str(), line.recheck_delta_pct.as_str()),
                (verdict, delta)
            );
        }
        let mut short = near();
        let reads = Recheck {
            before: &[100.0; 3],
            after: &[103.0; 3],
            sink: None,
            cpus: [&unread, &unread],
            sink_cpus: None,
        };
        short.recheck(&reads, 2.0);
        assert_eq!(
            short.verdict,
            "inconclusive (recheck: 3 before and 3 after reads)"
        );
        let busy = [cpu(412, Some(9), Some(1))];
        let mut noisy = near();
        let reads = Recheck {
            before: &[100.0; 2],
            after: &[103.0; 2],
            sink: None,
            cpus: [&unread, &busy],
            sink_cpus: None,
        };
        let mut exempt = Line {
            counts: true,
            insensitive: true,
            ..near()
        };
        exempt.recheck(&reads, 2.0);
        assert_eq!(exempt.verdict, "owner's call");
        noisy.recheck(&reads, 2.0);
        assert_eq!(
            noisy.verdict,
            "inconclusive (recheck: sibling busy on after, rerun)"
        );
    }

    #[test]
    fn a_net_row_is_rechecked_less_its_sink() {
        let builds: [(&[f64], usize); 3] = [(&[300.0; 2], 2), (&[302.0], 1), (&[300.0], 1)];
        let arm = Floors::new(&[303.0; 2], None, &builds);
        let sink = Floors::new(
            &[200.0; 2],
            None,
            &[(&[200.0; 2], 2), (&[200.0], 1), (&[200.0], 1)],
        );
        let mut whole = judged(&[300.0; 2], &[303.0; 2], arm.gate, arm.build);
        whole.noise_floor = pct(arm.gate);
        whole.build_floor = pct(arm.build);
        let floor = net_floor(&arm, &sink, 303.0, 200.0, 103.0);
        let mut net = Line::new("W1/a", RowKind::Net, "ok");
        net.judge(
            &[100.0; 2],
            &[103.0; 2],
            floor,
            arm.build.and(floor),
            Floor::Net,
        )
        .expect("paired");
        net.sink_arm = "W1/sink".to_owned();
        net.build_floor = pct(arm.build);
        net.net_floor = pct(floor);
        let unread: [ReadCpus; 2] = [None, None];
        for line in [&mut whole, &mut net] {
            let larger = line.near_floor().expect("near its floor");
            let sink_reads =
                (line.kind == RowKind::Net).then_some((&[200.0; 2][..], &[200.0; 2][..]));
            let sink_cpus = sink_reads.map(|_| [&unread[..], &unread[..]]);
            let reads = Recheck {
                before: &[300.0; 2],
                after: &[303.0; 2],
                sink: sink_reads,
                cpus: [&unread, &unread],
                sink_cpus,
            };
            line.recheck(&reads, larger);
        }
        assert_eq!(
            (
                net.net_floor.as_str(),
                net.delta_pct.as_str(),
                net.recheck_delta_pct.as_str()
            ),
            ("1.961", "3.000", "3.000")
        );
        assert_eq!(
            (
                net.verdict.as_str(),
                whole.verdict.as_str(),
                whole.recheck_delta_pct.as_str()
            ),
            ("owner's call", "pass", "1.000")
        );
    }

    #[test]
    fn a_reversed_recheck_raises_the_build_floor_never_lowers_it() {
        for (recheck_before, note, raised) in [
            (
                104.0,
                "ok (build floor of W1/a remeasured 3.960%, raised to 3.960%)",
                Some("3.960"),
            ),
            (
                100.0,
                "ok (build floor of W1/a remeasured 2.000%, kept at 2.000%)",
                None,
            ),
        ] {
            let mut lines = [Line {
                verdict: RECHECK_REVERSED.to_owned(),
                build_floor: "2.000".to_owned(),
                ..Line::new("W1/a", RowKind::Whole, "ok")
            }];
            let paths = |_: &str| {
                vec![
                    vec![100.0; 2],
                    vec![102.0],
                    vec![100.0],
                    vec![recheck_before; 2],
                ]
            };
            let raises = floor_raises(&mut lines, paths, &[]);
            assert_eq!(lines[0].status, note);
            let want: Vec<FloorRaise> = raised
                .into_iter()
                .map(|to| FloorRaise {
                    arm: "W1/a".to_owned(),
                    kind: RowKind::Whole,
                    from: "2.000".to_owned(),
                    to: to.to_owned(),
                    reason: FLOOR_RAISED,
                })
                .collect();
            assert_eq!(raises, want);
        }
        let mut lines = [
            Line {
                verdict: RECHECK_REVERSED.to_owned(),
                sink_arm: "W1/sink".to_owned(),
                ..Line::new("W1/a", RowKind::Net, "ok")
            },
            Line {
                build_floor: "0.500".to_owned(),
                ..Line::new("W1/sink", RowKind::Sink, "ok")
            },
        ];
        let paths = |arm: &str| {
            if arm == "W1/sink" {
                vec![vec![200.0; 2], vec![202.0], vec![200.0], vec![200.0; 2]]
            } else {
                vec![vec![300.0; 2], vec![], vec![300.0], vec![300.0; 2]]
            }
        };
        let raises = floor_raises(&mut lines, paths, &["W1/sink"]);
        assert_eq!(
            lines[0].status,
            "ok (build floor of W1/a not remeasured (a build path has no reads)) \
             (build floor of W1/sink remeasured 1.000%, raised to 1.000%)"
        );
        assert_eq!(
            (raises.len(), raises[0].kind, raises[0].from.as_str()),
            (1, RowKind::Sink, "0.500")
        );
    }

    #[test]
    fn a_drifting_control_makes_every_judged_verdict_inconclusive() {
        let mut control = judged(&[50.0; 2], &[60.0; 2], Some(0.0), None);
        control.id = "W1/ctl".to_owned();
        control.noise_floor = "0.000".to_owned();
        let arm = judged(&[100.0; 2], &[100.0; 2], Some(0.0), None);
        let fresh = Line {
            verdict: format!("{INCOMPARABLE} (cold flag differs): new baseline"),
            ..Line::new("W2/b", RowKind::Whole, "ok")
        };
        let unjudged = Line::new("W3/c", RowKind::Whole, "missing on before");
        let mut lines = [arm, control, fresh.clone(), unjudged.clone()];
        assert_eq!(
            control_drift(&mut lines, &["W1/ctl"]).as_deref(),
            Some("W1/ctl")
        );
        assert_eq!(lines[0].verdict, "inconclusive (control W1/ctl drifted)");
        assert_eq!(lines[1].verdict, "inconclusive (control W1/ctl drifted)");
        assert_eq!((&lines[2], &lines[3]), (&fresh, &unjudged));
        for (delta, floor, counts, want) in [
            ("0.100", "0.100", false, false),
            (&pct(Some(0.1004))[..], &pct(Some(0.1003))[..], false, false),
            ("-0.101", "0.100", false, true),
            ("-0.101", "0.100", true, true),
            ("0.001", "", false, true),
            ("", "0.100", false, false),
            // A live control's change between two builds of identical code, each side's reads equal.
            ("0.002", "0.000", false, true),
            ("0.002", "0.000", true, false),
            ("0.011", "0.000", true, true),
        ] {
            assert_eq!(
                control_drifted(delta, floor, counts),
                want,
                "{delta} {floor} {counts}"
            );
        }
    }

    #[test]
    fn a_warm_count_rise_over_5pct_of_the_saving_holds_a_win() {
        // The warm counts, the verdict, a harness arm, and the verdict and status after.
        type Case<'a> = (
            &'a [Option<f64>],
            &'a [Option<f64>],
            &'a str,
            bool,
            &'a str,
            &'a str,
        );
        let held = "win (warm-count rise over 5% of the 100 saved, owner's disposition)";
        let cases: [Case<'_>; 7] = [
            (
                &[Some(1000.0); 2],
                &[Some(1006.0); 2],
                "win",
                true,
                held,
                "ok (warm-count rise +6)",
            ),
            (
                &[Some(1000.0); 2],
                &[Some(1005.0); 2],
                "win",
                true,
                "win",
                "ok (warm-count rise +5)",
            ),
            (
                &[Some(1000.0); 2],
                &[Some(990.0); 2],
                "win",
                true,
                "win",
                "ok",
            ),
            (
                &[Some(1000.0); 2],
                &[Some(1500.0); 2],
                "pass",
                true,
                "pass",
                "ok (warm-count rise +500)",
            ),
            (
                &[Some(1000.0), None],
                &[Some(1000.0); 2],
                "win",
                true,
                "win (warm count unknown, owner's disposition)",
                "ok",
            ),
            (&[], &[], "win", false, "win", "ok"),
            (
                &[Some(1000.0); 2],
                &[Some(1002.5); 2],
                "pass",
                true,
                "pass",
                "ok (warm-count rise +2)",
            ),
        ];
        for (before, after, verdict, harness, want_verdict, want_status) in cases {
            let mut line = Line {
                verdict: verdict.to_owned(),
                n: "10".to_owned(),
                before: "100.0".to_owned(),
                delta_pct: "-10.000".to_owned(),
                ..Line::new("W1/a", RowKind::Whole, "ok")
            };
            line.warm_check(warm_rise(before, after), harness);
            assert_eq!(
                (line.verdict.as_str(), line.status.as_str()),
                (want_verdict, want_status),
                "{before:?} {after:?}"
            );
        }
        // The saving reads the printed before and delta: 100.04 prints 100.0 and -9.9996 prints -10.000.
        let mut line = Line {
            verdict: "win".to_owned(),
            n: "10".to_owned(),
            before: median_text(&[100.04]),
            delta_pct: pct(Some(-9.9996)),
            ..Line::new("W1/a", RowKind::Whole, "ok")
        };
        line.warm_check(Some(5.001), true);
        assert_eq!(
            (line.verdict.as_str(), line.status.as_str()),
            (held, "ok (warm-count rise +5)")
        );
        for (verdict, want) in [
            ("win", true),
            ("win (warm count unknown, owner's disposition)", true),
            ("near build floor: recheck (win)", true),
            ("pass, win unproven (no build floor)", false),
        ] {
            assert_eq!(is_win(verdict), want, "{verdict}");
        }
    }

    /// Rust's `{:.N}` and Python's `:.Nf` on values whose exact binary value ties at the printed place,
    /// and on near ties, with the answers Python 3.15 printed.
    #[test]
    fn printed_places_round_as_python_does_on_every_tie() {
        let three: [(f64, &str, &str); 22] = [
            (0.0625, "0.062", "+0.062"),
            (0.1875, "0.188", "+0.188"),
            (0.3125, "0.312", "+0.312"),
            (0.4375, "0.438", "+0.438"),
            (0.5625, "0.562", "+0.562"),
            (0.6875, "0.688", "+0.688"),
            (0.8125, "0.812", "+0.812"),
            (0.9375, "0.938", "+0.938"),
            (2.0625, "2.062", "+2.062"),
            (-0.0625, "-0.062", "-0.062"),
            (-0.1875, "-0.188", "-0.188"),
            (100.0625, "100.062", "+100.062"),
            (1_886_792.062_5, "1886792.062", "+1886792.062"),
            (0.0005, "0.001", "+0.001"),
            (1.0005, "1.000", "+1.000"),
            (0.0015, "0.002", "+0.002"),
            (2.0005, "2.001", "+2.001"),
            (-1.0005, "-1.000", "-1.000"),
            (1.2345, "1.234", "+1.234"),
            (-0.0, "-0.000", "-0.000"),
            (-0.0004, "-0.000", "-0.000"),
            (0.0, "0.000", "+0.000"),
        ];
        for (value, plain, signed) in three {
            assert_eq!(
                (format!("{value:.3}"), format!("{value:+.3}")),
                (plain.to_owned(), signed.to_owned()),
                "{value:?}"
            );
        }
        let one: [(f64, &str); 14] = [
            (0.25, "0.2"),
            (0.75, "0.8"),
            (1.25, "1.2"),
            (1.75, "1.8"),
            (-0.25, "-0.2"),
            (-1.25, "-1.2"),
            (1_886_792.25, "1886792.2"),
            (1_886_792.75, "1886792.8"),
            (100_000_000.25, "100000000.2"),
            (0.05, "0.1"),
            (0.15, "0.1"),
            (0.35, "0.3"),
            (-0.04, "-0.0"),
            (-0.0, "-0.0"),
        ];
        for (value, want) in one {
            assert_eq!(format!("{value:.1}"), want, "{value:?}");
        }
        let none: [(f64, &str, &str); 10] = [
            (0.5, "0", "+0"),
            (1.5, "2", "+2"),
            (2.5, "2", "+2"),
            (-0.5, "-0", "-0"),
            (-2.5, "-2", "-2"),
            (3.5, "4", "+4"),
            (99.5, "100", "+100"),
            (100.5, "100", "+100"),
            (4.999_999_999_999_999e-1, "0", "+0"),
            (-0.0, "-0", "-0"),
        ];
        for (value, plain, signed) in none {
            assert_eq!(
                (format!("{value:.0}"), format!("{value:+.0}")),
                (plain.to_owned(), signed.to_owned()),
                "{value:?}"
            );
        }
    }

    /// 100,000,000 against 102,000,000 instructions over N = 53: the per-operation values written to
    /// JSON and read back are the values counted, so the change is +2.000000000000004% either way,
    /// which prints 2.000 and is not under +2%.
    #[test]
    fn a_count_read_back_from_json_judges_as_the_live_count() {
        let (before, after): (f64, f64) = (100_000_000.0 / 53.0, 102_000_000.0 / 53.0);
        for value in [before, after] {
            let text = serde_json::to_string(&value).expect("a finite number");
            let read: f64 = serde_json::from_str(&text).expect("a number");
            let field: serde_json::Value =
                serde_json::from_str(&format!("{{\"value\": {text}}}")).expect("an object");
            assert_eq!(read.to_bits(), value.to_bits(), "{text}");
            assert_eq!(
                field["value"].as_f64().map(f64::to_bits),
                Some(value.to_bits()),
                "{text}"
            );
        }
        let counted = change(before, after).expect("a non-zero before");
        assert_eq!(counted.to_bits(), 2.000_000_000_000_004_f64.to_bits());
        let line = judged(&[before; 2], &[after; 2], Some(0.0), None);
        assert_eq!(
            (
                line.verdict.as_str(),
                line.before.as_str(),
                line.delta_pct.as_str(),
                line.pairs.as_str()
            ),
            ("owner's call", "1886792.5", "2.000", "2.000,2.000")
        );
    }

    /// Gungraun's `diff_pct` is `(new - old) / old * 100` on raw counts. The pair change is
    /// `100 x (after - before) / before` on counts over N. On W3/frame's N the two differ in the
    /// fourth place for one unchanged rule, so a check compares counts, never Gungraun's percentage.
    #[test]
    fn a_pair_change_is_hyperi_cis_arithmetic_and_gungrauns_differs_in_the_fourth_place() {
        let (n, old, new) = (86_000_000.0, 8_600_000_000.0, 8_600_004_300.0);
        let ours = change(old / n, new / n).expect("a non-zero before");
        let gungraun = (new - old) / old * 100.0_f64;
        assert_eq!(ours.to_bits(), 5.000_000_000_165_983e-5_f64.to_bits());
        assert_eq!(
            (format!("{ours:+.4}"), format!("{gungraun:+.4}")),
            ("+0.0001".to_owned(), "+0.0000".to_owned())
        );
        assert_eq!(
            (pct(Some(ours)), pct(Some(gungraun))),
            ("0.000".to_owned(), "0.000".to_owned())
        );
    }

    /// A sampler that runs before then after once a repeat gives three reads a side in three repeats,
    /// which can't pair. Three ABBA blocks give six reads a side and judge.
    #[test]
    fn a_repeat_is_one_abba_block_so_its_reads_pair() {
        let alternating = [Side::Before, Side::After].repeat(3);
        let abba: Vec<Side> = abba_order(3).collect();
        assert_eq!(abba[..4], ABBA);
        for (order, want) in [
            (&alternating, Err("3 before and 3 after reads".to_owned())),
            (&abba, Ok("pass".to_owned())),
        ] {
            let reads = |side| {
                order
                    .iter()
                    .filter(|&&s| s == side)
                    .map(|_| 100.0)
                    .collect::<Vec<f64>>()
            };
            let mut line = Line::default();
            let got = line
                .judge(
                    &reads(Side::Before),
                    &reads(Side::After),
                    Some(0.0),
                    None,
                    Floor::Noise,
                )
                .map(|judgement| judgement.to_string())
                .map_err(|why| why.to_string());
            assert_eq!(got, want);
        }
    }
}
