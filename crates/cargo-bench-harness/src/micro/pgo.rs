// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/micro/pgo.rs
// Purpose:   micro pgo: a bench target built the way a release ships, through PGO and BOLT
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `micro pgo`: a bench target built the way a release ships.
//!
//! A run of the bench trains the profile through cargo-pgo, and with `--bolt` BOLT rewrites the
//! result from a second run. The target flags come from the repo's `.cargo/config.toml` and fat
//! LTO from its release profile.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use super::shown;
use crate::ab::AbError;
use crate::group::{Ended, Interrupt, run_group};

/// Later flags win, so these undo the repo's own target flags.
pub const BASELINE: &str = "target.x86_64-unknown-linux-gnu.rustflags=\
                            [\"-C\", \"target-cpu=x86-64\", \"-C\", \"target-feature=-pclmulqdq\"]";
/// BOLT reads a PLT as 16-byte slots and mold's header is 32, so a build for BOLT links with lld.
pub const RELOCS: &str = "target.x86_64-unknown-linux-gnu.rustflags=\
                          [\"-C\", \"link-arg=-Wl,--emit-relocs\", \"-C\", \"link-arg=-fuse-ld=lld\"]";
/// BOLT's layout flags.
pub const BOLT_FLAGS: [&str; 5] = [
    "-reorder-blocks=ext-tsp",
    "-reorder-functions=cdsort",
    "-split-functions",
    "-split-all-cold",
    "-icf=all",
];
/// How long one step of the build may take.
const STEP_LIMIT: Duration = Duration::from_hours(12);

/// A `micro pgo` build.
#[derive(Clone, Debug)]
pub struct Ask {
    /// The bench target.
    pub bench: String,
    /// Its package, else the one cargo finds.
    pub package: Option<String>,
    /// Its features, comma-separated.
    pub features: Option<String>,
    /// BOLT the PGO build.
    pub bolt: bool,
    /// Build for plain x86-64.
    pub baseline: bool,
    /// Seconds a profiling run takes.
    pub profile_time: u64,
    /// Run the result.
    pub run: bool,
    /// The checkout.
    pub repo: PathBuf,
}

/// The cargo arguments every step names: the package, the bench, its features, the baseline.
#[must_use]
pub fn cargo_args(ask: &Ask) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(package) = &ask.package {
        args.extend(["-p".to_owned(), package.clone()]);
    }
    args.extend(["--bench".to_owned(), ask.bench.clone()]);
    if let Some(features) = ask
        .features
        .as_ref()
        .filter(|features| !features.is_empty())
    {
        args.extend(["--features".to_owned(), features.clone()]);
    }
    if ask.baseline {
        args.extend(["--config".to_owned(), BASELINE.to_owned()]);
    }
    args
}

/// Runs `command` in its own process group, its output on stderr, so stdout keeps the result.
fn step(command: &mut Command, interrupt: &Interrupt) -> Result<(), AbError> {
    let line = shown(command);
    eprintln!("+ {line}");
    command.stdout(Stdio::from(std::io::stderr()));
    match run_group(command, STEP_LIMIT, interrupt)
        .map_err(|why| AbError::Failed(format!("{line}: {why}")))?
    {
        Ended::Exited(status) if status.success() => Ok(()),
        Ended::Exited(status) => Err(AbError::Failed(format!("{line} failed: {status}"))),
        Ended::TimedOut => Err(AbError::Failed(format!("{line} ran past its time"))),
        Ended::Interrupted(signal) => Err(AbError::Interrupted(signal)),
    }
}

/// The newest bench executable `bench` left under `root`, cargo's build or target directory.
///
/// That's a file under a `release` directory named `<bench>-<hash>`, executable, with no
/// extension. cargo-pgo reads cargo's messages itself and prints no artefact path.
#[must_use]
pub fn newest_bench(root: &Path, bench: &str) -> Option<PathBuf> {
    let prefix = format!("{bench}-");
    let mut found: Option<(SystemTime, PathBuf)> = None;
    let mut dirs = vec![(root.to_path_buf(), false)];
    while let Some((dir, under_release)) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let release = under_release || entry.file_name() == "release";
                dirs.push((path, release));
                continue;
            }
            let named = entry.file_name().to_string_lossy().starts_with(&prefix);
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let runnable = kind.is_file()
                && path.extension().is_none()
                && meta.permissions().mode() & 0o111 != 0;
            if under_release && named && runnable {
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if found.as_ref().is_none_or(|(newest, _)| modified > *newest) {
                    found = Some((modified, path));
                }
            }
        }
    }
    found.map(|(_, path)| path)
}

