// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/bundle.rs
// Purpose:   Both revisions built into one checksummed bundle, a bad side failing, and the reader
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Both revisions build into one checksummed bundle, a bad side fails, and a moved bundle runs.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use cargo_bench_harness::bundle::open::{self, FIXTURES_ENV};
use cargo_bench_harness::bundle::sums::{check_sums, fingerprint};
use cargo_bench_harness::bundle::{
    self, BundleError, FLOOR_SIDES, MANIFEST, ORIGINAL_LOCK, READS_DIR, RECHECK_SIDES, Request,
    SIDES, Side, Tools,
};
use serde_json::Value;

use crate::common::{
    MARKER_BUILD, Scratch, command_block, commit, git, init_repo, leftovers, lock, side_commit,
    tools, write,
};

const fn request<'a>(
    repo: &'a Path,
    before: &'a str,
    after: &'a str,
    out: &'a Path,
) -> Request<'a> {
    Request {
        repo,
        before,
        after,
        out,
        build_floor: false,
        recheck: false,
    }
}

fn build(tools: &Tools, request: &Request<'_>) -> Result<Vec<Side>, BundleError> {
    bundle::build(tools, request, &|_| {})
}

fn manifest(side: &Path) -> Value {
    serde_json::from_slice(&fs::read(side.join(MANIFEST)).expect("a manifest")).expect("JSON")
}

