// Project:   bench-harness
// File:      crates/bench-harness/src/arm.rs
// Purpose:   An arm's declaration: its iteration, unit, digest and how it is warmed
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! A bench declares each arm once, as data, and [`crate::case()`] builds only the one a bench id names.

use crate::sink::Sink;

/// One record or prepare iteration: the work, and a sum of what it made. Every iteration returns the
/// arm's committed digest, so the sum of N is that digest times N.
pub type Iteration = Box<dyn FnMut(usize) -> u64>;

/// One batch iteration: its digest, and how many records it completed.
pub type BatchIteration = Box<dyn FnMut(usize) -> (u64, u64)>;

/// One record iteration of a returned-path arm: its output goes into the [`Sink`], and the harness
/// takes the digest from there.
pub type SunkIteration = Box<dyn FnMut(usize, &mut Sink)>;

/// What one completion is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// One record through the work.
    Record,
    /// A batch of B records, drained to its completion boundary inside the iteration.
    Batch,
    /// One compile, load or build an iteration.
    Prepare,
}

#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one of the inventory's own declarations"
)]
pub struct Meta {
    pub(crate) name: String,
    pub(crate) n: usize,
    pub(crate) unit: Unit,
    pub(crate) b: usize,
    pub(crate) path: String,
    pub(crate) expect: Option<u64>,
    pub(crate) threads: Vec<String>,
    pub(crate) required: bool,
    pub(crate) control: bool,
    pub(crate) warming: Warming,
    pub(crate) interference_sensitive: bool,
    pub(crate) digest_pending: bool,
    pub(crate) diagnosis_n: bool,
    /// The arm's output goes through the [`Sink`].
    pub(crate) sunk: bool,
    /// The name of the arm's sink-only arm, in the same workload.
    pub(crate) sink_arm: Option<String>,
    /// The name of the arm a sink-only arm replays.
    pub(crate) replay_of: Option<String>,
    /// The byte view the arm's output takes before the sink, `none` with no view.
    pub(crate) view_id: String,
}

impl Meta {
    /// Count `n` iterations for a diagnosis run, and mark every row this meta writes. A cold arm
    /// keeps its one iteration a process.
    pub const fn diagnosis(&mut self, n: usize) {
        if !matches!(self.warming, Warming::Cold) {
            self.n = n;
            self.diagnosis_n = true;
        }
    }
}

/// How an arm's lazy init is warmed before the counted interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warming {
    /// One untimed iteration, then the declared reset.
    Iteration,
    /// Setup's [`warm_throwaway`](crate::warm_throwaway), for an arm that can't reset.
    Setup,
    /// None, so the count includes the lazy init.
    Cold,
}

pub enum Body {
    Record(Iteration),
    Batch(BatchIteration),
    Sunk(SunkIteration),
}

/// One bench function's workload: the label its rows carry (`W1`), the name of the function that
/// runs its arms, and the arms. A label may take several functions, and the first holds its control.
pub type Workload<'a> = (&'a str, &'a str, Vec<Arm>);

/// An arm's declaration, and its setup, which reads the fixture and builds the plans.
pub struct Arm {
    pub(crate) meta: Meta,
    /// None on a sink-only arm, whose setup is its source's.
    pub(crate) setup: Option<Box<dyn Fn() -> Body>>,
}

impl Arm {
    /// A record arm of `n` iterations, whose setup runs only for the arm a bench id names.
    pub fn new(name: impl Into<String>, n: usize, setup: impl Fn() -> Iteration + 'static) -> Self {
        Self::build(name, (n, 1), Unit::Record, false, move || {
            Body::Record(setup())
        })
    }

    /// A batch arm of `n` iterations, each completing `b` records.
    pub fn batch(
        name: impl Into<String>,
        n: usize,
        b: usize,
        setup: impl Fn() -> BatchIteration + 'static,
    ) -> Self {
        Self::build(name, (n, b), Unit::Batch, false, move || {
            Body::Batch(setup())
        })
    }

    fn build(
        name: impl Into<String>,
        (n, b): (usize, usize),
        unit: Unit,
        sunk: bool,
        setup: impl Fn() -> Body + 'static,
    ) -> Self {
        let meta = Meta {
            name: name.into(),
            n,
            unit,
            b,
            path: String::new(),
            expect: None,
            threads: Vec::new(),
            required: true,
            control: false,
            warming: Warming::Iteration,
            // A false "insensitive" is the worse error, so an arm is sensitive until its author says otherwise.
            interference_sensitive: true,
            digest_pending: false,
            diagnosis_n: false,
            sunk,
            sink_arm: None,
            replay_of: None,
            view_id: "none".to_owned(),
        };
        Self {
            meta,
            setup: Some(Box::new(setup)),
        }
    }

