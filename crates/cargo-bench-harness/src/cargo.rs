// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/cargo.rs
// Purpose:   What a build asks cargo, and what it reads from a Cargo.lock
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! What a build asks cargo, and what it reads from a `Cargo.lock`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use cargo_metadata::semver::Version;
use cargo_metadata::{Message, Target, TargetKind};
use serde::Deserialize;

use crate::bundle::SIDES;
use crate::error::Error;
use crate::group::{Interrupt, output_group};
use crate::runner::BAKED;

/// The lockfile every build locks to.
pub const LOCK: &str = "Cargo.lock";
/// The library crate, and the prefix of every crate the overlay may move.
pub const GUNGRAUN: &str = "gungraun";
/// The harness package whose `proof` bench reads the counter floor, then its grippo-rs name.
pub const HARNESSES: [&str; 2] = ["bench-harness", "grippo-bench-harness"];

/// One `Cargo.lock` package, its source empty for a path package.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
pub struct Package {
    /// Its name.
    pub name: String,
    /// The version it resolves to.
    pub version: Version,
    #[serde(default)]
    source: String,
}

#[derive(Deserialize)]
struct Lockfile {
    #[serde(default)]
    package: BTreeSet<Package>,
}

fn lock_packages(text: &str) -> Result<BTreeSet<Package>, String> {
    toml::from_str::<Lockfile>(text)
        .map(|lock| lock.package)
        .map_err(|why| format!("a Cargo.lock doesn't parse: {why}"))
}

/// The one package a `Cargo.lock` resolves under any of `names`, `None` for none.
///
/// # Errors
///
/// The lock doesn't parse, or resolves more than one.
pub fn resolved(text: &str, names: &[&str]) -> Result<Option<Package>, String> {
    let mut found: Vec<Package> = lock_packages(text)?
        .into_iter()
        .filter(|package| names.contains(&package.name.as_str()))
        .collect();
    if found.len() > 1 {
        let listed: Vec<String> = found
            .iter()
            .map(|package| format!("{} {}", package.name, package.version))
            .collect();
        return Err(format!(
            "the lockfile resolves several: {}",
            listed.join(", ")
        ));
    }
    Ok(found.pop())
}

/// Which side the overlay moves, `before` or `after`, and the gungraun version it moves to.
/// `None` when the sides agree or either has no gungraun.
#[must_use]
pub fn overlay_target(
    before: Option<&Version>,
    after: Option<&Version>,
) -> Option<(&'static str, Version)> {
    let (before, after) = (before?, after?);
    match before.cmp_precedence(after) {
        std::cmp::Ordering::Less => Some((SIDES[0], after.clone())),
        std::cmp::Ordering::Greater => Some((SIDES[1], before.clone())),
        std::cmp::Ordering::Equal => None,
    }
}

/// Each lock entry outside the gungraun crates that differs between `old` and `new`, as
/// `name version`, sorted.
///
/// # Errors
///
/// Either lock doesn't parse.
pub fn moved_outside_family(old: &str, new: &str) -> Result<Vec<String>, String> {
    Ok(lock_packages(old)?
        .symmetric_difference(&lock_packages(new)?)
        .filter(|package| !package.name.starts_with(GUNGRAUN))
        .map(|package| format!("{} {}", package.name, package.version))
        .collect())
}

/// The last `chars` characters of `text`.
#[must_use]
pub fn tail(text: &str, chars: usize) -> &str {
    let start = text.char_indices().rev().take(chars).last();
    start.map_or("", |(at, _)| &text[at..])
}

/// A gungraun bench target.
#[derive(Clone, Copy, Debug)]
pub struct Bench<'a> {
    /// Its package.
    pub package: &'a str,
    /// Its name.
    pub target: &'a str,
    /// The cargo profile it builds with.
    pub profile: &'a str,
    /// cargo's feature flags.
    pub features: &'a [String],
}

/// `cargo` working in one directory.
#[derive(Clone, Copy, Debug)]
pub struct Cargo<'a> {
    /// The program.
    pub program: &'a Path,
    /// Where it works.
    pub dir: &'a Path,
    /// Where it builds, else where cargo's own config says.
    pub target: Option<&'a Path>,
    /// The signal that kills a run and what it started.
    pub interrupt: &'a Interrupt,
}