#[test]
fn both_sides_build_into_one_bundle() {
    let scratch = Scratch::new("both-sides");
    let repo = init_repo(&scratch.join("repo"));
    write(
        &repo,
        &[
            (
                "docs/performance.tsv",
                "id\trow_kind\trun_id\nW1/a\twhole\tr1\n",
            ),
            ("docs/performance-reads/r1.json", "{}"),
            ("docs/performance-reads/unnamed.json", "{}"),
        ],
    );
    let config = command_block(MARKER_BUILD);
    let before = side_commit(&repo, "one", Some(&config));
    let after = side_commit(&repo, "two", Some(&config));
    let out = scratch.join("bundle");
    // Rebuilds an earlier build left, which this one doesn't make, go.
    write(&out, &[("floor-2/stale", ""), ("recheck-after/stale", "")]);
    let tools = tools(None, &scratch.join("cargo-home"));
    build(&tools, &request(&repo, &before, &after, &out)).expect("a bundle");
    assert!(!out.join("floor-2").exists() && !out.join("recheck-after").exists());
    for (side, marker) in [("before", "one"), ("after", "two")] {
        let root = out.join(side);
        assert_eq!(
            fs::read_to_string(root.join("cmd/rows/rows")).unwrap(),
            marker
        );
        assert!(root.join(".hyperi-ci.yaml").is_file());
        assert_eq!(
            bundle::baseline_reads(&root),
            Ok(vec![format!("docs/{READS_DIR}/r1.json")])
        );
        let kept: Vec<String> = fs::read_dir(root.join("docs").join(READS_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(kept, ["r1.json"]);
        let manifest = manifest(&root);
        assert_eq!(manifest["side"], side);
        assert_eq!(manifest["repo"], "repo");
        assert_eq!(manifest["proof"], "");
        assert_eq!(manifest["lockfile"], "");
        assert_eq!(manifest["sources"], serde_json::json!(["rows"]));
        assert_eq!(
            manifest["selection_trees"],
            serde_json::json!({"rows": null})
        );
        assert_eq!(manifest["fixtures"].as_str().map(str::len), Some(64));
        assert_eq!(check_sums(&root), Vec::<String>::new());
    }
    assert_eq!(leftovers(&repo), Vec::<String>::new());
}

#[test]
fn a_changed_file_fails_the_sums() {
    let scratch = Scratch::new("changed-file");
    let repo = init_repo(&scratch.join("repo"));
    let rev = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let out = scratch.join("bundle");
    let tools = tools(None, &scratch.join("h"));
    build(&tools, &request(&repo, &rev, &rev, &out)).unwrap();
    fs::write(out.join("after/cmd/rows/rows"), "tampered").unwrap();
    assert_eq!(check_sums(&out.join("after")), ["after/cmd/rows/rows"]);
    assert_eq!(check_sums(&out.join("before")), Vec::<String>::new());
    fs::remove_file(out.join("before/MD5SUMS")).unwrap();
    assert_eq!(check_sums(&out.join("before")), ["before: no MD5SUMS"]);
}

#[test]
fn the_fixture_fingerprint_follows_content() {
    let scratch = Scratch::new("fingerprint");
    let dir = scratch.join("a");
    write(&dir, &[("x", "1")]);
    let first = fingerprint(&dir).unwrap();
    write(&dir, &[("x", "2")]);
    assert_ne!(fingerprint(&dir).unwrap(), first);
}

/// Each bad side fails the whole build with its reason and leaves no extract directory.
#[test]
fn a_bad_side_fails() {
    let block = command_block(MARKER_BUILD);
    let cases: [(&str, Option<String>, &str, &str); 6] = [
        (
            "no-bench-block",
            None,
            "HEAD",
            "the revision has no bench: block",
        ),
        (
            "build-writes-nothing",
            Some(command_block("true")),
            "HEAD",
            "rows: build put nothing in BENCH_OUT",
        ),
        (
            "build-fails",
            Some(command_block("echo broke >&2; exit 3")),
            "HEAD",
            "rows: build failed\nbroke",
        ),
        (
            "unknown-revision",
            Some(block.clone()),
            "no-such-rev",
            "no-such-rev is not a commit",
        ),
        (
            "invalid-block",
            Some("bench:\n  version: 9\n  sources: []\n".to_owned()),
            "HEAD",
            "bench.version: is 9",
        ),
        (
            "link-out-of-the-tree",
            Some(block),
            "HEAD",
            "escape: a link to ../../outside, which leads out of the tree",
        ),
    ];
    for (name, config, rev, why) in cases {
        let scratch = Scratch::new(&format!("bad-side-{name}"));
        let repo = init_repo(&scratch.join("repo"));
        if name == "link-out-of-the-tree" {
            symlink("../../outside", repo.join("escape")).unwrap();
        }
        side_commit(&repo, "one", config.as_deref());
        let tools = tools(None, &scratch.join("h"));
        let got = build(&tools, &request(&repo, rev, rev, &scratch.join("bundle")));
        let message = got.expect_err(name).0;
        assert!(message.contains(why), "{name}: {message}");
        assert_eq!(leftovers(&repo), Vec::<String>::new(), "{name}");
        assert!(!scratch.join("outside").exists(), "{name}");
    }
}

#[test]
fn a_tree_off_the_harness_builds_no_proof() {
    let scratch = Scratch::new("off-harness");
    let tree = scratch.join("tree");
    write(&tree, &[("Cargo.lock", &lock(&[("gungraun", "0.20.1")]))]);
    let out = scratch.join("out");
    let tools = tools(None, &scratch.join("h"));
    let got = bundle::build_proof(&tools, &tree, "release", &out);
    assert_eq!(got, (String::new(), String::new()));
    assert!(!out.exists());
}

#[test]
fn a_proof_that_fails_to_build_never_fails_the_bundle() {
    let scratch = Scratch::new("proof-fails");
    let tree = scratch.join("tree");
    let text = lock(&[("grippo-bench-harness", "0.5.0"), ("gungraun", "0.20.1")]);
    write(&tree, &[("Cargo.lock", &text)]);
    let out = scratch.join("out");
    let tools = tools(Some(scratch.join("no-such-cargo")), &scratch.join("h"));
    let (version, why) = bundle::build_proof(&tools, &tree, "release", &out);
    assert_eq!(version, "0.5.0");
    assert!(why.starts_with("the proof didn't build: "), "{why}");
    assert!(!out.join("proof").exists());
}

#[test]
fn the_plan_puts_the_overlay_on_the_older_side_and_its_rebuilds() {
    let scratch = Scratch::new("plan-overlay");
    let repo = init_repo(&scratch.join("repo"));
    let before = commit(&repo, &[("Cargo.lock", &lock(&[("gungraun", "0.20.1")]))]);
    let after = commit(&repo, &[("Cargo.lock", &lock(&[("gungraun", "0.21.0")]))]);
    let out = scratch.join("bundle");
    let tools = tools(None, &scratch.join("h"));
    let mut asked = request(&repo, &before, &after, &out);
    asked.build_floor = true;
    asked.recheck = true;
    let sides = bundle::plan(&tools, &asked).unwrap();
    let got: Vec<(&str, &str, &str, &str)> = sides
        .iter()
        .map(|side| {
            (
                side.name,
                side.commit.as_str(),
                side.src_dir,
                side.overlay_to.as_str(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("before", before.as_str(), ".bench-src", "0.21.0"),
            ("after", after.as_str(), ".bench-src", ""),
            ("floor-2", before.as_str(), ".bench-src-floor-2", "0.21.0"),
            ("floor-3", before.as_str(), ".bench-src-floor-3", "0.21.0"),
            (
                "recheck-before",
                before.as_str(),
                ".bench-src-recheck",
                "0.21.0"
            ),
            ("recheck-after", after.as_str(), ".bench-src-recheck", ""),
        ]
    );
    let unparsed = commit(&repo, &[("Cargo.lock", "[[package\n")]);
    let message = bundle::plan(&tools, &request(&repo, &unparsed, &after, &out))
        .expect_err("a lock that doesn't parse")
        .0;
    assert!(
        message.starts_with("a Cargo.lock doesn't parse"),
        "{message}"
    );
    asked.build_floor = false;
    assert_eq!(
        build(&tools, &asked),
        Err(BundleError(
            "--recheck needs --build-floor, its label reads that floor".to_owned()
        ))
    );
}

const CRATE: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

/// Every side a revision builds locks to one effective lockfile: the committed one, or the one
/// generated once for that revision.
#[test]
fn each_side_saves_one_effective_lockfile() {
    let committed = lock(&[("serde", "1.0.0")]);
    let cases: [(&str, Option<&str>, Option<&str>, &str); 3] = [
        ("no-lock", Some(CRATE), None, "generated"),
        ("committed", Some(CRATE), Some(&committed), "committed"),
        ("not-a-cargo-tree", None, None, ""),
    ];
    for (name, manifest_text, lock_text, origin) in cases {
        let scratch = Scratch::new(&format!("effective-lock-{name}"));
        let repo = init_repo(&scratch.join("repo"));
        let mut files = vec![("src/lib.rs", "")];
        files.extend(manifest_text.map(|text| ("Cargo.toml", text)));
        files.extend(lock_text.map(|text| ("Cargo.lock", text)));
        write(&repo, &files);
        let rev = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
        let out = scratch.join("bundle");
        let mut asked = request(&repo, &rev, &rev, &out);
        asked.build_floor = true;
        let tools = tools(None, &scratch.join("h"));
        let generated: Vec<bool> = bundle::plan(&tools, &asked)
            .unwrap()
            .iter()
            .map(|side| !side.generated_lock.is_empty())
            .collect();
        assert_eq!(generated, [origin == "generated"; 4], "{name}");
        build(&tools, &asked).unwrap();
        for side in SIDES.into_iter().chain(FLOOR_SIDES) {
            let root = out.join(side);
            let manifest = manifest(&root);
            assert_eq!(manifest["lockfile"], origin, "{name} {side}");
            assert_eq!(
                root.join("Cargo.lock").is_file(),
                !origin.is_empty(),
                "{name} {side}"
            );
            assert!(!bundle::missing_lock(&manifest, &root), "{name} {side}");
            if !origin.is_empty() {
                let effective = fs::read_to_string(root.join("Cargo.lock")).unwrap();
                let original = fs::read_to_string(root.join(ORIGINAL_LOCK)).unwrap();
                assert_eq!(effective, original, "{name} {side}");
                assert_ne!(manifest["provenance"]["cargo_lock"], "", "{name}");
                if origin == "generated" {
                    assert!(effective.contains("name = \"demo\""), "{effective}");
                }
            }
        }
        assert_eq!(leftovers(&repo), Vec::<String>::new(), "{name}");
    }
}

#[test]
fn a_lockfile_cargo_cannot_generate_fails_the_build() {
    let scratch = Scratch::new("no-lockfile");
    let repo = init_repo(&scratch.join("repo"));
    write(
        &repo,
        &[
            ("Cargo.toml", "[package\nname = 'demo'\n"),
            ("src/lib.rs", ""),
        ],
    );
    let rev = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let tools = tools(None, &scratch.join("h"));
    let got = build(&tools, &request(&repo, &rev, &rev, &scratch.join("bundle")));
    let message = got.expect_err("no lockfile").0;
    let want = format!("{rev} commits no Cargo.lock and cargo can't generate one");
    assert!(message.starts_with(&want), "{message}");
    assert_eq!(leftovers(&repo), Vec::<String>::new());
}

#[test]
fn a_cargo_side_without_its_lockfile_is_incomplete() {
    let scratch = Scratch::new("incomplete");
    let cases = [
        (serde_json::json!({"lockfile": "generated"}), false, true),
        (serde_json::json!({"lockfile": "committed"}), true, false),
        (serde_json::json!({"lockfile": ""}), false, false),
        (
            serde_json::json!({"feature_digests": {"b": "x"}}),
            false,
            true,
        ),
        (serde_json::json!({}), false, false),
    ];
    for (manifest, has_lock, missing) in cases {
        let side = scratch.join("side");
        fs::remove_dir_all(&side).ok();
        fs::create_dir_all(&side).unwrap();
        if has_lock {
            fs::write(side.join("Cargo.lock"), "version = 4\n").unwrap();
        }
        assert_eq!(
            bundle::missing_lock(&manifest, &side),
            missing,
            "{manifest}"
        );
    }
}

/// Two revisions committed long before the build extract in turn into one path, with their
/// intermediate output in one directory outside it, as a shared cargo build dir keeps it. Each
/// file takes the time it's written, so cargo sees the second revision's source as newer than the
/// first one's build and rebuilds it.
#[test]
fn two_old_revisions_build_two_programs_through_one_path() {
    let scratch = Scratch::new("old-revisions");
    let repo = init_repo(&scratch.join("repo"));
    let target = scratch.join("shared-target");
    let build_line = format!(
        "CARGO_TARGET_DIR={0} cargo build --quiet --offline && cp {0}/debug/stamp \"$BENCH_OUT\"/",
        target.display()
    );
    let manifest_text = "[package]\nname = \"stamp\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let config = command_block(&build_line);
    let mut revs = Vec::new();
    for word in ["one", "two"] {
        let main = format!("fn main() {{\n    println!(\"{word}\");\n}}\n");
        revs.push(commit(
            &repo,
            &[
                ("Cargo.toml", manifest_text),
                ("src/main.rs", &main),
                (".hyperi-ci.yaml", &config),
            ],
        ));
    }
    let out = scratch.join("bundle");
    let tools = tools(None, &scratch.join("h"));
    build(&tools, &request(&repo, &revs[0], &revs[1], &out)).unwrap();
    for (side, word) in [("before", "one"), ("after", "two")] {
        let ran = Command::new(out.join(side).join("cmd/rows/stamp"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), word, "{side}");
    }
}

/// `worktree` builds the working tree, edits and untracked files included, as a commit on HEAD
/// made in a private index. A clean tree is HEAD itself.
#[test]
fn the_working_tree_builds_as_a_commit_on_head() {
    let scratch = Scratch::new("worktree");
    let repo = init_repo(&scratch.join("repo"));
    let head = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let tools = tools(None, &scratch.join("h"));
    let elsewhere = scratch.join("b");
    let clean = bundle::plan(&tools, &request(&repo, "HEAD", "worktree", &elsewhere)).unwrap();
    let snapshot = clean[1].snapshot.clone().expect("a snapshot");
    assert_eq!(
        (
            snapshot.commit.as_str(),
            snapshot.parent.as_str(),
            snapshot.dirty
        ),
        (head.as_str(), head.as_str(), false)
    );
    write(
        &repo,
        &[("marker", "edited"), ("fixtures/new.txt", "untracked")],
    );
    let index_before = fs::read(repo.join(".git/index")).unwrap();
    let out = repo.join("bundle");
    build(&tools, &request(&repo, "HEAD", "worktree", &out)).unwrap();
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index_before);
    assert_eq!(
        fs::read_to_string(out.join("after/cmd/rows/rows")).unwrap(),
        "edited"
    );
    assert!(out.join("after/fixtures/new.txt").is_file());
    let manifest = manifest(&out.join("after"));
    assert_eq!(manifest["rev"], "worktree");
    assert_eq!(manifest["parent"], head.as_str());
    assert_eq!(manifest["dirty"], true);
    let commit = manifest["commit"].as_str().unwrap();
    assert_eq!(git(&repo, &["rev-parse", &format!("{commit}^")]), head);
    let tree = git(&repo, &["rev-parse", &format!("{commit}^{{tree}}")]);
    assert_eq!(manifest["tree"], tree.as_str());
    // The bundle inside the repo stays out of the next snapshot.
    let again = bundle::plan(&tools, &request(&repo, "HEAD", "worktree", &out)).unwrap();
    let again_tree = again[1]
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.tree.clone());
    assert_eq!(again_tree, Some(tree));
    // A bundle under a path git ignores, as the default under target/ is, stays out as well.
    write(&repo, &[(".gitignore", "target\nbundle\n")]);
    let ignored = repo.join("target/bench-harness/ab");
    write(&ignored, &[("after/manifest.json", "{}")]);
    let planned = bundle::plan(&tools, &request(&repo, "HEAD", "worktree", &ignored)).unwrap();
    let commit = &planned[1].snapshot.as_ref().unwrap().commit;
    let files = git(&repo, &["ls-tree", "-r", "--name-only", commit]);
    assert!(
        files.lines().all(|file| !file.starts_with("target")),
        "{files}"
    );
}

/// The bundle is consumable whole: moved away with its repo gone, every side opens against its own
/// sums, and each side's source runs from that side's files with that side's fixtures.
#[test]
fn a_moved_bundle_opens_and_runs_every_side() {
    let scratch = Scratch::new("moved-bundle");
    let repo = init_repo(&scratch.join("repo"));
    let config = command_block(MARKER_BUILD);
    let before = side_commit(&repo, "one", Some(&config));
    let after = side_commit(&repo, "two", Some(&config));
    let out = scratch.join("bundle");
    let mut asked = request(&repo, &before, &after, &out);
    asked.build_floor = true;
    asked.recheck = true;
    build(&tools(None, &scratch.join("h")), &asked).unwrap();
    fs::remove_dir_all(&repo).unwrap();
    let moved = scratch.join("elsewhere");
    fs::rename(&out, &moved).unwrap();
    let sides = open::open(&moved).unwrap();
    let names: Vec<&str> = sides.iter().map(|side| side.name.as_str()).collect();
    let mut want: Vec<&str> = SIDES.to_vec();
    want.extend(FLOOR_SIDES);
    want.extend(RECHECK_SIDES);
    assert_eq!(names, want);
    for side in &sides {
        let marker = if side.name.ends_with("after") {
            "two"
        } else {
            "one"
        };
        let mut command = side.command("rows").unwrap();
        let fixtures = command
            .get_envs()
            .find(|(name, _)| *name == FIXTURES_ENV)
            .and_then(|(_, value)| value.map(Path::new).map(Path::to_path_buf));
        assert_eq!(fixtures, Some(side.dir.join("fixtures")), "{}", side.name);
        let ran = command.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&ran.stdout),
            marker,
            "{}",
            side.name
        );
        let fixture = fs::read_to_string(side.dir.join("fixtures/input.txt")).unwrap();
        assert_eq!(fixture, format!("fixture {marker}"), "{}", side.name);
        assert_eq!(
            side.proof().unwrap_err(),
            "no setup proof reading: the bundle has no proof executable"
        );
    }
    fs::write(moved.join("floor-3/cmd/rows/rows"), "tampered").unwrap();
    let message = open::open(&moved).unwrap_err().0;
    assert_eq!(
        message,
        "the bundle fails its MD5SUMS: floor-3/cmd/rows/rows"
    );
}
