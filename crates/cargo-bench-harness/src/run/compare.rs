// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/compare.rs
// Purpose:   Each arm's row judged from both sides' reads, and the rules that take in the whole run
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Each arm's row judged from both sides' reads, and the rules that take in the whole run.
//!
//! No committed baseline is read: the noise floor is the wider spread of this run's own reads, and
//! the build floor needs floor rebuilds. Two reads compare only when their facts agree.

use std::collections::{BTreeMap, BTreeSet};

use super::proof::Proof;
use super::{COLD_TICKS, ColdPlan, MAX_PROCESSES, Reads, Selection, Taken, is_control};
use crate::bundle::{RECHECK_SIDES, SIDES};
use crate::record::{Arm, Cpu, Print, SideRun, Work};
use crate::verdict::{
    Band, COUNT_FLOOR, Deltas, Floors, Hold, NON_RESETTABLE_FROM, Verdict, judge, median, settle,
    spread_pct, warm_hold,
};

/// The least ticks a read spans.
pub const MIN_TICKS: u64 = 200;
/// A sibling busy past one tick in this many of the read's may have moved the count.
pub const SIBLING_SHARE: u64 = 100;
/// The busy ticks a sibling is always allowed.
pub const SIBLING_TICKS: u64 = 2;
/// What the name of a metric that counts instructions holds.
const INSTRUCTIONS: &str = "instructions";
/// The facts two sides may both leave unknown: a digest nobody committed, which holds the row's
/// verdict, and the build class of a harness arm.
const UNSAID: [&str; 2] = ["expected digest", "build class"];

/// What two reads must agree on to compare, by name, `None` where the arm doesn't report it. A
/// command source's row has none of what the harness adds, and a harness arm's build class is its
/// profile, which [`Context::builds`] compares.
fn facts(arm: &Arm) -> [(&'static str, Option<String>); 13] {
    let text = |print: Option<&Print>| print.map(Print::to_string);
    let (work, seen, declared) = (arm.work(), arm.observed.as_ref(), arm.declared.as_ref());
    let host = seen.and_then(|seen| seen.host.as_ref());
    let measured = arm.measured.as_ref();
    let class = measured.map(|row| row.work.build_class.to_string());
    [
        ("input fingerprint", text(arm.fingerprint())),
        ("N", work.map(|work| work.n.to_string())),
        ("B", work.map(|work| work.b.to_string())),
        ("unit", work.map(|work| work.unit.to_string())),
        ("tool", work.map(|work| work.tool.to_string())),
        ("build class", class),
        ("metric", Some(arm.metric().to_owned())),
        (
            "expected digest",
            text(seen.and_then(|seen| seen.expect.as_ref())),
        ),
        (
            "start state",
            text(seen.and_then(|seen| seen.state_digest.as_ref())),
        ),
        (
            "end state",
            text(seen.and_then(|seen| seen.end_state_digest.as_ref())),
        ),
        ("cold flag", declared.map(|row| row.cold.to_string())),
        (
            "resettable flag",
            declared.and_then(|row| Some(row.resettable?.to_string())),
        ),
        (
            "host",
            host.filter(|host| host.is_readable())
                .map(|host| format!("{} / {} / {}", host.hostname, host.cpu_model, host.kernel)),
        ),
    ]
}

/// The facts that differ between two reads of one build.
pub(super) fn changed(one: &Arm, other: &Arm) -> Vec<&'static str> {
    let pairs = facts(one).into_iter().zip(facts(other));
    pairs
        .filter(|((_, one), (_, other))| one != other)
        .map(|((name, _), _)| name)
        .collect()
}

/// The facts that differ between the sides, each with both values, and those one side leaves unknown.
/// Both sides may leave an [`UNSAID`] fact unknown, and a command source's row any fact.
fn disagreements(before: &Arm, after: &Arm) -> (Vec<String>, Vec<String>) {
    let harness = before.observed.is_some() || after.observed.is_some();
    let (mut differ, mut unknown) = (Vec::new(), Vec::new());
    for ((name, old), (_, new)) in facts(before).into_iter().zip(facts(after)) {
        match (old, new) {
            (Some(old), Some(new)) if old == new => {}
            (Some(old), Some(new)) => differ.push(format!("{name} {old} -> {new}")),
            (None, None) if UNSAID.contains(&name) || !harness => {}
            (old, new) => {
                let sides = [(SIDES[0], old), (SIDES[1], new)];
                let missing = sides.into_iter().filter(|(_, fact)| fact.is_none());
                let missing: Vec<&str> = missing.map(|(side, _)| side).collect();
                unknown.push(format!("{name} unknown on {}", missing.join(" and ")));
            }
        }
    }
    (differ, unknown)
}