impl Cargo<'_> {
    /// Runs cargo and returns its stdout.
    ///
    /// # Errors
    ///
    /// cargo can't start or fails, with the end of its stderr, or a signal stopped it.
    pub fn run(&self, args: &[&str]) -> Result<String, Error> {
        let mut command = Command::new(self.program);
        command.current_dir(self.dir).args(args);
        if let Some(target) = self.target {
            for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
                command.env(name, target);
            }
        }
        // A bench bakes these into its binary, and a bundle runs its own runner from PATH.
        for name in BAKED {
            command.env_remove(name);
        }
        let out = output_group(&mut command, self.interrupt)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Err(Error::Failed(format!(
                "cargo {} failed\n{}",
                args.first().unwrap_or(&""),
                tail(&stderr, 2000)
            )))
        }
    }

    /// The root of the workspace `dir` is in, `None` with no `Cargo.toml` from there up to `top`.
    ///
    /// # Errors
    ///
    /// As [`Cargo::run`].
    pub fn root(&self, top: &Path) -> Result<Option<PathBuf>, Error> {
        let mut above = self.dir.ancestors().take_while(|dir| dir.starts_with(top));
        if !above.any(|dir| dir.join("Cargo.toml").is_file()) {
            return Ok(None);
        }
        let manifest = self.run(&["locate-project", "--workspace", "--message-format", "plain"])?;
        Ok(Path::new(manifest.trim_end()).parent().map(PathBuf::from))
    }

    /// Runs a cargo build and returns the executable it made for the `kind` of target named `name`. A
    /// bench's package may build a binary of the same name beside it.
    fn build(&self, args: &[&str], kind: &TargetKind, name: &str) -> Result<PathBuf, Error> {
        let mut args = args.to_vec();
        args.push("--message-format=json-render-diagnostics");
        let stdout = self.run(&args)?;
        let is_it = |target: &Target| target.name == name && target.kind.contains(kind);
        Message::parse_stream(stdout.as_bytes())
            .filter_map(Result::ok)
            .filter_map(|message| match message {
                Message::CompilerArtifact(built) if is_it(&built.target) => built.executable,
                _ => None,
            })
            .last()
            .map(PathBuf::from)
            .ok_or_else(|| Error::Failed(format!("cargo built no executable for {name}")))
    }

    /// Builds a bench target without running it and returns its executable.
    ///
    /// # Errors
    ///
    /// As [`Cargo::run`], or cargo names no executable for the target.
    pub fn bench_build(&self, bench: Bench<'_>) -> Result<PathBuf, Error> {
        let mut args = vec!["bench", "-p", bench.package, "--bench", bench.target];
        args.extend(bench.features.iter().map(String::as_str));
        args.extend(["--profile", bench.profile, "--locked", "--no-run"]);
        self.build(&args, &TargetKind::Bench, bench.target)
    }

    /// Every package `bench` resolves, each as its name and the features it builds with.
    ///
    /// # Errors
    ///
    /// As [`Cargo::run`].
    pub fn features(&self, bench: Bench<'_>) -> Result<BTreeSet<String>, Error> {
        let mut args = vec!["tree", "-p", bench.package];
        args.extend(bench.features.iter().map(String::as_str));
        args.extend(["--locked", "--prefix", "none", "--format", "{p}|{f}"]);
        let tree = self.run(&args)?;
        // A line is `name v1.0.0 (/path)|one,two`, and ends ` (*)` where cargo listed it before.
        let packages = tree.lines().filter_map(|line| {
            let (package, features) = line.trim_end_matches(" (*)").rsplit_once('|')?;
            let (name, _) = package.split_once(' ')?;
            Some(format!("{name} {features}"))
        });
        Ok(packages.collect())
    }

    /// Builds example `name` under the release profile and returns its executable.
    ///
    /// # Errors
    ///
    /// As [`Cargo::run`], or cargo names no executable for the example.
    pub fn example_build(
        &self,
        package: Option<&str>,
        name: &str,
        features: Option<&str>,
    ) -> Result<PathBuf, Error> {
        let mut args = vec!["build", "--release"];
        if let Some(package) = package {
            args.extend(["-p", package]);
        }
        args.extend(["--example", name]);
        if let Some(features) = features {
            args.extend(["--features", features]);
        }
        if self.dir.join(LOCK).is_file() {
            args.push("--locked");
        }
        self.build(&args, &TargetKind::Example, name)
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
    fn a_lock_resolves_one_package_under_a_name() {
        let cases: [(String, &[&str], Result<Option<&str>, &str>); 7] = [
            (
                lock(&[("gungraun", "0.20.1"), ("serde", "1.0.0")]),
                &[GUNGRAUN],
                Ok(Some("gungraun 0.20.1")),
            ),
            (lock(&[("serde", "1.0.0")]), &[GUNGRAUN], Ok(None)),
            ("version = 4\n".to_owned(), &[GUNGRAUN], Ok(None)),
            (
                lock(&[("gungraun", "0.20.1"), ("gungraun", "0.21.0")]),
                &[GUNGRAUN],
                Err("several: gungraun 0.20.1, gungraun 0.21.0"),
            ),
            (
                "[[package\n".to_owned(),
                &[GUNGRAUN],
                Err("a Cargo.lock doesn't parse"),
            ),
            (
                lock(&[("grippo-bench-harness", "0.5.0"), ("gungraun", "0.20.1")]),
                &HARNESSES,
                Ok(Some("grippo-bench-harness 0.5.0")),
            ),
            (
                lock(&[
                    ("bench-harness", "0.6.0"),
                    ("grippo-bench-harness", "0.5.0"),
                ]),
                &HARNESSES,
                Err("several: bench-harness 0.6.0, grippo-bench-harness 0.5.0"),
            ),
        ];
        for (text, names, want) in cases {
            let got = resolved(&text, names)
                .map(|found| found.map(|one| format!("{} {}", one.name, one.version)));
            match want {
                Ok(want) => assert_eq!(got, Ok(want.map(str::to_owned)), "{text}"),
                Err(want) => {
                    let why = got.expect_err("refused");
                    assert!(why.contains(want), "{text}: {why}");
                }
            }
        }
    }

    #[test]
    fn the_overlay_moves_the_older_side_by_number() {
        let version = |text: &str| (!text.is_empty()).then(|| Version::parse(text).unwrap());
        for (before, after, want) in [
            ("0.20.1", "0.20.1", None),
            ("0.20.1", "0.21.0", Some(("before", "0.21.0"))),
            ("0.21.0", "0.20.1", Some(("after", "0.21.0"))),
            ("0.9.0", "0.10.0", Some(("before", "0.10.0"))),
            ("", "0.21.0", None),
            ("0.21.0", "", None),
        ] {
            let got = overlay_target(version(before).as_ref(), version(after).as_ref());
            let want = want.map(|(side, to)| (side, Version::parse(to).unwrap()));
            assert_eq!(got, want, "{before} {after}");
        }
    }

    #[test]
    fn the_overlay_may_move_only_the_gungraun_crates() {
        let old = lock(&[
            ("gungraun", "0.20.1"),
            ("gungraun-macros", "0.7.0"),
            ("serde", "1.0.0"),
        ]);
        let cases: [(String, &[&str]); 3] = [
            (
                lock(&[
                    ("gungraun", "0.21.0"),
                    ("gungraun-macros", "0.8.0"),
                    ("serde", "1.0.0"),
                ]),
                &[],
            ),
            (
                lock(&[
                    ("gungraun", "0.21.0"),
                    ("gungraun-macros", "0.7.0"),
                    ("serde", "1.0.1"),
                ]),
                &["serde 1.0.0", "serde 1.0.1"],
            ),
            (
                lock(&[
                    ("gungraun", "0.21.0"),
                    ("gungraun-macros", "0.7.0"),
                    ("libc", "0.2.0"),
                    ("serde", "1.0.0"),
                ]),
                &["libc 0.2.0"],
            ),
        ];
        for (new, moved) in cases {
            let moved = moved.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(moved_outside_family(&old, &new), Ok(moved));
        }
    }

    #[test]
    fn a_tail_keeps_the_last_characters() {
        for (text, chars, want) in [
            ("abcdef", 2, "ef"),
            ("ab", 5, "ab"),
            ("a\u{e9}\u{20ac}", 2, "\u{e9}\u{20ac}"),
            ("ab", 0, ""),
        ] {
            assert_eq!(tail(text, chars), want);
        }
    }
}
