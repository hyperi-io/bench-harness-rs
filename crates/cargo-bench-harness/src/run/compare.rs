// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/compare.rs
// Purpose:   Each arm's row judged in exploratory mode, and the run's verdicts
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Each arm's row judged in exploratory mode.
//!
//! Exploratory mode has no committed baseline: the gate floor is this run's after spread, the
//! build floor needs floor rebuilds, and the arms compared are those both static inventories list.

use std::collections::{BTreeMap, BTreeSet};

use bench_harness::verdict::{
    self, ArmTicks, Floors, Host, Line, ReadCpus, Recheck, Side, SideReads, counts_instructions,
    expected_reads, gate, judged_noise, median_text, pct, predates_cpus,
};

use super::proof::Proof;
use super::{ColdPlan, Reads, Selection, Taken, is_control};
use crate::record::{Arm, Observed, Print, SideRun};

/// The status of an arm whose candidate's cold read stayed short at 200 processes.
pub const BELOW_FLOOR: &str = "below_floor";
/// The verdict suffix of an arm with no committed expected digest on either side.
pub const PENDING_DIGEST: &str = " (provisional: no committed expected digest on either side)";

/// A row: the verdict module's line and what a reader needs beside it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// The judged line.
    pub line: Line,
    /// Whether the row is gated, and why not.
    pub gate: String,
    /// What one operation is.
    pub unit: String,
    /// The batch size.
    pub b: String,
    /// What the row counts.
    pub metric: String,
    /// The inventory's cold flag.
    pub cold: bool,
    /// The input fingerprint both sides agreed on.
    pub fingerprint: String,
    /// Each side's expected digest.
    pub expect: [String; 2],
    /// The arm's workload.
    pub workload: String,
    /// The workload's control arm.
    pub control_id: String,
    /// The control's printed change.
    pub control_delta_pct: String,
    /// Whether the row failed the run.
    pub failed: bool,
}

impl Row {
    /// A row with no reading, for the arm `id`.
    fn new(id: &str, status: &str) -> Self {
        Self {
            line: Line::new(id, status),
            ..Self::default()
        }
    }
}

/// What a comparison reads beside its reads.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// The floor rebuild sides read, in order.
    pub floors: Vec<String>,
    /// ABBA blocks read.
    pub blocks: usize,
    /// The control arms.
    pub controls: BTreeSet<String>,
    /// The gungraun sources, whose arms the harness reports in full.
    pub gungraun: BTreeSet<String>,
}

/// The fields two sides must agree on for an arm to compare, each `None` where the side doesn't
/// report it. A host with an unreadable part counts as unreported.
fn facts(arm: &Arm) -> [(&'static str, Option<String>); 6] {
    let seen = arm.observed.as_ref();
    let print = |of: fn(&Observed) -> &Option<Print>| {
        seen.and_then(|seen| of(seen).as_ref().map(Print::to_string))
    };
    let declared = arm.declared.as_ref();
    let host = seen
        .and_then(|seen| seen.host.as_ref())
        .filter(|host| host.values().all(|part| !part.is_empty()))
        .map(|host| format!("{host:?}"));
    [
        ("expected digest", print(|seen| &seen.expect)),
        ("start state digest", print(|seen| &seen.state_digest)),
        ("end state digest", print(|seen| &seen.end_state_digest)),
        ("cold flag", declared.map(|row| row.cold.to_string())),
        (
            "resettable flag",
            declared.and_then(|row| Some(row.resettable?.to_string())),
        ),
        ("host", host),
    ]
}

/// Which of the fields a harness arm reports differ between the sides, and which are unknown on
/// one. The host rules cover an unknown host.
fn disagreements(before: &Arm, after: &Arm) -> (Vec<String>, Vec<String>) {
    let (mut differ, mut unknown) = (Vec::new(), Vec::new());
    for ((name, old), (_, new)) in facts(before).into_iter().zip(facts(after)) {
        match (old, new) {
            (Some(old), Some(new)) if old != new => differ.push(format!("{name} differs")),
            (Some(_), Some(_)) => {}
            _ if name == "host" => {}
            (old, new) => {
                let sides = [("before", old), ("after", new)];
                let missing: Vec<&str> = sides
                    .into_iter()
                    .filter(|(_, fact)| fact.is_none())
                    .map(|(side, _)| side)
                    .collect();
                unknown.push(format!("{name} unknown on {}", missing.join(" and ")));
            }
        }
    }
    (differ, unknown)
}

/// The fingerprint two sides agree on, or why the row fails. Two sides that each read one schedule
/// and differ give `None`.
fn agreed_print(before: &Taken, after: &Taken) -> Result<Option<Print>, String> {
    let sides = [("before", before), ("after", after)];
    if let Some((side, _)) = sides.iter().find(|(_, taken)| taken.prints.len() > 1) {
        return Err(format!("fingerprint changes between repeats on {side}"));
    }
    let missing: Vec<&str> = sides
        .iter()
        .filter(|(_, taken)| taken.prints.is_empty())
        .map(|(side, _)| *side)
        .collect();
    if !missing.is_empty() {
        return Err(format!("no fingerprint on {}", missing.join(" and ")));
    }
    Ok(after.prints.intersection(&before.prints).next().cloned())
}

/// One arm's reads on every side.
#[derive(Clone, Copy)]
struct ArmReads<'a> {
    reads: &'a Reads,
    id: &'a str,
}

