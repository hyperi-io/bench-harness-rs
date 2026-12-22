// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/common.rs
// Purpose:   Scratch dirs, git repos, stand-in programs and helpers for running the binary
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Scratch dirs, git repos with old commit times, and a stand-in `cargo`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

use bench_harness::topology;
use cargo_bench_harness::bundle::Tools;
use cargo_bench_harness::group::Interrupt;
use cargo_bench_harness::host;
use cargo_bench_harness::lock::{FileLock, LockError};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;

/// Every commit's time, older than any build, so a kept archive time would look stale.
pub const OLD: &str = "2001-01-01T00:00:00Z";

/// A directory of one test's own, removed when it drops.
pub struct Scratch(PathBuf);

impl Scratch {
    /// A fresh directory named for `test` and this process.
    pub fn new(test: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("cargo-bench-harness-{test}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).expect("make the scratch dir");
        Self(dir.canonicalize().expect("the scratch dir's real path"))
    }

    /// `name` inside it.
    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// The first CPU this process may run on that a run may be pinned to, since a lease or a container
/// can leave CPU 0 out. Where it leaves a hybrid host's performance cores out, this thread moves to
/// the first of them.
pub fn a_cpu() -> usize {
    let allowed = rustix::thread::sched_getaffinity(None).expect("the affinity mask");
    let performance = fs::read_to_string("/sys/devices/cpu_core/cpus")
        .ok()
        .map(|cpus| topology::cpu_list(&cpus).expect("the performance cores"));
    let counted = |cpu: &usize| performance.as_ref().is_none_or(|cpus| cpus.contains(cpu));
    let found = (0..rustix::thread::CpuSet::MAX_CPU)
        .filter(|cpu| allowed.is_set(*cpu))
        .find(counted);
    found.unwrap_or_else(|| {
        let cpu = performance.expect("a CPU this process may run on")[0];
        host::pin(&[cpu]).expect("a performance core this thread may run on");
        cpu
    })
}

/// Runs git in `repo` with a test identity, old times and no hooks or signing, and returns stdout.
pub fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .envs([
            ("GIT_AUTHOR_NAME", "test"),
            ("GIT_AUTHOR_EMAIL", "test@localhost"),
            ("GIT_COMMITTER_NAME", "test"),
            ("GIT_COMMITTER_EMAIL", "test@localhost"),
            ("GIT_AUTHOR_DATE", OLD),
            ("GIT_COMMITTER_DATE", OLD),
        ])
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A new repo at `dir`.
pub fn init_repo(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).expect("make the repo dir");
    git(dir, &["init", "-q", "-b", "main"]);
    dir.to_path_buf()
}

/// Writes each `(path, text)` under `root`.
pub fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("make the parent");
        fs::write(&path, text).expect("write the file");
    }
}

/// Writes `files`, commits everything, and returns the commit id.
pub fn commit(repo: &Path, files: &[(&str, &str)]) -> String {
    write(repo, files);
    git(repo, &["add", "-A"]);
    git(
        repo,
        &["commit", "-q", "--allow-empty", "-m", "fix: a revision"],
    );
    git(repo, &["rev-parse", "HEAD"])
}

/// Writes the revision's marker into `BENCH_OUT`, so each side's output differs.
pub const MARKER_BUILD: &str = r#"cat marker > "$BENCH_OUT/rows""#;

/// A `bench:` block with fixtures and one command source, `rows`, built by `build` under `sh`.
pub fn command_block(build: &str) -> String {
    format!(
        "bench:\n  version: 1\n  fixtures: fixtures\n  sources:\n    - kind: command\n      \
         name: rows\n      build: [sh, -c, '{}']\n      run: [cat, rows]\n",
        build.replace('\'', "''")
    )
}

/// Commits a revision whose marker and fixture are `marker`, with `config` as its
/// `.hyperi-ci.yaml` when given.
pub fn side_commit(repo: &Path, marker: &str, config: Option<&str>) -> String {
    let fixture = format!("fixture {marker}");
    let mut files = vec![("marker", marker), ("fixtures/input.txt", fixture.as_str())];
    if let Some(config) = config {
        files.push((".hyperi-ci.yaml", config));
    }
    commit(repo, &files)
}

/// Writes an executable shell script.
pub fn script(path: &Path, body: &str) -> PathBuf {
    fs::create_dir_all(path.parent().expect("a parent")).expect("make the parent");
    fs::write(path, format!("#!/bin/sh\n{body}")).expect("write the script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make it executable");
    path.to_path_buf()
}

