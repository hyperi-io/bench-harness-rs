// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/host.rs
// Purpose:   The host lock, the saved load reading, and host check through the built binary
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The host lock between clients, the saved load reading, and `host check` through the binary:
//! a second client waiting out its wait, and an interrupted check killing its warm-up.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use cargo_bench_harness::group::Interrupt;
use cargo_bench_harness::host::{
    CpuChoice, HostError, LOAD_FILE, Plan, Session, saved_load, wait_load,
};
use cargo_bench_harness::lock::{HostLock, LOCK_ENV, LockError};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;

use crate::common::{Scratch, write};

/// Marks the processes one test starts, so it can find its warm-up's loops in `/proc`.
const MARK: &str = "CARGO_BENCH_HARNESS_TEST_MARK";

fn built(out: &Path) {
    write(
        out,
        &[
            ("before/manifest.json", "{}"),
            ("after/manifest.json", "{}"),
        ],
    );
}

#[test]
fn wait_load_saves_the_reading_taken_before_the_warm_up() {
    let scratch = Scratch::new("wait-load");
    let out = scratch.join("bundle");
    built(&out);
    let mut warmed = Vec::new();
    let load = wait_load(
        &out,
        &[0, 2],
        || Ok(0.02),
        |cpus| {
            warmed.push(cpus.to_vec());
            Ok(())
        },
    );
    assert_eq!(load, Ok(0.02));
    assert_eq!(warmed, [vec![0, 2]]);
    let saved: Value = serde_json::from_slice(&fs::read(out.join(LOAD_FILE)).unwrap()).unwrap();
    assert_eq!(saved, serde_json::json!({"load_1m": 0.02, "cpus": [0, 2]}));
    assert_eq!(saved_load(&out), Ok(0.02));
}

/// The old reading goes first, so a failed step leaves none for a run to use.
#[test]
fn wait_load_saves_nothing_when_a_step_fails() {
    /// Name, CPUs, whether both sides are built, the load wait's and warm-up's outcomes, and the
    /// reason given.
    type Case<'a> = (
        &'a str,
        &'a [usize],
        bool,
        Result<f64, HostError>,
        Result<(), HostError>,
        &'a str,
    );
    let failed = |why: &str| HostError::Failed(why.to_owned());
    let cases: [Case<'_>; 6] = [
        (
            "no-cpu",
            &[],
            true,
            Ok(0.0),
            Ok(()),
            "distinct, and at least one",
        ),
        ("duplicate-cpu", &[0, 0], true, Ok(0.0), Ok(()), "distinct"),
        (
            "unbuilt",
            &[0],
            false,
            Ok(0.0),
            Ok(()),
            "has no built before or after",
        ),
        (
            "never-quiet",
            &[0],
            true,
            Err(failed("still at or over")),
            Ok(()),
            "still at or over",
        ),
        (
            "warm-fails",
            &[0, 2],
            true,
            Ok(0.0),
            Err(failed("warm-up of CPUs [0, 2] exited 1")),
            "exited 1",
        ),
        (
            "interrupted",
            &[0],
            true,
            Err(HostError::Interrupted(2)),
            Ok(()),
            "signal 2",
        ),
    ];
    for (name, cpus, is_built, quiet, warm, why) in cases {
        let scratch = Scratch::new(&format!("wait-load-{name}"));
        let out = scratch.join("bundle");
        if is_built {
            built(&out);
        }
        write(&out, &[(LOAD_FILE, "{\"load_1m\": 0.01}")]);
        let got = wait_load(&out, cpus, || quiet, |_| warm);
        let message = got.expect_err(name).to_string();
        assert!(message.contains(why), "{name}: {message}");
        assert!(!out.join(LOAD_FILE).exists(), "{name}");
        let missing = saved_load(&out).expect_err("no reading").to_string();
        assert!(
            missing.ends_with("wait for a quiet host before measuring it"),
            "{missing}"
        );
    }
}

