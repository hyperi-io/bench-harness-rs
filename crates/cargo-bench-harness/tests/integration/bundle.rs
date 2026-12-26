// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/bundle.rs
// Purpose:   Both revisions built into one checksummed bundle, a bad side failing, and the reader
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Both revisions build into one checksummed bundle, a bad side fails, and a moved bundle runs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_bench_harness::block::Source;
use cargo_bench_harness::bundle::open::{self, FIXTURES_ENV};
use cargo_bench_harness::bundle::sums::{check_sums, copy, write_sums};
use cargo_bench_harness::bundle::{
    self, FLOOR_SIDES, MANIFEST, Manifest, ORIGINAL_LOCK, Origin, RECHECK_SIDES, Request, SIDES,
    Side, Tools,
};
use cargo_bench_harness::cargo::Bench;
use cargo_bench_harness::error::Error;

use crate::common::{
    MARKER_BUILD, Scratch, command_block, commit, git, gungraun_block, init_repo, lock, names,
    script, side_commit, tools, write,
};

const fn request<'a>(
    repo: &'a Path,
    before: &'a str,
    after: &'a str,
    out: &'a Path,
) -> Request<'a> {
    Request {
        repo,
        project: repo,
        before,
        after,
        out,
        build_floor: false,
        recheck: false,
    }
}

fn build(tools: &Tools, request: &Request<'_>) -> Result<Vec<Side>, Error> {
    bundle::build(tools, request, &|_| {})
}

fn manifest(side: &Path) -> Manifest {
    serde_json::from_slice(&fs::read(side.join(MANIFEST)).expect("a manifest")).expect("JSON")
}

#[test]
fn both_sides_build_into_one_bundle_and_a_changed_file_fails_its_sums() {
    let scratch = Scratch::new("both-sides");
    let repo = init_repo(&scratch.join("repo"));
    // A link the build leaves is copied as the file it leads to.
    let linked = format!("{MARKER_BUILD}; ln -s rows \"$BENCH_OUT/link\"");
    let config = command_block(&linked);
    let before = side_commit(&repo, "one", Some(&config));
    let after = side_commit(&repo, "two", Some(&config));
    let out = scratch.join("bundle");
    let tools = tools(None, &scratch.join("cargo-home"));
    build(&tools, &request(&repo, &before, &after, &out)).expect("a bundle");
    assert_eq!(names(&out), ["after", "before"]);
    for (side, marker, commit) in [("before", "one", &before), ("after", "two", &after)] {
        let root = out.join(side);
        for name in ["rows", "link"] {
            let text = fs::read_to_string(root.join("cmd/rows").join(name));
            assert_eq!(text.unwrap(), marker, "{side} {name}");
        }
        assert!(root.join(".hyperi-ci.yaml").is_file());
        let found = manifest(&root);
        assert_eq!(
            (found.side.as_str(), found.repo.as_str(), &found.commit),
            (side, "repo", commit)
        );
        assert_eq!((found.lockfile, found.harness), (None, None));
        assert!(found.rustc.starts_with("rustc "), "{}", found.rustc);
        assert_eq!(check_sums(&root), Vec::<String>::new());
    }
    write(
        &out,
        &[("after/cmd/rows/rows", "tampered"), ("after/new", "")],
    );
    assert_eq!(check_sums(&out.join("after")), ["cmd/rows/rows", "new"]);
    assert_eq!(check_sums(&out.join("before")), Vec::<String>::new());
    fs::remove_file(out.join("before/MD5SUMS")).unwrap();
    assert_eq!(check_sums(&out.join("before")), ["MD5SUMS"]);
}

/// Each bad side fails the whole build with its reason and puts nothing in `--out`.
#[test]
fn a_bad_side_fails() {
    let block = command_block(MARKER_BUILD);
    let cases: [(&str, Option<String>, &str, &str); 5] = [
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
            Some(block),
            "no-such-rev",
            "no-such-rev is not a commit",
        ),
        (
            "invalid-block",
            Some("bench:\n  version: 9\n  sources: []\n".to_owned()),
            "HEAD",
            "bench.version is 9",
        ),
    ];
    for (name, config, rev, why) in cases {
        let scratch = Scratch::new(&format!("bad-side-{name}"));
        let repo = init_repo(&scratch.join("repo"));
        side_commit(&repo, "one", config.as_deref());
        let tools = tools(None, &scratch.join("h"));
        let got = build(&tools, &request(&repo, rev, rev, &scratch.join("bundle")));
        let message = got.expect_err(name).to_string();
        assert!(message.contains(why), "{name}: {message}");
        assert_eq!(names(&scratch.join(".")), ["repo"], "{name}");
    }
}

