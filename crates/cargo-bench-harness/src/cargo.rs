// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/cargo.rs
// Purpose:   What a bundle build asks cargo, and what it reads from a Cargo.lock
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! What a bundle build asks cargo, and what it reads from a `Cargo.lock`.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bundle::sums::hex;
use crate::group::{Interrupt, output_group};
use crate::runner::BAKED;

/// The lockfile every build locks to.
pub const LOCK: &str = "Cargo.lock";
/// The library crate, and the prefix of every crate the overlay may move.
pub const GUNGRAUN: &str = "gungraun";
/// The harness package whose `proof` bench reads the counter floor, then its grippo-rs name.
pub const HARNESSES: [&str; 2] = ["bench-harness", "grippo-bench-harness"];

/// One `Cargo.lock` package: name, version, and source, empty for a path package.
pub type Package = (String, String, String);

/// A list as Python prints one, for messages hyperi-ci also prints.
pub(crate) fn python_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("'{item}'")).collect();
    format!("[{}]", quoted.join(", "))
}

/// The last `chars` characters of `text`.
#[must_use]
pub fn tail(text: &str, chars: usize) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(chars.saturating_sub(1))
        .map_or(0, |(at, _)| at);
    if chars == 0 { "" } else { &text[start..] }
}

/// The `debug` setting that gives Callgrind source lines and adds no code.
pub const LINE_TABLES: &str = "line-tables-only";

/// The variable that sets `key` in cargo profile `profile`: `CARGO_PROFILE_<PROFILE>_<KEY>`,
/// upper case with dashes as underscores.
#[must_use]
pub fn profile_env(profile: &str, key: &str) -> String {
    format!("CARGO_PROFILE_{profile}_{key}")
        .to_ascii_uppercase()
        .replace('-', "_")
}

/// The executable cargo's JSON messages name last for target `name`.
#[must_use]
pub fn built_executable(messages: &str, name: &str) -> Option<PathBuf> {
    messages
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|message| {
            message["executable"]
                .as_str()
                .is_some_and(|exe| !exe.is_empty())
                && message["target"]["name"].as_str() == Some(name)
        })
        .and_then(|message| message["executable"].as_str().map(PathBuf::from))
}

/// The package of `cargo metadata`'s `packages` that has example `name`.
#[must_use]
pub fn example_package(packages: &[Value], name: &str) -> Option<String> {
    packages
        .iter()
        .find(|package| {
            package["targets"].as_array().is_some_and(|targets| {
                targets.iter().any(|target| {
                    target["name"].as_str() == Some(name)
                        && target["kind"]
                            .as_array()
                            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "example"))
                })
            })
        })
        .and_then(|package| package["name"].as_str().map(str::to_owned))
}

/// Every package a `Cargo.lock` lists.
///
/// # Errors
///
/// The text isn't TOML, or a package has no name or version.
pub fn lock_packages(text: &str) -> Result<BTreeSet<Package>, String> {
    let table: toml::Table = text
        .parse()
        .map_err(|why| format!("a Cargo.lock doesn't parse: {why}"))?;
    let Some(packages) = table.get("package") else {
        return Ok(BTreeSet::new());
    };
    let Some(packages) = packages.as_array() else {
        return Err("a Cargo.lock doesn't parse: its package isn't a list".to_owned());
    };
    packages
        .iter()
        .map(|package| {
            let field = |key: &str| package.get(key).and_then(toml::Value::as_str);
            match (field("name"), field("version")) {
                (Some(name), Some(version)) => Ok((
                    name.to_owned(),
                    version.to_owned(),
                    field("source").unwrap_or_default().to_owned(),
                )),
                _ => Err("a Cargo.lock doesn't parse: a package has no name or version".to_owned()),
            }
        })
        .collect()
}

/// The gungraun version a `Cargo.lock` resolves, empty for none.
///
/// # Errors
///
/// The lock doesn't parse, or resolves more than one gungraun.
pub fn gungraun_version(text: &str) -> Result<String, String> {
    let versions: BTreeSet<String> = lock_packages(text)?
        .into_iter()
        .filter(|(name, _, _)| name == GUNGRAUN)
        .map(|(_, version, _)| version)
        .collect();
    let versions: Vec<String> = versions.into_iter().collect();
    match versions.as_slice() {
        [] => Ok(String::new()),
        [one] => Ok(one.clone()),
        several => Err(format!(
            "the lockfile resolves several gungraun: {}",
            python_list(several)
        )),
    }
}

