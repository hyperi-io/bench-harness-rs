// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/remote/mod.rs
// Purpose:   remote: a subcommand staged, run and pulled back on a host from the hosts file
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! `remote`: a subcommand run on a host from the hosts file ([`config`]).
//!
//! Each job stages into `<workdir>/jobs/<job id>/` on the host. A subcommand that builds or reads
//! the repo gets it by `git push` into the host's `store.git`, checked out as the job's `src` with
//! `HEAD` at the local `HEAD` and the working tree as it is here, and each revision it names
//! resolved here to its commit. Each file or directory the command line names goes by rsync into
//! `in/<n>/`, the binary beside them, all checked against MD5SUMS there. The subcommand then runs
//! directly and takes the host lock itself, so a direct client, a remote one and two aliases of one
//! host meet on one lock. Its outputs come back by rsync, each checked against the MD5 the host
//! read, and its stdout prints with the job's paths turned into the local ones. A bench host
//! refuses a build: a build runs on a build host and its bundle moves through here.

pub mod config;
pub mod ssh;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use clap::{Arg, CommandFactory, Parser};
use serde_json::{Value, json};

use self::config::{HostConfig, Role};
use self::ssh::{Fault, Link, home_quoted, quote};
use crate::bundle::{self, Tools, sums};
use crate::cli::{self, AbCommand, Cli, Command, Done, Exit, Failure, Global, Output};
use crate::git::Git;
use crate::group::{Ended, Interrupt, joined, read_all, wait_group};
use crate::host::CpuChoice;

/// The arguments that name a local file or directory a run reads.
const INPUTS: [&str; 6] = ["exe", "against", "runner", "fixtures", "proof", "dir"];
/// The arguments that name a revision, resolved here to its commit.
const REVS: [&str; 4] = ["base", "head", "before", "after"];
/// The binary's name on the host.
const BINARY: &str = "cargo-bench-harness";
/// How long the subcommand may run on the host.
const RUN_LIMIT: Duration = Duration::from_hours(24);

/// One value on a command line: its token, the token's text before it, and its argument's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    /// The token's index.
    pub index: usize,
    /// `--exe=` or `-p` for a value inside its flag's token, else empty.
    pub prefix: String,
    /// The argument's id.
    pub id: String,
}

/// The subcommand path of `argv`, a command line without the program name, and each value on it
/// with its argument, as this command line's own parser reads them.
#[must_use]
pub fn values(argv: &[OsString]) -> (Vec<String>, Vec<Slot>) {
    let mut root = Cli::command();
    root.build();
    let mut command = &root;
    let (mut path, mut slots) = (Vec::new(), Vec::new());
    let (mut positional, mut rest, mut at) = (0, false, 0);
    let takes = |arg: &&Arg| arg.get_action().takes_values();
    while at < argv.len() {
        let token = argv[at].to_string_lossy().into_owned();
        let mut slot = |index: usize, prefix: &str, arg: &Arg| {
            slots.push(Slot {
                index,
                prefix: prefix.to_owned(),
                id: arg.get_id().to_string(),
            });
        };
        if rest || token == "-" || !token.starts_with('-') {
            if let Some(sub) = command
                .find_subcommand(&token)
                .filter(|_| !rest && positional == 0)
            {
                path.push(sub.get_name().to_owned());
                command = sub;
            } else {
                let positionals: Vec<&Arg> = command.get_positionals().collect();
                if let Some(arg) = positionals.get(positional).or_else(|| positionals.last()) {
                    slot(at, "", arg);
                }
                positional += 1;
            }
        } else if token == "--" {
            rest = true;
        } else if let Some(long) = token.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            let found = command
                .get_arguments()
                .find(|arg| arg.get_long() == Some(name));
            if let Some(arg) = found.filter(takes) {
                if long.contains('=') {
                    slot(at, &format!("--{name}="), arg);
                } else {
                    at += 1;
                    slot(at, "", arg);
                }
            }
        } else {
            // A cluster of short flags: the first that takes a value takes the rest of the token,
            // else the next token.
            for (offset, letter) in token.char_indices().skip(1) {
                let found = command
                    .get_arguments()
                    .find(|arg| arg.get_short() == Some(letter));
                let Some(arg) = found else { break };
                if takes(&arg) {
                    let end = offset + letter.len_utf8();
                    let end = end + usize::from(token[end..].starts_with('='));
                    if end < token.len() {
                        slot(at, &token[..end], arg);
                    } else {
                        at += 1;
                        slot(at, "", arg);
                    }
                    break;
                }
            }
        }
        at += 1;
    }
    (path, slots)
}

