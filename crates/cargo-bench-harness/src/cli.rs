// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/cli.rs
// Purpose:   The command line: subcommands, global flags, exit codes and structured errors
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The command line, noun-verb, flags over position.
//!
//! JSON goes to stdout and everything else to stderr, `-o` defaults to text on a terminal and JSON
//! elsewhere, and a failure is data with a stable `error_type` and its own exit code. Nothing
//! prompts.

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::ab::{self, AbError, Measure, Prebuilt, Report};
use crate::bundle::{self, Request, Tools};
use crate::callgrind;
use crate::git::Git;
use crate::group::Interrupt;
use crate::host::{self, CpuChoice, HostError, Plan, Session};
use crate::lock::{CHECKOUT_LOCK, FileLock, lock_path, parse_duration};
use crate::micro::{self, count, perf_stat};
use crate::remote;
use crate::run::output;

const EXIT_CODES: &str = "\
Exit codes:
  0  done, a run that warns included (unconfirmed, below the floor, filtered)
  1  the run failed, or remote lost its host (error_type transport)
  2  usage
  3  not found: a bundle, side, run directory or host name
  4  permission: perf counters or /proc/stat unreadable
  5  conflict: another run held the host or the checkout past --lock-wait, or --out holds
     another bundle
  128+n  stopped by signal n, after its children's process groups were killed
remote exits with its subcommand's code.

Examples:
  cargo bench-harness micro ab instr_fields --base HEAD
  cargo bench-harness ab --base main --filter 'instr::app::parse::*' -o json";

/// `cargo bench-harness`: build, measure and judge instruction-count A/B runs.
#[derive(Debug, Parser)]
#[command(
    name = "cargo-bench-harness",
    bin_name = "cargo bench-harness",
    version,
    about = "Build, measure and judge instruction-count A/B runs of bench-harness benches",
    after_help = EXIT_CODES
)]
pub struct Cli {
    /// The flags every subcommand takes.
    #[command(flatten)]
    pub global: Global,
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// The flags every subcommand takes.
#[derive(Debug, Args)]
pub struct Global {
    /// Bare values only on stdout, for piping
    #[arg(short, long, global = true)]
    pub quiet: bool,
    /// Output format, text on a terminal and json elsewhere by default
    #[arg(short, long, value_enum, global = true)]
    pub output: Option<Output>,
    /// The hosts file `remote` reads
    #[arg(short, long, value_name = "FILE", global = true)]
    pub config: Option<PathBuf>,
    /// When each step of `remote` ends, on stderr
    #[arg(short, long, global = true)]
    pub debug: bool,
}

/// What stdout carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Output {
    /// One JSON document, or JSON lines for a stream.
    Json,
    /// Text for a person.
    Text,
}

/// The subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Measure an A/B of two revisions or two prebuilt benches and judge every arm
    Ab(Ab),
    /// The host a run measures on
    #[command(subcommand)]
    Host(Host),
    /// Rank the functions and lines a change moved, under Callgrind
    Callgrind(Callgrind),
    /// One primitive against its alternative, in a micro example
    #[command(subcommand)]
    Micro(Micro),
    /// Run a subcommand on a host from the hosts file
    Remote(Remote),
}

/// `ab`: an exploratory A/B, or `ab build` for a portable bundle.
#[derive(Debug, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    group(ArgGroup::new("input").required(true).multiple(false))
)]
pub struct Ab {
    /// `build`, else a measured A/B.
    #[command(subcommand)]
    pub command: Option<AbCommand>,
    /// The A/B's flags.
    #[command(flatten)]
    pub run: AbRun,
}

/// What `ab` does besides a measured A/B.
#[derive(Debug, Subcommand)]
pub enum AbCommand {
    /// Build a portable bundle of two revisions, and floor and recheck rebuilds on request
    Build(AbBuild),
    /// Measure a bundle built before, every side it holds, and judge every arm
    Run(AbRunBundle),
}

/// `ab run`.
#[derive(Debug, Args)]
pub struct AbRunBundle {
    /// The bundle directory
    pub dir: PathBuf,
    /// The arms shown, a `GUNGRAUN_FILTER` pattern. Their sink-only arms and controls are measured too
    #[arg(long, value_name = "PATTERN")]
    pub filter: Option<String>,
    /// The ABBA blocks, each two reads a side
    #[arg(long, value_name = "N", default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..))]
    pub blocks: u16,
    /// The host and its lock.
    #[command(flatten)]
    pub host: Pinning,
    /// Measure without the host check, which the run records
    #[arg(long)]
    pub no_host_check: bool,
}

/// A measured A/B: two revisions built in one path, or a prebuilt pair.
#[derive(Debug, Args)]
pub struct AbRun {
    /// The base revision
    #[arg(long, value_name = "REV", group = "input")]
    pub base: Option<String>,
    /// The head revision, else the working tree
    #[arg(long, value_name = "REV", conflicts_with = "exe")]
    pub head: Option<String>,
    /// A prebuilt bench executable, the base of the pair
    #[arg(long, value_name = "PATH", group = "input", requires = "against")]
    pub exe: Option<PathBuf>,
    /// A prebuilt bench executable, the head of the pair, measured against the base
    #[arg(long, value_name = "PATH", requires = "exe")]
    pub against: Option<PathBuf>,
    /// The gungraun-runner a prebuilt pair runs under, else one on PATH of the matching version
    #[arg(long, value_name = "PATH", requires = "exe")]
    pub runner: Option<PathBuf>,
    /// A prebuilt pair's fixtures, else the bench: block's
    #[arg(long, value_name = "DIR", requires = "exe")]
    pub fixtures: Option<PathBuf>,
    /// A prebuilt pair's harness proof bench, without which its run is unconfirmed
    #[arg(long, value_name = "PATH", requires = "exe")]
    pub proof: Option<PathBuf>,
    /// Where the bundle and the run go, else target/bench-harness/ab under the repo
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// The ABBA blocks, each two reads a side
    #[arg(long, value_name = "N", default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..))]
    pub blocks: u16,
    /// The arms shown, a `GUNGRAUN_FILTER` pattern. Their sink-only arms and controls are measured too
    #[arg(long, value_name = "PATTERN")]
    pub filter: Option<String>,
    /// A prebuilt pair's bench target, else instr
    #[arg(long, value_name = "TARGET", requires = "exe")]
    pub bench: Option<String>,
    /// Rebuild the base twice more for a build floor, without which no win is claimed
    #[arg(long, conflicts_with = "exe")]
    pub build_floor: bool,
    /// Rebuild both sides once more to settle a row near its build floor
    #[arg(long, requires = "build_floor")]
    pub recheck: bool,
    /// The host and its lock.
    #[command(flatten)]
    pub host: Pinning,
    /// Measure without the host check, which the run records
    #[arg(long)]
    pub no_host_check: bool,
}

