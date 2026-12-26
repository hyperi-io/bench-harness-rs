// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/host.rs
// Purpose:   The host lock between runs, and host check through the built binary
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The host lock between runs, and `host check` through the binary: a second run waiting out its
//! wait, and a signal ending each of a check's waits.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cargo_bench_harness::error::Error;
use cargo_bench_harness::group::Interrupt;
use cargo_bench_harness::lock::FileLock;
use serde_json::{Value, json};

use crate::common::{
    MARK, Scratch, a_cpu, binary, interrupt, json_of, marked, succeeded, take, until,
};

/// Two runs on one lock file: the second is told who holds it, waits out its wait, gets the lock
/// once the first lets go, and a lock file anyone could swap is refused.
#[test]
fn two_runs_meet_on_one_lock() {
    let scratch = Scratch::new("lock-clients");
    let path = scratch.join("bench-harness.lock");
    let first = take(&path, Duration::ZERO).unwrap();
    // A wait that is out before the first look still says who holds the lock.
    for wait in [Duration::from_nanos(1), Duration::from_millis(500)] {
        let said = std::cell::RefCell::new(Vec::new());
        let started = Instant::now();
        let second = FileLock::acquire(&path, wait, &Interrupt::default(), &|line| {
            said.borrow_mut().push(line.to_owned());
        });
        assert!(started.elapsed() >= wait);
        assert!(matches!(second, Err(Error::Conflict(_))), "{second:?}");
        let said = said.into_inner();
        assert_eq!(said.len(), 1, "{wait:?}: {said:?}");
        assert!(said[0].starts_with("another run holds "), "{said:?}");
    }
    let record = first.release();
    assert_eq!(record["path"], path.display().to_string());
    let at = record["acquired_at"].as_str().expect("when it was taken");
    assert!(at.ends_with('Z'), "{record}");
    take(&path, Duration::ZERO).unwrap();
    let open = scratch.join("open");
    fs::create_dir_all(&open).unwrap();
    for (mode, refused) in [(0o777, true), (0o1777, false), (0o755, false)] {
        fs::set_permissions(&open, fs::Permissions::from_mode(mode)).unwrap();
        let got = take(&open.join("lock"), Duration::ZERO);
        assert_eq!(
            matches!(&got, Err(Error::Failed(why)) if why.contains("not sticky")),
            refused,
            "{mode:o}: {got:?}"
        );
    }
}

fn host_check(lock: &Path, args: &[&str]) -> Command {
    let cpu = a_cpu().to_string();
    let mut command = binary(Path::new("/"), lock, &["host", "check", "--cpus", &cpu]);
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A second run on a held host exits 5 once its wait is out, and runs once the first is gone.
#[test]
fn a_second_run_on_a_held_host_exits_5() {
    let scratch = Scratch::new("held-host");
    let lock = scratch.join("bench-harness.lock");
    let any_load = ["--load-ceiling", "1000", "--warm"];
    let check = |more: &[&str]| host_check(&lock, &[&any_load, more].concat());
    // The warm-up outlasts the test, so the lock is held until the signal.
    let mut first = check(&["1h"]).spawn().unwrap();
    // The warm-up starts under the lock, so its line means the first run holds it.
    let mut stderr = BufReader::new(first.stderr.take().unwrap());
    let mut said = String::new();
    stderr.read_line(&mut said).unwrap();
    let second = check(&["0", "--lock-wait", "1s"]).output().unwrap();
    // Signalled before any assertion, so a failed one leaves nothing warming.
    first.stderr = Some(stderr.into_inner());
    interrupt(first);
    assert!(said.contains("warming CPUs"), "{said}");
    assert_eq!(second.status.code(), Some(5));
    let failure = json_of(&second);
    assert_eq!(
        (&failure["error_type"], &failure["retryable"]),
        (&Value::from("conflict"), &Value::from(true))
    );
    let record = succeeded(&check(&["3s", "--lock-wait", "0"]).output().unwrap());
    let check_made = &record["host_check"];
    assert_eq!(check_made["cpus"], json!([a_cpu()]));
    assert_eq!(check_made["warm_seconds"], 3);
    assert_ne!(check_made["host"]["hostname"], "");
    assert_eq!(record["lock"]["path"], lock.display().to_string());
}

/// Each wait of a check says what it waits for, and SIGTERM ends it there with 128 + 15 and the
/// lock free.
#[test]
fn a_check_tells_of_each_wait_and_a_signal_ends_it() {
    let scratch = Scratch::new("interrupted");
    let lock = scratch.join("bench-harness.lock");
    let mark = format!("interrupted-{}", std::process::id());
    // No load is under a ceiling of 0, so the second case waits for as long as it's let.
    let cases: [(bool, &[&str], &str); 3] = [
        (true, &["--lock-wait", "1m"], "waiting up to 60s"),
        (
            false,
            &["--load-ceiling", "0"],
            "waiting up to 15 minutes for the 1-minute load",
        ),
        (
            false,
            &["--load-ceiling", "1000", "--warm", "30s"],
            "warming CPUs",
        ),
    ];
    for (held, args, says) in cases {
        let holder = held.then(|| take(&lock, Duration::ZERO).unwrap());
        let mut child = host_check(&lock, args).env(MARK, &mark).spawn().unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        assert!(line.contains(says), "{args:?}: {line}");
        interrupt(child);
        assert!(
            until(10, || marked(&mark).is_empty()),
            "{args:?} left running: {:?}",
            marked(&mark)
        );
        drop(holder);
        take(&lock, Duration::ZERO).unwrap();
    }
}