/// A proof bench is built only on the harness, and one that doesn't build is recorded, never
/// failing the bundle.
#[test]
fn a_proof_that_fails_to_build_never_fails_the_bundle() {
    let cases = [
        ("off-harness", lock(&[("gungraun", "0.20.1")]), None),
        (
            "on-harness",
            lock(&[("grippo-bench-harness", "0.5.0"), ("gungraun", "0.20.1")]),
            Some("0.5.0"),
        ),
    ];
    for (name, lock, harness) in cases {
        let scratch = Scratch::new(&format!("proof-{name}"));
        let cargo = script(
            &scratch.join("bin/cargo"),
            "echo no bench here >&2; exit 101\n",
        );
        let repo = init_repo(&scratch.join("repo"));
        write(&repo, &[("Cargo.lock", &lock)]);
        let rev = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
        let out = scratch.join("bundle");
        let tools = tools(Some(cargo), &scratch.join("h"));
        build(&tools, &request(&repo, &rev, &rev, &out)).expect("a bundle");
        let before = manifest(&out.join("before"));
        assert_eq!((before.harness, before.proof_error), (None, None), "{name}");
        let after = manifest(&out.join("after"));
        assert_eq!(
            after.harness.map(|found| found.to_string()).as_deref(),
            harness,
            "{name}"
        );
        let why = after.proof_error.unwrap_or_default();
        assert_eq!(
            why.starts_with("the proof didn't build: ") && why.contains("no bench here"),
            harness.is_some(),
            "{name}: {why}"
        );
        assert!(!out.join("after/proof").exists(), "{name}");
    }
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
    let sides = bundle::plan(&tools, &asked, &scratch.join(".")).unwrap();
    let got: Vec<(&str, &str, &str, Option<String>)> = sides
        .iter()
        .map(|side| {
            let overlay = side.overlay_to.as_ref().map(ToString::to_string);
            (side.name, side.commit.as_str(), side.src_dir, overlay)
        })
        .collect();
    let (old, new) = (before.as_str(), after.as_str());
    let moved = || Some("0.21.0".to_owned());
    assert_eq!(
        got,
        [
            ("before", old, "src", moved()),
            ("after", new, "src", None),
            ("floor-2", old, "src-floor-2", moved()),
            ("floor-3", old, "src-floor-3", moved()),
            ("recheck-before", old, "src-recheck", moved()),
            ("recheck-after", new, "src-recheck", None),
        ]
    );
    let unparsed = commit(&repo, &[("Cargo.lock", "[[package\n")]);
    let bad = request(&repo, &unparsed, &after, &out);
    let message = bundle::plan(&tools, &bad, &scratch.join("."))
        .expect_err("a lock that doesn't parse")
        .to_string();
    assert!(
        message.starts_with("a Cargo.lock doesn't parse"),
        "{message}"
    );
    asked.build_floor = false;
    let why = "--recheck needs --build-floor, its label reads that floor";
    assert_eq!(build(&tools, &asked), Err(Error::Usage(why.to_owned())));
}

/// The overlay moves only the gungraun crates, and one that moves anything else leaves the two
/// sides incomparable. The stand-in `cargo update` writes the next lockfile.
#[test]
fn an_overlay_that_moves_another_crate_is_incomparable() {
    let old = lock(&[("gungraun", "0.20.1"), ("serde", "1.0.0")]);
    let moved = lock(&[("gungraun", "0.21.0"), ("serde", "1.0.0")]);
    let dragged = lock(&[("gungraun", "0.21.0"), ("serde", "1.0.1")]);
    for (name, updated, want) in [
        ("moves-gungraun", &moved, None),
        (
            "moves-serde",
            &dragged,
            Some("incomparable: moving gungraun to 0.21.0 moves serde 1.0.0, serde 1.0.1"),
        ),
    ] {
        let scratch = Scratch::new(&format!("overlay-{name}"));
        write(&scratch.join("."), &[("updated.lock", updated)]);
        let body = format!(
            "cp '{}' Cargo.lock\n",
            scratch.join("updated.lock").display()
        );
        let cargo = script(&scratch.join("bin/cargo"), &body);
        let repo = init_repo(&scratch.join("repo"));
        write(&repo, &[("Cargo.lock", &old)]);
        let config = command_block(MARKER_BUILD);
        let before = side_commit(&repo, "one", Some(&config));
        write(&repo, &[("Cargo.lock", &moved)]);
        let after = side_commit(&repo, "two", Some(&config));
        let out = scratch.join("bundle");
        let tools = tools(Some(cargo), &scratch.join("h"));
        let got = build(&tools, &request(&repo, &before, &after, &out));
        assert_eq!(
            got.err().map(|why| why.to_string()).as_deref(),
            want,
            "{name}"
        );
        if want.is_none() {
            let root = out.join("before");
            let found = manifest(&root);
            assert_eq!(found.overlay.as_deref(), Some("gungraun 0.20.1 -> 0.21.0"));
            assert_eq!(fs::read_to_string(root.join("Cargo.lock")).unwrap(), moved);
            assert_eq!(fs::read_to_string(root.join(ORIGINAL_LOCK)).unwrap(), old);
        }
    }
}