/// The CPUs a run pins to and how long it waits for another run.
#[derive(Debug, Args)]
pub struct Pinning {
    /// The CPUs to pin to, else two physical cores picked from /sys
    #[arg(long, value_name = "LIST", default_value = "auto", value_parser = host::parse_cpus)]
    pub cpus: CpuChoice,
    /// How long to wait while another run holds the host or this checkout, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
}

/// A duration flag: `90`, `90s`, `15m` or `1h`.
fn duration(text: &str) -> Result<Duration, String> {
    parse_duration(text).ok_or_else(|| format!("{text:?} isn't a duration such as 90s, 15m or 1h"))
}

/// Seconds as a finite number of 0 or more, such as 0.5.
fn seconds(text: &str) -> Result<f64, String> {
    text.parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .ok_or_else(|| format!("{text:?} isn't a number of seconds such as 0.5 or 45"))
}

/// `ab build`.
#[derive(Debug, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one of the command line's own switches"
)]
pub struct AbBuild {
    /// The base revision
    #[arg(long, value_name = "REV")]
    pub before: String,
    /// The head revision, or `worktree`
    #[arg(long, value_name = "REV", default_value = "worktree")]
    pub after: String,
    /// The bundle directory
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// Two more rebuilds of the base, for a build floor
    #[arg(long)]
    pub build_floor: bool,
    /// One more rebuild of each side, for a recheck
    #[arg(long, requires = "build_floor")]
    pub recheck: bool,
    /// Replace another bundle in --out
    #[arg(short, long)]
    pub force: bool,
    /// Show what would be built as JSON, and build nothing
    #[arg(short = 'n', long)]
    pub dry_run: bool,
}

/// `host`.
#[derive(Debug, Subcommand)]
pub enum Host {
    /// Make the check a run here makes, under the host lock: pick, wait, warm and pin, measuring
    /// nothing
    Check(HostCheck),
}

/// `host check`.
#[derive(Debug, Args)]
pub struct HostCheck {
    /// The CPUs to pin to, else two physical cores picked from /sys
    #[arg(long, value_name = "LIST", default_value = "auto", value_parser = host::parse_cpus)]
    pub cpus: CpuChoice,
    /// The 1-minute load a run waits under
    #[arg(long, value_name = "LOAD", default_value = "0.1")]
    pub load_ceiling: f64,
    /// How long to wait for the load, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub wait: Duration,
    /// How long the pinned CPUs warm, such as 45s, and 0 for no warm-up
    #[arg(long, value_name = "DURATION", default_value = "45s", value_parser = duration)]
    pub warm: Duration,
    /// How long to wait for the host lock, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
}

/// `callgrind`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("pair").multiple(false)))]
pub struct Callgrind {
    /// The base revision, built with the working tree as the head, else the working tree alone
    #[arg(long, value_name = "REV", group = "pair")]
    pub base: Option<String>,
    /// A prebuilt bench executable, the base of the pair
    #[arg(long, value_name = "PATH", group = "pair", requires = "against")]
    pub exe: Option<PathBuf>,
    /// A prebuilt bench executable, the head of the pair
    #[arg(long, value_name = "PATH", requires = "exe")]
    pub against: Option<PathBuf>,
    /// The gungraun-runner a prebuilt pair runs under, else one on PATH of the matching version
    #[arg(long, value_name = "PATH", requires = "exe")]
    pub runner: Option<PathBuf>,
    /// A prebuilt pair's fixtures, else the bench: block's
    #[arg(long, value_name = "DIR", requires = "exe")]
    pub fixtures: Option<PathBuf>,
    /// Where the builds and the Gungraun home go, else target/bench-harness/callgrind under the repo
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// The arms run, a `GUNGRAUN_FILTER` pattern
    #[arg(long, value_name = "PATTERN")]
    pub filter: Option<String>,
    /// The bench target, for a bench: block with more than one
    #[arg(long, value_name = "TARGET")]
    pub bench: Option<String>,
    /// The functions shown
    #[arg(long, value_name = "N", default_value_t = 12)]
    pub top: usize,
    /// The source lines shown
    #[arg(long, value_name = "N", default_value_t = 20)]
    pub lines: usize,
    /// The CPUs both sides run pinned to, else two physical cores picked from /sys
    #[arg(long, value_name = "LIST", default_value = "auto", value_parser = host::parse_cpus)]
    pub cpus: CpuChoice,
    /// How long to wait while another run holds the host or this checkout, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
}

/// `micro`.
#[derive(Debug, Subcommand)]
pub enum Micro {
    /// One raw count of an arm at N iterations, as JSON
    Count(MicroCount),
    /// The arms a micro example has
    List(MicroList),
    /// A micro A/B, or with --raw each repeat's figures
    Ab(MicroAb),
    /// Build a bench target with PGO, and BOLT on request
    Pgo(MicroPgo),
}

/// `micro count`.
#[derive(Debug, Args)]
pub struct MicroCount {
    /// The micro example's executable
    pub exe: PathBuf,
    /// The arm
    pub arm: String,
    /// The iterations, each counted in turn in one host session
    #[arg(required = true, num_args = 1..)]
    pub iterations: Vec<u64>,
    /// The CPU to pin to, else the host check's pick
    #[arg(long, value_name = "CPU")]
    pub pin: Option<usize>,
    /// glibc's tcache count
    #[arg(long, value_name = "COUNT", default_value_t = 4096)]
    pub tcache: u32,
    /// Count under Callgrind instead of perf stat
    #[arg(long, conflicts_with = "events")]
    pub callgrind: bool,
    /// The perf events, comma-separated
    #[arg(long, value_name = "EVENTS", default_value = "instructions:u")]
    pub events: String,
    /// How long to wait for the host lock, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
}

/// `micro list`.
#[derive(Debug, Args)]
pub struct MicroList {
    /// The micro example's executable
    pub exe: PathBuf,
}