impl<'a> ArmReads<'a> {
    fn taken(self, side: &str) -> Option<&'a Taken> {
        self.reads.get(side)?.get(self.id)
    }

    fn values(self, side: &str) -> Vec<f64> {
        self.taken(side)
            .map_or_default(|taken| taken.reads.iter().map(|read| read.value).collect())
    }

    /// `of` each read's observed row.
    fn seen<T>(self, side: &str, of: impl Fn(Option<&Observed>) -> T) -> Vec<T> {
        self.taken(side).map_or_default(|taken| {
            let reads = taken.reads.iter();
            reads.map(|read| of(read.observed.as_ref())).collect()
        })
    }

    fn cpus(self, side: &str) -> Vec<ReadCpus> {
        self.seen(side, |seen| seen.map(|seen| seen.cpus.clone()))
    }

    fn hosts(self, side: &str) -> Vec<Option<Host>> {
        self.seen(side, |seen| seen.and_then(|seen| seen.host.clone()))
    }

    #[allow(clippy::cast_precision_loss, reason = "a warm count is under 2^53")]
    fn warm(self, side: &str) -> Vec<Option<f64>> {
        self.seen(side, |seen| {
            seen.and_then(|seen| seen.warm_count)
                .map(|count| count as f64)
        })
    }
}

/// Whether every observed row on `side`, of any arm, records no pinned CPU.
fn predates(reads: &Reads, side: &str) -> bool {
    let cpus: Vec<ReadCpus> = reads
        .get(side)
        .into_iter()
        .flat_map(|arms| arms.keys())
        .flat_map(|id| ArmReads { reads, id }.cpus(side))
        .collect();
    predates_cpus(&cpus)
}

/// Compares one arm. A row that fails the run is marked failed.
#[must_use]
pub fn compare_arm(id: &str, reads: &Reads, ctx: &Context) -> Row {
    judge_arm(ArmReads { reads, id }, ctx).unwrap_or_else(|(unit, status)| Row {
        unit,
        failed: true,
        ..Row::new(id, &status)
    })
}

