// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/block.rs
// Purpose:   The bench: block that says where a repo's rows come from
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The `bench:` block that says where a repo's rows come from.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Component, Path};

use serde::Deserialize;

use crate::record::Name;

/// The files the block is read from, the first that has one.
pub const CONFIGS: [&str; 2] = [".hyperi-ci.yaml", "bench-harness.yaml"];

/// A name that is one plain path component, so a file named for it stays in the directory it's put
/// in.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct FileName(String);

impl TryFrom<String> for FileName {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let mut parts = Path::new(&text).components();
        match (parts.next(), parts.next()) {
            (Some(Component::Normal(part)), None) if part == text.as_str() => Ok(Self(text)),
            _ => Err(format!("{text:?} isn't one plain path component")),
        }
    }
}

impl Deref for FileName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// Where a source's rows come from.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Source {
    /// A Gungraun bench target, built and read here.
    Gungraun {
        /// The row group, the target when the block names none.
        name: Option<FileName>,
        /// The bench's package.
        package: Name,
        /// The bench target.
        target: FileName,
        /// Features to enable.
        #[serde(default)]
        features: Vec<Name>,
        /// Whether the default features stay on.
        #[serde(default = "on")]
        default_features: bool,
    },
    /// A command that builds its own binaries and prints a `BENCH_ROW` line a row.
    Command {
        /// The row group.
        name: FileName,
        /// The build argv.
        build: Vec<String>,
        /// The argv that prints the rows.
        run: Vec<String>,
    },
}

const fn on() -> bool {
    true
}

impl Source {
    /// The row group.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Gungraun { name, target, .. } => name.as_ref().unwrap_or(target),
            Self::Command { name, .. } => name,
        }
    }
}

/// The `bench:` block.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Block {
    /// The block's format, 1.
    pub version: u64,
    /// The cargo profile every bench builds with.
    #[serde(default = "release")]
    pub profile: String,
    /// The fixture directory, relative to the block's file.
    #[serde(default)]
    pub fixtures: String,
    /// The row id whose change checks for drift.
    #[serde(default)]
    pub control_arm: String,
    /// Where the rows come from, in order.
    pub sources: Vec<Source>,
}

fn release() -> String {
    "release".to_owned()
}

impl Block {
    /// What the types can't say: version 1, at least one source, no two of one name, and an argv
    /// for each command.
    fn check(self) -> Result<Self, String> {
        if self.version != 1 {
            return Err(format!(
                "bench.version is {}, and only 1 is known",
                self.version
            ));
        }
        if self.sources.is_empty() {
            return Err("bench.sources is empty, and needs one source".to_owned());
        }
        let mut names = BTreeSet::new();
        for source in &self.sources {
            let name = source.name();
            if !names.insert(name) {
                return Err(format!("bench.sources: name {name:?} appears twice"));
            }
            if let Source::Command { build, run, .. } = source
                && (build.is_empty() || run.is_empty())
            {
                return Err(format!("bench.sources: {name} has an empty build or run"));
            }
        }
        Ok(self)
    }
}

/// The CI file's one key read here.
#[derive(Deserialize)]
struct File {
    bench: Option<Block>,
}