/// A stand-in `cargo` in `dir/bin`, steered by files in `dir`: `metadata.json` is what
/// `cargo metadata` prints, `install-fails` fails `cargo install`, each call's arguments are
/// appended to `calls`, and `install-pwd` holds where the last install ran. `bench` writes an
/// "executable" holding the `GUNGRAUN_RUNNER` it saw, as gungraun's `option_env!` would bake it in,
/// and appends to `bench-debug` its target and every profile `debug` setting it was given. `build`
/// makes an example from the `example.sh` template, the tree's `slopes` and the build number when
/// `drift` exists, and appends to `build-dirs` where it ran and whether a `target` was there. `clean`
/// and `pgo` only record their call. With `hangs` there, every call runs until it's killed.
pub fn fake_cargo(dir: &Path) -> PathBuf {
    let control = dir.display();
    script(
        &dir.join("bin").join("cargo"),
        &format!(
            r#"echo "$*" >> "{control}/calls"
if [ -f "{control}/hangs" ]; then sleep 97; exit 1; fi
case "$1" in
  metadata)
    [ -f "{control}/metadata.json" ] || exit 1
    cat "{control}/metadata.json" ;;
  install)
    echo "$PWD" > "{control}/install-pwd"
    while [ $# -gt 0 ]; do
      case "$1" in --version) version=$2 ;; --root) root=$2 ;; esac
      shift
    done
    if [ -f "{control}/install-fails" ]; then echo boom >&2; exit 101; fi
    mkdir -p "$root/bin"
    printf '#!/bin/sh\necho "gungraun-runner %s"\n' "$version" > "$root/bin/gungraun-runner"
    chmod +x "$root/bin/gungraun-runner" ;;
  bench)
    while [ $# -gt 0 ]; do
      case "$1" in --bench) target=$2 ;; esac
      shift
    done
    echo "$target" $(env | grep '^CARGO_PROFILE_[A-Z0-9_]*_DEBUG=' | sort) >> "{control}/bench-debug"
    printf '%s' "${{GUNGRAUN_RUNNER-unset}}" > "$PWD/bench-exe"
    printf '{{"executable":"%s","target":{{"name":"%s"}}}}\n' "$PWD/bench-exe" "$target" ;;
  build)
    while [ $# -gt 0 ]; do
      case "$1" in --example) example=$2 ;; esac
      shift
    done
    builds=$(( $(cat "{control}/builds" 2>/dev/null || echo 0) + 1 ))
    echo "$builds" > "{control}/builds"
    drift=0
    if [ -f "{control}/drift" ]; then drift=$builds; fi
    if [ -d target ]; then found=kept; else found=fresh; fi
    echo "$PWD $found" >> "{control}/build-dirs"
    exe="$PWD/target/release/examples/$example"
    mkdir -p "$(dirname "$exe")"
    sed -e "s|@TREE@|$PWD|" -e "s|@SLOPES@|$(cat "$PWD/slopes")|" -e "s|@DRIFT@|$drift|" \
      "{control}/example.sh" > "$exe"
    chmod +x "$exe"
    printf '{{"executable":"%s","target":{{"name":"%s"}}}}\n' "$exe" "$example" ;;
  clean) ;;
  pgo) ;;
  tree) ;;
  *) exit 1 ;;
esac
"#
        ),
    )
}

/// `cargo metadata` output with `resolved` gungraun versions in the resolve graph, and
/// `unresolved` ones listed but outside it, as an optional dependency is with its feature off.
pub fn metadata(resolved: &[&str], unresolved: &[&str]) -> String {
    let mut packages =
        vec![serde_json::json!({"id": "serde-1", "name": "serde", "version": "1.0.0"})];
    let mut nodes = vec![serde_json::json!({"id": "serde-1"})];
    for version in resolved.iter().chain(unresolved) {
        packages.push(serde_json::json!({
            "id": format!("g-{version}"), "name": "gungraun", "version": version,
        }));
    }
    for version in resolved {
        nodes.push(serde_json::json!({ "id": format!("g-{version}") }));
    }
    serde_json::json!({ "packages": packages, "resolve": { "nodes": nodes } }).to_string()
}

/// The real programs, with `cargo` replaced when given and `$CARGO_HOME` at `cargo_home`.
pub fn tools(cargo: Option<PathBuf>, cargo_home: &Path) -> Tools {
    let mut tools = Tools::from_env(&Interrupt::default());
    if let Some(cargo) = cargo {
        tools.cargo = cargo;
    }
    tools.cargo_home = cargo_home.to_path_buf();
    tools
}

/// The `Cargo.lock` text naming each `(name, version)` from the registry.
pub fn lock(packages: &[(&str, &str)]) -> String {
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

/// Marks the processes one test starts, so it can find them, and any left running, in `/proc`.
pub const MARK: &str = "CARGO_BENCH_HARNESS_TEST_MARK";

/// The processes whose environment carries `MARK=mark`.
pub fn marked(mark: &str) -> Vec<u32> {
    let wanted = format!("{MARK}={mark}");
    fs::read_dir("/proc")
        .expect("read /proc")
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
                environ
                    .split(|&byte| byte == 0)
                    .any(|var| var == wanted.as_bytes())
            })
        })
        .collect()
}

/// Polls `done` every 50 ms for up to `seconds`.
pub fn until(seconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Takes the host lock at `path`, trying for `wait`.
pub fn take(path: &Path, wait: Duration) -> Result<FileLock, LockError> {
    FileLock::acquire(path, wait, |nap| {
        std::thread::sleep(nap);
        Ok(())
    })
}

/// The JSON a command wrote to stdout.
pub fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|why| {
        panic!(
            "{why}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// Sends `child` SIGTERM, which it reports as `interrupted` with exit code 128 + 15.
pub fn interrupt(child: Child) {
    let pid = i32::try_from(child.id())
        .ok()
        .and_then(Pid::from_raw)
        .expect("the child's process id");
    kill_process(pid, Signal::TERM).expect("signal the child");
    let ended = child.wait_with_output().expect("wait for the child");
    assert_eq!(
        ended.status.code(),
        Some(143),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    assert_eq!(json_of(&ended)["error_type"], "interrupted");
}

/// Every `.bench-src*` directory left in `repo`.
pub fn leftovers(repo: &Path) -> Vec<String> {
    fs::read_dir(repo)
        .expect("read the repo")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".bench-src"))
        .collect()
}
