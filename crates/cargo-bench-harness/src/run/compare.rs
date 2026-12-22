// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/compare.rs
// Purpose:   Each arm's whole and net rows judged in exploratory mode, and the run's verdicts
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Each arm's whole and net rows judged in exploratory mode.
//!
//! Exploratory mode has no committed baseline: the gate floor is this run's after spread, the
//! build floor needs floor rebuilds, and the arms compared are those both static inventories list.
//! A net row needs the call schedule on both sides, and is refused when the sink-only arm's replay
//! costs as much as the arm's own work.

use std::collections::{BTreeMap, BTreeSet};

use bench_harness::verdict::{
    self, ArmTicks, Cpu, Floor, Floors, Host, Line, NetError, ReadCpus, Recheck, RowKind, Side,
    SideReads, counts_instructions, expected_reads, gate, judged_noise, median, median_text,
    net_floor, net_reads, pct, predates_cpus,
};
use serde_json::{Map, Value};

use super::{ColdPlan, Proof, Reads, Selection, Taken, is_cold, is_control};
use crate::run_record::{STATIC_COLD, STATIC_VIEW, python_json, python_str};

/// The status of an arm whose candidate's cold read stayed short at 200 processes.
pub const BELOW_FLOOR: &str = "below_floor";
/// The fingerprint status that leads two differing fingerprints.
const DIFFERS: &str = "fingerprint differs";
/// The verdict suffix of an arm with no committed expected digest on either side.
pub const PENDING_DIGEST: &str = " (provisional: no committed expected digest on either side)";
/// What a pending digest's only gap reads as.
const BOTH_DIGESTS_UNKNOWN: &str = "expected digest unknown on before and after";

/// Fields that must match across the sides for an arm to compare.
const COMPARABLE: [(&str, &str); 7] = [
    ("expect", "expected digest"),
    ("state_digest", "start state digest"),
    ("end_state_digest", "end state digest"),
    (STATIC_COLD, "cold flag"),
    ("resettable", "resettable flag"),
    ("host", "host"),
    ("schedule", "call schedule"),
];
/// Fields a gungraun arm must report on both sides.
const KNOWN: [(&str, &str); 5] = [
    ("expect", "expected digest"),
    ("state_digest", "start state digest"),
    ("end_state_digest", "end state digest"),
    (STATIC_COLD, "cold flag"),
    ("resettable", "resettable flag"),
];

/// A row's columns beside the verdict module's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extra {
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

/// What a comparison reads beside its reads.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// The floor rebuild sides read, in order.
    pub floors: Vec<String>,
    /// ABBA blocks read.
    pub blocks: usize,
    /// The control arms.
    pub controls: BTreeSet<String>,
    /// The sources whose fixtures both sides select the same way.
    pub steady: BTreeSet<String>,
    /// The gungraun sources.
    pub gungraun: BTreeSet<String>,
}

fn text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(other) => python_str(other),
    }
}

/// A field as it compares: a host with an unreadable part compares as unreported.
fn field(meta: &Map<String, Value>, key: &str) -> String {
    match meta.get(key) {
        Some(Value::Object(parts)) => {
            if parts.values().all(|part| !text(Some(part)).is_empty()) {
                python_json(&Value::Object(parts.clone()))
            } else {
                String::new()
            }
        }
        other => text(other),
    }
}

/// The arm's view id, observed before static, empty when a gungraun arm reports none.
fn view_id(meta: &Map<String, Value>, gungraun: bool) -> String {
    ["view_id", STATIC_VIEW]
        .iter()
        .map(|key| text(meta.get(*key)))
        .find(|view| !view.is_empty())
        .unwrap_or_else(|| {
            if gungraun {
                String::new()
            } else {
                "none".to_owned()
            }
        })
}

fn sides_text(sides: &[&str]) -> String {
    sides.join(" and ")
}