const CRATE: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

/// Every side a revision builds locks to one lockfile: the committed one, or the one generated once
/// for that revision.
#[test]
fn each_side_saves_the_lockfile_it_built_from() {
    let committed = lock(&[("serde", "1.0.0")]);
    let cases: [(&str, Option<&str>, Option<&str>, Option<Origin>); 3] = [
        ("no-lock", Some(CRATE), None, Some(Origin::Generated)),
        (
            "committed",
            Some(CRATE),
            Some(&committed),
            Some(Origin::Committed),
        ),
        ("not-a-cargo-tree", None, None, None),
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
        build(&tools(None, &scratch.join("h")), &asked).unwrap();
        for side in SIDES.into_iter().chain(FLOOR_SIDES) {
            let root = out.join(side);
            assert_eq!(manifest(&root).lockfile, origin, "{name} {side}");
            let lock = fs::read_to_string(root.join("Cargo.lock")).ok();
            assert_eq!(lock.is_some(), origin.is_some(), "{name} {side}");
            if origin == Some(Origin::Generated) {
                assert!(lock.is_some_and(|text| text.contains("name = \"demo\"")));
            }
        }
    }
}

#[test]
fn a_lockfile_cargo_cannot_generate_fails_the_build() {
    let scratch = Scratch::new("no-lockfile");
    let repo = init_repo(&scratch.join("repo"));
    // It parses, so cargo locates the workspace, and its one dependency is missing.
    let manifest =
        "[package]\nname = 'demo'\nversion = '0.1.0'\n[dependencies]\ngone = { path = 'gone' }\n";
    write(&repo, &[("Cargo.toml", manifest), ("src/lib.rs", "")]);
    let rev = side_commit(&repo, "one", Some(&command_block(MARKER_BUILD)));
    let tools = tools(None, &scratch.join("h"));
    let got = build(&tools, &request(&repo, &rev, &rev, &scratch.join("bundle")));
    let message = got.expect_err("no lockfile").to_string();
    let want = format!("{rev} commits no Cargo.lock: cargo generate-lockfile failed");
    assert!(message.starts_with(&want), "{message}");
}

/// A gungraun source in a tree whose lockfile resolves no gungraun can't be run. One that can is
/// built with what it resolves in its side's manifest.
#[test]
fn a_gungraun_source_needs_gungraun_and_records_its_features() {
    let scratch = Scratch::new("no-gungraun");
    let cargo = crate::common::fake_cargo(&scratch.join("cargo"));
    let repo = init_repo(&scratch.join("repo"));
    write(&repo, &[("Cargo.lock", &lock(&[("serde", "1.0.0")]))]);
    side_commit(&repo, "one", Some(&gungraun_block("app", "p", "app")));
    let (tools, out) = (tools(Some(cargo), &scratch.join("h")), scratch.join("b"));
    let got = build(&tools, &request(&repo, "HEAD", "HEAD", &out));
    let want = "HEAD: its Cargo.lock resolves no gungraun";
    assert_eq!(got, Err(Error::Failed(want.to_owned())));
    commit(&repo, &[("Cargo.lock", &lock(&[("gungraun", "0.20.1")]))]);
    build(&tools, &request(&repo, "HEAD", "HEAD", &out)).expect("a bundle");
    let resolved = BTreeSet::from(["p default".to_owned(), "q ".to_owned()]);
    let want = BTreeMap::from([("app".to_owned(), resolved)]);
    assert_eq!(manifest(&out.join("after")).features, want);
}

