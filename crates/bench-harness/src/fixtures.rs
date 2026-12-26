// Project:   bench-harness
// File:      crates/bench-harness/src/fixtures.rs
// Purpose:   Where a run's fixtures come from, in the parent and in the counted process
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The parent resolves the corpus once, and the counted process reads only the path it was handed.

use std::path::{Path, PathBuf};

/// Where [`corpus_root`] reads, passed through Gungraun's cleared environment.
pub const CORPUS_VAR: &str = "BENCH_FIXTURES";

/// The `corpus` directory beside the executable, where a saved executable carries its fixtures.
pub fn bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("corpus")).filter(|dir| dir.is_dir())
}

/// A set, non-empty `BENCH_FIXTURES`.
pub fn fixtures_var() -> Option<PathBuf> {
    std::env::var_os(CORPUS_VAR)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// The fixtures a run reads: `BENCH_FIXTURES`, else the [`bundle`], else `checkout` when cargo
/// started this process.
///
/// Never `CARGO_MANIFEST_DIR` or the working directory at run time, because cargo's variables reach a
/// saved executable that anything cargo started launches, and a saved executable may start in a
/// directory that holds some other corpus.
pub fn fixtures(checkout: &Path) -> Result<PathBuf, String> {
    let var = fixtures_var().map(|dir| corpus_dir(&dir)).transpose()?;
    let checkout = started_by_cargo()
        .then(|| std::fs::canonicalize(checkout).ok())
        .flatten();
    fixtures_from(var, bundle(), checkout)
}

/// `dir` made absolute, because the counted process may start in another directory, and checked to
/// be a directory, so a mistyped `BENCH_FIXTURES` stops the run before any arm starts.
pub fn corpus_dir(dir: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(dir)
        .ok()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| format!("{CORPUS_VAR}={}: not a directory", dir.display()))
}

pub fn fixtures_from(
    var: Option<PathBuf>,
    bundle: Option<PathBuf>,
    checkout: Option<PathBuf>,
) -> Result<PathBuf, String> {
    var.or(bundle).or(checkout).ok_or_else(|| {
        format!(
            "no fixtures: set {CORPUS_VAR} to a corpus directory, or put a `corpus` directory beside the executable"
        )
    })
}