/// Each field a gungraun arm leaves unreported, with the sides missing it.
fn unknown(before: &Map<String, Value>, after: &Map<String, Value>) -> Vec<String> {
    let mut reasons = Vec::new();
    for (key, name) in KNOWN.into_iter().chain([("view_id", "view id")]) {
        let missing: Vec<&str> = [("before", before), ("after", after)]
            .into_iter()
            .filter(|(_, meta)| {
                if key == "view_id" {
                    view_id(meta, true).is_empty()
                } else {
                    field(meta, key).is_empty()
                }
            })
            .map(|(side, _)| side)
            .collect();
        if !missing.is_empty() {
            reasons.push(format!("{name} unknown on {}", sides_text(&missing)));
        }
    }
    reasons
}

/// Each field both sides report that differs.
fn incomparable(before: &Map<String, Value>, after: &Map<String, Value>) -> Vec<String> {
    COMPARABLE
        .into_iter()
        .filter(|(key, _)| {
            let (old, new) = (field(before, key), field(after, key));
            !old.is_empty() && !new.is_empty() && old != new
        })
        .map(|(_, name)| format!("{name} differs"))
        .collect()
}

/// The fingerprint status, whether it fails, and the fingerprint both sides agree on.
fn fingerprint_check(
    before: &BTreeSet<String>,
    after: &BTreeSet<String>,
) -> (String, bool, String) {
    for (side, prints) in [("before", before), ("after", after)] {
        if prints.len() > 1 {
            return (
                format!("fingerprint changes between repeats on {side}"),
                true,
                String::new(),
            );
        }
    }
    let missing: Vec<&str> = [("before", before), ("after", after)]
        .into_iter()
        .filter(|(_, prints)| prints.is_empty())
        .map(|(side, _)| side)
        .collect();
    if !missing.is_empty() {
        return (
            format!("no fingerprint on {}", sides_text(&missing)),
            true,
            String::new(),
        );
    }
    let (old, new) = (before.iter().next(), after.iter().next());
    match (old, new) {
        (Some(old), Some(new)) if old != new => (
            format!("{DIFFERS} (before {old}, after {new})"),
            true,
            String::new(),
        ),
        (_, Some(new)) => ("ok".to_owned(), false, new.clone()),
        _ => ("ok".to_owned(), false, String::new()),
    }
}

/// Each read's pinned CPUs as the verdict module reads them.
fn read_cpus(ticks: &[Option<Vec<Value>>]) -> Vec<ReadCpus> {
    ticks
        .iter()
        .map(|read| {
            read.as_ref().map(|cpus| {
                cpus.iter()
                    .map(|cpu| {
                        let get = |key: &str| cpu.get(key).and_then(Value::as_u64);
                        Cpu::new(
                            usize::try_from(get("cpu").unwrap_or(0)).unwrap_or(usize::MAX),
                            get("sibling_cpu").and_then(|cpu| usize::try_from(cpu).ok()),
                            get("interval_ticks").unwrap_or(0),
                            get("sibling_busy_ticks"),
                        )
                    })
                    .collect()
            })
        })
        .collect()
}

/// Every read's pinned CPUs on one side, every arm's.
fn side_cpus(taken: Option<&Taken>) -> Vec<ReadCpus> {
    taken.map_or_default(|taken| {
        taken
            .ticks
            .values()
            .flat_map(|reads| read_cpus(reads))
            .collect()
    })
}

fn read_hosts(hosts: &[Option<Map<String, Value>>]) -> Vec<Option<Host>> {
    hosts
        .iter()
        .map(|host| {
            host.as_ref().map(|parts| {
                parts
                    .iter()
                    .map(|(part, value)| (part.clone(), text(Some(value))))
                    .collect()
            })
        })
        .collect()
}

/// One arm's reads on every side.
struct ArmReads<'a> {
    reads: &'a Reads,
    id: &'a str,
}

impl<'a> ArmReads<'a> {
    fn values(&self, side: &str) -> &'a [f64] {
        self.reads
            .get(side)
            .and_then(|taken| taken.values.get(self.id))
            .map_or(&[], Vec::as_slice)
    }

    fn taken(&self, side: &str) -> Option<&'a Taken> {
        self.reads.get(side)
    }
}