/// `micro ab`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("against_what").multiple(false)))]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one of the command line's own switches"
)]
pub struct MicroAb {
    /// The micro example
    pub example: String,
    /// The example's package, else the one cargo finds
    #[arg(short, long, value_name = "PKG")]
    pub package: Option<String>,
    /// Features to enable, comma-separated
    #[arg(long, value_name = "FEATURES")]
    pub features: Option<String>,
    /// The arms, comma-separated
    #[arg(long, value_name = "ARMS")]
    pub arms: Option<String>,
    /// A revision built as A, with the working tree as B, both in one path
    #[arg(long, value_name = "REV", group = "against_what")]
    pub base: Option<String>,
    /// A prebuilt example executable, A
    #[arg(long, value_name = "PATH", group = "against_what")]
    pub exe: Option<PathBuf>,
    /// A prebuilt example executable, B, read against A
    #[arg(long, value_name = "PATH", requires = "exe")]
    pub against: Option<PathBuf>,
    /// The working tree built twice in one path, B read against A, the run void if B moves
    #[arg(long, group = "against_what")]
    pub control: bool,
    /// Elapsed time in place of instructions
    #[arg(long)]
    pub elapsed: bool,
    /// Count under Callgrind instead of perf stat
    #[arg(long, conflicts_with_all = ["elapsed", "side"])]
    pub callgrind: bool,
    /// Cycles and branch misses of A as well, when counting instructions
    #[arg(long)]
    pub side: bool,
    /// The iterations, else sized from timed runs to fill --seconds
    #[arg(long = "n", value_name = "N")]
    pub iterations: Option<u64>,
    /// Estimates of one build, or ABBA blocks of two, each two estimates a side
    #[arg(long, value_name = "N", default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..))]
    pub repeats: u16,
    /// The time a sized N fills
    #[arg(long, value_name = "SECONDS", default_value_t = 2.0, value_parser = seconds)]
    pub seconds: f64,
    /// glibc's tcache count
    #[arg(long, value_name = "COUNT", default_value_t = 4096)]
    pub tcache: u32,
    /// The CPU to pin to, else the host check's pick
    #[arg(long, value_name = "CPU")]
    pub pin: Option<usize>,
    /// Seconds of runs of A's first arm before timing, with --elapsed
    #[arg(long, value_name = "SECONDS", value_parser = seconds)]
    pub warmup: Option<f64>,
    /// Each repeat's full-precision figures, and no verdict
    #[arg(long)]
    pub raw: bool,
    /// How long to wait while another run holds the host or this checkout, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
}

/// `micro pgo`.
#[derive(Debug, Args)]
pub struct MicroPgo {
    /// The bench target
    pub bench: String,
    /// The bench's package, else the one cargo finds
    #[arg(short, long, value_name = "PKG")]
    pub package: Option<String>,
    /// Features to enable, comma-separated
    #[arg(long, value_name = "FEATURES")]
    pub features: Option<String>,
    /// BOLT the PGO build as well
    #[arg(long)]
    pub bolt: bool,
    /// Build for plain x86-64 as the baseline
    #[arg(long)]
    pub baseline: bool,
    /// Seconds the profiling run takes
    #[arg(long, value_name = "SECONDS", default_value_t = 5)]
    pub profile_time: u64,
    /// Run the built bench
    #[arg(long)]
    pub run: bool,
}

/// `remote`.
#[derive(Debug, Args)]
pub struct Remote {
    /// The host, by its name in the hosts file
    #[arg(long, value_name = "NAME")]
    pub host: String,
    /// Show the transfers and the command as JSON, and run nothing
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// The subcommand and its flags, after --
    #[arg(last = true, required = true, value_name = "SUBCOMMAND")]
    pub args: Vec<OsString>,
}

/// How a command ended when it didn't finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The run failed.
    Failed,
    /// The command line was wrong.
    Usage,
    /// A bundle, side, run directory or host name doesn't exist.
    NotFound,
    /// Perf counters or `/proc/stat` can't be read.
    Permission,
    /// Another run held the host or the checkout past `--lock-wait`, or `--out` holds another
    /// bundle.
    Conflict,
    /// A signal stopped it after its children were killed: its number.
    Interrupted(i32),
    /// `remote` couldn't reach its host, or lost it: ssh's 255.
    Transport,
}

impl Exit {
    /// The `error_type` a failure reports.
    #[must_use]
    pub const fn error_type(self) -> &'static str {
        match self {
            Self::Failed => "failed",
            Self::Usage => "usage",
            Self::NotFound => "not_found",
            Self::Permission => "permission",
            Self::Conflict => "conflict",
            Self::Interrupted(_) => "interrupted",
            Self::Transport => "transport",
        }
    }

    /// The process exit code: 1 to 5, or 128 and the signal's number.
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            Self::Failed | Self::Transport => 1,
            Self::Usage => 2,
            Self::NotFound => 3,
            Self::Permission => 4,
            Self::Conflict => 5,
            Self::Interrupted(signal) => u8::try_from(128 + signal).unwrap_or(u8::MAX),
        }
    }
}

/// A command that didn't finish: why, the input that was wrong, and what to do instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The exit code and `error_type`.
    pub exit: Exit,
    /// What went wrong.
    pub message: String,
    /// The input it concerns.
    pub input: Value,
    /// What to do instead.
    pub suggestion: String,
    /// Whether running it again could work.
    pub retryable: bool,
}

impl Failure {
    /// The failure as the JSON document `-o json` prints.
    #[must_use]
    pub fn json(&self) -> Value {
        json!({
            "error_type": self.exit.error_type(), "message": self.message, "input": self.input,
            "suggestion": self.suggestion, "retryable": self.retryable,
        })
    }
}

/// The subcommand's name, for a failure that names it.
const fn name(command: &Command) -> &'static str {
    match command {
        Command::Ab(Ab {
            command: Some(AbCommand::Build(_)),
            ..
        }) => "ab build",
        Command::Ab(Ab {
            command: Some(AbCommand::Run(_)),
            ..
        }) => "ab run",
        Command::Ab(_) => "ab",
        Command::Host(Host::Check(_)) => "host check",
        Command::Callgrind(_) => "callgrind",
        Command::Micro(Micro::Count(_)) => "micro count",
        Command::Micro(Micro::List(_)) => "micro list",
        Command::Micro(Micro::Ab(_)) => "micro ab",
        Command::Micro(Micro::Pgo(_)) => "micro pgo",
        Command::Remote(_) => "remote",
    }
}

/// What a finished command prints: JSON for `-o json`, text for a person, the bare value for `-q`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// The JSON document.
    pub json: Value,
    /// The text.
    pub text: String,
    /// The one value a pipe wants.
    pub bare: String,
}

