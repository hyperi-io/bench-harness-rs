// Project:   bench-harness
// File:      crates/cargo-bench-harness/tests/integration/remote.rs
// Purpose:   remote through the built binary, against an sshd of the test's own on this host
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `remote` through the built binary, against an sshd the test runs as itself on a loopback port,
//! every host in the hosts file an ssh alias of it: a build on one host measured on another, and
//! the host lock met by a direct client, a remote one and two aliases.

use std::fmt::Write as _;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use cargo_bench_harness::lock::{HostLock, LOCK_ENV};
use cargo_bench_harness::remote::ssh::SSH_ENV;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

use crate::common::{MARK, Scratch, a_cpu, command_block, commit, init_repo, marked, script};

/// An sshd of the test's own, which only this user can log in to with the test's key.
struct Sshd {
    child: Child,
    /// The ssh command line that reaches it under each alias.
    ssh: String,
}

impl Drop for Sshd {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn keygen(path: &Path) {
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", ""])
        .arg("-f")
        .arg(path)
        .status()
        .expect("run ssh-keygen");
    assert!(made.success(), "ssh-keygen {}", path.display());
}

/// Starts an sshd on a free loopback port whose sessions get `env`, and an ssh config naming it
/// `one`, `two`, `build` and `quiet`. Its sessions find no git repo above `dir`'s parent.
fn sshd(dir: &Path, env: &[(&str, String)]) -> Sshd {
    fs::create_dir_all(dir).unwrap();
    let ceiling = dir.parent().unwrap().display().to_string();
    let env = [env, &[("GIT_CEILING_DIRECTORIES", ceiling)][..]].concat();
    keygen(&dir.join("host_key"));
    keygen(&dir.join("user_key"));
    fs::copy(dir.join("user_key.pub"), dir.join("authorized_keys")).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let set: Vec<String> = env
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let d = dir.display();
    fs::write(
        dir.join("sshd_config"),
        format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host_key\n\
             AuthorizedKeysFile {d}/authorized_keys\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPubkeyAuthentication yes\nUsePAM no\n\
             StrictModes no\nPidFile none\nSetEnv {}\n",
            set.join(" ")
        ),
    )
    .unwrap();
    let user = Command::new("id").arg("-un").output().unwrap();
    let user = String::from_utf8_lossy(&user.stdout).trim().to_owned();
    fs::write(
        dir.join("ssh_config"),
        format!(
            "Host one two build quiet\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  \
             IdentityFile {d}/user_key\n  IdentitiesOnly yes\n  StrictHostKeyChecking no\n  \
             UserKnownHostsFile /dev/null\n  LogLevel ERROR\n"
        ),
    )
    .unwrap();
    let log = fs::File::create(dir.join("sshd.log")).unwrap();
    let mut child = Command::new("/usr/sbin/sshd")
        .args(["-D", "-e", "-f"])
        .arg(dir.join("sshd_config"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .expect("start /usr/sbin/sshd");
    let up = until(10, || {
        assert!(
            child.try_wait().unwrap().is_none(),
            "sshd exited: {}",
            fs::read_to_string(dir.join("sshd.log")).unwrap_or_default()
        );
        TcpStream::connect(("127.0.0.1", port)).is_ok()
    });
    assert!(up, "sshd never listened on {port}");
    Sshd {
        child,
        ssh: format!("ssh -F {d}/ssh_config"),
    }
}

/// Polls `done` every 50 ms for up to `seconds`.
fn until(seconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A hosts file with `build` as a build host, and `quiet`, `one` and `two` as bench hosts, each
/// staging under a workdir of its own in `dir`.
fn hosts(dir: &Path) -> PathBuf {
    let mut text = String::new();
    for (name, role) in [
        ("build", "build"),
        ("quiet", "bench"),
        ("one", "bench"),
        ("two", "bench"),
    ] {
        writeln!(
            text,
            "[host.{name}]\nssh = \"{name}\"\nrole = \"{role}\"\nworkdir = \"{}\"",
            dir.join(format!("work-{name}")).display()
        )
        .unwrap();
    }
    let file = dir.join("hosts.toml");
    fs::write(&file, text).unwrap();
    file
}

fn remote(cwd: &Path, ssh: &Sshd, hosts: &Path, host: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"));
    command
        .current_dir(cwd)
        .args(["-o", "json", "-c"])
        .arg(hosts)
        .args(["remote", "--host", host, "--"])
        .args(args)
        .env(SSH_ENV, &ssh.ssh)
        .env("GIT_CEILING_DIRECTORIES", hosts.parent().unwrap())
        .env_remove(LOCK_ENV)
        .env_remove(MARK)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|why| {
        panic!(
            "{why}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// Each job a host staged that's still there.
fn jobs_left(dir: &Path, host: &str) -> Vec<String> {
    fs::read_dir(dir.join(format!("work-{host}/jobs"))).map_or_default(|entries| {
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    })
}

/// A stand-in gungraun bench that carries its records in itself, so it runs from wherever it's
/// copied: the inventory to its `--home`, and for each arm its filter matches, the observed row to
/// `BENCH_ROWS_FILE` and the summary to stdout. Each arm is an id, a key and its count an
/// operation.
fn bench(arms: &[(&str, &str, f64)]) -> String {
    let mut inventory = String::new();
    let mut calls = String::new();
    for (id, key, value) in arms {
        let row = json!({"record": "inventory", "id": id, "kind": "W", "tool": "gungraun",
            "build_class": "bench", "n": 1000, "b": 1, "unit": "record", "workload": "W1",
            "bench_key": key, "cold": false});
        writeln!(inventory, "BENCH_ROW {row}").unwrap();
        let observed = json!({"record": "observed", "id": id, "fingerprint": "fp", "n": 1000,
            "expect": 7, "state_digest": "s", "end_state_digest": "e", "resettable": true,
            "view_id": "none", "warm_count": 10,
            "cpus": [{"cpu": 0, "sibling_cpu": null, "interval_ticks": 500, "sibling_busy_ticks": null}],
            "host": {"hostname": "h", "cpu_model": "m", "kernel": "k"}});
        let (path, name) = key.rsplit_once("::").unwrap();
        let summary = json!({"module_path": path, "id": name, "profiles": [{"tool": "Perf", "data":
            {"parts": [{"metrics": {"instructions:u": {"values": {"new": {"value": value * 1000.0}}}}}]}}]});
        writeln!(calls, "arm '{key}' 'BENCH_ROW {observed}' '{summary}'").unwrap();
    }
    format!(
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --home) home=$2 ;; esac; shift; done\n\
         cat > \"$home/instr-inventory.jsonl\" <<'INVENTORY'\n{inventory}INVENTORY\n\
         arm() {{\n  if [ -n \"$GUNGRAUN_FILTER\" ]; then\n    \
         eval \"case \\\"\\$1\\\" in $GUNGRAUN_FILTER) ;; *) return ;; esac\"\n  fi\n  \
         printf '%s\\n' \"$2\" >> \"$BENCH_ROWS_FILE\"\n  printf '%s\\n' \"$3\"\n}}\n{calls}"
    )
}

/// `ab build` runs on a build host from the repo pushed there, and its bundle comes back here with
/// every file checked. A bench host refuses the build, then measures the bundle's benches pushed to
/// it, and its run comes back, the job's paths printed as the local ones. Both hosts' jobs are gone
/// after.
#[test]
fn a_build_host_builds_and_a_bench_host_measures_what_comes_back() {
    let scratch = Scratch::new("remote-build-measure");
    let ssh = sshd(
        &scratch.join("sshd"),
        &[
            ("PATH", "/usr/local/bin:/usr/bin:/bin".to_owned()),
            (LOCK_ENV, scratch.join("lock").display().to_string()),
        ],
    );
    let hosts = hosts(&scratch.join("."));
    let repo = init_repo(&scratch.join("repo"));
    let recipe = r#"cp bench "$BENCH_OUT/bench" && chmod +x "$BENCH_OUT/bench""#;
    let arms = |slower: f64| {
        bench(&[
            ("W1/same", "instr::w1::same", 1.0),
            ("W1/slower", "instr::w1::slower", slower),
        ])
    };
    commit(
        &repo,
        &[
            (".hyperi-ci.yaml", &command_block(recipe)),
            ("fixtures/input.txt", "fixture"),
            ("bench", &arms(1.0)),
        ],
    );
    commit(&repo, &[("bench", &arms(1.1))]);
    let build_args = [
        "ab",
        "build",
        "--before",
        "HEAD~1",
        "--after",
        "HEAD",
        "--out",
        "../bundle",
    ];
    let planned = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"))
        .current_dir(&repo)
        .args(["-o", "json", "-c"])
        .arg(&hosts)
        .args(["remote", "--host", "build", "-n", "--"])
        .args(build_args)
        .output()
        .unwrap();
    let plan = json_of(&planned);
    let bundle = scratch.join("bundle");
    assert_eq!(
        (&plan["repo"], &plan["push"], &plan["pull"][0]["to"]),
        (&json!(repo), &json!([]), &json!(bundle))
    );
    let before = plan["command"][3].as_str().unwrap();
    assert!(
        before.len() == 40 && before.bytes().all(|b| b.is_ascii_hexdigit()),
        "{plan}"
    );
    assert!(
        !scratch.join("work-build").exists(),
        "a dry run reached the host"
    );
    let refused = remote(&repo, &ssh, &hosts, "quiet", &build_args)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        json_of(&refused)["message"],
        "quiet is a bench host, and `ab build` builds"
    );
    let built = remote(&repo, &ssh, &hosts, "build", &build_args)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let shown = String::from_utf8_lossy(&built.stdout);
    assert!(!shown.contains("/jobs/"), "{shown}");
    assert!(shown.contains(&bundle.display().to_string()), "{shown}");
    for side in ["before", "after"] {
        assert!(bundle.join(side).join("MD5SUMS").is_file(), "{side}");
        assert!(bundle.join(side).join("cmd/rows/bench").is_file(), "{side}");
    }
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let measured = remote(
        &scratch.join("."),
        &ssh,
        &hosts,
        "quiet",
        &[
            "ab",
            "--exe",
            "bundle/before/cmd/rows/bench",
            "--against",
            "bundle/after/cmd/rows/bench",
            "--runner",
            runner.to_str().unwrap(),
            "--blocks",
            "1",
            "--no-host-check",
            "--out",
            "measured",
        ],
    )
    .output()
    .unwrap();
    assert!(
        measured.status.success(),
        "{}",
        String::from_utf8_lossy(&measured.stderr)
    );
    let report = json_of(&measured);
    let ids: Vec<&str> = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, ["W1/same", "W1/slower"]);
    let run_dir = PathBuf::from(report["run_dir"].as_str().unwrap());
    assert!(
        run_dir.starts_with(scratch.join("measured")),
        "{}",
        run_dir.display()
    );
    assert!(run_dir.join("verdicts.jsonl").is_file());
    for host in ["build", "quiet"] {
        assert_eq!(
            jobs_left(&scratch.join("."), host),
            Vec::<String>::new(),
            "{host}"
        );
    }
}

/// A file that changes on its way to the host or back fails its MD5SUMS there or here, exit 1, and
/// the job is gone after. An rsync in front of the real one appends to each copied file named
/// `CORRUPT`.
#[test]
fn a_transfer_that_fails_its_md5sums_fails_the_run() {
    let scratch = Scratch::new("remote-md5sums");
    let ssh = sshd(
        &scratch.join("sshd"),
        &[
            ("PATH", "/usr/local/bin:/usr/bin:/bin".to_owned()),
            (LOCK_ENV, scratch.join("lock").display().to_string()),
        ],
    );
    let hosts = hosts(&scratch.join("."));
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("rsync"))
        .find(|path| path.is_file())
        .expect("rsync on PATH");
    let wrapper = script(
        &scratch.join("bin/rsync"),
        &format!(
            "{} \"$@\" || exit $?\nfor last; do :; done\ndest=${{last#*:}}\n\
             find \"$dest\" -type f -name \"$CORRUPT\" -exec sh -c 'printf x >> \"$1\"' _ {{}} \\;\n",
            real.display()
        ),
    );
    let path = format!(
        "{}:{}",
        wrapper.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let before = script(
        &scratch.join("pair/before"),
        &bench(&[("W1/a", "instr::w1::a", 1.0)]),
    );
    let after = script(
        &scratch.join("pair/after"),
        &bench(&[("W1/a", "instr::w1::a", 1.0)]),
    );
    let runner = script(&scratch.join("runner/gungraun-runner"), "exit 0\n");
    let pair = [
        "ab",
        "--exe",
        before.to_str().unwrap(),
        "--against",
        after.to_str().unwrap(),
        "--runner",
        runner.to_str().unwrap(),
        "--blocks",
        "1",
        "--no-host-check",
        "--out",
        "measured",
    ];
    for (corrupt, says) in [
        ("after", "fails its MD5SUMS or checkout"),
        ("verdicts.jsonl", "/verdicts.jsonl"),
    ] {
        let failed = remote(&scratch.join("."), &ssh, &hosts, "quiet", &pair)
            .env("PATH", &path)
            .env("CORRUPT", corrupt)
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(1), "{corrupt}");
        let failure = json_of(&failed);
        let message = failure["message"].as_str().unwrap();
        assert!(message.contains(says), "{corrupt}: {message}");
        assert_eq!(jobs_left(&scratch.join("."), "quiet"), Vec::<String>::new());
    }
}

/// One host lock, whoever comes: a direct client holding it turns a remote one away with exit 5,
/// a remote client holding it turns away another alias of the host and a direct client, and a
/// signal to the remote client stops its run on the host and frees the lock.
#[test]
fn a_direct_client_a_remote_one_and_two_aliases_meet_on_one_lock() {
    let scratch = Scratch::new("remote-lock");
    let lock = scratch.join("bench-harness.lock");
    let mark = format!("remote-lock-{}", std::process::id());
    let ssh = sshd(
        &scratch.join("sshd"),
        &[
            ("PATH", "/usr/local/bin:/usr/bin:/bin".to_owned()),
            (LOCK_ENV, lock.display().to_string()),
            (MARK, mark.clone()),
        ],
    );
    let hosts = hosts(&scratch.join("."));
    let cpu = a_cpu().to_string();
    let check = |warm: &str, wait: &str| {
        [
            "host",
            "check",
            "--cpus",
            &cpu,
            "--load-ceiling",
            "1000",
            "--warm",
            warm,
            "--lock-wait",
            wait,
        ]
        .map(str::to_owned)
    };
    let held = || HostLock::acquire(&lock, Duration::ZERO).is_err();
    let direct = |warm: &str, wait: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-bench-harness"));
        command
            .args(["-o", "json"])
            .args(check(warm, wait))
            .env(LOCK_ENV, &lock)
            .env_remove(MARK)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let on = |host: &str, warm: &str, wait: &str| {
        let args = check(warm, wait);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        remote(&scratch.join("."), &ssh, &hosts, host, &args)
    };
    let stopped = |holder: Child| {
        let pid = i32::try_from(holder.id())
            .ok()
            .and_then(Pid::from_raw)
            .unwrap();
        kill_process(pid, Signal::TERM).unwrap();
        let ended = holder.wait_with_output().unwrap();
        assert_eq!(
            ended.status.code(),
            Some(143),
            "{}",
            String::from_utf8_lossy(&ended.stderr)
        );
        assert_eq!(json_of(&ended)["error_type"], "interrupted");
    };
    let holder = direct("30s", "0").spawn().unwrap();
    assert!(until(10, held), "the direct client never took the lock");
    let turned = on("one", "0", "0").output().unwrap();
    assert_eq!(
        turned.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&turned.stderr)
    );
    assert_eq!(json_of(&turned)["error_type"], "conflict");
    stopped(holder);
    let holder = on("one", "30s", "1m").spawn().unwrap();
    assert!(until(30, held), "the remote client never took the lock");
    for turned in [
        on("two", "0", "0").output().unwrap(),
        direct("0", "0").output().unwrap(),
    ] {
        assert_eq!(
            turned.status.code(),
            Some(5),
            "{}",
            String::from_utf8_lossy(&turned.stderr)
        );
    }
    stopped(holder);
    assert!(
        until(10, || marked(&mark).is_empty()),
        "left running: {:?}",
        marked(&mark)
    );
    assert!(!held(), "the lock is still held");
    for host in ["one", "two"] {
        assert_eq!(
            jobs_left(&scratch.join("."), host),
            Vec::<String>::new(),
            "{host}"
        );
    }
}