/// A file or directory pushed to the job: its slot and where it is here.
#[derive(Clone, Debug)]
struct Pushed {
    slot: Slot,
    local: PathBuf,
}

impl Pushed {
    /// Its path in the job, `in/<n>/<name>`.
    fn staged(&self, n: usize) -> String {
        let name = self
            .local
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        format!("in/{n}/{name}")
    }
}

/// A directory pulled back: where it is in the job and here, and the slot that names it, if any.
#[derive(Clone, Debug)]
struct Pulled {
    staged: String,
    local: PathBuf,
    slot: Option<Slot>,
}

/// What a remote run does, planned here before the host is reached.
#[derive(Clone, Debug)]
struct Job {
    host: HostConfig,
    argv: Vec<String>,
    path: String,
    repo: Option<PathBuf>,
    cwd: PathBuf,
    pushed: Vec<Pushed>,
    pulled: Vec<Pulled>,
    revs: Vec<(Slot, String)>,
    extra: Vec<String>,
    replace: bool,
    id: String,
}

impl Job {
    /// The subcommand's command line on the host, the job's own paths under `root`.
    fn remote_argv(&self, root: &str) -> Vec<String> {
        let mut argv = self.argv.clone();
        let mut put = |slot: &Slot, value: &str| {
            argv[slot.index] = format!("{}{value}", slot.prefix);
        };
        for (n, pushed) in self.pushed.iter().enumerate() {
            put(&pushed.slot, &format!("{root}/{}", pushed.staged(n)));
        }
        for (slot, commit) in &self.revs {
            put(slot, commit);
        }
        let mut extra = Vec::new();
        for pulled in &self.pulled {
            let staged = format!("{root}/{}", pulled.staged);
            match &pulled.slot {
                Some(slot) => put(slot, &staged),
                None if pulled.staged.starts_with("out/") => {
                    extra.extend(["--out".to_owned(), staged]);
                }
                None => {}
            }
        }
        argv.extend(extra);
        argv.extend(self.extra.iter().cloned());
        argv
    }

    /// Where the subcommand runs on the host: the local directory's place in the repo's copy, else
    /// the job itself.
    fn remote_cwd(&self, root: &str) -> String {
        if self.repo.is_some() {
            let inside = self.cwd.display().to_string();
            if inside.is_empty() {
                format!("{root}/src")
            } else {
                format!("{root}/src/{inside}")
            }
        } else {
            root.to_owned()
        }
    }

    /// Each job path the subcommand may print, with the local path it stands for, longest first.
    fn local_names(&self, root: &str) -> Vec<(String, String)> {
        let mut names: Vec<(String, String)> = self
            .pushed
            .iter()
            .enumerate()
            .map(|(n, pushed)| {
                (
                    format!("{root}/{}", pushed.staged(n)),
                    pushed.local.display().to_string(),
                )
            })
            .chain(self.pulled.iter().map(|pulled| {
                (
                    format!("{root}/{}", pulled.staged),
                    pulled.local.display().to_string(),
                )
            }))
            .chain(
                self.repo
                    .iter()
                    .map(|repo| (format!("{root}/src"), repo.display().to_string())),
            )
            .collect();
        names.sort_by_key(|(remote, _)| std::cmp::Reverse(remote.len()));
        names
    }
}

/// What `remote` ends with: a plan for `--dry-run`, else the subcommand's stdout with the job's
/// paths turned into local ones, and its exit code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The dry run's plan.
    Planned(Done),
    /// The subcommand's stdout and exit code.
    Relayed {
        /// Its stdout.
        stdout: Vec<u8>,
        /// Its exit code.
        code: u8,
    },
}

fn failure(exit: Exit, message: String, input: &Value, suggestion: &str) -> Failure {
    Failure {
        exit,
        message,
        input: input.clone(),
        suggestion: suggestion.to_owned(),
        retryable: matches!(exit, Exit::Transport | Exit::Conflict),
    }
}

fn fault_failure(fault: Fault, input: &Value) -> Failure {
    match fault {
        Fault::Transport(why) => failure(
            Exit::Transport,
            why,
            input,
            "check that `ssh -o BatchMode=yes <host> true` works",
        ),
        Fault::Failed(why) => failure(Exit::Failed, why, input, "fix what the message names"),
        Fault::Interrupted(signal) => failure(
            Exit::Interrupted(signal),
            "a signal stopped it".to_owned(),
            input,
            "run it again",
        ),
    }
}