/// An arm's floors from its after reads and, with floor rebuilds, the before build and each
/// rebuild.
fn floors_of(arm: &ArmReads<'_>, ctx: &Context) -> Floors {
    let mut builds: Vec<(&[f64], usize)> =
        vec![(arm.values("before"), expected_reads("before", ctx.blocks))];
    builds.extend(
        ctx.floors
            .iter()
            .map(|side| (arm.values(side), expected_reads(side, ctx.blocks))),
    );
    if ctx.floors.is_empty() {
        builds.truncate(1);
    }
    Floors::new(arm.values("after"), None, &builds)
}

/// One row being built.
struct Building {
    line: Line,
    extra: Extra,
}

/// Compares one arm: a whole row, and a net row when it names a sink-only arm and counts
/// instructions. A row that fails the run is marked failed.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one rule after another, in hyperi-ci's order"
)]
pub fn compare_arm(
    id: &str,
    reads: &Reads,
    ctx: &Context,
    sink_ids: &BTreeSet<String>,
) -> Vec<(Line, Extra)> {
    let arm = ArmReads { reads, id };
    let after_meta = arm
        .taken("after")
        .and_then(|taken| taken.meta.get(id))
        .cloned()
        .unwrap_or_default();
    let before_meta = arm
        .taken("before")
        .and_then(|taken| taken.meta.get(id))
        .cloned()
        .unwrap_or_default();
    let unit = text(after_meta.get("unit"));
    let kind = if sink_ids.contains(id) {
        RowKind::Sink
    } else {
        RowKind::Whole
    };
    let failed = |status: String| -> Vec<(Line, Extra)> {
        let extra = Extra {
            unit: unit.clone(),
            failed: true,
            ..Extra::default()
        };
        vec![(Line::new(id, kind, &status), extra)]
    };
    let mut sides: Vec<&str> = vec!["before", "after"];
    sides.extend(ctx.floors.iter().map(String::as_str));
    let missing: Vec<&str> = sides
        .iter()
        .copied()
        .filter(|side| arm.values(side).is_empty())
        .collect();
    if !missing.is_empty() {
        return failed(format!("missing on {}", sides_text(&missing)));
    }
    let short: Vec<String> = sides
        .iter()
        .filter(|side| arm.values(side).len() != expected_reads(side, ctx.blocks))
        .map(|side| {
            format!(
                "{side} ({} of {})",
                arm.values(side).len(),
                expected_reads(side, ctx.blocks)
            )
        })
        .collect();
    if !short.is_empty() {
        return failed(format!("short reads on {}", short.join(", ")));
    }
    if predates_cpus(&side_cpus(arm.taken("after"))) {
        return failed("the after harness predates cpus, update the harness".to_owned());
    }
    let metric = after_meta
        .get("metric")
        .map(python_str)
        .filter(|metric| !metric.is_empty())
        .unwrap_or_else(|| "instructions".to_owned());
    let instructions = counts_instructions(Some(&metric));
    let sink = after_meta
        .get("sink_arm")
        .map(python_str)
        .filter(|sink| !sink.is_empty());
    if let Some(sink) = &sink
        && ctx.controls.contains(sink)
    {
        return failed(NetError::Control { sink: sink.clone() }.to_string());
    }
    let floors = floors_of(&arm, ctx);
    let prints = |side: &str| {
        arm.taken(side)
            .and_then(|taken| taken.prints.get(id))
            .cloned()
            .unwrap_or_default()
    };
    let (status, mut fails, fingerprint) = fingerprint_check(&prints("before"), &prints("after"));
    let source = text(after_meta.get("source"));
    let rescheduled = status.starts_with(DIFFERS) && !ctx.steady.contains(&source);
    fails = fails && !rescheduled;
    let harness = ctx.gungraun.contains(&source);
    let extra = Extra {
        unit: unit.clone(),
        b: text(after_meta.get("b")),
        metric,
        cold: is_cold(&after_meta),
        fingerprint,
        expect: [
            text(before_meta.get("expect")),
            text(after_meta.get("expect")),
        ],
        workload: text(after_meta.get("workload")),
        failed: fails,
        ..Extra::default()
    };
    let mut whole = Line::new(id, kind, &status);
    whole.counts = instructions;
    whole.insensitive = [&before_meta, &after_meta]
        .iter()
        .all(|meta| meta.get("interference_sensitive") == Some(&Value::Bool(false)));
    whole.n = text(after_meta.get("n"));
    whole.noise_floor = pct(floors.gate);
    whole.build_floor = pct(floors.build);
    whole.view_id_before = view_id(&before_meta, harness);
    whole.view_id_after = view_id(&after_meta, harness);
    let mut rows = vec![Building {
        line: whole.clone(),
        extra: Extra {
            gate: gate(floors.gate, floors.build, None).to_string(),
            ..extra.clone()
        },
    }];
    let mut net_rows: Option<(Vec<f64>, Vec<f64>)> = None;
    let mut net_floor_value = None;
    let mut refused: Option<String> = None;
    if let Some(sink) = sink.as_ref().filter(|_| instructions) {
        let sink_arm = ArmReads { reads, id: sink };
        let pairs = [
            ("before", arm.values("before"), sink_arm.values("before")),
            ("after", arm.values("after"), sink_arm.values("after")),
        ];
        let schedules: Vec<(&str, String)> = [("before", &before_meta), ("after", &after_meta)]
            .into_iter()
            .map(|(side, meta)| (side, field(meta, "schedule")))
            .collect();
        let unscheduled: Vec<&str> = schedules
            .iter()
            .filter(|(_, schedule)| schedule.is_empty())
            .map(|(side, _)| *side)
            .collect();
        match net_reads(sink, false, &pairs) {
            Err(NetError::AtOrBelow { side, .. }) => {
                refused = Some(format!(
                    "incomparable (the sink-only arm {sink} reads at or above the arm on {side}: \
                     its replay costs as much as the arm's own work, no net verdict)"
                ));
            }
            Err(why) => return failed(why.to_string()),
            Ok(net) => {
                let sink_floors = floors_of(&sink_arm, ctx);
                let (arm_after, sink_after, net_after) = (
                    median(arm.values("after")).unwrap_or(0.0),
                    median(sink_arm.values("after")).unwrap_or(0.0),
                    median(&net[1]).unwrap_or(0.0),
                );
                if let Some(sink_floor) = sink_floors.larger()
                    && net_after <= sink_floor * sink_after / 100.0
                {
                    refused = Some(format!(
                        "incomparable (the net count is within the sink-only arm {sink}'s floor: \
                         no net verdict)"
                    ));
                }
                net_floor_value =
                    net_floor(&floors, &sink_floors, arm_after, sink_after, net_after);
                net_rows = Some((net[0].clone(), net[1].clone()));
            }
        }
        if !unscheduled.is_empty() {
            refused = Some(format!(
                "incomparable (call schedule unknown on {}: no net verdict)",
                sides_text(&unscheduled)
            ));
        } else if schedules[0].1 != schedules[1].1 {
            refused = Some("incomparable (call schedule differs: no net verdict)".to_owned());
        }
        let mut net = whole;
        net.kind = RowKind::Net;
        sink.clone_into(&mut net.sink_arm);
        net.net_floor = pct(net_floor_value);
        rows.push(Building {
            line: net,
            extra: Extra {
                gate: gate(floors.gate, floors.build, net_floor_value).to_string(),
                ..extra
            },
        });
    }
    let sink_name = sink.unwrap_or_default();
    let sink_reads = ArmReads {
        reads,
        id: &sink_name,
    };
    let mut out = Vec::new();
    for Building {
        mut line,
        mut extra,
    } in rows
    {
        let is_net = line.kind == RowKind::Net;
        let (before, after): (&[f64], &[f64]) = match (&net_rows, is_net) {
            (Some((before, after)), true) => (before, after),
            (None, true) => (&[], &[]),
            _ => (arm.values("before"), arm.values("after")),
        };
        line.after = median_text(after);
        if is_net && let Some(reason) = &refused {
            line.before = median_text(before);
            line.verdict.clone_from(reason);
            out.push((line, extra));
            continue;
        }
        let mut others = incomparable(&before_meta, &after_meta);
        if rescheduled {
            others.insert(0, "schedule changed".to_owned());
        }
        if !others.is_empty() {
            line.before = median_text(before);
            line.verdict = if others.len() == 1 && rescheduled {
                verdict::RESCHEDULED.to_owned()
            } else {
                format!(
                    "{} ({}): new baseline, owner's disposition",
                    verdict::INCOMPARABLE,
                    others.join(", ")
                )
            };
            out.push((line, extra));
            continue;
        }
        let (noise, build, floor) = if is_net {
            (
                net_floor_value,
                floors.build.and(net_floor_value),
                Floor::Net,
            )
        } else {
            (
                floors.gate.map(|floor| judged_noise(floor, instructions)),
                floors.build,
                Floor::Noise,
            )
        };
        if let Err(why) = line.judge(before, after, noise, build, floor) {
            line.status = why.to_string();
            extra.failed = true;
            out.push((line, extra));
            continue;
        }
        let gaps = if harness {
            unknown(&before_meta, &after_meta)
        } else {
            Vec::new()
        };
        let pending = gaps == [BOTH_DIGESTS_UNKNOWN];
        if !gaps.is_empty() && !pending {
            line.verdict = format!("inconclusive ({})", gaps.join("; "));
        }
        line.dispositions(after_meta.get("resettable").and_then(Value::as_bool));
        if !extra.failed {
            let taken = |side: &str| arm.taken(side);
            let cpus: Vec<Vec<ReadCpus>> = ["before", "after"]
                .iter()
                .map(|side| {
                    taken(side)
                        .and_then(|t| t.ticks.get(id))
                        .map_or_else(Vec::new, |t| read_cpus(t))
                })
                .collect();
            let hosts: Vec<Vec<Option<Host>>> = ["before", "after"]
                .iter()
                .map(|side| {
                    taken(side)
                        .and_then(|t| t.hosts.get(id))
                        .map_or_else(Vec::new, |h| read_hosts(h))
                })
                .collect();
            let side_reads = [
                SideReads {
                    side: Side::Before,
                    cpus: &cpus[0],
                    hosts: &hosts[0],
                },
                SideReads {
                    side: Side::After,
                    cpus: &cpus[1],
                    hosts: &hosts[1],
                },
            ];
            let sink_cpus: Vec<Vec<ReadCpus>> = ["before", "after"]
                .iter()
                .map(|side| {
                    sink_reads
                        .taken(side)
                        .and_then(|t| t.ticks.get(&sink_name))
                        .map_or_else(Vec::new, |t| read_cpus(t))
                })
                .collect();
            let replay = [
                (Side::Before, sink_cpus[0].as_slice()),
                (Side::After, sink_cpus[1].as_slice()),
            ];
            let predating: Vec<Side> = [(Side::Before, "before"), (Side::After, "after")]
                .into_iter()
                .filter(|(_, side)| predates_cpus(&side_cpus(taken(side))))
                .map(|(side, _)| side)
                .collect();
            line.apply_ticks(&ArmTicks {
                sides: &side_reads,
                replay: is_net.then_some(&replay[..]),
                predating: &predating,
                sink_only: sink_ids.contains(id),
            });
        }
        let judged = !line.verdict.is_empty()
            && !line.verdict.starts_with("inconclusive")
            && !verdict::new_baseline(&line.verdict);
        if pending && judged {
            line.verdict.push_str(PENDING_DIGEST);
        }
        out.push((line, extra));
    }
    out
}