/// What a workload's control did.
#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    /// Its row id.
    pub id: String,
    /// Its median change in percent, `None` when it has none.
    pub change: Option<f64>,
}

/// One arm's row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    /// The arm.
    pub id: String,
    /// Its workload, empty for a command source's row.
    pub workload: String,
    /// What one operation is.
    pub unit: String,
    /// What the row counts.
    pub metric: String,
    /// Iterations a run.
    pub n: u64,
    /// Records an iteration.
    pub b: u64,
    /// Whether it's counted cold.
    pub cold: bool,
    /// The before reads' median, for one operation.
    pub before: Option<f64>,
    /// The after reads'.
    pub after: Option<f64>,
    /// Each pair's change.
    pub deltas: Option<Deltas>,
    /// The recheck's median change.
    pub recheck: Option<f64>,
    /// What the changes are judged against.
    pub floors: Option<Floors>,
    /// The verdict, `None` for a row with nothing to judge.
    pub verdict: Option<Verdict>,
    /// What its builds differ in besides their source, which sends the verdict to the owner.
    pub builds: Vec<&'static str>,
    /// The workload's control.
    pub control: Option<Control>,
    /// What a reader should know beside the verdict.
    pub notes: Vec<String>,
    /// Why the row fails the run.
    pub failed: Option<String>,
}

impl Row {
    fn new(id: &str, arm: &Arm) -> Self {
        let work = arm.work();
        Self {
            id: id.to_owned(),
            workload: arm.workload().to_owned(),
            unit: work.map_or_default(|work| work.unit.to_string()),
            metric: arm.metric().to_owned(),
            n: work.map_or(0, |work| work.n.get()),
            b: work.map_or(0, |work| work.b.get()),
            cold: arm.is_cold(),
            ..Self::default()
        }
    }

    /// Whether a recheck would settle it.
    #[must_use]
    pub fn needs_recheck(&self) -> bool {
        matches!(&self.verdict, Some(Verdict::Judged { holds, .. }) if holds.contains(&Hold::NearFloor))
    }

    /// The verdict as text, with what its builds differ in.
    #[must_use]
    pub fn verdict_text(&self) -> Option<String> {
        let verdict = self.verdict.as_ref()?;
        let verb = match self.builds[..] {
            [] => return Some(verdict.to_string()),
            ["rustc" | "profile"] => "differs",
            _ => "differ",
        };
        let facts = self.builds.join(" and ");
        Some(format!("{verdict} ({facts} {verb}, owner's disposition)"))
    }

    /// The verdict or the failure as text.
    #[must_use]
    pub fn outcome(&self) -> String {
        let failed = self.failed.as_ref().map(|why| format!("failed: {why}"));
        let text = failed.or_else(|| self.verdict_text());
        text.unwrap_or_else(|| "no verdict".to_owned())
    }
}

/// What a comparison reads beside its reads.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// The floor rebuild sides read, in order.
    pub floors: Vec<String>,
    /// ABBA blocks read.
    pub blocks: usize,
    /// The block's `control_arm`, empty for none.
    pub control_arm: String,
    /// What each bench source's two builds differ in besides their source, by its name.
    pub builds: BTreeMap<String, Vec<&'static str>>,
}

/// `id`'s reads on `side`, every one the run asked for and all of one bench.
fn whole<'a>(reads: &'a Reads, side: &str, id: &str, ctx: &Context) -> Result<&'a Taken, String> {
    let taken = reads.get(side).and_then(|arms| arms.get(id));
    let taken = taken.ok_or_else(|| format!("missing on {side}"))?;
    let floor = ctx.floors.iter().any(|floor| floor == side);
    let want = if floor { ctx.blocks } else { 2 * ctx.blocks };
    if taken.reads.len() != want {
        let got = taken.reads.len();
        return Err(format!("{got} of {want} reads on {side}"));
    }
    if !taken.unsteady.is_empty() {
        let unsteady: Vec<&str> = taken.unsteady.iter().copied().collect();
        let unsteady = unsteady.join(", ");
        return Err(format!("{unsteady} changes between reads on {side}"));
    }
    Ok(taken)
}