/// Runs `remote`: the subcommand after `--` on the host named, or with `--dry-run` its plan.
///
/// # Errors
///
/// The hosts file or the host isn't there, the subcommand doesn't parse or is a build on a bench
/// host, an input or revision isn't there, the host can't be reached, a transfer fails its MD5SUMS,
/// or a signal arrives.
pub fn relay(global: &Global, args: &cli::Remote, output: Output) -> Result<Outcome, Failure> {
    let input = json!({ "command": "remote", "host": args.host });
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let file = config::path(
        global.config.as_deref(),
        xdg.as_deref(),
        std::env::home_dir().as_deref(),
    )
    .ok_or_else(|| {
        failure(
            Exit::NotFound,
            "no hosts file: HOME and XDG_CONFIG_HOME are unset".to_owned(),
            &input,
            "pass -c FILE",
        )
    })?;
    let host = config::load(&file, &args.host).map_err(|why| match why {
        config::ConfigError::NotFound(why) => failure(
            Exit::NotFound,
            why,
            &input,
            "add a [host.NAME] table with its ssh destination, or pass -c FILE",
        ),
        config::ConfigError::Invalid(why) => {
            failure(Exit::Usage, why, &input, "fix the hosts file")
        }
    })?;
    let job = plan(host, &args.args, &input)?;
    if args.dry_run {
        return Ok(Outcome::Planned(planned(&job)));
    }
    let interrupt = Interrupt::install().map_err(|why| {
        failure(
            Exit::Failed,
            format!("signal handlers: {why}"),
            &input,
            "run it again",
        )
    })?;
    let link = Link::new(std::env::var(ssh::SSH_ENV).ok().as_deref(), &job.host.ssh);
    execute(&job, &link, global, output, &interrupt, &input)
}

/// The job `argv` asks of `host`, checked here: the subcommand parses, a bench host isn't asked to
/// build, and each input and revision exists.
fn plan(host: HostConfig, argv: &[OsString], input: &Value) -> Result<Job, Failure> {
    let usage = |why: String, suggestion: &str| failure(Exit::Usage, why, input, suggestion);
    let full = std::iter::once(OsString::from(BINARY)).chain(argv.iter().cloned());
    let parsed = Cli::try_parse_from(full).map_err(|why| {
        usage(
            why.render().to_string().trim().to_owned(),
            "fix the subcommand",
        )
    })?;
    let (path, slots) = values(argv);
    let path = path.join(" ");
    if path == "remote" {
        return Err(usage(
            "remote runs a subcommand, not another remote".to_owned(),
            "name the subcommand",
        ));
    }
    let has = |id: &str| slots.iter().any(|slot| slot.id == id);
    let builds = match path.as_str() {
        "ab build" | "micro pgo" => true,
        "ab" | "callgrind" | "micro ab" => !has("exe"),
        _ => false,
    };
    if builds && host.role == Role::Bench {
        return Err(usage(
            format!("{} is a bench host, and `{path}` builds", host.name),
            "build on a build host with `ab build`, then measure the bundle or a prebuilt pair here",
        ));
    }
    let tools = Tools::from_env();
    let here = std::env::current_dir().map_err(|why| {
        failure(
            Exit::Failed,
            format!("the working directory: {why}"),
            input,
            "run it again",
        )
    })?;
    let top = Git::top_level(&tools.git, &here);
    let reads_repo = builds || matches!(path.as_str(), "ab" | "callgrind");
    let repo = top.clone().filter(|_| reads_repo);
    if builds && repo.is_none() {
        return Err(failure(
            Exit::Failed,
            format!("{} isn't inside a git repository", here.display()),
            input,
            "run it from the repo it builds",
        ));
    }
    let argv: Vec<String> = argv
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let value = |slot: &Slot| argv[slot.index][slot.prefix.len()..].to_owned();
    let not_found = |why: String| failure(Exit::NotFound, why, input, "name one that exists");
    let mut pushed = Vec::new();
    for slot in slots
        .iter()
        .filter(|slot| INPUTS.contains(&slot.id.as_str()))
    {
        let named = value(slot);
        let local =
            cli::absolute(Path::new(&named)).map_err(|why| not_found(format!("{named}: {why}")))?;
        if fs::metadata(&local).is_err() {
            return Err(not_found(format!("{} isn't there", local.display())));
        }
        pushed.push(Pushed {
            slot: slot.clone(),
            local,
        });
    }
    let mut revs = Vec::new();
    if let Some(repo) = &repo {
        let git = Git::new(&tools.git, repo);
        for slot in slots.iter().filter(|slot| REVS.contains(&slot.id.as_str())) {
            let rev = value(slot);
            if rev == bundle::WORKTREE {
                continue;
            }
            let commit = git
                .commit(&rev)
                .ok_or_else(|| not_found(format!("{rev} is not a commit in {}", repo.display())))?;
            revs.push((slot.clone(), commit));
        }
    }
    let replace = matches!(
        parsed.command,
        Command::Ab(cli::Ab { command: Some(AbCommand::Build(ref build)), .. }) if build.force
    );
    let pulled = pulls(
        &path,
        &slots,
        &pushed,
        top.as_deref().unwrap_or(&here),
        &value,
        input,
    )?;
    if path == "ab build" && !replace {
        let held = pulled.iter().find(|pulled| {
            fs::read_dir(&pulled.local).is_ok_and(|mut entries| entries.next().is_some())
        });
        if let Some(held) = held {
            return Err(failure(
                Exit::Conflict,
                format!("{} holds something already", held.local.display()),
                input,
                "pass --force to replace it, or name another --out",
            ));
        }
    }
    let cwd = top
        .as_deref()
        .and_then(|top| here.strip_prefix(top).ok())
        .map_or_default(Path::to_path_buf);
    Ok(Job {
        extra: pinned(&path, &slots, &host.cpus),
        host,
        argv,
        path,
        repo,
        cwd,
        pushed,
        pulled,
        revs,
        replace,
        id: job_id(),
    })
}