/// Run the parsed command. `remote` prints its subcommand's own output, so [`main`] runs it, and
/// here it's a usage failure.
///
/// # Errors
///
/// The command fails.
pub fn run(cli: &Cli) -> Result<Done, Failure> {
    match &cli.command {
        Command::Ab(Ab {
            command: Some(AbCommand::Build(build)),
            ..
        }) => ab_build(&cli.global, build),
        Command::Ab(Ab {
            command: Some(AbCommand::Run(args)),
            ..
        }) => ab_run_bundle(&cli.global, args),
        Command::Ab(Ab { command: None, run }) => ab_exploratory(&cli.global, run),
        Command::Host(Host::Check(args)) => host_check(&cli.global, args),
        Command::Callgrind(args) => callgrind(&cli.global, args),
        Command::Micro(Micro::Count(args)) => micro_count(&cli.global, args),
        Command::Micro(Micro::List(args)) => micro_list(args),
        Command::Micro(Micro::Ab(args)) => micro_ab(&cli.global, args),
        Command::Micro(Micro::Pgo(args)) => micro_pgo(args),
        Command::Remote(_) => Err(usage(
            "`remote` relays its subcommand's output and exit code, so only the command line runs \
             it"
            .to_owned(),
            json!({ "command": name(&cli.command) }),
            "run `cargo bench-harness remote ...`",
        )),
    }
}

/// Prints each line of `command`'s progress on stderr, none under `--quiet`.
fn progress(global: &Global, command: &'static str) -> impl Fn(&str) + use<> {
    let quiet = global.quiet;
    move |line| {
        if !quiet {
            eprintln!("{command}: {line}");
        }
    }
}

/// A host check's failure: a held lock is a conflict, and a signal exits 128 and its number.
fn host_failure(why: &HostError, input: Value) -> Failure {
    let (exit, suggestion) = match *why {
        HostError::Held(_) => (
            Exit::Conflict,
            "wait for the other run, or raise --lock-wait",
        ),
        HostError::Interrupted(signal) => (Exit::Interrupted(signal), "run it again"),
        HostError::Failed(_) => (
            Exit::Failed,
            "fix what the message names, then run it again",
        ),
    };
    Failure {
        exit,
        message: why.to_string(),
        input,
        suggestion: suggestion.to_owned(),
        retryable: matches!(exit, Exit::Conflict | Exit::Interrupted(_)),
    }
}

/// `host check`: the check a run here makes, under the host lock, with nothing measured.
fn host_check(global: &Global, args: &HostCheck) -> Result<Done, Failure> {
    let input = json!({ "command": "host check" });
    let interrupt = Interrupt::install().map_err(|why| {
        host_failure(
            &HostError::Failed(format!("signal handlers: {why}")),
            input.clone(),
        )
    })?;
    let plan = Plan {
        cpus: args.cpus.clone(),
        load_ceiling: args.load_ceiling,
        wait: args.wait,
        warm: args.warm,
    };
    let progress = progress(global, "host check");
    let session = Session::open(&lock_path(), args.lock_wait, &plan, &interrupt, &progress)
        .map_err(|why| host_failure(&why, input))?;
    let cpus: Vec<String> = session.check().cpus.iter().map(usize::to_string).collect();
    let check = session.check().clone();
    let record = session.close();
    let text = format!(
        "pinned to CPUs {} ({} counts there), siblings {:?} left idle, 1-minute load {}, warmed {}s",
        cpus.join(","),
        check.pmus.join(","),
        check.siblings,
        check.load_1m,
        check.warm.as_secs()
    );
    Ok(Done {
        json: record,
        text,
        bare: cpus.join(","),
    })
}

/// An A/B's failure: a missing bundle is not found, a held lock or a foreign `--out` a conflict.
fn ab_failure(why: &AbError, input: Value) -> Failure {
    let (exit, suggestion) = match why {
        AbError::Failed(_) => (
            Exit::Failed,
            "fix what the message names, then run it again",
        ),
        AbError::NotFound(_) => (Exit::NotFound, "build a bundle with `ab build`, or name it"),
        AbError::Conflict(_) => (
            Exit::Conflict,
            "wait for the other run or raise --lock-wait, or name another --out",
        ),
        AbError::Permission(_) => (
            Exit::Permission,
            "lower kernel.perf_event_paranoid to 2 or under, or count with --callgrind",
        ),
        AbError::Interrupted(signal) => (Exit::Interrupted(*signal), "run it again"),
    };
    Failure {
        exit,
        message: why.to_string(),
        input,
        suggestion: suggestion.to_owned(),
        retryable: matches!(exit, Exit::Conflict | Exit::Interrupted(_)),
    }
}

/// Takes the lock on `repo`'s checkout, which a command that builds there holds until it ends,
/// waiting up to `wait` for another.
fn hold_checkout(
    tools: &Tools,
    repo: &Path,
    wait: Duration,
    say: &dyn Fn(&str),
) -> Result<FileLock, AbError> {
    let path = Git::new(&tools.git, repo)
        .own_path(CHECKOUT_LOCK)
        .ok_or_else(|| AbError::Failed(format!("git names no directory for {}", repo.display())))?;
    Ok(host::take_lock(&path, wait, &tools.interrupt, say)?)
}

/// How a measured A/B measures: the host check unless `--no-host-check`, which exploratory mode
/// allows and the run record names.
fn measure_of(
    host: &Pinning,
    no_host_check: bool,
    filter: Option<&String>,
    blocks: u16,
) -> Measure {
    Measure {
        filter: filter.cloned(),
        blocks: usize::from(blocks),
        host: (!no_host_check).then(|| Plan {
            cpus: host.cpus.clone(),
            load_ceiling: host::LOAD_CEILING,
            wait: host::WAIT,
            warm: host::WARM,
        }),
        cpus: host.cpus.clone(),
        lock_wait: host.lock_wait,
    }
}

/// A finished run as the command prints it. A failed row fails the command, its run written.
fn report_done(report: &Report, command: &str) -> Result<Done, Failure> {
    let rows: Vec<Value> = report
        .outcome
        .lines
        .iter()
        .zip(&report.outcome.extras)
        .map(|(line, extra)| output::verdict_line(line, extra))
        .collect();
    let table = report.dir.join("table.md");
    if report.outcome.failed > 0 {
        return Err(Failure {
            exit: Exit::Failed,
            message: format!(
                "{} row(s) failed, written to {}",
                report.outcome.failed,
                table.display()
            ),
            input: json!({ "command": command, "run_dir": report.dir }),
            suggestion: "read the failed rows' status, fix what they name, then run it again"
                .to_owned(),
            retryable: false,
        });
    }
    for warning in &report.outcome.warnings {
        eprintln!("{command}: {warning}");
    }
    Ok(Done {
        json: json!({ "run_dir": report.dir, "run": report.record, "rows": rows }),
        text: format!(
            "{}\nrun written to {}",
            output::table(&report.outcome).trim_end(),
            report.dir.display()
        ),
        bare: report.dir.display().to_string(),
    })
}