/// Why the CPUs a side's reads ran on leave its value in doubt, and what to note of them. A command
/// source's reads record none. An `insensitive` arm's instruction count stands through a short read
/// or a busy sibling.
fn doubts(side: &str, taken: &Taken, insensitive: bool) -> (Vec<String>, Vec<&'static str>) {
    let seen = || taken.reads.iter().filter_map(|read| read.observed.as_ref());
    let any = |test: fn(&Cpu) -> bool| seen().flat_map(|seen| &seen.cpus).any(test);
    let busy = |cpu: &Cpu| {
        let allowed = (cpu.interval_ticks / SIBLING_SHARE).max(SIBLING_TICKS);
        cpu.sibling_busy_ticks.is_some_and(|busy| busy > allowed)
    };
    let (mut doubts, mut notes) = (Vec::new(), Vec::new());
    if seen().any(|seen| seen.cpus.is_empty()) {
        doubts.push(format!("no pinned CPU recorded on {side}"));
    }
    if any(|cpu| cpu.interval_ticks < MIN_TICKS) {
        if insensitive {
            notes.push("short read: CPU-time void");
        } else {
            doubts.push(format!("a read under {MIN_TICKS} ticks on {side}, raise N"));
        }
    }
    if any(busy) && !insensitive {
        doubts.push(format!("an SMT sibling was busy on {side}, rerun"));
    }
    if any(|cpu| cpu.sibling_cpu.is_none()) {
        notes.push("no SMT sibling to check");
    }
    (doubts, notes)
}

/// The verdict of `before` against `after`'s reads as the CPUs they ran on allow it, with the
/// changes and what to note. `verdict` gets the changes when nothing puts them in doubt.
fn reading(
    sides: [(&str, &Taken); 2],
    mut unknown: Vec<String>,
    verdict: impl FnOnce(&Deltas) -> Verdict,
) -> Result<(Deltas, Verdict, BTreeSet<&'static str>), String> {
    let [before, after] = sides.map(|(_, taken)| taken.values());
    let deltas = Deltas::new(&before, &after).ok_or("its reads give no change")?;
    let insensitive = sides.iter().all(|(_, taken)| {
        let declared = taken.arm.declared.as_ref();
        declared.is_some_and(|row| row.interference_sensitive == Some(false))
            && taken.arm.metric().contains(INSTRUCTIONS)
    });
    let mut notes = BTreeSet::new();
    for (side, taken) in sides {
        let (doubts, unchecked) = doubts(side, taken, insensitive);
        unknown.extend(doubts);
        notes.extend(unchecked);
    }
    let verdict = if unknown.is_empty() {
        verdict(&deltas)
    } else {
        Verdict::Inconclusive(unknown.join("; "))
    };
    Ok((deltas, verdict, notes))
}

/// Judges `row` from both sides' reads, or says why it fails the run.
fn judge_row(row: &mut Row, reads: &Reads, ctx: &Context) -> Result<(), String> {
    let [before, after] = SIDES.map(|side| whole(reads, side, &row.id, ctx));
    let (before, after) = (before?, after?);
    let [old, new] = [before, after].map(Taken::values);
    let mut builds = vec![median(&old)];
    for side in &ctx.floors {
        let floor = whole(reads, side, &row.id, ctx)?;
        let differ = changed(&before.arm, &floor.arm);
        if !differ.is_empty() {
            let differ = differ.join(", ");
            return Err(format!("{side} rebuilds before and differs in {differ}"));
        }
        builds.push(median(&floor.values()));
    }
    (row.before, row.after) = (median(&old), median(&new));
    let (differ, unknown) = disagreements(&before.arm, &after.arm);
    if !differ.is_empty() {
        row.verdict = Some(Verdict::Incomparable(differ));
        return Ok(());
    }
    let builds: Vec<f64> = builds.into_iter().flatten().collect();
    let least = if row.metric.contains(INSTRUCTIONS) {
        COUNT_FLOOR
    } else {
        0.0
    };
    let (old, new) = spread_pct(&old)
        .zip(spread_pct(&new))
        .ok_or("its reads give no noise floor")?;
    let floors = Floors {
        noise: old.max(new).max(least),
        build: spread_pct(&builds),
    };
    let sides = [(SIDES[0], before), (SIDES[1], after)];
    let (deltas, mut verdict, notes) = reading(sides, unknown, |deltas| judge(deltas, floors))?;
    let declared = after.arm.declared.as_ref();
    if declared.and_then(|row| row.resettable) == Some(false)
        && deltas.median >= NON_RESETTABLE_FROM
    {
        verdict.hold(Hold::NonResettable(deltas.median));
    }
    let digest = |taken: &Taken| {
        let seen = taken.arm.observed.as_ref();
        seen.is_some_and(|seen| seen.expect.is_some())
    };
    if !digest(after) {
        verdict.hold(Hold::NoDigest);
    }
    row.notes.extend(notes.into_iter().map(str::to_owned));
    (row.deltas, row.floors, row.verdict) = (Some(deltas), Some(floors), Some(verdict));
    Ok(())
}

