// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/verdict.rs
// Purpose:   The verdict on one arm's reads of two builds
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The verdict on one arm's reads of two builds.
//!
//! Every rule decides on full-precision numbers, and the text is made from the [`Verdict`] last. The
//! floors come from the run itself, so a verdict is exploratory and never gates a change.

use std::fmt;

/// One ABBA block's run order, each an index into the two builds. It reads each build twice, and a
/// steady drift lands on both equally.
pub const ABBA: [usize; 4] = [0, 1, 1, 0];

/// A greatest change under this percent passes.
pub const PASS_BELOW: f64 = 2.0;
/// A least change at or over this percent is reworked or goes opt-in.
pub const REWORK_FROM: f64 = 5.0;
/// A row with a floor over this percent is too noisy to settle.
pub const NOISY_OVER: f64 = 1.0;
/// The least noise floor in percent an instruction count is judged against. Two builds of one tree
/// move a count about this much through allocator and hash seeds.
pub const COUNT_FLOOR: f64 = 0.01;
/// A non-resettable arm whose median change is at or over this percent goes to the owner.
pub const NON_RESETTABLE_FROM: f64 = 1.0;
/// A win is held when the warm iteration's count rose by more than this share of what the win saved.
pub const WARM_RISE_SHARE: f64 = 0.05;

/// The median, `None` for no values.
#[must_use]
pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let half = sorted.len() / 2;
    let upper = *sorted.get(half)?;
    if sorted.len().is_multiple_of(2) {
        Some(f64::midpoint(sorted[half - 1], upper))
    } else {
        Some(upper)
    }
}

/// The least and the greatest of `values`.
fn range(values: &[f64]) -> (f64, f64) {
    let ends = (f64::INFINITY, f64::NEG_INFINITY);
    let widen = |(low, high): (f64, f64), value: &f64| (low.min(*value), high.max(*value));
    values.iter().fold(ends, widen)
}

/// `100 x (max - min) / median`: a noise floor over one build's reads, or a build floor over the
/// medians of rebuilds. `None` under two values, or for a median not over 0.
#[must_use]
pub fn spread_pct(values: &[f64]) -> Option<f64> {
    let middle = median(values).filter(|middle| values.len() > 1 && *middle > 0.0)?;
    let (low, high) = range(values);
    Some(100.0 * (high - low) / middle)
}

/// The change of each pair of reads taken in ABBA order, `100 x (after - before) / before`.
#[derive(Clone, Debug, PartialEq)]
pub struct Deltas {
    /// The changes in run order, two a block.
    pub pairs: Vec<f64>,
    /// Their median.
    pub median: f64,
    /// The least.
    pub low: f64,
    /// The greatest.
    pub high: f64,
}

impl Deltas {
    /// The changes between two builds' reads, `None` unless both have the same even number of them,
    /// at least two, and every change is a number.
    #[must_use]
    pub fn new(before: &[f64], after: &[f64]) -> Option<Self> {
        let paired = before.len() == after.len() && before.len().is_multiple_of(2);
        let pairs: Vec<f64> = before
            .iter()
            .zip(after)
            .map(|(before, after)| 100.0 * (after - before) / before)
            .collect();
        let median = median(&pairs)?;
        let (low, high) = range(&pairs);
        (paired && pairs.iter().all(|pair| pair.is_finite())).then_some(Self {
            pairs,
            median,
            low,
            high,
        })
    }

    /// Whether the median of each block's first pair and that of its second are further apart than
    /// `floor`, as a drift across the run or a disturbed read a block leaves them.
    #[must_use]
    pub fn split(&self, floor: f64) -> bool {
        let half = |from: usize| {
            let pairs: Vec<f64> = self.pairs.iter().copied().skip(from).step_by(2).collect();
            median(&pairs).unwrap_or(f64::NAN)
        };
        (half(0) - half(1)).abs() > floor
    }
}

/// A row's floors, in percent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Floors {
    /// How far one build's reads spread.
    pub noise: f64,
    /// How far rebuilds of one revision spread, when any were read.
    pub build: Option<f64>,
}

impl Floors {
    /// The larger of the two.
    #[must_use]
    pub fn larger(self) -> f64 {
        self.noise.max(self.build.unwrap_or(0.0))
    }

    /// Whether `change` is past the larger floor and under twice the build floor, which one more
    /// rebuild of both revisions settles.
    #[must_use]
    pub fn near(self, change: f64) -> bool {
        let twice = self.build.map_or(0.0, |build| 2.0 * build);
        self.larger() < change.abs() && change.abs() < twice
    }
}