/// `ab run DIR`: a bundle built before, measured and judged.
fn ab_run_bundle(global: &Global, args: &AbRunBundle) -> Result<Done, Failure> {
    let input = json!({ "command": "ab run", "dir": args.dir });
    let interrupt = Interrupt::install().map_err(|why| {
        ab_failure(
            &AbError::Failed(format!("signal handlers: {why}")),
            input.clone(),
        )
    })?;
    let dir = absolute(&args.dir)
        .map_err(|why| ab_failure(&AbError::Failed(why.to_string()), input.clone()))?;
    let how = measure_of(
        &args.host,
        args.no_host_check,
        args.filter.as_ref(),
        args.blocks,
    );
    let report = ab::run_bundle(&dir, &how, &progress(global, "ab run"), &interrupt)
        .map_err(|why| ab_failure(&why, input.clone()))?;
    report_done(&report, "ab run")
}

/// `ab`: two revisions built into a bundle and measured, or a prebuilt pair measured.
fn ab_exploratory(global: &Global, args: &AbRun) -> Result<Done, Failure> {
    let input = json!({ "command": "ab" });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let progress = progress(global, "ab");
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let tools = Tools::from_env(&interrupt);
    let here =
        std::env::current_dir().map_err(|why| failed(format!("the working directory: {why}")))?;
    let repo = Git::top_level(&tools.git, &here);
    let base_dir = repo.clone().unwrap_or_else(|| here.clone());
    let out = match &args.out {
        Some(out) => absolute(out).map_err(|why| failed(format!("{}: {why}", out.display())))?,
        None => base_dir.join("target").join("bench-harness").join("ab"),
    };
    let how = measure_of(
        &args.host,
        args.no_host_check,
        args.filter.as_ref(),
        args.blocks,
    );
    let report = if let (Some(exe), Some(against)) = (&args.exe, &args.against) {
        let path = |path: &PathBuf| {
            absolute(path).map_err(|why| failed(format!("{}: {why}", path.display())))
        };
        let pair = Prebuilt {
            exe: path(exe)?,
            against: path(against)?,
            runner: args.runner.as_ref().map(path).transpose()?,
            fixtures: args.fixtures.as_ref().map(path).transpose()?,
            proof: args.proof.as_ref().map(path).transpose()?,
            source: args.bench.clone().unwrap_or_else(|| "instr".to_owned()),
            repo: base_dir,
        };
        ab::run_prebuilt(&pair, &out, &how, &progress, &interrupt)
    } else {
        let repo = repo
            .ok_or_else(|| failed(format!("{} isn't inside a git repository", here.display())))?;
        let base = args.base.as_deref().unwrap_or("HEAD");
        // The default directory is this command's own, whatever an earlier run left in it.
        if args.out.is_some() && bundle::foreign(&out) {
            return Err(ab_failure(
                &AbError::Conflict(format!(
                    "{} holds something other than a bundle",
                    out.display()
                )),
                input,
            ));
        }
        let _checkout = hold_checkout(&tools, &repo, how.lock_wait, &progress)
            .map_err(|why| ab_failure(&why, input.clone()))?;
        let request = Request {
            repo: &repo,
            before: base,
            after: args.head.as_deref().unwrap_or(bundle::WORKTREE),
            out: &out,
            build_floor: args.build_floor,
            recheck: args.recheck,
        };
        let built = bundle::build(&tools, &request, &progress);
        if let Some(signal) = interrupt.signal() {
            return Err(ab_failure(&AbError::Interrupted(signal), input.clone()));
        }
        built.map_err(|why| failed(why.0))?;
        ab::run_bundle(&out, &how, &progress, &interrupt)
    }
    .map_err(|why| ab_failure(&why, input.clone()))?;
    report_done(&report, "ab")
}

/// `callgrind`: the working tree, a base and the working tree, or a prebuilt pair, run under
/// Callgrind and shown by function and by source line.
fn callgrind(global: &Global, args: &Callgrind) -> Result<Done, Failure> {
    let input = json!({ "command": "callgrind" });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let tools = Tools::from_env(&interrupt);
    let progress = progress(global, "callgrind");
    let here =
        std::env::current_dir().map_err(|why| failed(format!("the working directory: {why}")))?;
    let repo = Git::top_level(&tools.git, &here);
    let path =
        |path: &PathBuf| absolute(path).map_err(|why| failed(format!("{}: {why}", path.display())));
    let read = match (&args.base, &args.exe, &args.against) {
        (_, Some(exe), Some(against)) => callgrind::Input::Prebuilt {
            base: path(exe)?,
            head: path(against)?,
            runner: args.runner.as_ref().map(path).transpose()?,
            fixtures: args.fixtures.as_ref().map(path).transpose()?,
        },
        (Some(base), _, _) => callgrind::Input::Base(base.clone()),
        _ => callgrind::Input::Tree,
    };
    let root = match (&read, repo) {
        (_, Some(repo)) => repo,
        (callgrind::Input::Prebuilt { .. }, None) => here,
        (_, None) => {
            return Err(failed(format!(
                "{} isn't inside a git repository",
                here.display()
            )));
        }
    };
    let out = match &args.out {
        Some(out) => path(out)?,
        None => root.join("target").join("bench-harness").join("callgrind"),
    };
    let builds = !matches!(read, callgrind::Input::Prebuilt { .. });
    let _checkout = builds
        .then(|| hold_checkout(&tools, &root, args.lock_wait, &progress))
        .transpose()
        .map_err(|why| ab_failure(&why, input.clone()))?;
    let asked = callgrind::Run {
        input: read,
        repo: root,
        out: out.clone(),
        bench: args.bench.clone(),
        filter: args.filter.clone(),
        top: args.top,
        lines: args.lines,
        cpus: args.cpus.clone(),
        lock_wait: args.lock_wait,
    };
    let (report, record) = callgrind::run(&tools, &asked, &progress, &interrupt)
        .map_err(|why| ab_failure(&why, input.clone()))?;
    for warning in &report.warnings {
        eprintln!("callgrind: {warning}");
    }
    let cpus = record["host_check"]["cpus"].clone();
    let pinned: Vec<String> = cpus
        .as_array()
        .map_or_default(|cpus| cpus.iter().map(Value::to_string).collect());
    let mut json = report.json;
    json["out"] = json!(out);
    json["cpus"] = cpus;
    json["host_check"] = record["host_check"].clone();
    json["lock"] = record["lock"].clone();
    Ok(Done {
        json,
        text: format!(
            "{}\n\nPinned to CPUs {}",
            report.text.trim_end(),
            pinned.join(",")
        ),
        bare: out.display().to_string(),
    })
}