/// [`compare_arm`]'s row, or the unit and the reason of an arm that can't be compared at all.
fn judge_arm(arm: ArmReads<'_>, ctx: &Context) -> Result<Row, (String, String)> {
    let nothing = Taken::default();
    let [before, after] = ["before", "after"].map(|side| arm.taken(side).unwrap_or(&nothing));
    let declared = after.arm.declared.as_ref();
    let unit = declared.map_or_default(|row| row.unit.to_string());
    let failed = |status: String| (unit.clone(), status);
    let sides: Vec<&str> = ["before", "after"]
        .into_iter()
        .chain(ctx.floors.iter().map(String::as_str))
        .collect();
    let mut missing = Vec::new();
    let mut short = Vec::new();
    for side in &sides {
        let (got, want) = (arm.values(side).len(), expected_reads(side, ctx.blocks));
        if got == 0 {
            missing.push(*side);
        } else if got != want {
            short.push(format!("{side} ({got} of {want})"));
        }
    }
    if !missing.is_empty() {
        return Err(failed(format!("missing on {}", missing.join(" and "))));
    }
    if !short.is_empty() {
        return Err(failed(format!("short reads on {}", short.join(", "))));
    }
    if predates(arm.reads, "after") {
        let status = "the after harness predates cpus, update the harness";
        return Err(failed(status.to_owned()));
    }
    let (old, new) = (arm.values("before"), arm.values("after"));
    let rebuilds: Vec<(Vec<f64>, usize)> = std::iter::once("before")
        .chain(ctx.floors.iter().map(String::as_str))
        .map(|side| (arm.values(side), expected_reads(side, ctx.blocks)))
        .collect();
    let builds: Vec<(&[f64], usize)> = rebuilds
        .iter()
        .map(|(reads, want)| (reads.as_slice(), *want))
        .collect();
    let floors = Floors::new(&new, None, &builds);
    let metric = after.arm.metric().to_owned();
    let print = agreed_print(before, after);
    let expect = [before, after].map(|taken| {
        let seen = taken.arm.observed.as_ref();
        seen.and_then(|seen| seen.expect.as_ref())
            .map_or_default(Print::to_string)
    });
    let mut row = Row {
        gate: gate(floors.gate, floors.build).to_string(),
        unit: unit.clone(),
        b: declared.map_or_default(|row| row.b.to_string()),
        metric,
        cold: after.arm.is_cold(),
        expect,
        workload: after.arm.workload().to_owned(),
        failed: print.is_err(),
        ..Row::new(arm.id, "ok")
    };
    let line = &mut row.line;
    line.counts = counts_instructions(Some(&row.metric));
    line.insensitive = [before, after].iter().all(|taken| {
        let declared = taken.arm.declared.as_ref();
        declared.is_some_and(|row| row.interference_sensitive == Some(false))
    });
    line.n = after.arm.n().map_or_default(|n| n.to_string());
    line.noise_floor = pct(floors.gate);
    line.build_floor = pct(floors.build);
    line.after = median_text(&new);
    let (mut differ, unknown) = disagreements(&before.arm, &after.arm);
    let rescheduled = print == Ok(None);
    match print {
        Ok(Some(print)) => row.fingerprint = print.to_string(),
        Ok(None) => {
            let of = |taken: &Taken| taken.prints.first().map_or_default(Print::to_string);
            line.status = format!(
                "fingerprint differs (before {}, after {})",
                of(before),
                of(after)
            );
            differ.insert(0, "schedule changed".to_owned());
        }
        Err(why) => line.status = why,
    }
    if !differ.is_empty() {
        line.before = median_text(&old);
        line.verdict = if rescheduled && differ.len() == 1 {
            verdict::RESCHEDULED.to_owned()
        } else {
            format!(
                "{} ({}): new baseline, owner's disposition",
                verdict::INCOMPARABLE,
                differ.join(", ")
            )
        };
        return Ok(row);
    }
    let noise = floors.gate.map(|floor| judged_noise(floor, line.counts));
    if let Err(why) = line.judge(&old, &new, noise, floors.build) {
        line.status = why.to_string();
        row.failed = true;
        return Ok(row);
    }
    let harness = ctx.gungraun.contains(&after.arm.source);
    let pending = harness && unknown == ["expected digest unknown on before and after"];
    if harness && !unknown.is_empty() && !pending {
        line.verdict = format!("inconclusive ({})", unknown.join("; "));
    }
    line.dispositions(declared.and_then(|row| row.resettable));
    if !row.failed {
        let sides = [(Side::Before, "before"), (Side::After, "after")];
        let cpus = sides.map(|(_, side)| arm.cpus(side));
        let hosts = sides.map(|(_, side)| arm.hosts(side));
        let reads = [0, 1].map(|at| SideReads {
            side: sides[at].0,
            cpus: &cpus[at],
            hosts: &hosts[at],
        });
        // The after side was refused above when it predates them.
        let predating: &[Side] = if predates(arm.reads, "before") {
            &[Side::Before]
        } else {
            &[]
        };
        line.apply_ticks(&ArmTicks {
            sides: &reads,
            predating,
        });
    }
    if pending && !line.verdict.starts_with("inconclusive") {
        line.verdict.push_str(PENDING_DIGEST);
    }
    Ok(row)
}

/// The result of comparing every arm of a run.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The rows, in the order printed.
    pub rows: Vec<Row>,
    /// Rows that failed the run.
    pub failed: usize,
    /// What the run warns of: arms below the floor and unconfirmed rows.
    pub warnings: Vec<String>,
}

/// Every arm either side's static inventory lists, with the after side's record where it has one.
#[must_use]
pub fn arms(reads: &Reads) -> SideRun {
    ["before", "after"]
        .into_iter()
        .filter_map(|side| reads.get(side))
        .flatten()
        .filter(|(_, taken)| taken.arm.declared.is_some())
        .map(|(id, taken)| (id.clone(), taken.arm.clone()))
        .collect()
}

/// Whether `side`'s static inventory lists the arm.
fn lists(reads: &Reads, side: &str, id: &str) -> bool {
    let taken = ArmReads { reads, id }.taken(side);
    taken.is_some_and(|taken| taken.arm.declared.is_some())
}

