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
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::ab::{self, Measure, Prebuilt, Report};
use crate::block::{self, FileName};
use crate::bundle::{self, Request, Tools, out};
use crate::error::{Error, at};
use crate::git::Git;
use crate::group::Interrupt;
use crate::host::{self, CpuChoice, Plan, Session};
use crate::lock::parse_duration;
use crate::micro::{self, perf_stat};
use crate::run::output;
use crate::work;

const EXIT_CODES: &str = "\
Exit codes:
  0  done, whatever its verdicts say, a run that warns included (unconfirmed, below the floor,
     filtered)
  1  the run failed
  2  usage
  3  not found: a bundle, a side or a revision
  4  permission: perf may not count here
  5  conflict: another run held the host past --lock-wait, or --out holds another bundle, or
     anything but this command's own output
  128+n  stopped by signal n, after its children's process groups were killed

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
    /// Bare values only on stdout, for piping
    #[arg(short, long, global = true)]
    pub quiet: bool,
    /// Output format, text on a terminal and json elsewhere by default
    #[arg(short, long, value_enum, global = true)]
    pub output: Option<Output>,
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// What stdout carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Output {
    /// One JSON document.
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
    /// One primitive against its alternative, in a micro example
    #[command(subcommand)]
    Micro(Micro),
}