/// A usage failure: exit 2, with what to do instead.
fn usage(message: String, input: Value, suggestion: &str) -> Failure {
    Failure {
        exit: Exit::Usage,
        message,
        input,
        suggestion: suggestion.to_owned(),
        retryable: false,
    }
}

/// The CPUs a micro run takes, a shared bench slot's refusal of a timing a usage failure.
fn micro_cpus(pin: Option<usize>, elapsed: bool, input: &Value) -> Result<CpuChoice, Failure> {
    let shared = std::env::var(micro::SHARED_CPU).ok();
    micro::cpus(shared.as_deref(), pin, elapsed).map_err(|why| {
        usage(
            why,
            input.clone(),
            "count instructions, or unset HYPERI_AI_BENCH_CPU",
        )
    })
}

/// `micro count`: raw counts of one arm at each N asked, in one host session.
fn micro_count(global: &Global, args: &MicroCount) -> Result<Done, Failure> {
    let input = json!({ "command": "micro count", "exe": args.exe, "arm": args.arm });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let cpus = micro_cpus(args.pin, false, &input)?;
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let exe =
        absolute(&args.exe).map_err(|why| failed(format!("{}: {why}", args.exe.display())))?;
    let events = if args.callgrind {
        Vec::new()
    } else {
        args.events.split(',').map(str::to_owned).collect()
    };
    let ask = count::Ask {
        exe: &exe,
        arm: &args.arm,
        iterations: &args.iterations,
        events,
        tcache: args.tcache,
        cpus,
        lock_wait: args.lock_wait,
    };
    let (counted, record) = count::run(&ask, &progress(global, "micro count"), &interrupt)
        .map_err(|why| ab_failure(&why, input.clone()))?;
    let line = |counted: &count::Counted| {
        let counts: Vec<String> = counted
            .counts
            .iter()
            .map(|(event, count)| format!("{event} {count}"))
            .collect();
        format!("{} {}", counted.n, counts.join(" "))
    };
    let bare: Vec<String> = counted
        .iter()
        .map(|counted| {
            counted
                .counts
                .first()
                .map_or_default(|(_, count)| count.to_string())
        })
        .collect();
    Ok(Done {
        json: json!({
            "exe": exe, "arm": args.arm,
            "counts": counted.iter().map(count::Counted::json).collect::<Vec<_>>(),
            "host_check": record["host_check"], "lock": record["lock"],
        }),
        text: counted.iter().map(line).collect::<Vec<_>>().join("\n"),
        bare: bare.join("\n"),
    })
}

/// `micro list`: the arms an example has.
fn micro_list(args: &MicroList) -> Result<Done, Failure> {
    let input = json!({ "command": "micro list", "exe": args.exe });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let exe =
        absolute(&args.exe).map_err(|why| failed(format!("{}: {why}", args.exe.display())))?;
    let arms = micro::arms(&exe, &interrupt).map_err(|why| ab_failure(&why, input.clone()))?;
    Ok(Done {
        json: json!({ "exe": exe, "arms": arms }),
        text: arms.join("\n"),
        bare: arms.join("\n"),
    })
}

/// `micro ab`: an estimate an iteration for each arm of one build or two, B judged against A.
fn micro_ab(global: &Global, args: &MicroAb) -> Result<Done, Failure> {
    let input = json!({ "command": "micro ab", "example": args.example });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let cpus = micro_cpus(args.pin, args.elapsed, &input)?;
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let tools = Tools::from_env(&interrupt);
    let progress = progress(global, "micro ab");
    let here =
        std::env::current_dir().map_err(|why| failed(format!("the working directory: {why}")))?;
    let found = Git::top_level(&tools.git, &here);
    let path =
        |path: &PathBuf| absolute(path).map_err(|why| failed(format!("{}: {why}", path.display())));
    let builds = match (&args.base, &args.exe, args.control) {
        (Some(base), _, _) => micro::ab::Builds::Base(base.clone()),
        (_, Some(exe), _) => micro::ab::Builds::Prebuilt {
            exe: path(exe)?,
            against: args.against.as_ref().map(path).transpose()?,
        },
        (_, _, true) => micro::ab::Builds::Control,
        _ => micro::ab::Builds::Tree,
    };
    let two_builds = matches!(
        builds,
        micro::ab::Builds::Base(_) | micro::ab::Builds::Control
    );
    let repo = match found {
        Some(repo) => repo,
        None if two_builds => {
            return Err(failed(format!(
                "{} isn't inside a git repository",
                here.display()
            )));
        }
        None => here,
    };
    let _checkout = two_builds
        .then(|| hold_checkout(&tools, &repo, args.lock_wait, &progress))
        .transpose()
        .map_err(|why| ab_failure(&why, input.clone()))?;
    let measure = if args.elapsed {
        perf_stat::Measure::Elapsed
    } else if args.callgrind {
        perf_stat::Measure::Callgrind
    } else {
        perf_stat::Measure::Instructions
    };
    let ask = micro::ab::Ask {
        example: args.example.clone(),
        package: args.package.clone(),
        features: args.features.clone(),
        arms: args.arms.clone(),
        builds,
        measure,
        side: args.side,
        n: args.iterations,
        repeats: usize::from(args.repeats),
        seconds: args.seconds,
        tcache: args.tcache,
        cpus,
        warmup: args.warmup.unwrap_or_default(),
        raw: args.raw,
        lock_wait: args.lock_wait,
        repo,
    };
    let (report, record) = micro::ab::run(&tools, &ask, &progress, &interrupt)
        .map_err(|why| ab_failure(&why, input.clone()))?;
    let mut json = report.json;
    json["host_check"] = record["host_check"].clone();
    json["lock"] = record["lock"].clone();
    if let Some(why) = report.void {
        return Err(Failure {
            exit: Exit::Failed,
            message: why,
            input: json,
            suggestion: "find what a rebuild of the same tree moves before reading a change"
                .to_owned(),
            retryable: false,
        });
    }
    Ok(Done {
        json,
        text: report.text.trim_end().to_owned(),
        bare: report.text.trim_end().to_owned(),
    })
}