/// What a bench resolves names each package with its features, one with no library included, whatever
/// its version, and a feature it doesn't have fails.
#[test]
fn a_bench_resolves_packages_and_features_and_no_versions() {
    let scratch = Scratch::new("features");
    let package = |name: &str, version: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2024\"\n{rest}")
    };
    let demo = package(
        "demo",
        "0.1.0",
        "[features]\ndefault = [\"base\"]\nbase = []\nextra = [\"part-one/fast\"]\n\
         [dependencies]\npart-one = { path = \"one\" }\ntwo = { path = \"two\" }\n[workspace]\n",
    );
    let one = "[features]\nfast = []\n";
    let two = "[dependencies]\npart-one = { path = \"../one\" }\n";
    let first = &["demo base,default", "part-one ", "two "][..];
    for (version, flags, want) in [
        ("1.0.0", &[][..], Ok(first)),
        ("2.0.0", &[], Ok(first)),
        (
            "1.0.0",
            &["--features", "extra"],
            Ok(&["demo base,default,extra", "part-one fast", "two "]),
        ),
        (
            "1.0.0",
            &["--no-default-features"],
            Ok(&["demo ", "part-one ", "two "]),
        ),
        ("1.0.0", &["--features", "gone"], Err("cargo tree failed")),
    ] {
        let root = scratch.join(&format!("{version}-{}", flags.concat()));
        let files = [
            ("Cargo.toml", &demo),
            ("one/Cargo.toml", &package("part-one", version, one)),
            ("two/Cargo.toml", &package("two", "0.1.0", two)),
            ("src/main.rs", &String::from("fn main() {}\n")),
            ("one/src/lib.rs", &String::new()),
            ("two/src/lib.rs", &String::new()),
        ];
        write(&root, &files.map(|(path, text)| (path, text.as_str())));
        let tools = tools(None, &scratch.join("h"));
        let cargo = tools.cargo_in(&root, None);
        let locked = cargo.run(&["generate-lockfile", "--offline"]);
        locked.expect("a lockfile");
        let flags: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
        let bench = Bench {
            package: "demo",
            target: "app",
            profile: "bench",
            features: &flags,
        };
        let got = cargo.features(bench).map_err(|why| why.to_string());
        match want {
            Ok(want) => {
                let want = want.iter().map(|name| (*name).to_owned()).collect();
                assert_eq!(got, Ok(want), "{version} {flags:?}");
            }
            Err(want) => {
                let why = got.expect_err("refused");
                assert!(why.starts_with(want), "{why}");
            }
        }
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
    let planned = |out: &Path| {
        let asked = request(&repo, "HEAD", "worktree", out);
        let sides = bundle::plan(&tools, &asked, &scratch.join(".")).unwrap();
        sides[1].snapshot.clone().expect("a snapshot")
    };
    let clean = planned(&scratch.join("b"));
    assert_eq!(
        (&clean.commit, &clean.parent, clean.dirty),
        (&head, &head, false)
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
    let found = manifest(&out.join("after"));
    let snapshot = found.snapshot.expect("the snapshot recorded");
    assert_eq!(
        (found.rev.as_str(), &found.commit),
        ("worktree", &snapshot.commit)
    );
    assert_eq!((&snapshot.parent, snapshot.dirty), (&head, true));
    let of = |what: &str| git(&repo, &["rev-parse", &format!("{}{what}", found.commit)]);
    assert_eq!((of("^"), of("^{tree}")), (head, snapshot.tree.clone()));
    // The bundle inside the repo stays out of the next snapshot.
    assert_eq!(planned(&out).tree, snapshot.tree);
    // A bundle under a path git ignores, as the default under target/ is, stays out as well.
    write(&repo, &[(".gitignore", "target\nbundle\n")]);
    let ignored = repo.join("target/bench-harness/ab");
    write(&ignored, &[("after/manifest.json", "{}")]);
    let commit = planned(&ignored).commit;
    let files = git(&repo, &["ls-tree", "-r", "--name-only", &commit]);
    assert!(
        files.lines().all(|file| !file.starts_with("target")),
        "{files}"
    );
}

/// The bundle is consumable whole: moved away with its repo gone, every side opens against its own
/// sums, and each side's source runs from that side's files with a copy of that side's fixtures.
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
    let work = scratch.join("work");
    let sides = open::open(&moved, &work).unwrap();
    let names: Vec<&str> = sides.iter().map(|side| side.side.as_str()).collect();
    let want: Vec<&str> = SIDES
        .into_iter()
        .chain(FLOOR_SIDES)
        .chain(RECHECK_SIDES)
        .collect();
    assert_eq!(names, want);
    for side in &sides {
        let (name, second) = (&side.side, side.side.ends_with("after"));
        let marker = if second { "two" } else { "one" };
        let Source::Command { run, .. } = &side.block.sources[0] else {
            panic!("a command source");
        };
        let mut command = side.command("rows", run).unwrap();
        let fixtures = command
            .get_envs()
            .find(|(name, _)| *name == FIXTURES_ENV)
            .and_then(|(_, value)| value.map(Path::new).map(Path::to_path_buf));
        let own = side.root.join("fixtures");
        assert_eq!(fixtures.as_ref(), Some(&own), "{name}");
        assert!(side.root.starts_with(&work), "{name}");
        let ran = command.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout), marker, "{name}");
        let fixture = fs::read_to_string(own.join("input.txt")).unwrap();
        assert_eq!(fixture, format!("fixture {marker}"), "{name}");
        assert_eq!(side.proof(), None, "{name}");
    }
}