/// `ab`: an exploratory A/B, or `ab build` for a portable bundle.
#[derive(Debug, Args)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    group(ArgGroup::new("input").required(true).multiple(false))
)]
pub struct Ab {
    /// `build` or `run`, else both.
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

/// How a measured A/B reads.
#[derive(Debug, Args)]
pub struct Reading {
    /// The ABBA blocks, each two reads a side
    #[arg(long, value_name = "N", default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..))]
    pub blocks: u16,
    /// The arms shown, a `GUNGRAUN_FILTER` pattern. Their controls are measured too
    #[arg(long, value_name = "PATTERN")]
    pub filter: Option<String>,
    /// The CPUs to pin to, else two physical cores picked from /sys
    #[arg(long, value_name = "LIST", default_value = "auto", value_parser = host::parse_cpus)]
    pub cpus: CpuChoice,
    /// How long to wait for the host lock, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
    /// Measure without the host check, which the run records
    #[arg(long)]
    pub no_host_check: bool,
}

impl Reading {
    /// The run's settings. Without the host check only named CPUs are pinned to.
    fn measure(&self) -> Measure {
        let plan = match &self.cpus {
            CpuChoice::Auto if self.no_host_check => Plan::pin_only(CpuChoice::Unpinned),
            cpus if self.no_host_check => Plan::pin_only(cpus.clone()),
            cpus => Plan::full(cpus.clone()),
        };
        Measure {
            filter: self.filter.clone(),
            blocks: usize::from(self.blocks),
            plan,
            lock_wait: self.lock_wait,
        }
    }
}

/// `ab run`.
#[derive(Debug, Args)]
pub struct AbRunBundle {
    /// The bundle directory
    pub dir: PathBuf,
    /// How it reads.
    #[command(flatten)]
    pub reading: Reading,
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
    /// The directory the run is written in, under runs, else target/bench-harness/ab in the project
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// A prebuilt pair's bench target
    #[arg(long, value_name = "TARGET", requires = "exe", default_value = "instr", value_parser = file_name)]
    pub bench: FileName,
    /// Rebuild the base twice more for a build floor, without which no win is claimed
    #[arg(long, conflicts_with = "exe")]
    pub build_floor: bool,
    /// Rebuild both sides once more to settle a row near its build floor
    #[arg(long, requires = "build_floor")]
    pub recheck: bool,
    /// How it reads.
    #[command(flatten)]
    pub reading: Reading,
}

/// A duration flag: `90`, `90s`, `15m` or `1h`.
fn duration(text: &str) -> Result<Duration, String> {
    parse_duration(text).ok_or_else(|| format!("{text:?} isn't a duration such as 90s, 15m or 1h"))
}

fn file_name(text: &str) -> Result<FileName, String> {
    text.to_owned().try_into()
}

/// Seconds from 0 to a day, such as 0.5.
fn seconds(text: &str) -> Result<f64, String> {
    text.parse::<f64>()
        .ok()
        .filter(|seconds| (0.0..=86_400.0).contains(seconds))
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
    #[arg(long, value_name = "LOAD", default_value_t = host::LOAD_CEILING)]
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

/// `micro`.
#[derive(Debug, Subcommand)]
pub enum Micro {
    /// One raw count of an arm at N iterations, as JSON
    Count(MicroCount),
    /// The arms a micro example has
    List(MicroList),
    /// A micro A/B, or with --raw each repeat's figures
    Ab(MicroAb),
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
    #[arg(long, value_name = "COUNT", default_value_t = micro::TCACHE)]
    pub tcache: u32,
    /// The perf events, comma-separated
    #[arg(long, value_name = "EVENTS", default_value = perf_stat::INSTRUCTIONS)]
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
    #[arg(long, group = "against_what", conflicts_with = "raw")]
    pub control: bool,
    /// Elapsed time in place of instructions
    #[arg(long)]
    pub elapsed: bool,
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
    #[arg(long, value_name = "COUNT", default_value_t = micro::TCACHE)]
    pub tcache: u32,
    /// The CPU to pin to, else the host check's pick
    #[arg(long, value_name = "CPU")]
    pub pin: Option<usize>,
    /// Seconds of runs of A's first arm before timing, with --elapsed
    #[arg(long, value_name = "SECONDS", default_value_t = 0.0, value_parser = seconds)]
    pub warmup: f64,
    /// Each repeat's full-precision figures, and no verdict
    #[arg(long)]
    pub raw: bool,
    /// How long to wait for the host lock, such as 15m
    #[arg(long, value_name = "DURATION", default_value = "15m", value_parser = duration)]
    pub lock_wait: Duration,
}

impl Command {
    /// The subcommand's name, for a failure that names it.
    const fn name(&self) -> &'static str {
        match self {
            Self::Ab(Ab { command: None, .. }) => "ab",
            Self::Ab(Ab {
                command: Some(AbCommand::Build(_)),
                ..
            }) => "ab build",
            Self::Ab(Ab {
                command: Some(AbCommand::Run(_)),
                ..
            }) => "ab run",
            Self::Host(Host::Check(_)) => "host check",
            Self::Micro(Micro::Count(_)) => "micro count",
            Self::Micro(Micro::List(_)) => "micro list",
            Self::Micro(Micro::Ab(_)) => "micro ab",
        }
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
    /// Why the run failed, for one that finished and was written.
    pub failed: Option<String>,
}

/// What every subcommand runs with.
struct Context {
    command: &'static str,
    quiet: bool,
    interrupt: Interrupt,
    here: PathBuf,
}

impl Context {
    /// Prints a line of progress on stderr, none under `--quiet`.
    fn say(&self, line: &str) {
        if !self.quiet {
            eprintln!("{}: {line}", self.command);
        }
    }

    fn tools(&self) -> Tools {
        Tools::from_env(&self.interrupt)
    }

    /// The repository holding the working directory.
    fn repo(&self, tools: &Tools) -> Result<PathBuf, Error> {
        Git::top_level(&tools.git, &self.here).ok_or_else(|| {
            Error::Usage(format!(
                "{} isn't inside a git repository",
                self.here.display()
            ))
        })
    }

    /// The root of the cargo workspace holding the working directory. Where `repo` doesn't hold
    /// that root, the nearest directory up in `repo` with a `Cargo.toml`, else `repo`.
    fn project(&self, tools: &Tools, repo: &Path) -> Result<PathBuf, Error> {
        let root = tools.cargo_in(&self.here, None).root(repo)?;
        let nearest = || {
            let mut up = self
                .here
                .ancestors()
                .take_while(|dir| dir.starts_with(repo));
            let found = up.find(|dir| dir.join("Cargo.toml").is_file());
            found.unwrap_or(repo).to_path_buf()
        };
        Ok(root
            .filter(|root| root.starts_with(repo))
            .unwrap_or_else(nearest))
    }
}

/// Runs the parsed command.
///
/// # Errors
///
/// The command didn't finish. A run that finished and failed is a [`Done`] that says so.
pub fn run(cli: &Cli) -> Result<Done, Error> {
    let cx = Context {
        command: cli.command.name(),
        quiet: cli.quiet,
        interrupt: Interrupt::install()
            .map_err(|why| Error::from_io(why).context("signal handlers"))?,
        here: std::env::current_dir()
            .map_err(|why| Error::from_io(why).context("the working directory"))?,
    };
    match &cli.command {
        Command::Ab(Ab { command: None, run }) => ab_exploratory(&cx, run),
        Command::Ab(Ab {
            command: Some(AbCommand::Build(args)),
            ..
        }) => ab_build(&cx, args),
        Command::Ab(Ab {
            command: Some(AbCommand::Run(args)),
            ..
        }) => ab_run(&cx, args),
        Command::Host(Host::Check(args)) => host_check(&cx, args),
        Command::Micro(Micro::Count(args)) => micro_count(&cx, args),
        Command::Micro(Micro::List(args)) => micro_list(&cx, args),
        Command::Micro(Micro::Ab(args)) => micro_ab(&cx, args),
    }
}

/// `host check`: the check a run here makes, under the host lock, with nothing measured.
fn host_check(cx: &Context, args: &HostCheck) -> Result<Done, Error> {
    let plan = Plan {
        cpus: args.cpus.clone(),
        load_ceiling: Some(args.load_ceiling),
        wait: args.wait,
        warm: args.warm,
    };
    let session = Session::open(args.lock_wait, &plan, &cx.interrupt, &|line| cx.say(line))?;
    let check = &session.check;
    let cpus: Vec<String> = check.cpus.iter().map(usize::to_string).collect();
    let cpus = cpus.join(",");
    let text = format!(
        "pinned to CPUs {cpus} ({} counts there), siblings {:?} left idle, 1-minute load {}, warmed {}s",
        check.pmu, check.siblings, check.load_1m, check.warm_seconds
    );
    Ok(Done {
        json: session.close(),
        text,
        bare: cpus,
        failed: None,
    })
}

/// A finished run as the command prints it. A failed row fails the command, its run written.
fn report_done(cx: &Context, report: &Report) -> Done {
    let outcome = &report.outcome;
    for warning in &outcome.warnings {
        eprintln!("{}: {warning}", cx.command);
    }
    let rows: Vec<Value> = outcome.rows.iter().map(output::verdict_line).collect();
    let dir = report.dir.display();
    Done {
        json: json!({ "run_dir": report.dir, "run": report.record, "rows": rows }),
        text: format!(
            "{}\nrun written to {dir}",
            output::table(&outcome.rows).trim_end()
        ),
        bare: dir.to_string(),
        failed: (outcome.failed() > 0)
            .then(|| format!("{} row(s) failed, written to {dir}", outcome.failed())),
    }
}

/// `ab run DIR`: a bundle built before, measured and judged.
fn ab_run(cx: &Context, args: &AbRunBundle) -> Result<Done, Error> {
    let (dir, how, work) = (absolute(&args.dir)?, args.reading.measure(), work::fresh()?);
    let places = (dir.as_path(), work.path(), dir.as_path());
    let report = ab::run_bundle(places, &how, &|line| cx.say(line), &cx.interrupt)?;
    Ok(report_done(cx, &report))
}

/// `ab`: two revisions built and measured, or a prebuilt pair measured, the run alone kept.
fn ab_exploratory(cx: &Context, args: &AbRun) -> Result<Done, Error> {
    let tools = cx.tools();
    let say = |line: &str| cx.say(line);
    let how = args.reading.measure();
    let work = work::fresh()?;
    let out_in = |root: &Path| -> Result<PathBuf, Error> {
        let unnamed = || Ok(root.join("target").join("bench-harness").join("ab"));
        let out = args.out.as_deref().map_or_else(unnamed, absolute)?;
        out::check(&out)?;
        Ok(out)
    };
    if let (Some(exe), Some(against)) = (&args.exe, &args.against) {
        let given = |path: &Option<PathBuf>| path.as_deref().map(absolute).transpose();
        let repo = cx.repo(&tools).unwrap_or_else(|_| cx.here.clone());
        // A prebuilt pair is measured without cargo, so its block is the nearest one up to the top.
        let up = cx.here.ancestors().take_while(|dir| dir.starts_with(&repo));
        let block = block::load(&up.collect::<Vec<_>>())?;
        let block = block.map(|(dir, block)| (dir.to_path_buf(), block));
        let out = out_in(block.as_ref().map_or(&repo, |(dir, _)| dir))?;
        let pair = Prebuilt {
            exe: absolute(exe)?,
            against: absolute(against)?,
            runner: given(&args.runner)?,
            fixtures: given(&args.fixtures)?,
            proof: given(&args.proof)?,
            source: args.bench.clone(),
            block,
        };
        let targets = pair.targets(work.path())?;
        let report = ab::measure(targets, &out, &how, &say, &cx.interrupt)?;
        return Ok(report_done(cx, &report));
    }
    let repo = cx.repo(&tools)?;
    let project = cx.project(&tools, &repo)?;
    let out = out_in(&project)?;
    let request = Request {
        repo: &repo,
        project: &project,
        before: args.base.as_deref().unwrap_or("HEAD"),
        after: args.head.as_deref().unwrap_or(bundle::WORKTREE),
        out: &out,
        build_floor: args.build_floor,
        recheck: args.recheck,
    };
    let built = work.path().join("bundle");
    bundle::build_into(&tools, &request, &built, &say)?;
    let places = (built.as_path(), work.path(), out.as_path());
    let report = ab::run_bundle(places, &how, &say, &cx.interrupt)?;
    Ok(report_done(cx, &report))
}

/// The CPUs a micro run takes, a shared bench slot's refusal of a timing a usage failure.
fn micro_cpus(pin: Option<usize>, elapsed: bool) -> Result<CpuChoice, Error> {
    let shared = std::env::var(micro::SHARED_CPU).ok();
    micro::cpus(shared.as_deref(), pin, elapsed).map_err(Error::Usage)
}

/// `micro count`: raw counts of one arm at each N asked, in one host session.
fn micro_count(cx: &Context, args: &MicroCount) -> Result<Done, Error> {
    let exe = absolute(&args.exe)?;
    let ask = micro::Ask {
        exe: &exe,
        arm: &args.arm,
        iterations: &args.iterations,
        events: args.events.split(',').map(str::to_owned).collect(),
        tcache: args.tcache,
        cpus: micro_cpus(args.pin, false)?,
        lock_wait: args.lock_wait,
    };
    let (counted, record) = micro::count(&ask, &|line| cx.say(line), &cx.interrupt)?;
    let (mut text, mut bare) = (Vec::new(), Vec::new());
    for (n, counts) in &counted {
        let shown: Vec<String> = counts
            .iter()
            .map(|(event, count)| format!("{event} {count}"))
            .collect();
        text.push(format!("{n} {}", shown.join(" ")));
        bare.push(
            counts
                .first()
                .map_or_default(|(_, count)| count.to_string()),
        );
    }
    let counts: Vec<Value> = counted.iter().map(micro::count_json).collect();
    Ok(Done {
        json: json!({
            "exe": exe, "arm": args.arm, "counts": counts,
            "host_check": record["host_check"], "lock": record["lock"],
        }),
        text: text.join("\n"),
        bare: bare.join("\n"),
        failed: None,
    })
}

/// `micro list`: the arms an example has.
fn micro_list(cx: &Context, args: &MicroList) -> Result<Done, Error> {
    let exe = absolute(&args.exe)?;
    let arms = micro::arms(&exe, &cx.interrupt)?;
    Ok(Done {
        json: json!({ "exe": exe, "arms": arms }),
        text: arms.join("\n"),
        bare: arms.join("\n"),
        failed: None,
    })
}

/// `micro ab`: an estimate an iteration for each arm of one build or two, B judged against A.
fn micro_ab(cx: &Context, args: &MicroAb) -> Result<Done, Error> {
    use micro::ab::Builds;
    let tools = cx.tools();
    let builds = match (&args.base, &args.exe, args.control) {
        (Some(base), _, _) => Builds::Base(base.clone()),
        (_, Some(exe), _) => Builds::Prebuilt {
            exe: absolute(exe)?,
            against: args.against.as_deref().map(absolute).transpose()?,
        },
        (_, _, true) => Builds::Control,
        _ => Builds::Tree,
    };
    let two_builds = matches!(builds, Builds::Base(_) | Builds::Control);
    let repo = match cx.repo(&tools) {
        Err(_) if !two_builds => cx.here.clone(),
        found => found?,
    };
    // Nothing reads a prebuilt pair's project, so cargo isn't asked for one.
    let project = match builds {
        Builds::Prebuilt { .. } => repo.clone(),
        _ => cx.project(&tools, &repo)?,
    };
    let ask = micro::ab::Ask {
        example: args.example.clone(),
        package: args.package.clone(),
        features: args.features.clone(),
        arms: args.arms.clone(),
        builds,
        measure: if args.elapsed {
            perf_stat::Measure::Elapsed
        } else {
            perf_stat::Measure::Instructions
        },
        side: args.side,
        n: args.iterations,
        repeats: usize::from(args.repeats),
        seconds: args.seconds,
        tcache: args.tcache,
        cpus: micro_cpus(args.pin, args.elapsed)?,
        warmup: args.warmup,
        raw: args.raw,
        lock_wait: args.lock_wait,
        project,
        repo,
    };
    let (report, record) = micro::ab::run(&tools, &ask, &|line| cx.say(line))?;
    let mut json = report.json;
    json["host_check"] = record["host_check"].clone();
    json["lock"] = record["lock"].clone();
    let text = report.text.trim_end().to_owned();
    Ok(Done {
        json,
        bare: text.clone(),
        text,
        failed: report.void,
    })
}

/// `path` made absolute with its `.` and `..` resolved.
pub(crate) fn absolute(path: &Path) -> Result<PathBuf, Error> {
    let mut clean = PathBuf::new();
    for part in std::path::absolute(path).map_err(at(path))?.components() {
        match part {
            // The parent of what a link leads to, as the kernel has it, never of the link.
            Component::ParentDir => {
                clean = std::fs::canonicalize(&clean).unwrap_or(clean);
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other),
        }
    }
    Ok(clean)
}

/// `ab build`: the project holding the working directory, built into `--out`.
fn ab_build(cx: &Context, args: &AbBuild) -> Result<Done, Error> {
    let tools = cx.tools();
    let repo = cx.repo(&tools)?;
    let project = cx.project(&tools, &repo)?;
    let out = absolute(&args.out)?;
    let request = Request {
        repo: &repo,
        project: &project,
        before: &args.before,
        after: &args.after,
        out: &out,
        build_floor: args.build_floor,
        recheck: args.recheck,
    };
    out::check(&out)?;
    if !args.force && bundle::holds_another(&out, &request) {
        return Err(Error::Conflict(format!(
            "{} holds another bundle: pass --force to replace it",
            out.display()
        )));
    }
    let (verb, sides) = if args.dry_run {
        let work = work::fresh()?;
        ("would build", bundle::plan(&tools, &request, work.path())?)
    } else {
        let sides = bundle::build(&tools, &request, &|line| cx.say(line))?;
        ("built", sides)
    };
    let mut text = format!("{verb} {} side(s) into {}", sides.len(), out.display());
    let mut listed = Vec::new();
    for side in &sides {
        let short = side.commit.get(..12).unwrap_or(&side.commit);
        let _ = write!(text, "\n  {:<15} {} {short}", side.name, side.rev);
        listed.push(json!({
            "name": side.name, "rev": side.rev, "commit": side.commit,
            "overlay_to": side.overlay_to, "lockfile": side.lock.as_ref().map(|(_, origin)| origin),
            "dirty": side.snapshot.as_ref().map(|snapshot| snapshot.dirty),
        }));
    }
    Ok(Done {
        json: json!({ "out": out, "dry_run": args.dry_run, "sides": listed }),
        text,
        bare: out.display().to_string(),
        failed: None,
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

/// The JSON a command that didn't finish or failed prints, with the finished run when there is one.
#[must_use]
pub fn failure(command: &str, why: &Error, run: Option<&Value>) -> Value {
    json!({
        "error_type": why.error_type(), "message": why.to_string(), "command": command,
        "suggestion": why.suggestion(), "retryable": why.retryable(), "run": run,
    })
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
    let piped = || !std::io::stdout().is_terminal();
    let as_json = cli
        .output
        .map_or_else(piped, |output| output == Output::Json);
    let (done, why) = match run(&cli) {
        Ok(mut done) => {
            let why = done.failed.take().map(Error::Failed);
            (Some(done), why)
        }
        Err(why) => (None, Some(why)),
    };
    let Some(why) = why else {
        if let Some(done) = done {
            match (cli.quiet, as_json) {
                (true, _) => println!("{}", done.bare),
                (false, true) => println!("{}", done.json),
                (false, false) => println!("{}", done.text),
            }
        }
        return ExitCode::SUCCESS;
    };
    if as_json {
        let run = done.as_ref().map(|done| &done.json);
        println!("{}", failure(cli.command.name(), &why, run));
    } else {
        if let Some(done) = done {
            println!("{}", done.text);
        }
        eprintln!("cargo bench-harness: {why}\n  {}", why.suggestion());
    }
    ExitCode::from(why.exit_code())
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
        let cases: [(&[&str], &[&str]); 5] = [
            (&[], &["ab", "host", "micro", "Exit codes:", "--output"]),
            (
                &["ab"],
                &[
                    "build",
                    "run",
                    "--base",
                    "--exe",
                    "--build-floor",
                    "--lock-wait",
                ],
            ),
            (&["host"], &["check"]),
            (&["micro"], &["count", "list", "ab"]),
            (&["micro", "ab"], &["--repeats", "--raw", "--control"]),
        ];
        for (path, names) in cases {
            let mut command = Cli::command();
            for name in path {
                command = command.find_subcommand(name).expect("a subcommand").clone();
            }
            let text = command.render_long_help().to_string();
            for name in names {
                assert!(text.contains(name), "{name} in {path:?}: {text}");
            }
        }
    }

    #[test]
    fn each_subcommand_parses_its_flags_and_refuses_a_wrong_mix() {
        let good = [
            "host check --cpus 0,2 --load-ceiling 0.2 --warm 0 --wait 90 --lock-wait 1h",
            "bench-harness ab --base v1",
            "ab --base v1 --cpus 0,2 --no-host-check --lock-wait 5m",
            "ab --base v1 --head v2 --filter *::a --build-floor --recheck",
            "ab --exe a --against b --runner r --bench instr",
            "ab build --before v1 --out bundle -n",
            "ab run bundle --blocks 2",
            "micro count exe arm 100 --pin 0",
            "micro count exe arm 0 100 400 2000 --events cycles:u",
            "micro ab instr_csv --exe a --against b --arms x,y --side --pin 0",
            "micro ab instr_csv --n 20 --repeats 3 --raw",
            "micro ab instr_csv --elapsed --warmup 45 --seconds 0.5",
        ];
        for line in good {
            assert_eq!(parse(line).map(|_| ()), Ok(()), "{line}");
        }
        let bad = [
            ("frobnicate", ErrorKind::InvalidSubcommand),
            ("-V", ErrorKind::DisplayVersion),
            ("host check --warm 5d", ErrorKind::ValueValidation),
            ("ab", ErrorKind::MissingRequiredArgument),
            ("ab --base v1 --cpus 0,0", ErrorKind::ValueValidation),
            // The bench: block names a build's package, features and targets.
            ("ab --base v1 -p pkg", ErrorKind::UnknownArgument),
            (
                "ab --base v1 --bench instr",
                ErrorKind::MissingRequiredArgument,
            ),
            (
                "ab --base v1 --exe a --against b",
                ErrorKind::ArgumentConflict,
            ),
            ("ab --exe a", ErrorKind::MissingRequiredArgument),
            // A prebuilt pair has no source to rebuild for a floor, and names its own head.
            (
                "ab --exe a --against b --build-floor",
                ErrorKind::ArgumentConflict,
            ),
            (
                "ab --exe a --against b --head v2",
                ErrorKind::ArgumentConflict,
            ),
            ("ab --head v2", ErrorKind::MissingRequiredArgument),
            ("ab --base v1 --recheck", ErrorKind::MissingRequiredArgument),
            ("ab build --out bundle", ErrorKind::MissingRequiredArgument),
            ("micro count exe arm", ErrorKind::MissingRequiredArgument),
            // Callgrind counts on a simulated CPU, so no command takes its count.
            ("micro ab instr_csv --callgrind", ErrorKind::UnknownArgument),
            ("micro ab instr_csv --repeats 0", ErrorKind::ValueValidation),
            (
                "micro ab instr_csv --elapsed --warmup inf",
                ErrorKind::ValueValidation,
            ),
            (
                "micro ab instr_csv --seconds NaN",
                ErrorKind::ValueValidation,
            ),
            (
                "micro ab instr_csv --base v1 --control",
                ErrorKind::ArgumentConflict,
            ),
            // Raw reads judge nothing, so nothing would void on them.
            (
                "micro ab instr_csv --control --raw",
                ErrorKind::ArgumentConflict,
            ),
        ];
        for (line, want) in bad {
            assert_eq!(parse(line).map(|_| ()), Err(want), "{line}");
        }
    }

    #[test]
    fn a_failure_is_structured_and_names_its_exit() {
        let why = || "why".to_owned();
        let cases = [
            (Error::Failed(why()), 1, "failed", false),
            (Error::Usage(why()), 2, "usage", false),
            (Error::NotFound(why()), 3, "not_found", false),
            (Error::Permission(why()), 4, "permission", false),
            (Error::Conflict(why()), 5, "conflict", true),
            (Error::Interrupted(15), 143, "interrupted", true),
        ];
        for (error, code, name, retryable) in cases {
            assert_eq!(error.exit_code(), code, "{error:?}");
            let shown = failure("ab", &error, None);
            assert_eq!(shown["error_type"], json!(name));
            assert_eq!(shown["retryable"], json!(retryable), "{name}");
            assert_eq!(shown["command"], json!("ab"));
        }
        let run = json!({ "run_dir": "/x" });
        let shown = failure("ab", &Error::Failed(why()), Some(&run));
        assert_eq!(shown["run"], run);
    }
}