/// The row of an arm either side lists. One the before side alone has fails the run when the
/// inventory requires it. One the after side alone has is new, and has nothing to compare with.
fn compare_arm(id: &str, reads: &Reads, ctx: &Context) -> Option<Row> {
    let [before, after] = SIDES.map(|side| reads.get(side).and_then(|arms| arms.get(id)));
    let mut row = Row::new(id, &after.or(before)?.arm);
    match (before, after) {
        (Some(before), None) => {
            row.before = median(&before.values());
            if before.arm.is_required() {
                row.failed = Some("a required arm, missing on after".to_owned());
            } else {
                row.notes.push("only on before".to_owned());
            }
        }
        (None, Some(after)) => {
            row.after = median(&after.values());
            row.notes.push("new on after".to_owned());
        }
        _ => row.failed = judge_row(&mut row, reads, ctx).err(),
    }
    Some(row)
}

/// Every arm either side has, with the after side's records where it has some.
#[must_use]
pub fn arms(reads: &Reads) -> SideRun {
    let sides = SIDES.into_iter().filter_map(|side| reads.get(side));
    sides
        .flatten()
        .map(|(id, taken)| (id.clone(), taken.arm.clone()))
        .collect()
}

/// Whether both sides have the arm.
#[must_use]
pub fn in_common(reads: &Reads, id: &str) -> bool {
    let has = |side| {
        reads
            .get(side)
            .is_some_and(|arms: &BTreeMap<String, Taken>| arms.contains_key(id))
    };
    SIDES.into_iter().all(has)
}

/// Why the run judges nothing: its proof wasn't read, or a control both sides have moved or wasn't
/// compared.
fn voided(rows: &[Row], controls: &[String], proof: &Proof) -> Option<String> {
    if let Proof::Unconfirmed { note } = proof {
        return Some(format!("unconfirmed: {note}"));
    }
    let mut rows = rows.iter().filter(|row| controls.contains(&row.id));
    rows.find_map(|row| match (&row.deltas, row.floors) {
        (Some(deltas), Some(floors)) if deltas.median.abs() <= floors.noise => None,
        (Some(deltas), _) => Some(format!("control {} moved {:+.3}%", row.id, deltas.median)),
        (None, _) => {
            let why = row.outcome();
            Some(format!("control {} has no change: {why}", row.id))
        }
    })
}

/// Settles a row near its build floor from the reads of one more rebuild of both revisions.
fn recheck_row(row: &mut Row, first: &Reads, again: &Reads, ctx: &Context) -> Result<(), String> {
    let (Some(deltas), Some(floors), Some(verdict)) = (&row.deltas, row.floors, &row.verdict)
    else {
        return Ok(());
    };
    let [before, after] = RECHECK_SIDES.map(|side| whole(again, side, &row.id, ctx));
    let (before, after) = (before?, after?);
    for (side, rebuilt) in SIDES.into_iter().zip([before, after]) {
        let differ = changed(&whole(first, side, &row.id, ctx)?.arm, &rebuilt.arm);
        if !differ.is_empty() {
            return Err(format!("{} differs from {side}", differ.join(", ")));
        }
    }
    let sides = [(RECHECK_SIDES[0], before), (RECHECK_SIDES[1], after)];
    let (first, verdict) = (deltas.median, verdict.clone());
    let settled = |again: &Deltas| settle(verdict, first, again, floors.larger());
    let (again, verdict, _) = reading(sides, Vec::new(), settled)?;
    (row.recheck, row.verdict) = (Some(again.median), Some(verdict));
    Ok(())
}