/// A bundle opens with every side its one build made, each under its own name and from the commit it
/// rebuilds, or it doesn't open.
#[test]
fn a_bundle_opens_whole_or_not_at_all() {
    let scratch = Scratch::new("whole-bundle");
    let repo = init_repo(&scratch.join("repo"));
    let config = command_block(MARKER_BUILD);
    let before = side_commit(&repo, "one", Some(&config));
    let after = side_commit(&repo, "two", Some(&config));
    let tools = tools(None, &scratch.join("h"));
    let made = |name: &str, rebuilds: bool| {
        let out = scratch.join(name);
        let mut asked = request(&repo, &before, &after, &out);
        (asked.build_floor, asked.recheck) = (rebuilds, rebuilds);
        build(&tools, &asked).expect("a bundle");
        out
    };
    // Two builds of the same two revisions, and one with no rebuilds.
    let [first, second] = ["first", "second"].map(|name| made(name, true));
    let plain = made("plain", false);
    let recommitted = |side: &Path| {
        let mut manifest = manifest(side);
        manifest.commit = "0".repeat(40);
        fs::write(
            side.join(MANIFEST),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        write_sums(side).unwrap();
    };
    let other = "is no part of the bundle before is from";
    let (old, new) = (
        "isn't built from before's commit",
        "isn't built from after's commit",
    );
    // Each case is a bundle, a side of it, and the bundle and the side that take that one's place:
    // none, or itself under another commit.
    let cases: [(&PathBuf, &str, Option<(&PathBuf, &str)>, &str); 9] = [
        (
            &plain,
            "after",
            Some((&plain, "before")),
            "holds the before side",
        ),
        (&first, "after", Some((&second, "after")), other),
        (&first, "floor-2", Some((&second, "floor-2")), other),
        // Left behind by an earlier copy of a bundle that had rebuilds.
        (&plain, "floor-2", Some((&first, "floor-2")), other),
        (&first, "floor-3", Some((&first, "floor-3")), old),
        (
            &first,
            "recheck-after",
            Some((&first, "recheck-after")),
            new,
        ),
        (&first, "floor-3", None, ""),
        (&first, "before", None, ""),
        (&plain, "after", None, ""),
    ];
    let bundle = scratch.join("bundle");
    for (from, side, placed, why) in cases {
        copy(from, &bundle).unwrap();
        fs::remove_dir_all(bundle.join(side)).ok();
        let dir = bundle.display();
        let want = if let Some((of, other)) = placed {
            copy(&of.join(other), &bundle.join(side)).unwrap();
            if (of, other) == (from, side) {
                recommitted(&bundle.join(side));
            }
            Error::Failed(format!("{dir} isn't one whole bundle: {side} {why}"))
        } else {
            Error::NotFound(format!(
                "{dir} has no {side} side: build it with `ab build`"
            ))
        };
        let got = open::open(&bundle, &scratch.join("work"));
        assert_eq!(got.expect_err("not whole"), want);
        fs::remove_dir_all(&bundle).unwrap();
    }
    write(&first, &[("floor-3/cmd/rows/rows", "tampered")]);
    symlink("rows", second.join("after/cmd/rows/link")).unwrap();
    for (bundle, want) in [
        (&first, "floor-3: fails its MD5SUMS: cmd/rows/rows"),
        (
            &second,
            "after: fails its MD5SUMS: cmd/rows/link is a link or a special file",
        ),
    ] {
        let why = open::open(bundle, &scratch.join("work")).unwrap_err();
        assert_eq!(why.to_string(), want);
    }
}

/// A bundle builds the proof bench out of the harness package, so the published one has to hold it.
#[test]
fn the_published_harness_holds_its_proof_bench() {
    let out = Command::new(env!("CARGO"))
        .args(["package", "--list", "--allow-dirty", "-p", "bench-harness"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo");
    let files = String::from_utf8_lossy(&out.stdout);
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(
        files.lines().any(|file| file == "benches/proof.rs"),
        "{files}{why}"
    );
}