/// Where cargo keeps bench executables: its build directory when it has one, else its target
/// directory, from `cargo metadata`.
fn build_root(metadata: &Value) -> Option<PathBuf> {
    metadata["build_directory"]
        .as_str()
        .or_else(|| metadata["target_directory"].as_str())
        .map(PathBuf::from)
}

/// Instruments `exe`, runs it for `seconds` a bench, and returns BOLT's rewrite.
fn bolt(exe: &Path, seconds: u64, interrupt: &Interrupt) -> Result<PathBuf, AbError> {
    let name = exe
        .file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned());
    let fdata = exe.with_extension("fdata");
    let inst = exe.with_file_name(format!("{name}.inst"));
    let bolted = exe.with_file_name(format!("{name}.bolt"));
    step(
        Command::new("llvm-bolt")
            .arg(exe)
            .arg("-instrument")
            .arg("-o")
            .arg(&inst)
            .arg(format!("--instrumentation-file={}", fdata.display())),
        interrupt,
    )?;
    step(
        Command::new(&inst)
            .args(["--bench", "--profile-time"])
            .arg(seconds.to_string()),
        interrupt,
    )?;
    step(
        Command::new("llvm-bolt")
            .arg(exe)
            .arg("-o")
            .arg(&bolted)
            .arg(format!("-data={}", fdata.display()))
            .args(BOLT_FLAGS),
        interrupt,
    )?;
    Ok(bolted)
}

/// Trains, builds and optionally BOLTs the bench, then runs it on request. Returns the executable.
///
/// # Errors
///
/// A step fails, cargo names no build directory, the bench executable isn't found, or a signal
/// arrives.
pub fn build(cargo: &Path, ask: &Ask, interrupt: &Interrupt) -> Result<PathBuf, AbError> {
    let args = cargo_args(ask);
    let seconds = ask.profile_time.to_string();
    let in_repo = |command: &mut Command| {
        command.current_dir(&ask.repo);
    };
    let mut train = Command::new(cargo);
    in_repo(&mut train);
    train
        .args(["pgo", "bench", "--"])
        .args(&args)
        .args(["--", "--profile-time", &seconds]);
    step(&mut train, interrupt)?;
    let mut optimise = Command::new(cargo);
    in_repo(&mut optimise);
    optimise
        .args(["pgo", "optimize", "bench", "--"])
        .args(&args);
    if ask.bolt {
        optimise.args(["--config", RELOCS]);
    }
    optimise.arg("--no-run");
    step(&mut optimise, interrupt)?;
    let metadata = Command::new(cargo)
        .current_dir(&ask.repo)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|why| AbError::Failed(format!("cargo metadata: {why}")))?;
    let metadata: Value = serde_json::from_slice(&metadata.stdout)
        .map_err(|why| AbError::Failed(format!("cargo metadata: {why}")))?;
    let root = build_root(&metadata)
        .ok_or_else(|| AbError::Failed("cargo metadata names no target directory".to_owned()))?;
    let mut exe = newest_bench(&root, &ask.bench).ok_or_else(|| {
        AbError::Failed(format!(
            "no {} executable under {}",
            ask.bench,
            root.display()
        ))
    })?;
    if ask.bolt {
        exe = bolt(&exe, ask.profile_time, interrupt)?;
    }
    if ask.run {
        step(Command::new(&exe).arg("--bench"), interrupt)?;
    }
    Ok(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_names_the_package_bench_features_and_baseline() {
        let ask = |package: Option<&str>, features: Option<&str>, baseline| Ask {
            bench: "lines".to_owned(),
            package: package.map(str::to_owned),
            features: features.map(str::to_owned),
            bolt: false,
            baseline,
            profile_time: 5,
            run: false,
            repo: PathBuf::new(),
        };
        let cases: [(Ask, &[&str]); 3] = [
            (ask(None, None, false), &["--bench", "lines"]),
            (
                ask(Some("grippo"), Some("format-ndjson,format-csv"), false),
                &[
                    "-p",
                    "grippo",
                    "--bench",
                    "lines",
                    "--features",
                    "format-ndjson,format-csv",
                ],
            ),
            (
                ask(Some("grippo"), Some(""), true),
                &["-p", "grippo", "--bench", "lines", "--config", BASELINE],
            ),
        ];
        for (asked, want) in cases {
            assert_eq!(cargo_args(&asked), want);
        }
    }
}