/// The first `bench:` block in `dirs`, with the directory it's in, which its paths are relative to.
/// `None` when no file there has one.
///
/// # Errors
///
/// A file is there and can't be read, a file isn't YAML, or its block has an unknown or missing key, a wrong type, another version, no
/// source, or two sources of one name.
pub fn load<'a>(dirs: &[&'a Path]) -> Result<Option<(&'a Path, Block)>, String> {
    let files = dirs.iter().flat_map(|dir| CONFIGS.map(|name| (*dir, name)));
    for (dir, name) in files {
        let path = dir.join(name);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(why) if why.kind() == ErrorKind::NotFound => continue,
            Err(why) => return Err(format!("{}: {why}", path.display())),
        };
        let file: File = serde_saphyr::from_str(&text)
            .map_err(|why| format!("{}: bench: {why}", path.display()))?;
        if let Some(block) = file.bench {
            return block
                .check()
                .map(|block| Some((dir, block)))
                .map_err(|why| format!("{}: {why}", path.display()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUNGRAUN: &str = "{kind: gungraun, package: grippo-bench, target: app}";

    /// The block `text` gives, from the CI file or the harness's own.
    fn loaded(files: &[(&str, &str)]) -> Result<Option<Block>, String> {
        let dir = tempfile::tempdir().expect("a temp dir");
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).expect("a config");
        }
        load(&[dir.path()]).map(|found| found.map(|(_, block)| block))
    }

    #[test]
    fn a_full_block_loads_and_a_short_one_takes_its_defaults() {
        let text = "language: rust\nbench:\n  version: 1\n  profile: bench\n  fixtures: bench/fixtures\n  \
                    control_arm: W0/noop\n  sources:\n    - {kind: gungraun, name: fast, package: p, \
                    target: app, features: [a, b], default_features: false}\n    - {kind: command, \
                    name: crates, build: [cargo, build], run: [./rows, -v]}\n";
        let block = loaded(&[(".hyperi-ci.yaml", text)]).unwrap().unwrap();
        assert_eq!(
            (
                block.profile.as_str(),
                block.fixtures.as_str(),
                block.control_arm.as_str()
            ),
            ("bench", "bench/fixtures", "W0/noop")
        );
        let names: Vec<&str> = block.sources.iter().map(Source::name).collect();
        assert_eq!(names, ["fast", "crates"]);
        assert!(
            matches!(&block.sources[0], Source::Gungraun { features, default_features: false, .. }
                     if features.len() == 2)
        );
        let short = format!("bench: {{version: 1, sources: [{GUNGRAUN}]}}\n");
        let block = loaded(&[(".hyperi-ci.yaml", &short)]).unwrap().unwrap();
        assert_eq!(
            (block.profile.as_str(), block.sources[0].name()),
            ("release", "app")
        );
        assert!(
            matches!(
                &block.sources[0],
                Source::Gungraun {
                    default_features: true,
                    ..
                }
            ),
            "{block:?}"
        );
    }

    #[test]
    fn a_bad_block_names_its_problem() {
        let cases = [
            (format!("{{version: 2, sources: [{GUNGRAUN}]}}"), "bench.version is 2"),
            (format!("{{version: true, sources: [{GUNGRAUN}]}}"), "version"),
            ("{version: 1}".to_owned(), "missing field `sources`"),
            ("{version: 1, sources: []}".to_owned(), "bench.sources is empty"),
            (
                "{version: 1, sources: [{kind: gungraun, package: p}]}".to_owned(),
                "missing field `target`",
            ),
            (
                "{version: 1, sources: [{kind: gungraun, package: '', target: t}]}".to_owned(),
                "is empty",
            ),
            (
                "{version: 1, sources: [{kind: command, name: c, build: [x], run: []}]}".to_owned(),
                "c has an empty build or run",
            ),
            (
                "{version: 1, sources: [{kind: criterion, name: x}]}".to_owned(),
                "unknown variant `criterion`",
            ),
            (
                "{version: 1, sources: [{kind: command, name: c, build: [x], run: [z], target: t}]}"
                    .to_owned(),
                "unknown field `target`",
            ),
            (format!("{{version: 1, sources: [{GUNGRAUN}], profle: x}}"), "unknown field `profle`"),
            (
                format!("{{version: 1, sources: [{GUNGRAUN}, {GUNGRAUN}]}}"),
                "name \"app\" appears twice",
            ),
            ("[1, 2]".to_owned(), "bench"),
            ("[1, 2".to_owned(), "bench"),
        ];
        for (block, want) in cases {
            let text = format!("bench: {block}\n");
            let why = loaded(&[(".hyperi-ci.yaml", &text)]).expect_err("a bad block");
            assert!(why.contains(want), "{block}: {why}");
        }
    }

    /// A source's files are named for it, so its name can't lead out of their directory.
    #[test]
    fn a_source_name_is_one_plain_path_component() {
        for (name, plain) in [
            ("instr", true),
            ("a.b-c_1", true),
            ("...", true),
            ("", false),
            (".", false),
            ("..", false),
            ("/", false),
            ("/etc", false),
            ("a/b", false),
            ("a/", false),
            ("./a", false),
            ("../../x", false),
        ] {
            for source in [
                format!("{{kind: gungraun, package: p, target: '{name}'}}"),
                format!("{{kind: gungraun, name: '{name}', package: p, target: t}}"),
                format!("{{kind: command, name: '{name}', build: [x], run: [z]}}"),
            ] {
                let text = format!("bench: {{version: 1, sources: [{source}]}}\n");
                match loaded(&[(".hyperi-ci.yaml", &text)]) {
                    Ok(_) => assert!(plain, "{source}"),
                    Err(why) => assert!(
                        !plain && why.contains("isn't one plain path component"),
                        "{source}: {why}"
                    ),
                }
            }
        }
    }

    #[test]
    fn the_ci_files_block_wins_and_an_empty_key_is_no_block() {
        let named = |target: &str| {
            format!(
                "bench: {{version: 1, sources: [{{kind: gungraun, package: p, target: {target}}}]}}\n"
            )
        };
        let (own, ci, top) = (named("own"), named("ci"), named("top"));
        let empty = (".hyperi-ci.yaml", "language: rust\nbench:\n");
        let own = ("bench-harness.yaml", own.as_str());
        let ci = (".hyperi-ci.yaml", ci.as_str());
        let top = (".hyperi-ci.yaml", top.as_str());
        let (near, far) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let dirs = [near.path(), far.path()];
        for (nearer, farther, want) in [
            (vec![], vec![], None),
            (vec![empty], vec![], None),
            (vec![empty, own], vec![], Some("own")),
            (vec![ci, own], vec![], Some("ci")),
            (vec![], vec![top], Some("top")),
            (vec![empty], vec![top], Some("top")),
            (vec![own], vec![top], Some("own")),
        ] {
            for (dir, files) in dirs.iter().zip([&nearer, &farther]) {
                for name in CONFIGS {
                    std::fs::remove_file(dir.join(name)).ok();
                }
                for (name, text) in files {
                    std::fs::write(dir.join(name), text).expect("a config");
                }
            }
            let block = load(&dirs).unwrap().map(|(_, block)| block);
            let name = block.as_ref().map(|block| block.sources[0].name());
            assert_eq!(name, want, "{nearer:?} {farther:?}");
        }
        // Not UTF-8: it stops the load, though the directory after has a block.
        std::fs::write(near.path().join(".hyperi-ci.yaml"), [0xff]).expect("a config");
        let why = load(&dirs).expect_err("an unreadable config");
        assert!(why.contains(".hyperi-ci.yaml"), "{why}");
    }
}