/// Two clients of one lock file: the second waits out its wait and is told who holds it, gets the
/// lock once the first lets go, and a lock file anyone could swap is refused.
#[test]
fn two_clients_meet_on_one_lock() {
    let scratch = Scratch::new("lock-clients");
    let path = scratch.join("bench-harness.lock");
    let first = HostLock::acquire(&path, Duration::ZERO).unwrap();
    let started = Instant::now();
    let second = HostLock::acquire(&path, Duration::from_millis(500));
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(matches!(second, Err(LockError::Held { .. })), "{second:?}");
    let record = first.release();
    assert_eq!(record["path"], path.display().to_string());
    assert!(
        record["acquired_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')),
        "{record}"
    );
    HostLock::acquire(&path, Duration::ZERO).unwrap();
    let open = scratch.join("open");
    fs::create_dir_all(&open).unwrap();
    for (mode, refused) in [(0o777, true), (0o1777, false), (0o755, false)] {
        fs::set_permissions(&open, fs::Permissions::from_mode(mode)).unwrap();
        let got = HostLock::acquire(&open.join("lock"), Duration::ZERO);
        assert_eq!(
            matches!(&got, Err(LockError::Failed(why)) if why.contains("not sticky")),
            refused,
            "{mode:o}: {got:?}"
        );
    }
}

/// A lock taken a step at a time leaves a gap between steps that another client takes, so a
/// sample sequence holds a session instead: the lock across every step, and one host check for
/// all of them.
#[test]
fn a_session_holds_the_lock_across_its_steps_and_checks_the_host_once() {
    let scratch = Scratch::new("session");
    let path = scratch.join("bench-harness.lock");
    for step in 0..2 {
        drop(HostLock::acquire(&path, Duration::ZERO).unwrap());
        let between = HostLock::acquire(&path, Duration::ZERO);
        assert!(between.is_ok(), "step {step}: {between:?}");
    }
    let plan = Plan {
        cpus: CpuChoice::List(vec![0]),
        load_ceiling: 1000.0,
        wait: Duration::from_secs(1),
        warm: Duration::ZERO,
    };
    let session = Session::open(&path, Duration::ZERO, &plan, &Interrupt::default()).unwrap();
    let checked = session.check().clone();
    for step in 0..3 {
        let other = HostLock::acquire(&path, Duration::ZERO);
        assert!(
            matches!(other, Err(LockError::Held { .. })),
            "step {step}: {other:?}"
        );
        assert_eq!(session.check(), &checked, "step {step}");
    }
    assert_eq!(checked.cpus, [0]);
    assert_ne!(checked.pmus, Vec::<String>::new());
    assert_ne!(checked.host["hostname"], "");
    let record = session.close();
    assert_eq!(record["host_check"]["cpus"], serde_json::json!([0]));
    assert!(record["lock"]["released_at"].is_string(), "{record}");
    HostLock::acquire(&path, Duration::ZERO).unwrap();
}

/// The processes whose environment carries `MARK=mark`.
fn marked(mark: &str) -> Vec<u32> {
    let wanted = format!("{MARK}={mark}");
    fs::read_dir("/proc")
        .unwrap()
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

/// Polls `done` every 50 ms for up to 10 s.
fn within(done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn host_check(lock: &Path, mark: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"));
    command
        .args([
            "-o",
            "json",
            "host",
            "check",
            "--cpus",
            "0",
            "--load-ceiling",
            "1000",
        ])
        .args(args)
        .env(LOCK_ENV, lock)
        .env(MARK, mark)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|why| panic!("{why}: {}", String::from_utf8_lossy(&out.stderr)))
}

/// A second run on a held host exits 5 once its wait is out, and runs once the first has ended.
#[test]
fn a_second_run_on_a_held_host_exits_5() {
    let scratch = Scratch::new("held-host");
    let lock = scratch.join("bench-harness.lock");
    let mark = format!("held-{}", std::process::id());
    let first: Child = host_check(&lock, &mark, &["--warm", "3s"]).spawn().unwrap();
    // The warm-up starts under the lock, so its processes mean the first run holds it.
    assert!(
        within(|| marked(&mark).len() > 1),
        "the first run never warmed"
    );
    let second = host_check(&lock, "second", &["--warm", "0", "--lock-wait", "1s"])
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(5));
    let failure = json(&second);
    assert_eq!(
        (&failure["error_type"], &failure["retryable"]),
        (&Value::from("conflict"), &Value::from(true))
    );
    let first = first.wait_with_output().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let record = json(&first);
    assert_eq!(record["host_check"]["cpus"], serde_json::json!([0]));
    assert_eq!(record["host_check"]["warm_seconds"], 3);
    assert_eq!(record["lock"]["path"], lock.display().to_string());
    let third = host_check(&lock, "third", &["--warm", "0", "--lock-wait", "0"])
        .output()
        .unwrap();
    assert!(
        third.status.success(),
        "{}",
        String::from_utf8_lossy(&third.stderr)
    );
}

/// SIGTERM during the warm-up kills the warm-up's whole process group, frees the lock and exits
/// 128 + 15.
#[test]
fn an_interrupted_check_kills_its_warm_up_and_frees_the_lock() {
    let scratch = Scratch::new("interrupted");
    let lock = scratch.join("bench-harness.lock");
    let mark = format!("interrupted-{}", std::process::id());
    let child = host_check(&lock, &mark, &["--warm", "30s"])
        .spawn()
        .unwrap();
    assert!(
        within(|| marked(&mark).len() > 1),
        "the warm-up never started"
    );
    let pid = i32::try_from(child.id())
        .ok()
        .and_then(Pid::from_raw)
        .unwrap();
    kill_process(pid, Signal::TERM).unwrap();
    let ended = child.wait_with_output().unwrap();
    assert_eq!(
        ended.status.code(),
        Some(143),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    assert_eq!(json(&ended)["error_type"], "interrupted");
    assert!(
        within(|| marked(&mark).is_empty()),
        "left running: {:?}",
        marked(&mark)
    );
    HostLock::acquire(&lock, Duration::ZERO).unwrap();
}