/// The result of comparing every arm of a run.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The rows, in the order printed.
    pub lines: Vec<Line>,
    /// Each row's columns beside the verdict module's.
    pub extras: Vec<Extra>,
    /// Rows that failed the run.
    pub failed: usize,
    /// What the run warns of: arms below the floor and unconfirmed rows.
    pub warnings: Vec<String>,
}

/// The arms both static inventories list, those one side alone lists with which side, and every
/// arm's record.
pub type Inventories = (
    BTreeSet<String>,
    Vec<(String, &'static str)>,
    BTreeMap<String, Map<String, Value>>,
);

/// The arms both static inventories list, those one side alone lists, and every arm's record from
/// the after side, else the before side.
#[must_use]
pub fn inventories(reads: &Reads) -> Inventories {
    let empty = Taken::default();
    let before = reads.get("before").unwrap_or(&empty);
    let after = reads.get("after").unwrap_or(&empty);
    let common: BTreeSet<String> = before
        .inventory
        .intersection(&after.inventory)
        .cloned()
        .collect();
    let mut one_sided: Vec<(String, &'static str)> = before
        .inventory
        .difference(&after.inventory)
        .map(|id| (id.clone(), "only in before's inventory"))
        .collect();
    one_sided.extend(
        after
            .inventory
            .difference(&before.inventory)
            .map(|id| (id.clone(), "only in after's inventory")),
    );
    let mut meta = before.meta.clone();
    for (id, fields) in &after.meta {
        meta.insert(id.clone(), fields.clone());
    }
    (common, one_sided, meta)
}

/// Compares every arm the selection reads, then applies the run-wide rules: control drift, the
/// proof, the near-floor recheck and the warm-count check.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "the run-wide rules in hyperi-ci's order"
)]
pub fn compare(
    reads: &Reads,
    recheck: Option<&Reads>,
    ctx: &Context,
    selection: &Selection,
    (plan, proof): (&ColdPlan, &Proof),
) -> Outcome {
    let (common, one_sided, meta) = inventories(reads);
    let empty = Map::new();
    let sink_ids: BTreeSet<String> = selection
        .measured
        .iter()
        .filter_map(|id| meta.get(id)?.get("sink_arm").map(python_str))
        .collect();
    let mut outcome = Outcome::default();
    for id in selection.measured.iter().filter(|id| common.contains(*id)) {
        if plan.below_floor.contains(id) {
            let mut line = Line::new(id, RowKind::Whole, BELOW_FLOOR);
            line.n = text(meta.get(id).unwrap_or(&empty).get("n"));
            outcome.lines.push(line);
            outcome.extras.push(Extra {
                cold: true,
                workload: text(meta.get(id).unwrap_or(&empty).get("workload")),
                ..Extra::default()
            });
            outcome.warnings.push(format!(
                "{id} is below the floor: {} cold processes span under {} ticks, so it has no \
                 reading (drop it or move it to a warm arm)",
                super::MAX_PROCESSES,
                super::COLD_TICKS
            ));
            continue;
        }
        for (mut line, extra) in compare_arm(id, reads, ctx, &sink_ids) {
            if !selection.shown.contains(id) {
                line.status = format!("{} (read for a shown arm)", line.status);
            }
            if selection.uncontrolled.contains(&extra.workload) {
                line.status = format!("{} (no control in selection)", line.status);
            }
            outcome.failed += usize::from(extra.failed);
            outcome.lines.push(line);
            outcome.extras.push(extra);
        }
    }
    for (id, status) in one_sided {
        if selection.shown.contains(&id) {
            outcome.lines.push(Line::new(&id, RowKind::Whole, status));
            outcome.extras.push(Extra::default());
        }
    }
    let controls: Vec<&str> = ctx.controls.iter().map(String::as_str).collect();
    verdict::control_drift(&mut outcome.lines, &controls);
    if let Some(why) = proof.unconfirmed() {
        for line in &mut outcome.lines {
            if !line.verdict.is_empty() {
                line.verdict = format!("inconclusive (unconfirmed: {why})");
            }
        }
        outcome
            .warnings
            .push(format!("every row is unconfirmed: {why}"));
    }
    let near: Vec<(usize, f64)> = outcome
        .lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| Some((index, line.near_floor()?)))
        .collect();
    for (index, larger) in &near {
        let line = &mut outcome.lines[*index];
        let Some(recheck) = recheck else {
            line.mark_near();
            continue;
        };
        let values = |side: &str, id: &str| -> Vec<f64> {
            recheck
                .get(side)
                .and_then(|taken| taken.values.get(id))
                .cloned()
                .unwrap_or_default()
        };
        let cpus = |side: &str, id: &str| -> Vec<ReadCpus> {
            recheck
                .get(side)
                .and_then(|taken| taken.ticks.get(id))
                .map_or_else(Vec::new, |reads| read_cpus(reads))
        };
        let id = line.id.clone();
        let sink = (line.kind == RowKind::Net).then(|| line.sink_arm.clone());
        let (before, after) = (values("recheck-before", &id), values("recheck-after", &id));
        let sink_values = sink.as_ref().map(|sink| {
            (
                values("recheck-before", sink),
                values("recheck-after", sink),
            )
        });
        let (cpus_before, cpus_after) = (cpus("recheck-before", &id), cpus("recheck-after", &id));
        let sink_cpus = sink
            .as_ref()
            .map(|sink| (cpus("recheck-before", sink), cpus("recheck-after", sink)));
        line.recheck(
            &Recheck {
                before: &before,
                after: &after,
                sink: sink_values
                    .as_ref()
                    .map(|(b, a)| (b.as_slice(), a.as_slice())),
                cpus: [&cpus_before, &cpus_after],
                sink_cpus: sink_cpus
                    .as_ref()
                    .map(|(b, a)| [b.as_slice(), a.as_slice()]),
            },
            *larger,
        );
    }
    if let Some(recheck) = recheck {
        let sinks: Vec<&str> = sink_ids.iter().map(String::as_str).collect();
        let paths = |id: &str| -> Vec<Vec<f64>> {
            let mut paths: Vec<Vec<f64>> = std::iter::once("before")
                .chain(ctx.floors.iter().map(String::as_str))
                .map(|side| {
                    reads
                        .get(side)
                        .and_then(|taken| taken.values.get(id))
                        .cloned()
                        .unwrap_or_default()
                })
                .collect();
            paths.push(
                recheck
                    .get("recheck-before")
                    .and_then(|taken| taken.values.get(id))
                    .cloned()
                    .unwrap_or_default(),
            );
            paths
        };
        verdict::floor_raises(&mut outcome.lines, paths, &sinks);
    }
    for line in &mut outcome.lines {
        let arm_meta = meta.get(&line.id).unwrap_or(&empty);
        if is_cold(arm_meta) || line.verdict.is_empty() {
            continue;
        }
        let warm = |side: &str| -> Vec<Option<f64>> {
            reads
                .get(side)
                .and_then(|taken| taken.warm.get(&line.id))
                .cloned()
                .unwrap_or_default()
        };
        let rise = verdict::warm_rise(&warm("before"), &warm("after"));
        let harness = ctx.gungraun.contains(&text(arm_meta.get("source")));
        line.warm_check(rise, harness);
    }
    let control_of: BTreeMap<String, (String, String)> = outcome
        .lines
        .iter()
        .zip(&outcome.extras)
        .filter(|(line, _)| line.kind != RowKind::Net && ctx.controls.contains(&line.id))
        .map(|(line, extra)| {
            (
                extra.workload.clone(),
                (line.id.clone(), line.delta_pct.clone()),
            )
        })
        .collect();
    for extra in &mut outcome.extras {
        if let Some((id, delta)) = control_of.get(&extra.workload) {
            extra.control_id.clone_from(id);
            extra.control_delta_pct.clone_from(delta);
        }
    }
    outcome
}

/// The controls a run reads: the inventory's and the block's `control_arm`.
#[must_use]
pub fn controls(
    meta: &BTreeMap<String, Map<String, Value>>,
    control_arm: &str,
) -> BTreeSet<String> {
    meta.iter()
        .filter(|(id, fields)| is_control(id, fields, control_arm))
        .map(|(id, _)| id.clone())
        .collect()
}

/// The sources whose fixture records both sides select the same way: equal fixture hashes and
/// equal, non-null selection trees.
#[must_use]
pub fn steady_sources(before: &Value, after: &Value) -> BTreeSet<String> {
    if before["fixtures"] != after["fixtures"] {
        return BTreeSet::new();
    }
    after["selection_trees"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, tree)| {
            !tree.is_null() && before["selection_trees"][name.as_str()] == **tree
        })
        .map(|(name, _)| name.clone())
        .collect()
}