/// Holds a win the warm iteration's count puts in doubt, and notes any rise in it.
#[allow(
    clippy::cast_precision_loss,
    reason = "a warm count and an arm's operations are under 2^53"
)]
fn check_warm(row: &mut Row, reads: &Reads) {
    let warm = |side: &str| -> Option<f64> {
        let taken = reads.get(side)?.get(&row.id)?;
        let counts = taken.reads.iter().map(|read| {
            let seen = read.observed.as_ref()?;
            seen.warm_count.map(|count| count as f64)
        });
        median(&counts.collect::<Option<Vec<f64>>>()?)
    };
    let [before, after] = SIDES.map(warm);
    let rise = after.zip(before).map(|(after, before)| after - before);
    if let Some(rise) = rise.filter(|rise| *rise > 0.0) {
        row.notes.push(format!("warm count up {rise:.0}"));
    }
    let after = reads.get(SIDES[1]).and_then(|arms| arms.get(&row.id));
    let Some(after) = after.filter(|after| after.arm.observed.is_some()) else {
        return;
    };
    let work = after.arm.work().and_then(Work::operations);
    let (Some(operations), Some(before), Some(deltas)) = (work, row.before, &row.deltas) else {
        return;
    };
    let saved = operations as f64 * before * -deltas.median / 100.0;
    if let Some(verdict) = &mut row.verdict
        && let Verdict::Judged {
            band: Band::Win | Band::WinUnproven,
            ..
        } = verdict
        && let Some(hold) = warm_hold(rise, saved)
    {
        verdict.hold(hold);
    }
}

/// The result of comparing every arm of a run.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The rows, by id.
    pub rows: Vec<Row>,
    /// What the run warns of: arms below the floor, and why nothing is judged.
    pub warnings: Vec<String>,
}

impl Outcome {
    /// How many rows fail the run.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.rows.iter().filter(|row| row.failed.is_some()).count()
    }
}

/// Compares every arm the selection reads, then applies the rules that take in the whole run.
///
/// The proof and the controls come first, then the recheck of a row near its build floor and the
/// warm count, all before anything is printed.
#[must_use]
pub fn compare(
    reads: &Reads,
    recheck: Option<&Reads>,
    ctx: &Context,
    selection: &Selection,
    (plan, proof): (&ColdPlan, &Proof),
) -> Outcome {
    let mut outcome = Outcome::default();
    let arms = arms(reads);
    for id in &selection.measured {
        let Some(arm) = arms.get(id) else { continue };
        let mut row = if plan.below_floor.contains(id) {
            let why = format!(
                "below the floor: {MAX_PROCESSES} cold processes span under {COLD_TICKS} ticks"
            );
            outcome.warnings.push(format!("{id} is {why}"));
            Row {
                notes: vec![why],
                ..Row::new(id, arm)
            }
        } else if let Some(row) = compare_arm(id, reads, ctx) {
            row
        } else {
            continue;
        };
        if !selection.shown.contains(id) {
            row.notes.push("read for a shown arm".to_owned());
        }
        outcome.rows.push(row);
    }
    let controls: Vec<String> = arms
        .iter()
        .filter(|(id, arm)| is_control(id, arm, &ctx.control_arm) && in_common(reads, id))
        .map(|(id, _)| id.clone())
        .collect();
    let void = voided(&outcome.rows, &controls, proof);
    if let Some(why) = &void {
        outcome.warnings.push(format!("no row is judged, {why}"));
    }
    for row in &mut outcome.rows {
        if !matches!(row.verdict, Some(Verdict::Judged { .. })) {
            continue;
        }
        if let Some(why) = &void {
            row.verdict = Some(Verdict::Inconclusive(why.clone()));
            continue;
        }
        let floors = row.floors.zip(row.deltas.as_ref());
        if floors.is_some_and(|(floors, deltas)| floors.near(deltas.median)) {
            if let Some(again) = recheck {
                if let Err(why) = recheck_row(row, reads, again, ctx) {
                    row.verdict = Some(Verdict::Inconclusive(format!("recheck: {why}")));
                }
            } else if let Some(verdict) = &mut row.verdict {
                verdict.hold(Hold::NearFloor);
            }
        }
        if !row.cold {
            check_warm(row, reads);
        }
        if let Some(Verdict::Judged { .. } | Verdict::Neutral) = row.verdict {
            let source = arms.get(&row.id).map_or("", |arm| &arm.source);
            row.builds = ctx.builds.get(source).cloned().unwrap_or_default();
        }
    }
    let of_workload: BTreeMap<String, Control> = outcome
        .rows
        .iter()
        .filter(|row| controls.contains(&row.id))
        .map(|row| {
            let control = Control {
                id: row.id.clone(),
                change: row.deltas.as_ref().map(|deltas| deltas.median),
            };
            (row.workload.clone(), control)
        })
        .collect();
    for row in &mut outcome.rows {
        row.control = of_workload.get(&row.workload).cloned();
        if row.control.is_none() {
            row.notes.push("no control to check for drift".to_owned());
        }
    }
    outcome
}