/// Where a row's changes fall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    /// Every pair fell by more than both floors.
    Win,
    /// Every pair fell by more than the noise floor, with no build floor to compare with.
    WinUnproven,
    /// Every pair rose by less than [`PASS_BELOW`].
    Pass,
    /// Every pair rose by [`PASS_BELOW`] or more.
    OwnersCall,
    /// Every pair rose by [`REWORK_FROM`] or more, on a row quiet enough to say so.
    Rework,
}

impl fmt::Display for Band {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Win => "win",
            Self::WinUnproven => "pass, win unproven (no build floor)",
            Self::Pass => "pass",
            Self::OwnersCall => "owner's call",
            Self::Rework => "rework",
        })
    }
}

/// Why a row in a band isn't settled there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hold {
    /// The change is [near](Floors::near) the build floor and no recheck was read.
    NearFloor,
    /// A floor is over [`NOISY_OVER`]: the larger one.
    Noisy(f64),
    /// The arm can't rewind its workload, so its sink's cost dilutes this change.
    NonResettable(f64),
    /// The warm iteration's count isn't known on both sides.
    WarmUnknown,
    /// The warm iteration's count rose by this, past its share of the instructions saved.
    WarmRise {
        /// The rise.
        rise: f64,
        /// What the run saved.
        saved: f64,
    },
    /// Neither side commits a digest, so nothing checked the answer.
    NoDigest,
    /// The base's slope at 2N left the noise floor.
    Unstable,
}

impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NearFloor => f.write_str("near its build floor, needs a recheck"),
            Self::Noisy(floor) => write!(f, "a floor of {floor:.3}% is over {NOISY_OVER}%"),
            Self::NonResettable(change) => {
                write!(f, "non-resettable at {change:+.3}%, owner's call")
            }
            Self::WarmUnknown => f.write_str("warm count unknown, owner's call"),
            Self::WarmRise { rise, saved } => write!(
                f,
                "the warm iteration rose by {rise:.0}, over {:.0}% of the {saved:.0} saved, \
                 owner's call",
                100.0 * WARM_RISE_SHARE
            ),
            Self::NoDigest => f.write_str("no committed digest on either side"),
            Self::Unstable => f.write_str("its slope at 2N leaves the noise floor"),
        }
    }
}

/// What a row's reads come to.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// The band, settled when nothing holds it.
    Judged {
        /// The band.
        band: Band,
        /// Why it isn't settled.
        holds: Vec<Hold>,
    },
    /// A recheck inside the larger floor.
    Neutral,
    /// The reads can't settle it, and why.
    Inconclusive(String),
    /// The sides did different work, which these facts name, so the after side is a new baseline.
    Incomparable(Vec<String>),
}

impl Verdict {
    /// Holds a judged row, and leaves any other as it is.
    pub fn hold(&mut self, why: Hold) {
        if let Self::Judged { holds, .. } = self {
            holds.push(why);
        }
    }

    /// Whether it's a settled win.
    #[must_use]
    pub const fn is_win(&self) -> bool {
        matches!(self, Self::Judged { band: Band::Win, holds } if holds.is_empty())
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Judged { band, holds } if holds.is_empty() => band.fmt(f),
            Self::Judged { band, holds } => {
                let holds: Vec<String> = holds.iter().map(Hold::to_string).collect();
                write!(f, "unsettled {band} ({})", holds.join("; "))
            }
            Self::Neutral => f.write_str("neutral (the recheck is inside the larger floor)"),
            Self::Inconclusive(why) => write!(f, "inconclusive ({why})"),
            Self::Incomparable(facts) => {
                let facts = facts.join(", ");
                write!(f, "incomparable, a new baseline (differs in {facts})")
            }
        }
    }
}

/// The verdict on one arm's changes, before any rule holds or replaces it.
#[must_use]
pub fn judge(deltas: &Deltas, floors: Floors) -> Verdict {
    if deltas.split(floors.noise) {
        return Verdict::Inconclusive("halves split, rerun".to_owned());
    }
    let larger = floors.larger();
    let noisy = larger > NOISY_OVER;
    let band = if deltas.high < -larger {
        if floors.build.is_some() {
            Band::Win
        } else {
            Band::WinUnproven
        }
    } else if deltas.high < PASS_BELOW {
        Band::Pass
    } else if deltas.low < PASS_BELOW {
        return Verdict::Inconclusive(format!("the pairs cross +{PASS_BELOW}%"));
    } else if deltas.low < REWORK_FROM || noisy {
        Band::OwnersCall
    } else {
        Band::Rework
    };
    let holds = noisy.then_some(Hold::Noisy(larger)).into_iter().collect();
    Verdict::Judged { band, holds }
}