/// The directories a subcommand writes, pulled back once it exits 0: `--out` (its default under
/// `base` when left out), and a bundle's `runs` for `ab run`.
fn pulls(
    path: &str,
    slots: &[Slot],
    pushed: &[Pushed],
    base: &Path,
    value: &dyn Fn(&Slot) -> String,
    input: &Value,
) -> Result<Vec<Pulled>, Failure> {
    let out = slots.iter().find(|slot| slot.id == "out");
    let out_local = |default: &str| -> Result<PathBuf, Failure> {
        out.map_or_else(
            || Ok(base.join("target").join("bench-harness").join(default)),
            |slot| {
                let named = value(slot);
                cli::absolute(Path::new(&named)).map_err(|why| {
                    failure(
                        Exit::Failed,
                        format!("{named}: {why}"),
                        input,
                        "name another --out",
                    )
                })
            },
        )
    };
    let staged = |local: PathBuf| Pulled {
        staged: "out/0".to_owned(),
        local,
        slot: out.cloned(),
    };
    Ok(match path {
        "ab build" | "ab" => vec![staged(out_local("ab")?)],
        "callgrind" => vec![staged(out_local("callgrind")?)],
        "ab run" => pushed
            .iter()
            .enumerate()
            .filter(|(_, pushed)| pushed.slot.id == "dir")
            .map(|(n, pushed)| Pulled {
                staged: format!("{}/runs", pushed.staged(n)),
                local: pushed.local.join("runs"),
                slot: None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

/// The flags that pin a run to the host's CPUs from the hosts file, when the command line names
/// none: `--cpus`, or `--pin` for one CPU on a micro run.
fn pinned(path: &str, slots: &[Slot], cpus: &CpuChoice) -> Vec<String> {
    let CpuChoice::List(cpus) = cpus else {
        return Vec::new();
    };
    let named = |id: &str| slots.iter().any(|slot| slot.id == id);
    let list: Vec<String> = cpus.iter().map(usize::to_string).collect();
    match path {
        "ab" | "ab run" | "host check" | "callgrind" if !named("cpus") => {
            vec!["--cpus".to_owned(), list.join(",")]
        }
        "micro count" | "micro ab" if !named("pin") && list.len() == 1 => {
            vec!["--pin".to_owned(), list[0].clone()]
        }
        _ => Vec::new(),
    }
}

/// A job id: the UTC time, this host's name and this process, so two clients never share one.
fn job_id() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let name: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!(
        "{}-{name}-{}",
        jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ"),
        std::process::id()
    )
}

/// The `--dry-run` plan: the host, what goes there and comes back, and the command line.
fn planned(job: &Job) -> Done {
    let root = format!("{}/jobs/{}", job.host.workdir, job.id);
    let push: Vec<Value> = job
        .pushed
        .iter()
        .enumerate()
        .map(|(n, pushed)| json!({ "from": pushed.local, "to": pushed.staged(n) }))
        .collect();
    let pull: Vec<Value> = job
        .pulled
        .iter()
        .map(|pulled| json!({ "from": pulled.staged, "to": pulled.local }))
        .collect();
    let revs: serde_json::Map<String, Value> = job
        .revs
        .iter()
        .map(|(slot, commit)| {
            (
                job.argv[slot.index][slot.prefix.len()..].to_owned(),
                json!(commit),
            )
        })
        .collect();
    let command = job.remote_argv(&root);
    let mut text = format!(
        "{} ({}, {}): {} {}\nin {}\n",
        job.host.name,
        job.host.ssh,
        job.host.role.as_str(),
        BINARY,
        command.join(" "),
        job.remote_cwd(&root)
    );
    if let Some(repo) = &job.repo {
        let _ = writeln!(text, "push the repo {} as src", repo.display());
    }
    for (n, pushed) in job.pushed.iter().enumerate() {
        let _ = writeln!(
            text,
            "push {} to {}",
            pushed.local.display(),
            pushed.staged(n)
        );
    }
    for pulled in &job.pulled {
        let _ = writeln!(text, "pull {} to {}", pulled.staged, pulled.local.display());
    }
    Done {
        json: json!({
            "host": job.host.name, "ssh": job.host.ssh, "role": job.host.role.as_str(),
            "subcommand": job.path, "job": root, "cwd": job.remote_cwd(&root), "repo": job.repo,
            "revs": revs,
            "push": push, "pull": pull, "command": command,
        }),
        text: text.trim_end().to_owned(),
        bare: command.join(" "),
    }
}

/// The job's directory on the host, removed when the run ends whichever way it ends.
struct Staged<'a> {
    link: &'a Link,
    workdir: String,
    id: String,
    repo: bool,
}

impl Staged<'_> {
    fn root(&self) -> String {
        format!("{}/jobs/{}", self.workdir, self.id)
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        let store = format!("{}/store.git", self.workdir);
        let mut script = String::from("cd /\n");
        if self.repo {
            let _ = writeln!(
                script,
                "git -C {store} worktree remove --force {src} 2>/dev/null || true\n\
                 git -C {store} for-each-ref --format='delete %(refname)' {refs} | \
                 git -C {store} update-ref --stdin\n\
                 git -C {store} worktree prune",
                store = quote(&store),
                src = quote(&format!("{}/src", self.root())),
                refs = quote(&format!("refs/bench-harness/{}/", self.id)),
            );
        }
        let _ = writeln!(script, "rm -rf {}", quote(&self.root()));
        if let Err(why) = self.link.script(&script, &Interrupt::default()) {
            eprintln!("remote: {} stays on the host: {why}", self.root());
        }
    }
}

/// The first call: the job's directories, the store when the repo goes, and what's there.
fn probe(job: &Job) -> String {
    let mut script = format!(
        "set -e\nmkdir -p {workdir}\ncd {workdir}\nmkdir -p bin jobs/{id}\n",
        workdir = home_quoted(&job.host.workdir),
        id = quote(&job.id)
    );
    for n in 0..job.pushed.len() {
        let _ = writeln!(script, "mkdir -p jobs/{}/in/{n}", quote(&job.id));
    }
    if job.repo.is_some() {
        script.push_str(
            "flock store.lock sh -c '[ -d store.git ] || git init -q --bare store.git'\n",
        );
    }
    let _ = writeln!(
        script,
        "echo {PROBED}\npwd -P\nuname -sm\nmd5sum bin/{BINARY} 2>/dev/null | cut -d' ' -f1"
    );
    script
}

/// The line the probe's answers follow, so a login shell that prints first can't shift them.
const PROBED: &str = "bench-harness-probe";

/// Stages everything the subcommand reads, checks it against MD5SUMS there, runs it, and pulls
/// back what it wrote.
fn execute(
    job: &Job,
    link: &Link,
    global: &Global,
    output: Output,
    interrupt: &Interrupt,
    input: &Value,
) -> Result<Outcome, Failure> {
    let faulted = |fault: Fault| fault_failure(fault, input);
    let started = Instant::now();
    let reached = |step: &str| {
        if global.debug {
            eprintln!("remote: {step} at {:.2}s", started.elapsed().as_secs_f64());
        }
    };
    let said = link.script(&probe(job), interrupt).map_err(faulted)?;
    reached("probed");
    let mut lines = said
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != PROBED)
        .skip(1);
    let workdir = lines.next().unwrap_or_default().to_owned();
    if !workdir.starts_with('/') {
        return Err(failure(
            Exit::Failed,
            format!("{} named no workdir: {said}", job.host.name),
            input,
            "check the host's workdir in the hosts file",
        ));
    }
    let system = lines.next().unwrap_or_default().to_lowercase();
    let there = lines.next().unwrap_or_default().to_owned();
    let staged = Staged {
        link,
        workdir: workdir.clone(),
        id: job.id.clone(),
        repo: job.repo.is_some(),
    };
    let root = staged.root();
    let here = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    if system != here {
        return Err(failure(
            Exit::Failed,
            format!(
                "{} runs {system}, and this binary is built for {here}",
                job.host.name
            ),
            input,
            "run remote from a host of the same system",
        ));
    }
    let binary = std::env::current_exe().map_err(|why| {
        failure(
            Exit::Failed,
            format!("this binary: {why}"),
            input,
            "run it again",
        )
    })?;
    let mine = sums::md5_of(&binary).map_err(|why| {
        failure(
            Exit::Failed,
            format!("{}: {why}", binary.display()),
            input,
            "run it again",
        )
    })?;
    reached("summed");
    if there != mine {
        eprintln!("remote: shipping {BINARY} to {}", job.host.name);
        link.rsync(
            &binary.display().to_string(),
            &link.at(&format!("{workdir}/bin/{BINARY}")),
            interrupt,
        )
        .map_err(faulted)?;
        reached("shipped");
    }
    stage(job, link, &workdir, &root, &mine, interrupt, input)?;
    reached("staged");
    let (code, stdout) = run(job, link, global, output, &root, interrupt, input)?;
    reached("ran");
    if code == 0 {
        for pulled in &job.pulled {
            pull(job, link, pulled, &root, interrupt, input)?;
        }
        reached("pulled");
    }
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    for (remote, local) in job.local_names(&root) {
        text = text.replace(&remote, &local);
    }
    drop(staged);
    reached("cleaned");
    Ok(Outcome::Relayed {
        stdout: text.into_bytes(),
        code,
    })
}

/// The repo pushed and checked out, the inputs and binary copied in, all checked against MD5SUMS
/// in the job.
fn stage(
    job: &Job,
    link: &Link,
    workdir: &str,
    root: &str,
    binary_md5: &str,
    interrupt: &Interrupt,
    input: &Value,
) -> Result<(), Failure> {
    let faulted = |fault: Fault| fault_failure(fault, input);
    let mut script = format!("set -e\ncd {}\n", quote(root));
    if let Some(repo) = &job.repo {
        let tools = Tools::from_env();
        let git = Git::new(&tools.git, repo);
        let snapshot = git
            .snapshot(&bundle::snapshot_excludes(&git, repo, repo))
            .map_err(|why| failure(Exit::Failed, why, input, "fix what the message names"))?;
        let mut refspecs = vec![
            format!("{}:refs/bench-harness/{}/tree", snapshot.commit, job.id),
            format!("{}:refs/bench-harness/{}/head", snapshot.parent, job.id),
        ];
        refspecs.extend(
            job.revs
                .iter()
                .enumerate()
                .map(|(n, (_, commit))| format!("{commit}:refs/bench-harness/{}/rev-{n}", job.id)),
        );
        eprintln!("remote: pushing {} to {}", repo.display(), job.host.name);
        link.push(
            &tools.git,
            repo,
            &format!("{workdir}/store.git"),
            &refspecs,
            interrupt,
        )
        .map_err(faulted)?;
        let _ = writeln!(
            script,
            "git -C {store} worktree add -q --detach {src} {tree}\ngit -C {src} reset -q {head}",
            store = quote(&format!("{workdir}/store.git")),
            src = quote(&format!("{root}/src")),
            tree = snapshot.commit,
            head = snapshot.parent,
        );
    }
    let mut sums_text = format!("{binary_md5}  {BINARY}\n").into_bytes();
    for (n, pushed) in job.pushed.iter().enumerate() {
        eprintln!("remote: pushing {}", pushed.local.display());
        link.rsync(
            &pushed.local.display().to_string(),
            &link.at(&format!("{root}/in/{n}/")),
            interrupt,
        )
        .map_err(faulted)?;
        let listed = sums::md5_lines(&pushed.local, Path::new(&pushed.staged(n)), Path::new(""))
            .map_err(|why| {
                failure(
                    Exit::Failed,
                    format!("{}: {why}", pushed.local.display()),
                    input,
                    "run it again",
                )
            })?;
        sums_text.extend(listed);
    }
    let fence = format!("BENCH_HARNESS_SUMS_{}", job.id.replace('-', "_"));
    let _ = write!(
        script,
        "cp {bin} {BINARY}\ncat > MD5SUMS.in <<'{fence}'\n{}{fence}\n\
         md5sum -c --quiet --strict MD5SUMS.in\n",
        String::from_utf8_lossy(&sums_text),
        bin = quote(&format!("{workdir}/bin/{BINARY}")),
    );
    link.script(&script, interrupt)
        .map(drop)
        .map_err(|fault| match fault {
            Fault::Failed(why) => failure(
                Exit::Failed,
                format!(
                    "the push to {} fails its MD5SUMS or checkout: {why}",
                    job.host.name
                ),
                input,
                "run it again, and check the host's disk",
            ),
            other => faulted(other),
        })
}

/// Runs the subcommand on the host, its stderr shown live and its stdout kept. Returns its exit
/// code and stdout.
fn run(
    job: &Job,
    link: &Link,
    global: &Global,
    output: Output,
    root: &str,
    interrupt: &Interrupt,
    input: &Value,
) -> Result<(u8, Vec<u8>), Failure> {
    let mut words = vec![
        format!("{root}/{BINARY}"),
        "-o".to_owned(),
        match output {
            Output::Json => "json",
            Output::Text => "text",
        }
        .to_owned(),
    ];
    if global.quiet {
        words.push("-q".to_owned());
    }
    words.extend((0..global.verbose).map(|_| "-v".to_owned()));
    if global.debug {
        words.push("-d".to_owned());
    }
    words.extend(job.remote_argv(root));
    let shell = format!(
        "cd {} && echo $$ > {} && exec {}",
        quote(&job.remote_cwd(root)),
        quote(&format!("{root}/pid")),
        words
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let mut command = link.command(&shell);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .map_err(|why| failure(Exit::Failed, format!("ssh: {why}"), input, "install ssh"))?;
    let stdout = read_all(child.stdout.take());
    let ended = wait_group(&mut child, RUN_LIMIT, interrupt)
        .map_err(|why| failure(Exit::Failed, format!("ssh: {why}"), input, "run it again"))?;
    let stdout = joined(stdout)
        .map_err(|why| failure(Exit::Failed, format!("ssh: {why}"), input, "run it again"))?;
    match ended {
        Ended::Exited(status) => match status.code().and_then(|code| u8::try_from(code).ok()) {
            Some(255) | None => Err(failure(
                Exit::Transport,
                format!("ssh to {} exited {status}", job.host.name),
                input,
                "check the host answers ssh, then run it again",
            )),
            Some(code) => Ok((code, stdout)),
        },
        Ended::TimedOut | Ended::Interrupted(_) => {
            let pid = quote(&format!("{root}/pid"));
            let stop = format!(
                "p=$(cat {pid} 2>/dev/null) || exit 0\nkill -TERM \"$p\" 2>/dev/null || exit 0\n\
                 i=0\nwhile kill -0 \"$p\" 2>/dev/null && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\n"
            );
            link.script(&stop, &Interrupt::default()).ok();
            Err(match ended {
                Ended::Interrupted(signal) => fault_failure(Fault::Interrupted(signal), input),
                _ => failure(
                    Exit::Failed,
                    format!("the run ran past {}h", RUN_LIMIT.as_secs() / 3600),
                    input,
                    "run a smaller part of it",
                ),
            })
        }
    }
}

/// Pulls one directory back and checks each file against the MD5 the host read.
fn pull(
    job: &Job,
    link: &Link,
    pulled: &Pulled,
    root: &str,
    interrupt: &Interrupt,
    input: &Value,
) -> Result<(), Failure> {
    let faulted = |fault: Fault| fault_failure(fault, input);
    let remote = format!("{root}/{}", pulled.staged);
    let listed = link
        .script(
            &format!(
                "cd {} 2>/dev/null || exit 0\nfind . -type f -exec md5sum {{}} +\n",
                quote(&remote)
            ),
            interrupt,
        )
        .map_err(faulted)?;
    let listed: Vec<(&str, &str)> = listed
        .lines()
        .filter_map(|line| line.split_once("  "))
        .map(|(md5, name)| (md5, name.trim_start_matches("./")))
        .collect();
    if listed.is_empty() {
        return Ok(());
    }
    let local_failure = |why: String| {
        failure(
            Exit::Failed,
            why,
            input,
            "check the local disk, then run it again",
        )
    };
    if job.replace && pulled.local.exists() {
        fs::remove_dir_all(&pulled.local)
            .map_err(|why| local_failure(format!("{}: {why}", pulled.local.display())))?;
    }
    fs::create_dir_all(&pulled.local)
        .map_err(|why| local_failure(format!("{}: {why}", pulled.local.display())))?;
    eprintln!("remote: pulling {}", pulled.local.display());
    link.rsync(
        &link.at(&format!("{remote}/")),
        &format!("{}/", pulled.local.display()),
        interrupt,
    )
    .map_err(faulted)?;
    let bad: Vec<&str> = listed
        .iter()
        .filter(|(md5, name)| sums::md5_of(&pulled.local.join(name)).ok().as_deref() != Some(*md5))
        .map(|(_, name)| *name)
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(local_failure(format!(
            "the pull of {} fails its MD5SUMS: {}",
            pulled.local.display(),
            bad.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn each_value_is_found_with_its_argument_as_clap_reads_it() {
        let cases: [(&str, &str, &[(usize, &str, &str)]); 7] = [
            (
                "ab --exe a --against=b --bench t --blocks 2",
                "ab",
                &[
                    (2, "", "exe"),
                    (3, "--against=", "against"),
                    (5, "", "bench"),
                    (7, "", "blocks"),
                ],
            ),
            (
                "ab build --before v1 --out o -f",
                "ab build",
                &[(3, "", "before"), (5, "", "out")],
            ),
            (
                "ab run bundle --cpus 0",
                "ab run",
                &[(2, "", "dir"), (4, "", "cpus")],
            ),
            (
                "micro count --pin 0 x arm 0 100",
                "micro count",
                &[
                    (3, "", "pin"),
                    (4, "", "exe"),
                    (5, "", "arm"),
                    (6, "", "iterations"),
                    (7, "", "iterations"),
                ],
            ),
            (
                "micro list x -o json",
                "micro list",
                &[(2, "", "exe"), (4, "", "output")],
            ),
            (
                "-q micro ab -pgrippo x --exe=a",
                "micro ab",
                &[
                    (3, "-p", "package"),
                    (4, "", "example"),
                    (5, "--exe=", "exe"),
                ],
            ),
            ("host check -- x", "host check", &[]),
        ];
        for (line, path, want) in cases {
            let (got_path, got) = values(&argv(line));
            let got: Vec<(usize, &str, &str)> = got
                .iter()
                .map(|slot| (slot.index, slot.prefix.as_str(), slot.id.as_str()))
                .collect();
            assert_eq!(
                (got_path.join(" "), got),
                (path.to_owned(), want.to_vec()),
                "{line}"
            );
        }
    }

    fn job(line: &str, role: Role, cpus: CpuChoice) -> Result<Job, String> {
        let host = HostConfig {
            name: "quiet".to_owned(),
            ssh: "bench-quiet".to_owned(),
            role,
            workdir: "/w".to_owned(),
            cpus,
        };
        plan(host, &argv(line), &Value::Null).map_err(|why| why.message)
    }

    #[test]
    fn a_job_rewrites_its_paths_into_the_job_and_pins_from_the_hosts_file() {
        let exe = std::env::current_exe().expect("this test");
        let exe = exe.display();
        let planned = job(
            &format!("ab --exe {exe} --against={exe} --out /o"),
            Role::Bench,
            CpuChoice::List(vec![2, 3]),
        )
        .expect("a job");
        let name = std::env::current_exe()
            .expect("this test")
            .file_name()
            .expect("a name")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            planned.remote_argv("/w/jobs/j"),
            [
                "ab".to_owned(),
                "--exe".to_owned(),
                format!("/w/jobs/j/in/0/{name}"),
                format!("--against=/w/jobs/j/in/1/{name}"),
                "--out".to_owned(),
                "/w/jobs/j/out/0".to_owned(),
                "--cpus".to_owned(),
                "2,3".to_owned(),
            ]
        );
        let micro = job(
            &format!("micro count {exe} a 10"),
            Role::Bench,
            CpuChoice::List(vec![5]),
        )
        .expect("a job");
        assert_eq!(micro.extra, ["--pin", "5"]);
        assert!(micro.repo.is_none());
        assert_eq!(micro.remote_cwd("/w/jobs/j"), "/w/jobs/j");
    }

    #[test]
    fn a_bench_host_refuses_a_build_and_a_missing_input_is_named() {
        for (line, role, why) in [
            (
                "ab build --before HEAD --out /o",
                Role::Bench,
                "quiet is a bench host, and `ab build` builds",
            ),
            (
                "micro pgo lines",
                Role::Bench,
                "quiet is a bench host, and `micro pgo` builds",
            ),
            (
                "micro count /no/such a 10",
                Role::Build,
                "/no/such isn't there",
            ),
            (
                "remote --host x -- host check",
                Role::Build,
                "remote runs a subcommand, not another remote",
            ),
        ] {
            assert_eq!(
                job(line, role, CpuChoice::Auto).err().as_deref(),
                Some(why),
                "{line}"
            );
        }
    }
}