/// `micro pgo`: a bench target built through PGO, and BOLT on request.
fn micro_pgo(args: &MicroPgo) -> Result<Done, Failure> {
    let input = json!({ "command": "micro pgo", "bench": args.bench });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let tools = Tools::from_env(&interrupt);
    let here =
        std::env::current_dir().map_err(|why| failed(format!("the working directory: {why}")))?;
    let ask = micro::pgo::Ask {
        bench: args.bench.clone(),
        package: args.package.clone(),
        features: args.features.clone(),
        bolt: args.bolt,
        baseline: args.baseline,
        profile_time: args.profile_time,
        run: args.run,
        repo: Git::top_level(&tools.git, &here).unwrap_or(here),
    };
    let exe = micro::pgo::build(&tools.cargo, &ask, &interrupt)
        .map_err(|why| ab_failure(&why, input.clone()))?;
    Ok(Done {
        json: json!({ "exe": exe }),
        text: exe.display().to_string(),
        bare: exe.display().to_string(),
    })
}

/// `path` made absolute with its `.` and `..` resolved by name, as Python's `os.path.abspath` does.
pub(crate) fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    Ok(clean)
}

/// `ab build`: the repo holding the working directory, built into `--out`.
fn ab_build(global: &Global, build: &AbBuild) -> Result<Done, Failure> {
    let input = json!({ "command": "ab build", "before": build.before, "after": build.after });
    let failed = |why: String| ab_failure(&AbError::Failed(why), input.clone());
    let interrupt =
        Interrupt::install().map_err(|why| failed(format!("signal handlers: {why}")))?;
    let tools = Tools::from_env(&interrupt);
    let here =
        std::env::current_dir().map_err(|why| failed(format!("the working directory: {why}")))?;
    let repo = Git::top_level(&tools.git, &here)
        .ok_or_else(|| failed(format!("{} isn't inside a git repository", here.display())))?;
    let out =
        absolute(&build.out).map_err(|why| failed(format!("{}: {why}", build.out.display())))?;
    let repo_name = bundle::name_of(&repo);
    if !build.force
        && let Some(why) = bundle::holds_another(&out, &repo_name, &build.before, &build.after)
    {
        return Err(Failure {
            exit: Exit::Conflict,
            message: why,
            input: json!({ "command": "ab build", "out": out }),
            suggestion: "pass --force to replace it, or name another --out".to_owned(),
            retryable: false,
        });
    }
    let request = Request {
        repo: &repo,
        before: &build.before,
        after: &build.after,
        out: &out,
        build_floor: build.build_floor,
        recheck: build.recheck,
    };
    let sides = if build.dry_run {
        bundle::plan(&tools, &request)
    } else {
        let progress = progress(global, "ab build");
        let _checkout = hold_checkout(&tools, &repo, host::WAIT, &progress)
            .map_err(|why| ab_failure(&why, input.clone()))?;
        bundle::build(&tools, &request, &progress)
    };
    if let Some(signal) = interrupt.signal() {
        return Err(ab_failure(&AbError::Interrupted(signal), input));
    }
    let sides = sides.map_err(|why| failed(why.0))?;
    let listed: Vec<Value> = sides
        .iter()
        .map(|side| {
            json!({
                "name": side.name, "rev": side.rev, "commit": side.commit, "src_dir": side.src_dir,
                "overlay_to": side.overlay_to, "generated_lock": !side.generated_lock.is_empty(),
                "dirty": side.snapshot.as_ref().map(|snapshot| snapshot.dirty),
            })
        })
        .collect();
    let verb = if build.dry_run {
        "would build"
    } else {
        "built"
    };
    let mut lines = vec![format!(
        "{verb} {} side(s) into {}",
        sides.len(),
        out.display()
    )];
    lines.extend(sides.iter().map(|side| {
        let short = side.commit.get(..12).unwrap_or(&side.commit);
        format!("  {:<15} {} {short}", side.name, side.rev)
    }));
    Ok(Done {
        json: json!({ "out": out, "dry_run": build.dry_run, "sides": listed }),
        text: lines.join("\n"),
        bare: out.display().to_string(),
    })
}

/// The arguments with the `bench-harness` cargo adds when it runs `cargo bench-harness` taken out,
/// so the binary runs the same either way.
#[must_use]
pub fn arguments(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<OsString> = args.into_iter().collect();
    if args.get(1).is_some_and(|arg| arg == "bench-harness") {
        args.remove(1);
    }
    args
}

