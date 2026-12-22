// Project:   bench-harness
// File:      crates/bench-harness/src/inventory.rs
// Purpose:   The inventory: one line an arm, written before any arm runs
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A reader pairs each count with the arm that made it through the inventory's `bench_key`, and
//! knows which arms a run must have from `required`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;

use crate::arm::{Warming, Workload};
use crate::case::committed;
use crate::row::{bench_key, line, row_id};

/// `text` at `path` through `<path>.<pid>.part` and a rename, creating the directory, so a reader
/// never sees half of it and two bench targets on one home never overwrite each other.
pub fn write_inventory(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension(format!("jsonl.{}.part", std::process::id()));
    std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, path))
}

/// The arms with no committed digest, which run unchecked: how many, and their row ids.
pub fn pending_summary(workloads: &[Workload<'_>]) -> Option<String> {
    let ids: Vec<String> = workloads
        .iter()
        .flat_map(|(label, _, arms)| arms.iter().map(move |arm| (label, arm)))
        .filter(|(_, arm)| arm.meta.expect.is_none())
        .map(|(label, arm)| row_id(label, &arm.meta.name))
        .collect();
    (!ids.is_empty()).then(|| {
        format!(
            "digest_checked false: {} arms have no committed digest: {}",
            ids.len(),
            ids.join(" ")
        )
    })
}

/// Each workload carries one control arm, the drift check every comparison is read against, every
/// arm commits a digest or is on the pending list, no two arms share a row id or a bench key, and
/// no arm that names threads calls itself insensitive.
pub fn declared(module: &str, workloads: &[Workload<'_>]) -> Result<(), String> {
    let mut controls: BTreeMap<&str, usize> = BTreeMap::new();
    let mut ids: BTreeMap<String, &str> = BTreeMap::new();
    let mut keys: BTreeMap<String, String> = BTreeMap::new();
    for (label, function, arms) in workloads {
        *controls.entry(label).or_default() += arms.iter().filter(|arm| arm.meta.control).count();
        for arm in arms {
            let id = row_id(label, &arm.meta.name);
            if arm.meta.digest_pending && arm.meta.expect.is_some() {
                return Err(format!(
                    "{id} is on the pending list but commits a digest, so take it off the list"
                ));
            }
            committed(&id, arm.meta.expect, arm.meta.digest_pending)?;
            if !arm.meta.interference_sensitive && !arm.meta.threads.is_empty() {
                return Err(format!(
                    "{id} declares threads, so it can't be interference-insensitive"
                ));
            }
            if let Some(other) = ids.insert(id.clone(), &arm.meta.name) {
                return Err(format!(
                    "workload {label}: arms {other} and {} share a row id",
                    arm.meta.name
                ));
            }
            let key = bench_key(module, function, &arm.meta.name);
            if let Some(other) = keys.insert(key.clone(), id.clone()) {
                return Err(format!("{other} and {id} share the bench key {key}"));
            }
        }
    }
    match controls.into_iter().find(|&(_, n)| n != 1) {
        Some((label, n)) => Err(format!("workload {label} has {n} control arms, needs one")),
        None => Ok(()),
    }
}

/// `<target>-inventory.jsonl`, the bench target being the first segment of `module`, so two targets
/// sharing a home keep separate inventories.
pub fn inventory_name(module: &str) -> String {
    let target = module.split("::").next().unwrap_or(module);
    format!("{target}-inventory.jsonl")
}

/// One inventory line an arm, or why a declaration can't be counted, before any arm runs.
pub fn inventory(
    class: &str,
    module: &str,
    workloads: &[Workload<'_>],
    n_override: Option<usize>,
) -> Result<String, String> {
    let arms = workloads.iter().flat_map(|(label, function, arms)| {
        arms.iter().map(move |arm| (label, function, &arm.meta))
    });
    arms.map(|(label, function, m)| {
        let key = bench_key(module, function, &m.name);
        let mut marked = m.clone();
        if let Some(n) = n_override {
            marked.diagnosis(n);
        }
        let m = &marked;
        let cold = m.warming == Warming::Cold;
        if cold && m.n != 1 {
            return Err(format!(
                "{}: a cold arm counts one iteration a process, and this one declares {}",
                row_id(label, &m.name),
                m.n
            ));
        }
        let extra = json!({
            "required": m.required, "control": m.control, "threads": m.threads, "bench_key": key,
            "resettable": m.warming == Warming::Iteration, "cold": cold,
            "interference_sensitive": m.interference_sensitive, "view_id": "none",
        });
        Ok(line(m, label, class, "inventory", extra) + "\n")
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::arm::Arm;
    use crate::testkit::arms;

    #[test]
    fn the_inventory_has_a_line_an_arm_with_its_declaration() {
        let text = inventory("bench", "m::g", &[("W1", "f", arms())], None).expect("declarations");
        let rows: Vec<Value> = text
            .lines()
            .map(|l| {
                serde_json::from_str(l.strip_prefix("BENCH_ROW ").expect("the prefix"))
                    .expect("JSON")
            })
            .collect();
        assert_eq!(rows.len(), 14);
        let get = |row: usize, key: &str| rows[row][key].clone();
        assert_eq!(get(0, "record"), json!("inventory"));
        assert_eq!(
            (
                get(2, "b"),
                get(2, "unit"),
                get(2, "path_label"),
                get(2, "control")
            ),
            (json!(2), json!("batch"), json!("tier-2"), json!(true))
        );
        assert_eq!(
            (get(3, "unit"), get(3, "required")),
            (json!("prepare"), json!(false))
        );
        assert_eq!(
            (get(4, "id"), get(4, "threads")),
            (json!("W1/pooled"), json!(["w-a", "w-b"]))
        );
        assert_eq!(
            (get(0, "bench_key"), get(2, "bench_key")),
            (json!("m::g::f::tens"), json!("m::g::f::pairs"))
        );
        assert!(
            rows.iter()
                .all(|row| row["interference_sensitive"].is_boolean()),
            "every arm's line carries the key"
        );
        // Row 0 never declares it and counts as sensitive, row 9 declares itself insensitive and cold.
        for (row, resettable, cold, sensitive) in [(0, true, false, true), (9, false, true, false)]
        {
            assert_eq!(
                (
                    get(row, "resettable"),
                    get(row, "cold"),
                    get(row, "interference_sensitive"),
                    get(row, "view_id")
                ),
                (
                    json!(resettable),
                    json!(cold),
                    json!(sensitive),
                    json!("none")
                ),
                "row {row}"
            );
        }
        let cold = |n: usize| {
            let arm = Arm::new("cold", n, || Box::new(|_| 1)).expect(1).cold();
            inventory("bench", "m::g", &[("W1", "f", vec![arm])], None)
        };
        let why = cold(4).expect_err("a cold arm of 4 iterations");
        assert!(
            why.contains("W1/cold") && why.contains("declares 4"),
            "{why}"
        );
        let line = cold(1).expect("a cold arm of one iteration");
        assert!(line.contains(r#""cold":true"#), "{line}");
    }

    #[test]
    fn the_inventory_is_written_whole_through_a_part_file_into_a_created_directory() {
        let dir =
            std::env::temp_dir().join(format!("bench-harness-inventory-{}", std::process::id()));
        let home = dir.join("not/yet/there");
        let (instr, proof) = (
            home.join(inventory_name("instr::app")),
            home.join(inventory_name("proof::proof")),
        );
        write_inventory(&instr, "one\n").expect("a created directory");
        write_inventory(&proof, "two\n").expect("a second target in the same home");
        write_inventory(&instr, "three\n").expect("a rewrite");
        assert_eq!(std::fs::read_to_string(&instr).expect("instr"), "three\n");
        assert_eq!(std::fs::read_to_string(&proof).expect("proof"), "two\n");
        let mut names: Vec<String> = std::fs::read_dir(&home)
            .expect("the home")
            .map(|e| {
                e.expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["instr-inventory.jsonl", "proof-inventory.jsonl"]);
        let blocked = dir.join("instr-inventory.jsonl");
        std::fs::create_dir(&blocked).expect("a directory where the file goes");
        assert!(write_inventory(&blocked, "x").is_err());
        std::fs::remove_dir_all(&dir).expect("the temp dir goes");
    }

    #[test]
    fn a_workload_needs_one_control_and_distinct_row_ids_and_bench_keys() {
        let arm = |name: &'static str| Arm::new(name, 1, || Box::new(|_| 0)).expect(0);
        let digested: Vec<Arm> = arms().into_iter().filter(|a| a.name() != "bare").collect();
        assert!(declared("m", &[("W1", "f", digested)]).is_ok());
        let why = declared("m", &[("W1", "f", arms())]).expect_err("an arm with no digest");
        assert!(why.starts_with("W1/bare: no committed"), "{why}");
        // One label over two functions takes its control on one of them.
        let split = vec![
            ("W7", "filters", vec![arm("a").control()]),
            ("W7", "compile", vec![arm("b")]),
        ];
        assert!(declared("m", &split).is_ok());
        for (have, why) in [
            (vec![("W2", "f", vec![arm("plain")])], "needs one"),
            (
                vec![(
                    "W2",
                    "f",
                    vec![Arm::new("loose", 1, || Box::new(|_| 0)).control()],
                )],
                "isn't on the pending list",
            ),
            (
                vec![("W2", "f", vec![arm("a").control(), arm("b").control()])],
                "needs one",
            ),
            (
                vec![
                    ("W2", "f", vec![arm("a").control()]),
                    ("W2", "g", vec![arm("b").control()]),
                ],
                "needs one",
            ),
            (
                vec![("W2", "f", vec![arm("foo-bar").control(), arm("foo_bar")])],
                "share a row id",
            ),
            (
                vec![(
                    "W2",
                    "f",
                    vec![
                        arm("a")
                            .control()
                            .threads(["t"])
                            .interference_sensitive(false),
                    ],
                )],
                "can't be interference-insensitive",
            ),
            (
                vec![
                    ("W2", "f", vec![arm("a").control()]),
                    ("W3", "f", vec![arm("a").control()]),
                ],
                "share the bench key m::f::a",
            ),
        ] {
            let got = declared("m", &have).expect_err("an undeclarable workload");
            assert!(got.contains("W2") && got.contains(why), "{got}");
        }
    }

    /// The verb reads its counter floor from `setup_only::bare` and asserts `setup_only::burnt` equals it.
    #[test]
    fn the_proof_bench_keeps_the_bare_and_burnt_ids() {
        let proof = include_str!("../benches/proof.rs");
        assert!(
            proof.contains(r#"["bare", "burnt"]"#),
            "the setup-only arms are no longer named bare and burnt"
        );
        for id in ["bare", "burnt"] {
            let attribute = format!(r#"#[bench::{id}("{id}")]"#);
            assert!(proof.contains(&attribute), "setup_only lost {attribute}");
        }
        for key in [
            "fn setup_only(",
            r#""proof::proof""#,
            r#"("P3", "setup_only""#,
        ] {
            assert!(proof.contains(key), "the bench key lost {key}");
        }
    }
}