/// Whether cargo is this process's parent, as it is for a bench `cargo bench` runs.
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        clippy::missing_const_for_fn,
        reason = "off Linux the body is `false`, and on Linux it reads /proc"
    )
)]
pub fn started_by_cargo() -> bool {
    #[cfg(target_os = "linux")]
    {
        let parent = format!("/proc/{}/comm", std::os::unix::process::parent_id());
        std::fs::read_to_string(parent).is_ok_and(|comm| is_cargo(&comm))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
pub fn is_cargo(comm: &str) -> bool {
    comm.trim_end() == "cargo"
}

/// The fixtures [`config()`](crate::config()) resolved, read in the counted process from `BENCH_FIXTURES` alone.
///
/// # Panics
///
/// When `BENCH_FIXTURES` is unset or empty, because only a run [`config()`](crate::config()) set up may count.
#[must_use]
pub fn corpus_root() -> PathBuf {
    root_from(fixtures_var()).unwrap_or_else(|why| panic!("{why}"))
}

pub fn root_from(var: Option<PathBuf>) -> Result<PathBuf, String> {
    var.ok_or_else(|| {
        format!("{CORPUS_VAR} unset: the bench's config() sets it for the counted process")
    })
}

/// The bytes of the fixture `rel` under [`corpus_root`].
///
/// # Panics
///
/// When the fixture is missing, so the run fails and never counts on less data.
#[must_use]
pub fn fixture(rel: impl AsRef<Path>) -> Vec<u8> {
    read_fixture(&corpus_root(), rel.as_ref())
}

pub fn read_fixture(root: &Path, rel: &Path) -> Vec<u8> {
    let path = root.join(rel);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::inventory_name;

    #[test]
    fn a_missing_fixture_stops_the_run() {
        let stopped = std::panic::catch_unwind(|| read_fixture(Path::new("/"), "no/such".as_ref()));
        assert!(stopped.is_err());
    }

    #[test]
    fn the_fixtures_are_the_variable_then_the_bundle_then_the_checkout_under_cargo() {
        let path = |p: &str| Some(PathBuf::from(p));
        let cases = [
            (path("/v"), path("/b"), path("/c"), "/v"),
            (path("/v"), None, None, "/v"),
            (None, path("/b"), path("/c"), "/b"),
            (None, None, path("/c"), "/c"),
        ];
        for (var, bundle, checkout, want) in cases {
            assert_eq!(fixtures_from(var, bundle, checkout), Ok(want.into()));
        }
        let why = fixtures_from(None, None, None).expect_err("no fixtures");
        assert!(
            why.contains(CORPUS_VAR) && why.contains("beside the executable"),
            "{why}"
        );
        let here = std::env::current_dir().expect("a working directory");
        assert_eq!(
            corpus_dir(Path::new(".")),
            std::fs::canonicalize(&here).map_err(|e| e.to_string())
        );
        for bad in ["/no/such/corpus", file!()] {
            let why = corpus_dir(Path::new(bad)).expect_err(bad);
            assert!(why.contains(CORPUS_VAR) && why.contains(bad), "{why}");
        }
        assert_eq!(inventory_name("instr::app"), "instr-inventory.jsonl");
        assert_eq!(inventory_name("proof::proof"), "proof-inventory.jsonl");
        #[cfg(target_os = "linux")]
        {
            assert!(is_cargo("cargo\n") && is_cargo("cargo"));
            for comm in ["cargo-nextest\n", "gungraun-runner\n", "bash\n", ""] {
                assert!(!is_cargo(comm), "{comm:?}");
            }
        }
    }

    /// Set in a copy of this test executable that [`a_saved_executable_reads_its_bundle_or_stops`]
    /// runs, so [`saved_executable_child`] reports what it resolves.
    const CHILD_VAR: &str = "BENCH_HARNESS_SAVED_CHILD";

    #[test]
    fn saved_executable_child() {
        if std::env::var_os(CHILD_VAR).is_some() {
            let checkout = std::env::current_dir().expect("a working directory");
            println!("RESOLVED {:?}", fixtures(&checkout));
        }
    }

    /// Removes its directory however the test ends.
    struct Removed(PathBuf);

    impl Drop for Removed {
        fn drop(&mut self) {
            // A panic here would hide the failed assertion that is unwinding.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_saved_executable_reads_its_bundle_or_stops() {
        let dir = std::env::temp_dir().join(format!("bench-harness-saved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp dir");
        // The copy reads its own path resolved, under a linked TMPDIR too.
        let dir = std::fs::canonicalize(dir).expect("its real path");
        let _removed = Removed(dir.clone());
        let exe = dir.join("saved");
        std::fs::copy(std::env::current_exe().expect("this executable"), &exe).expect("a copy");
        let resolve = || {
            let out = std::process::Command::new(&exe)
                .args([
                    "fixtures::tests::saved_executable_child",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD_VAR, "1")
                .env_remove(CORPUS_VAR)
                .current_dir(&dir)
                .output()
                .expect("the copy runs");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let nothing = resolve();
        assert!(nothing.contains("RESOLVED Err(\"no fixtures"), "{nothing}");
        std::fs::create_dir(dir.join("corpus")).expect("a bundle");
        let bundled = resolve();
        let want = format!("RESOLVED Ok({:?})", dir.join("corpus"));
        assert!(bundled.contains(&want), "{bundled}");
    }

    #[test]
    fn the_counted_process_reads_only_the_variable() {
        assert_eq!(root_from(Some("/v".into())), Ok("/v".into()));
        let why = root_from(None).expect_err("unset");
        assert!(why.contains(CORPUS_VAR), "{why}");
    }
}