    /// Mark a record arm as a prepare arm: each iteration is one compile, load or build.
    #[must_use]
    pub const fn prepare(mut self) -> Self {
        self.meta.unit = Unit::Prepare;
        self
    }

    /// The tier or branch the arm runs, so a path change shows as a change.
    #[must_use]
    pub fn path(mut self, label: impl Into<String>) -> Self {
        self.meta.path = label.into();
        self
    }

    /// A returned-path record arm of `n` iterations. Each iteration puts its output into the [`Sink`]
    /// it is given, and the harness takes the digest from the sink.
    pub fn sunk(
        name: impl Into<String>,
        n: usize,
        setup: impl Fn() -> SunkIteration + 'static,
    ) -> Self {
        Self::build(
            name,
            (n, 1),
            Unit::Record,
            true,
            move || Body::Sunk(setup()),
        )
    }

    /// The sink-only arm of a returned-path arm: each iteration feeds the [`Sink`] the calls one
    /// iteration of `source` made, the same bytes in the same lengths and kinds, so the arm's net row
    /// is its count less this one's.
    ///
    /// Its setup runs `source`'s, takes one iteration's calls outside the count, and replays them. It
    /// takes `source`'s N, B, unit, digest, view, threads and path, and `source` names it with
    /// [`Arm::sink_arm`]. Both rows record the warm iteration's call schedule, so a reader can see the
    /// replay made the arm's calls.
    #[must_use]
    pub fn replay(name: impl Into<String>, source: &Self) -> Self {
        let mut meta = source.meta.clone();
        meta.name = name.into();
        meta.control = false;
        meta.sink_arm = None;
        meta.replay_of = Some(source.meta.name.clone());
        Self { meta, setup: None }
    }

    /// Name the arm's sink-only arm, an [`Arm::replay`] of this arm in the same bench function. Only a
    /// resettable returned-path arm has one.
    #[must_use]
    pub fn sink_arm(mut self, name: impl Into<String>) -> Self {
        self.meta.sink_arm = Some(name.into());
        self
    }

    /// Name the byte view the arm's output takes before the [`Sink`], so a change to it shows. An arm
    /// with no view declares nothing and reports `none`.
    #[must_use]
    pub fn view(mut self, id: impl Into<String>) -> Self {
        self.meta.view_id = id.into();
        self
    }

    /// One iteration's expected result digest, from an independent source and never the bench's own
    /// run. Every iteration returns it, so a run of N returns it N times over. A setup with none
    /// stops the run, unless the arm is [`Arm::digest_pending`].
    ///
    /// An arm that cycles through records has no one digest. It becomes a [`Arm::batch`] arm, one
    /// pass over its records an iteration, and its digest is the sum of the pass.
    #[must_use]
    pub const fn expect(mut self, digest: u64) -> Self {
        self.meta.expect = Some(digest);
        self
    }

    /// The names of the threads setup starts, which teardown finds running and no others.
    #[must_use]
    pub fn threads(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.meta.threads = names.into_iter().map(Into::into).collect();
        self.meta.threads.sort_unstable();
        self
    }

    /// The workload's control: an arm the change under test doesn't touch, read as a drift check.
    #[must_use]
    pub const fn control(mut self) -> Self {
        self.meta.control = true;
        self
    }

    /// An arm a candidate may drop, where the baseline's inventory would otherwise require it.
    #[must_use]
    pub const fn optional(mut self) -> Self {
        self.meta.required = false;
        self
    }

    /// The arm's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.meta.name
    }

    /// The iteration count the arm declares.
    #[must_use]
    pub const fn n(&self) -> usize {
        self.meta.n
    }

    /// An arm that has no committed digest yet: its row writes `expect` null and `digest_checked`
    /// false, and the run lists it. Without this a setup with no digest stops the run.
    #[must_use]
    pub const fn digest_pending(mut self) -> Self {
        self.meta.digest_pending = true;
        self
    }

    /// An arm that can't reset its workload, which runs no warm iteration. Its setup warms the lazy
    /// init with [`warm_throwaway`](crate::warm_throwaway), or the arm is [`Arm::cold`].
    #[must_use]
    pub const fn non_resettable(mut self) -> Self {
        self.meta.warming = Warming::Setup;
        self
    }

    /// A non-resettable arm whose setup can't warm its lazy init, so the count includes it. It runs
    /// one iteration a process, and the inventory refuses any other `n`.
    #[must_use]
    pub const fn cold(mut self) -> Self {
        self.meta.warming = Warming::Cold;
        self
    }

    /// Whether a job on the same host can change the arm's count: it runs two threads, or sits on a
    /// timer, retry or poll path. `false` is for a single-thread arm with none of those.
    #[must_use]
    pub const fn interference_sensitive(mut self, sensitive: bool) -> Self {
        self.meta.interference_sensitive = sensitive;
        self
    }
}