/// Compares every arm the selection reads, then applies the run-wide rules: control drift, the
/// proof, the near-floor recheck and the warm-count check.
#[must_use]
pub fn compare(
    reads: &Reads,
    recheck: Option<&Reads>,
    ctx: &Context,
    selection: &Selection,
    (plan, proof): (&ColdPlan, &Proof),
) -> Outcome {
    let mut outcome = Outcome::default();
    let mut one_sided = Vec::new();
    for (id, arm) in arms(reads) {
        let gone = [("before", "after"), ("after", "before")]
            .into_iter()
            .find(|(_, other)| !lists(reads, other, &id));
        if let Some((side, _)) = gone {
            if selection.shown.contains(&id) {
                one_sided.push(Row::new(&id, &format!("only in {side}'s inventory")));
            }
            continue;
        }
        if !selection.measured.contains(&id) {
            continue;
        }
        if plan.below_floor.contains(&id) {
            let mut row = Row {
                cold: true,
                workload: arm.workload().to_owned(),
                ..Row::new(&id, BELOW_FLOOR)
            };
            row.line.n = arm.n().map_or_default(|n| n.to_string());
            outcome.rows.push(row);
            outcome.warnings.push(format!(
                "{id} is below the floor: {} cold processes span under {} ticks, so it has no \
                 reading (drop it or move it to a warm arm)",
                super::MAX_PROCESSES,
                super::COLD_TICKS
            ));
            continue;
        }
        let mut row = compare_arm(&id, reads, ctx);
        if !selection.shown.contains(&id) {
            row.line.status.push_str(" (read for a shown arm)");
        }
        if selection.uncontrolled.contains(&row.workload) {
            row.line.status.push_str(" (no control in selection)");
        }
        outcome.failed += usize::from(row.failed);
        outcome.rows.push(row);
    }
    outcome.rows.extend(one_sided);
    let mut lines: Vec<Line> = outcome
        .rows
        .iter_mut()
        .map(|row| std::mem::take(&mut row.line))
        .collect();
    let controls: Vec<&str> = ctx.controls.iter().map(String::as_str).collect();
    verdict::control_drift(&mut lines, &controls);
    if let Proof::Unconfirmed { note } = proof {
        for line in lines.iter_mut().filter(|line| !line.verdict.is_empty()) {
            line.verdict = format!("inconclusive (unconfirmed: {note})");
        }
        let warning = format!("every row is unconfirmed: {note}");
        outcome.warnings.push(warning);
    }
    settle(&mut lines, reads, recheck, ctx);
    for (row, line) in outcome.rows.iter_mut().zip(lines) {
        row.line = line;
        if row.cold || row.line.verdict.is_empty() {
            continue;
        }
        let id = row.line.id.clone();
        let arm = ArmReads { reads, id: &id };
        let rise = verdict::warm_rise(&arm.warm("before"), &arm.warm("after"));
        let source = arm.taken("after").map(|taken| &taken.arm.source);
        let harness = source.is_some_and(|source| ctx.gungraun.contains(source));
        row.line.warm_check(rise, harness);
    }
    let control_of: BTreeMap<String, (String, String)> = outcome
        .rows
        .iter()
        .filter(|row| ctx.controls.contains(&row.line.id))
        .map(|row| {
            let control = (row.line.id.clone(), row.line.delta_pct.clone());
            (row.workload.clone(), control)
        })
        .collect();
    for row in &mut outcome.rows {
        if let Some((id, delta)) = control_of.get(&row.workload) {
            row.control_id.clone_from(id);
            row.control_delta_pct.clone_from(delta);
        }
    }
    outcome
}

/// Settles each row near its build floor from the recheck's reads, or marks it when there are none.
fn settle(lines: &mut [Line], reads: &Reads, recheck: Option<&Reads>, ctx: &Context) {
    for line in lines.iter_mut() {
        let Some(larger) = line.near_floor() else {
            continue;
        };
        let Some(recheck) = recheck else {
            line.mark_near();
            continue;
        };
        let id = line.id.clone();
        let again = ArmReads {
            reads: recheck,
            id: &id,
        };
        let sides = ["recheck-before", "recheck-after"];
        let [before, after] = sides.map(|side| again.values(side));
        let cpus = sides.map(|side| again.cpus(side));
        line.recheck(
            &Recheck {
                before: &before,
                after: &after,
                cpus: [&cpus[0], &cpus[1]],
            },
            larger,
        );
    }
    if let Some(recheck) = recheck {
        verdict::floor_raises(lines, |id| {
            let (first, again) = (ArmReads { reads, id }, ArmReads { reads: recheck, id });
            std::iter::once("before")
                .chain(ctx.floors.iter().map(String::as_str))
                .map(|side| first.values(side))
                .chain([again.values("recheck-before")])
                .collect()
        });
    }
}

/// The controls a run reads: the inventory's and the block's `control_arm`.
#[must_use]
pub fn controls(arms: &SideRun, control_arm: &str) -> BTreeSet<String> {
    arms.iter()
        .filter(|(id, arm)| is_control(id, arm, control_arm))
        .map(|(id, _)| id.clone())
        .collect()
}