/// The whole command: parse, run, report and exit. Help and version exit 0, and bad usage 2.
pub fn main(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let cli = match Cli::try_parse_from(arguments(args)) {
        Ok(cli) => cli,
        Err(why) => {
            why.print().ok();
            return ExitCode::from(u8::try_from(why.exit_code()).unwrap_or(2));
        }
    };
    let output = cli.global.output.unwrap_or_else(|| {
        if std::io::stdout().is_terminal() {
            Output::Text
        } else {
            Output::Json
        }
    });
    let ran = if let Command::Remote(args) = &cli.command {
        match remote::relay(&cli.global, args, output) {
            Ok(remote::Outcome::Relayed { stdout, code }) => {
                let mut out = std::io::stdout().lock();
                out.write_all(&stdout).and_then(|()| out.flush()).ok();
                return ExitCode::from(code);
            }
            Ok(remote::Outcome::Planned(done)) => Ok(done),
            Err(failure) => Err(failure),
        }
    } else {
        run(&cli)
    };
    match ran {
        Ok(done) => {
            match (cli.global.quiet, output) {
                (true, _) => println!("{}", done.bare),
                (false, Output::Json) => println!("{}", done.json),
                (false, Output::Text) => println!("{}", done.text),
            }
            ExitCode::SUCCESS
        }
        Err(failure) => {
            match output {
                Output::Json => println!("{}", failure.json()),
                Output::Text => {
                    eprintln!(
                        "cargo bench-harness: {}\n  {}",
                        failure.message, failure.suggestion
                    );
                }
            }
            ExitCode::from(failure.exit.code())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    use clap::error::ErrorKind;

    use super::*;

    fn parse(line: &str) -> Result<Cli, ErrorKind> {
        let args = std::iter::once("cargo-bench-harness").chain(line.split_whitespace());
        Cli::try_parse_from(arguments(args.map(OsString::from))).map_err(|why| why.kind())
    }

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    /// `--help` lists every subcommand, a child's help lists its own, and the exit codes are there.
    #[test]
    fn help_lists_every_subcommand_and_the_exit_codes() {
        let help = |path: &[&str]| {
            let mut command = Cli::command();
            for name in path {
                command = command.find_subcommand(name).expect("a subcommand").clone();
            }
            command.render_long_help().to_string()
        };
        let top = help(&[]);
        for name in [
            "ab",
            "host",
            "callgrind",
            "micro",
            "remote",
            "Exit codes:",
            "--output",
        ] {
            assert!(top.contains(name), "{name} in {top}");
        }
        let children: [(&[&str], &[&str]); 6] = [
            (
                &["ab"],
                &["build", "--base", "--exe", "--build-floor", "--lock-wait"],
            ),
            (&["host"], &["check"]),
            (
                &["callgrind"],
                &["--base", "--against", "--top", "--lines", "--lock-wait"],
            ),
            (&["micro"], &["count", "list", "ab", "pgo"]),
            (&["micro", "ab"], &["--repeats", "--raw", "--control"]),
            (&["remote"], &["--host", "--dry-run"]),
        ];
        for (path, names) in children {
            let text = help(path);
            for name in names {
                assert!(text.contains(name), "{name} in {path:?}: {text}");
            }
        }
    }

    #[test]
    fn each_subcommand_parses_its_flags_and_refuses_a_wrong_mix() {
        let cases: [(&str, Result<(), ErrorKind>); 41] = [
            (
                "host check --cpus 0 --warm 0 --wait 90 --lock-wait 1h",
                Ok(()),
            ),
            ("host check --warm 5d", Err(ErrorKind::ValueValidation)),
            ("ab --base v1 --cpus 0,0", Err(ErrorKind::ValueValidation)),
            ("bench-harness ab --base v1", Ok(())),
            (
                "ab --base v1 --cpus 0,2 --no-host-check --lock-wait 5m",
                Ok(()),
            ),
            // The bench: block names a build's package, features and targets.
            ("ab --base v1 -p pkg", Err(ErrorKind::UnknownArgument)),
            (
                "ab --base v1 --bench instr",
                Err(ErrorKind::MissingRequiredArgument),
            ),
            ("ab --exe a --against b --bench instr", Ok(())),
            (
                "micro ab instr_csv --exe a --against b --arms x,y --side --pin 0",
                Ok(()),
            ),
            (
                "ab --base v1 --head v2 --filter *::a --build-floor --recheck",
                Ok(()),
            ),
            ("ab --exe a --against b --runner r", Ok(())),
            ("ab", Err(ErrorKind::MissingRequiredArgument)),
            (
                "ab --base v1 --exe a --against b",
                Err(ErrorKind::ArgumentConflict),
            ),
            ("ab --exe a", Err(ErrorKind::MissingRequiredArgument)),
            // A prebuilt pair has no source to rebuild for a floor, and names its own head.
            (
                "ab --exe a --against b --build-floor",
                Err(ErrorKind::ArgumentConflict),
            ),
            (
                "ab --exe a --against b --head v2",
                Err(ErrorKind::ArgumentConflict),
            ),
            ("ab --head v2", Err(ErrorKind::MissingRequiredArgument)),
            (
                "ab --base v1 --recheck",
                Err(ErrorKind::MissingRequiredArgument),
            ),
            ("ab build --before v1 --out bundle -n", Ok(())),
            (
                "ab build --out bundle",
                Err(ErrorKind::MissingRequiredArgument),
            ),
            ("host check --cpus 0,2 --load-ceiling 0.2", Ok(())),
            ("callgrind", Ok(())),
            (
                "callgrind --base v1 --exe a --against b",
                Err(ErrorKind::ArgumentConflict),
            ),
            (
                "callgrind --exe a --against b --runner r --fixtures f --out o --lock-wait 5m --top 3",
                Ok(()),
            ),
            (
                "callgrind --base v1 --runner r",
                Err(ErrorKind::MissingRequiredArgument),
            ),
            ("callgrind --exe a", Err(ErrorKind::MissingRequiredArgument)),
            ("micro count exe arm 100 --pin 0", Ok(())),
            (
                "micro count exe arm 0 100 400 2000 --events cycles:u",
                Ok(()),
            ),
            (
                "micro count exe arm",
                Err(ErrorKind::MissingRequiredArgument),
            ),
            (
                "micro count exe arm 100 --callgrind --events cycles:u",
                Err(ErrorKind::ArgumentConflict),
            ),
            ("micro ab instr_csv --n 20 --repeats 3 --raw", Ok(())),
            (
                "micro ab instr_csv --callgrind --elapsed",
                Err(ErrorKind::ArgumentConflict),
            ),
            (
                "micro ab instr_csv --callgrind --side",
                Err(ErrorKind::ArgumentConflict),
            ),
            (
                "micro ab instr_csv --repeats 0",
                Err(ErrorKind::ValueValidation),
            ),
            (
                "micro ab instr_csv --elapsed --warmup 45 --seconds 0.5",
                Ok(()),
            ),
            (
                "micro ab instr_csv --elapsed --warmup inf",
                Err(ErrorKind::ValueValidation),
            ),
            ("micro pgo lines -p grippo --bolt --baseline --run", Ok(())),
            (
                "micro ab instr_csv --base v1 --control",
                Err(ErrorKind::ArgumentConflict),
            ),
            ("remote --host quiet -- ab --base v1", Ok(())),
            (
                "remote --host quiet",
                Err(ErrorKind::MissingRequiredArgument),
            ),
            ("frobnicate", Err(ErrorKind::InvalidSubcommand)),
        ];
        for (line, want) in cases {
            assert_eq!(parse(line).map(|_| ()), want, "{line}");
        }
        let Ok(Cli {
            global,
            command: Command::Remote(remote),
        }) = parse("-o json remote --host quiet -- micro count exe arm 10")
        else {
            panic!("a remote command");
        };
        assert_eq!(global.output, Some(Output::Json));
        assert_eq!(remote.args.len(), 5, "{:?}", remote.args);
        assert_eq!(parse("-V").map(|_| ()), Err(ErrorKind::DisplayVersion));
    }

    /// A failure is data: its exit code, `error_type` and the command named. `remote` relays its
    /// subcommand's output, so `run` refuses it as usage.
    #[test]
    fn a_failure_is_structured_and_names_its_exit() {
        let cli = parse("remote --host quiet -- ab --base v1").expect("a parsed command");
        let failure = run(&cli).expect_err("relayed from main");
        assert_eq!(failure.exit.code(), 2);
        let shown = failure.json();
        assert_eq!(
            (
                &shown["error_type"],
                &shown["input"]["command"],
                &shown["retryable"]
            ),
            (&json!("usage"), &json!("remote"), &json!(false))
        );
        let codes: Vec<(u8, &str)> = [
            Exit::Failed,
            Exit::Usage,
            Exit::NotFound,
            Exit::Permission,
            Exit::Conflict,
            Exit::Interrupted(15),
            Exit::Transport,
        ]
        .map(|exit| (exit.code(), exit.error_type()))
        .into();
        assert_eq!(
            codes,
            [
                (1, "failed"),
                (2, "usage"),
                (3, "not_found"),
                (4, "permission"),
                (5, "conflict"),
                (143, "interrupted"),
                (1, "transport")
            ]
        );
    }
}