/// The verdict on a row [near](Floors::near) its build floor once both revisions were rebuilt and
/// read again. `verdict` stands when they moved the way `first` did, past the larger floor.
#[must_use]
pub fn settle(verdict: Verdict, first: f64, again: &Deltas, larger: f64) -> Verdict {
    if again.split(larger) {
        Verdict::Inconclusive("recheck halves split, rerun".to_owned())
    } else if again.median.abs() <= larger {
        Verdict::Neutral
    } else if (again.median > 0.0) == (first > 0.0) {
        verdict
    } else {
        let why = "the recheck moved the other way, read the build floor again";
        Verdict::Inconclusive(why.to_owned())
    }
}

/// Why a win over `saved` instructions is held when the warm iteration's count rose by `rise`, `None`
/// when it isn't. Work moved into the first iteration leaves the count without being saved.
#[must_use]
pub fn warm_hold(rise: Option<f64>, saved: f64) -> Option<Hold> {
    match rise {
        None => Some(Hold::WarmUnknown),
        Some(rise) if rise > WARM_RISE_SHARE * saved => Some(Hold::WarmRise { rise, saved }),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn floors(noise: f64, build: Option<f64>) -> Floors {
        Floors { noise, build }
    }

    fn deltas(before: &[f64], after: &[f64]) -> Deltas {
        Deltas::new(before, after).expect("paired reads")
    }

    #[test]
    fn a_spread_needs_two_values_and_a_median_over_0() {
        for (values, middle, spread) in [
            (&[][..], None, None),
            (&[3.0][..], Some(3.0), None),
            (&[4.0, 1.0][..], Some(2.5), Some(120.0)),
            (&[100.0, 102.0, 100.0][..], Some(100.0), Some(2.0)),
            (&[0.0, 0.0][..], Some(0.0), None),
            (&[-1.0, -2.0][..], Some(-1.5), None),
            (&[f64::MAX, f64::MAX][..], Some(f64::MAX), Some(0.0)),
        ] {
            assert_eq!(
                (median(values), spread_pct(values)),
                (middle, spread),
                "{values:?}"
            );
        }
    }

    /// No reads, one read, unequal or odd reads, and a count that isn't one all give no change.
    #[test]
    fn only_whole_abba_blocks_of_real_counts_give_a_change() {
        let cases: [(&[f64], &[f64]); 8] = [
            (&[], &[]),
            (&[1.0], &[1.0]),
            (&[1.0; 3], &[1.0; 3]),
            (&[1.0; 2], &[1.0; 4]),
            (&[0.0, 1.0], &[1.0; 2]),
            (&[0.0, 1.0], &[0.0, 1.0]),
            (&[1.0; 2], &[f64::NAN, 1.0]),
            (&[1.0; 2], &[f64::INFINITY, 1.0]),
        ];
        for (before, after) in cases {
            assert_eq!(Deltas::new(before, after), None, "{before:?} {after:?}");
        }
        let two = deltas(&[100.0, 200.0], &[101.0, 206.0]);
        assert_eq!((two.pairs, two.median), (vec![1.0, 3.0], 2.0));
        assert_eq!((two.low, two.high), (1.0, 3.0));
    }

    #[test]
    fn each_band_decides_on_every_bit() {
        let quiet = floors(0.1, Some(0.1));
        let owner = "owner's call";
        let crossing = "inconclusive (the pairs cross +2%)";
        let unproven = "pass, win unproven (no build floor)";
        let wide_pass = "unsettled pass (a floor of 3.000% is over 1%)";
        let wide_call = "unsettled owner's call (a floor of 1.500% is over 1%)";
        let wide_win = "unsettled win (a floor of 1.500% is over 1%)";
        let cases: [(&[f64], Floors, &str); 16] = [
            (&[1.0, 1.05], quiet, "pass"),
            (&[2.0, 2.05], quiet, owner),
            (&[5.0, 5.05], quiet, "rework"),
            (&[4.99, 5.05], quiet, owner),
            // A change that prints as 2.000 and is a hair under it, then a hair over.
            (&[1.9996; 2], quiet, "pass"),
            (&[2.000_000_000_000_004; 2], quiet, owner),
            (&[1.95, 2.0], quiet, crossing),
            (&[-3.0, -2.95], floors(0.1, Some(1.0)), "win"),
            (&[-3.0, -2.95], floors(0.1, Some(3.0)), wide_pass),
            (&[-0.9, -0.8], floors(0.1, Some(1.0)), "pass"),
            // No rebuilds: a win stays unproven.
            (&[-10.0; 2], floors(0.0, None), unproven),
            (&[0.0; 2], floors(0.0, None), "pass"),
            // Halves 0.10004 apart split on 0.1, though both print 0.100.
            (&[0.0, 0.10004], quiet, "inconclusive (halves split, rerun)"),
            (&[0.0, 0.0999], quiet, "pass"),
            // A noisy row never says rework, and its win isn't one.
            (&[9.0, 9.5], floors(1.5, None), wide_call),
            (&[-9.0; 2], floors(0.0, Some(1.5)), wide_win),
        ];
        for (pairs, floors, want) in cases {
            let (low, high) = range(pairs);
            let median = median(pairs).expect("pairs");
            let deltas = Deltas {
                pairs: pairs.to_vec(),
                median,
                low,
                high,
            };
            let got = judge(&deltas, floors);
            assert_eq!(got.to_string(), want, "{pairs:?} {floors:?}");
            assert_eq!(got.is_win(), want == "win", "{pairs:?} {floors:?}");
        }
    }

    /// A steady drift and a read disturbed in every block both leave the halves apart.
    #[test]
    fn a_drift_across_the_run_splits_its_halves() {
        let drift = [100.0, 104.0, 100.0, 104.0, 100.0, 104.0];
        let disturbed = [103.0, 100.0, 103.0, 100.0, 103.0, 100.0];
        for (before, after) in [(&drift, &[102.0; 6]), (&disturbed, &[100.0; 6])] {
            assert!(deltas(before, after).split(0.5), "{before:?}");
        }
        // One arm of identical code built twice, and its reads by perf stat.
        let built = deltas(
            &[3_467.167_525, 3_467.175_937_5],
            &[3_467.173_237_5, 3_467.171_675],
        );
        assert!(!built.split(COUNT_FLOOR));
    }

    #[test]
    fn a_change_near_the_build_floor_is_settled_by_one_recheck() {
        for (change, noise, build, near) in [
            (3.0, 0.5, Some(2.0), true),
            (-1.5, 1.0, Some(0.8), true),
            (1.5, 0.5, Some(2.0), false),
            (4.0, 0.5, Some(2.0), false),
            (3.0, 0.5, None, false),
        ] {
            let floors = floors(noise, build);
            assert_eq!(floors.near(change), near, "{change} {floors:?}");
        }
        let call = || Verdict::Judged {
            band: Band::OwnersCall,
            holds: Vec::new(),
        };
        let mut unread = call();
        unread.hold(Hold::NearFloor);
        let want = "unsettled owner's call (near its build floor, needs a recheck)";
        assert_eq!(unread.to_string(), want);
        let neutral = "neutral (the recheck is inside the larger floor)";
        for (after, want) in [
            ([103.0; 2], "owner's call"),
            ([101.0; 2], neutral),
            (
                [97.0; 2],
                "inconclusive (the recheck moved the other way, read the build floor again)",
            ),
            ([97.0, 103.0], "inconclusive (recheck halves split, rerun)"),
        ] {
            let again = deltas(&[100.0; 2], &after);
            let got = settle(call(), 3.0, &again, 2.0).to_string();
            assert_eq!(got, want, "{after:?}");
        }
    }

    /// Every hold leaves a win unsettled, and says so before it says win.
    #[test]
    fn a_held_win_is_no_win() {
        let warm = |rise| warm_hold(rise, 100.0);
        assert_eq!((warm(Some(5.0)), warm(Some(-9.0))), (None, None));
        let holds = [
            Hold::NearFloor,
            Hold::Noisy(1.5),
            Hold::NonResettable(1.1),
            Hold::NoDigest,
            Hold::Unstable,
            warm(None).expect("a hold"),
            warm(Some(5.1)).expect("a hold"),
        ];
        for hold in holds {
            let mut win = Verdict::Judged {
                band: Band::Win,
                holds: Vec::new(),
            };
            assert!(win.is_win());
            win.hold(hold);
            assert!(!win.is_win(), "{win}");
            assert!(win.to_string().starts_with("unsettled win ("), "{win}");
        }
    }
}