/// The harness package and version a `Cargo.lock` resolves, `None` when it has neither name.
///
/// # Errors
///
/// The lock doesn't parse, or resolves more than one harness under either name.
pub fn harness(text: &str) -> Result<Option<(String, String)>, String> {
    let found: BTreeSet<(String, String)> = lock_packages(text)?
        .into_iter()
        .filter(|(name, _, _)| HARNESSES.contains(&name.as_str()))
        .map(|(name, version, _)| (name, version))
        .collect();
    if found.len() > 1 {
        let listed: Vec<String> = found
            .iter()
            .map(|(name, version)| format!("{name} {version}"))
            .collect();
        return Err(format!(
            "the lockfile resolves several harnesses: {}",
            python_list(&listed)
        ));
    }
    Ok(found.into_iter().next())
}

/// A version's numeric parts before any `-` or `+`, compared as numbers.
fn version_key(version: &str) -> Vec<u64> {
    let core = version.split('-').next().unwrap_or_default();
    let core = core.split('+').next().unwrap_or_default();
    core.split('.')
        .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// Which side the overlay moves, `before` or `after`, and the gungraun version it moves to.
/// `None` when the sides agree or either has no gungraun.
#[must_use]
pub fn overlay_target(before: &str, after: &str) -> Option<(&'static str, String)> {
    if before.is_empty() || after.is_empty() || before == after {
        return None;
    }
    if version_key(before) < version_key(after) {
        Some(("before", after.to_owned()))
    } else {
        Some(("after", before.to_owned()))
    }
}

/// Each lock entry outside the gungraun crates that differs between `old` and `new`, as
/// `name version`, sorted.
///
/// # Errors
///
/// Either lock doesn't parse.
pub fn moved_outside_family(old: &str, new: &str) -> Result<Vec<String>, String> {
    let (old, new) = (lock_packages(old)?, lock_packages(new)?);
    let mut moved: Vec<String> = old
        .symmetric_difference(&new)
        .filter(|(name, _, _)| !name.starts_with(GUNGRAUN))
        .map(|(name, version, _)| format!("{name} {version}"))
        .collect();
    moved.sort();
    Ok(moved)
}

/// The end of a ` vX.Y.Z...` version starting at `at`: a space, `v`, three dot-separated digit
/// runs, then the rest of that word.
fn version_end(line: &str, at: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    if bytes.get(at..at + 2) != Some(b" v") {
        return None;
    }
    let mut end = at + 2;
    for part in 0..3 {
        if part > 0 {
            if bytes.get(end) != Some(&b'.') {
                return None;
            }
            end += 1;
        }
        let digits = bytes[end..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        end += digits;
    }
    Some(
        line[end..]
            .char_indices()
            .find(|(_, char)| char.is_whitespace())
            .map_or(line.len(), |(rest, _)| end + rest),
    )
}

/// The end of a ` (...)` group starting at `at` that holds a `/` or `\` and no other bracket: a
/// path or git source.
fn source_end(line: &str, at: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    if bytes.get(at..at + 2) != Some(b" (") {
        return None;
    }
    let inner = &bytes[at + 2..];
    let close = inner
        .iter()
        .position(|&byte| byte == b'(' || byte == b')')?;
    (inner[close] == b')'
        && inner[..close]
            .iter()
            .any(|&byte| byte == b'/' || byte == b'\\'))
    .then_some(at + 2 + close + 1)
}

/// `line` with every span `end_at` matches taken out, scanning left to right.
fn without(line: &str, end_at: fn(&str, usize) -> Option<usize>) -> String {
    let mut kept = String::with_capacity(line.len());
    let (mut at, mut copied) = (0, 0);
    while at < line.len() {
        if let Some(end) = end_at(line, at) {
            kept.push_str(&line[copied..at]);
            (at, copied) = (end, end);
        } else {
            at += 1;
        }
    }
    kept.push_str(&line[copied..]);
    kept
}

/// A sha256 of each package's resolved features, from `cargo tree -e features --prefix none`.
///
/// Versions, repeat marks and path or git sources are taken out, so a version-only
/// `cargo update` or another checkout path leaves it unchanged.
#[must_use]
pub fn feature_set_digest(tree_text: &str) -> String {
    let entries: BTreeSet<String> = tree_text
        .lines()
        .map(|line| {
            let line = line.strip_suffix(" (*)").unwrap_or(line);
            without(&without(line, version_end), source_end)
                .trim()
                .to_owned()
        })
        .filter(|entry| !entry.is_empty())
        .collect();
    let joined: Vec<String> = entries.into_iter().collect();
    hex(&Sha256::digest(joined.join("\n")))
}

/// `path` with its symlinks resolved as far as it exists, and the rest taken as written.
fn resolve(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = at.canonicalize() {
            return rest.iter().rev().fold(real, |path, name| path.join(name));
        }
        match (at.parent(), at.components().next_back()) {
            (Some(parent), Some(Component::Normal(name))) => {
                rest.push(name.to_owned());
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The path under `root` holding a bench target, from `cargo metadata` packages.
///
/// A member crate's whole directory, or for the root package the target alone
/// (`benches/<target>`, or its single file), because the root package's other bench targets share
/// `benches`. `None` when no package has that bench target inside `root`.
#[must_use]
pub fn selection_dir(
    packages: &[Value],
    root: &Path,
    package: &str,
    target: &str,
) -> Option<PathBuf> {
    let package = packages
        .iter()
        .find(|candidate| candidate["name"].as_str() == Some(package))?;
    let crate_dir = resolve(Path::new(package["manifest_path"].as_str()?).parent()?);
    let bench = package["targets"].as_array()?.iter().find(|candidate| {
        candidate["name"].as_str() == Some(target)
            && candidate["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bench"))
    })?;
    let source = PathBuf::from(bench["src_path"].as_str()?);
    let mut dir = if crate_dir == root {
        source.clone()
    } else {
        crate_dir
    };
    if dir == source && source.file_name().is_some_and(|name| name == "main.rs") {
        dir = source.parent()?.to_path_buf();
    }
    resolve(&dir).strip_prefix(root).ok().map(Path::to_path_buf)
}

/// cargo's flags for a source's features: `--features a,b`, then `--no-default-features` when the
/// defaults are off.
#[must_use]
pub fn feature_args(features: &[String], default_features: bool) -> Vec<String> {
    let mut args = Vec::new();
    if !features.is_empty() {
        args.extend(["--features".to_owned(), features.join(",")]);
    }
    if !default_features {
        args.push("--no-default-features".to_owned());
    }
    args
}

/// `cargo` working in one directory.
#[derive(Clone, Copy, Debug)]
pub struct Cargo<'a> {
    program: &'a Path,
    dir: &'a Path,
    interrupt: &'a Interrupt,
}

impl<'a> Cargo<'a> {
    /// `program` working in `dir`, each run and what it started killed when `interrupt` records a
    /// signal.
    #[must_use]
    pub const fn new(program: &'a Path, dir: &'a Path, interrupt: &'a Interrupt) -> Self {
        Self {
            program,
            dir,
            interrupt,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.program);
        command.current_dir(self.dir).args(args);
        // A bench bakes these into its binary, and a bundle runs its own runner from PATH.
        for name in BAKED {
            command.env_remove(name);
        }
        command
    }

    /// Runs cargo, and on failure gives the last `chars` characters of its stderr.
    fn run(&self, args: &[&str], chars: usize) -> Result<Output, String> {
        self.finish(&mut self.command(args), chars)
    }

    /// Runs `command`, and on failure gives the last `chars` characters of its stderr.
    fn finish(&self, command: &mut Command, chars: usize) -> Result<Output, String> {
        let out = output_group(command, self.interrupt)
            .map_err(|why| format!("{}: {why}", self.program.display()))?;
        if out.status.success() {
            Ok(out)
        } else {
            Err(tail(&String::from_utf8_lossy(&out.stderr), chars).to_owned())
        }
    }

    /// `cargo generate-lockfile`.
    ///
    /// # Errors
    ///
    /// cargo fails, with the end of its stderr.
    pub fn generate_lockfile(&self) -> Result<(), String> {
        self.run(&["generate-lockfile"], 1000).map(drop)
    }

    /// `cargo update -p <krate> --precise <version>`.
    ///
    /// # Errors
    ///
    /// cargo fails, with the end of its stderr.
    pub fn update_precise(&self, krate: &str, version: &str) -> Result<(), String> {
        self.run(&["update", "-p", krate, "--precise", version], 1000)
            .map(drop)
    }

    /// Builds a bench target without running it and returns its executable. `debug` sets the
    /// profile's `debug` for this build alone.
    ///
    /// # Errors
    ///
    /// cargo fails, with the end of its stderr, or names no executable for the target.
    pub fn bench_build(
        &self,
        package: &str,
        target: &str,
        features: &[String],
        (profile, debug): (&str, Option<&str>),
    ) -> Result<PathBuf, String> {
        let mut args = vec!["bench", "-p", package, "--bench", target];
        args.extend(features.iter().map(String::as_str));
        args.extend([
            "--profile",
            profile,
            "--locked",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ]);
        let mut command = self.command(&args);
        if let Some(debug) = debug {
            command.env(profile_env(profile, "debug"), debug);
        }
        let out = self.finish(&mut command, 2000)?;
        built_executable(&String::from_utf8_lossy(&out.stdout), target)
            .ok_or_else(|| format!("no executable for bench target {target}"))
    }

    /// Builds example `name` under the release profile and returns its executable.
    ///
    /// # Errors
    ///
    /// cargo fails, with the end of its stderr, or names no executable for the example.
    pub fn example_build(
        &self,
        package: Option<&str>,
        name: &str,
        features: Option<&str>,
    ) -> Result<PathBuf, String> {
        let mut args = vec!["build", "--release"];
        if let Some(package) = package {
            args.extend(["-p", package]);
        }
        args.extend(["--example", name]);
        if let Some(features) = features.filter(|features| !features.is_empty()) {
            args.extend(["--features", features]);
        }
        args.push("--message-format=json-render-diagnostics");
        let out = self.run(&args, 2000)?;
        built_executable(&String::from_utf8_lossy(&out.stdout), name)
            .ok_or_else(|| format!("no {name} executable built"))
    }

    /// `cargo clean --release -p <package>`, so the next build compiles the package again.
    ///
    /// # Errors
    ///
    /// cargo fails, with the end of its stderr.
    pub fn clean_release(&self, package: &str) -> Result<(), String> {
        self.run(&["clean", "--release", "-p", package], 1000)
            .map(drop)
    }

    /// `cargo tree -e features --prefix none` for one package, `None` when cargo fails.
    #[must_use]
    pub fn feature_tree(&self, package: &str, features: &[String]) -> Option<String> {
        let mut args = vec!["tree", "-e", "features", "--prefix", "none", "-p", package];
        args.extend(features.iter().map(String::as_str));
        args.push("--locked");
        let out = self.run(&args, 0).ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// `cargo metadata --format-version 1` with `extra` flags, `None` when cargo fails.
    #[must_use]
    pub fn metadata(&self, extra: &[String]) -> Option<Value> {
        let mut args = vec!["metadata", "--format-version", "1"];
        args.extend(extra.iter().map(String::as_str));
        let out = self.run(&args, 0).ok()?;
        serde_json::from_slice(&out.stdout).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(packages: &[(&str, &str)]) -> String {
        let blocks: Vec<String> = packages
            .iter()
            .map(|(name, version)| {
                format!(
                    "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
                     source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
                )
            })
            .collect();
        format!("version = 4\n\n{}", blocks.join("\n"))
    }

    #[test]
    fn a_lock_names_its_gungraun_and_harness() {
        let gungraun: [(String, Result<&str, &str>); 5] = [
            (
                lock(&[("gungraun", "0.20.1"), ("serde", "1.0.0")]),
                Ok("0.20.1"),
            ),
            (lock(&[("serde", "1.0.0")]), Ok("")),
            ("version = 4\n".to_owned(), Ok("")),
            (
                lock(&[("gungraun", "0.20.1"), ("gungraun", "0.21.0")]),
                Err("the lockfile resolves several gungraun: ['0.20.1', '0.21.0']"),
            ),
            ("[[package\n".to_owned(), Err("a Cargo.lock doesn't parse")),
        ];
        for (text, want) in gungraun {
            match (gungraun_version(&text), want) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "{text}"),
                (Err(got), Err(want)) => assert!(got.starts_with(want), "{got}"),
                (got, want) => panic!("{text}: {got:?} against {want:?}"),
            }
        }
        let pair = |name: &str, version: &str| Some((name.to_owned(), version.to_owned()));
        let harnesses: [(String, Result<Option<(String, String)>, &str>); 6] = [
            (
                lock(&[("bench-harness", "0.6.0"), ("gungraun", "0.20.1")]),
                Ok(pair("bench-harness", "0.6.0")),
            ),
            (
                lock(&[("grippo-bench-harness", "0.5.0"), ("gungraun", "0.20.1")]),
                Ok(pair("grippo-bench-harness", "0.5.0")),
            ),
            (lock(&[("gungraun", "0.20.1")]), Ok(None)),
            ("version = 4\n".to_owned(), Ok(None)),
            (
                lock(&[
                    ("bench-harness", "0.6.0"),
                    ("grippo-bench-harness", "0.5.0"),
                ]),
                Err("the lockfile resolves several harnesses: \
                     ['bench-harness 0.6.0', 'grippo-bench-harness 0.5.0']"),
            ),
            (
                lock(&[("bench-harness", "0.6.0"), ("bench-harness", "0.7.0")]),
                Err("the lockfile resolves several harnesses: \
                     ['bench-harness 0.6.0', 'bench-harness 0.7.0']"),
            ),
        ];
        for (text, want) in harnesses {
            assert_eq!(harness(&text), want.map_err(str::to_owned), "{text}");
        }
    }

    #[test]
    fn the_overlay_moves_the_older_side_by_number() {
        let cases = [
            ("0.20.1", "0.20.1", None),
            ("0.20.1", "0.21.0", Some(("before", "0.21.0"))),
            ("0.21.0", "0.20.1", Some(("after", "0.21.0"))),
            ("0.9.0", "0.10.0", Some(("before", "0.10.0"))),
            ("", "0.21.0", None),
            ("0.21.0", "", None),
        ];
        for (before, after, want) in cases {
            let want = want.map(|(side, version)| (side, version.to_owned()));
            assert_eq!(overlay_target(before, after), want, "{before} {after}");
        }
    }

    #[test]
    fn the_overlay_may_move_only_the_gungraun_crates() {
        let old = lock(&[
            ("gungraun", "0.20.1"),
            ("gungraun-runner", "0.20.1"),
            ("gungraun-macros", "0.7.0"),
            ("serde", "1.0.0"),
        ]);
        let cases: [(String, &[&str]); 3] = [
            (
                lock(&[
                    ("gungraun", "0.21.0"),
                    ("gungraun-runner", "0.21.0"),
                    ("gungraun-macros", "0.8.0"),
                    ("serde", "1.0.0"),
                ]),
                &[],
            ),
            (
                lock(&[
                    ("gungraun", "0.21.0"),
                    ("gungraun-runner", "0.21.0"),
                    ("gungraun-macros", "0.7.0"),
                    ("serde", "1.0.1"),
                ]),
                &["serde 1.0.0", "serde 1.0.1"],
            ),
            (
                lock(&[
                    ("gungraun", "0.21.0"),
                    ("gungraun-runner", "0.21.0"),
                    ("gungraun-macros", "0.7.0"),
                    ("serde", "1.0.0"),
                    ("libc", "0.2.0"),
                ]),
                &["libc 0.2.0"],
            ),
        ];
        for (new, moved) in cases {
            assert_eq!(
                moved_outside_family(&old, &new),
                Ok(moved.iter().map(|s| (*s).to_owned()).collect())
            );
        }
    }

    const TREE: &str = "\
grippo v0.4.5 (/src/grippo)
grippo feature \"default\"
serde v1.0.200
serde feature \"derive\"
serde_derive v1.0.200 (proc-macro)
serde v1.0.200 (*)
cel v0.16.1 (https://github.com/x/cel#0a1b2c3)
cel v0.16.1 (https://github.com/x/cel#0a1b2c3) (*)
";

    /// The digests hyperi-ci's `feature_set_digest` gives the same text (b184ad09), and what a
    /// change to the tree does to it.
    #[test]
    fn the_feature_digest_ignores_versions_and_sources_only() {
        let parity = [
            (
                TREE,
                "a0bec3fb772327c4c6591b9dc669c0f890b876c60972e64cc47ccc2533e659d9",
            ),
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "a v1.2.3-rc.1+build (*)\nb v1.2 (x/y) (z\\w) (no-slash)\n  c v10.20.30x  \n",
                "95d9efca591d14b1f30307e4e7b805e809f294652cddc083c9fedde1cc1677c0",
            ),
        ];
        for (text, digest) in parity {
            assert_eq!(feature_set_digest(text), digest, "{text}");
        }
        let cases = [
            (TREE.replace("1.0.200", "1.0.228"), true),
            (TREE.replace("serde v1.0.200 (*)\n", ""), true),
            (TREE.replace("feature \"derive\"", "feature \"rc\""), false),
            (TREE.replace("/src/grippo", "/build/after/grippo"), true),
            (TREE.replace("#0a1b2c3", "#9f8e7d6"), true),
            (TREE.replace(" (proc-macro)", ""), false),
            (TREE.replace("serde_derive", "serde_with"), false),
        ];
        for (other, same) in cases {
            assert_eq!(
                feature_set_digest(TREE) == feature_set_digest(&other),
                same,
                "{other}"
            );
        }
    }

    #[test]
    fn the_selection_dir_is_the_bench_targets_own_directory() {
        let root = Path::new("/nonexistent-bench-harness/repo");
        let package = |name: &str, dir: &Path, targets: &[(&str, &str, &str)]| {
            serde_json::json!({
                "name": name,
                "manifest_path": dir.join("Cargo.toml"),
                "targets": targets.iter().map(|(target, kind, source)| serde_json::json!({
                    "name": target, "kind": [kind], "src_path": dir.join(source),
                })).collect::<Vec<_>>(),
            })
        };
        let packages = [
            package(
                "app",
                root,
                &[
                    ("instr", "bench", "benches/instr/main.rs"),
                    ("rows", "bench", "benches/rows.rs"),
                    ("main", "bin", "src/main.rs"),
                ],
            ),
            package(
                "app-bench",
                &root.join("crates/app-bench"),
                &[("instr", "bench", "benches/instr.rs")],
            ),
            package(
                "outside",
                Path::new("/nonexistent-bench-harness/elsewhere"),
                &[("instr", "bench", "b/i.rs")],
            ),
        ];
        let cases = [
            ("app-bench", "instr", Some("crates/app-bench")),
            ("app", "instr", Some("benches/instr")),
            ("app", "rows", Some("benches/rows.rs")),
            ("app", "main", None),
            ("app", "gone", None),
            ("other", "instr", None),
            ("outside", "instr", None),
        ];
        for (name, target, want) in cases {
            assert_eq!(
                selection_dir(&packages, root, name, target),
                want.map(PathBuf::from),
                "{name} {target}"
            );
        }
    }

    #[test]
    fn a_tail_keeps_the_last_characters() {
        for (text, chars, want) in [
            ("abcdef", 2, "ef"),
            ("ab", 5, "ab"),
            ("aé€", 2, "é€"),
            ("ab", 0, ""),
        ] {
            assert_eq!(tail(text, chars), want);
        }
    }

    /// cargo reads a profile's settings from `CARGO_PROFILE_<NAME>_<KEY>`, a dash an underscore.
    #[test]
    fn a_profile_setting_is_named_as_cargo_reads_it() {
        for (profile, key, want) in [
            ("release", "debug", "CARGO_PROFILE_RELEASE_DEBUG"),
            ("bench", "debug", "CARGO_PROFILE_BENCH_DEBUG"),
            ("fast-bench", "debug", "CARGO_PROFILE_FAST_BENCH_DEBUG"),
            (
                "release",
                "split-debuginfo",
                "CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO",
            ),
        ] {
            assert_eq!(profile_env(profile, key), want);
        }
    }
}
