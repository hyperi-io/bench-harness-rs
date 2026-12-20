// Project:   bench-harness
// File:      crates/bench-harness/src/sink.rs
// Purpose:   The sink a returned-path arm sends its output through before its iteration ends
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! An arm built with `Arm::sunk` gets a [`Sink`] in every iteration and has nowhere else to put its
//! output, so a returned value is folded into the iteration's digest inside the count. The harness
//! resets the digest before the iteration and checks it against the arm's committed digest after.
//!
//! On an arm with a sink-only arm, the warm iteration also notes the call schedule (each call's kind
//! and length), and the sink-only arm's setup copies one iteration's calls, which it replays.

use xxhash_rust::xxh3::xxh3_64_with_seed;

use crate::arm::SunkIteration;

/// One iteration's output digest: xxh3-64 over each record, seeded with 0 for the first and with the
/// previous value after. It folds into a fixed-size digest and never allocates.
pub struct Sink {
    arm: String,
    expect: Option<u64>,
    iteration: usize,
    digest: u64,
    /// What the sink notes of each call, outside the counted iterations only.
    log: Option<Box<Log>>,
}

/// What a call into the sink was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Record,
    Stream,
}

/// The calls of the iterations a sink logs: the schedule's fingerprint, and the calls themselves
/// where the sink copies them.
#[derive(Default)]
pub struct Log {
    schedule: u64,
    copy: Option<Capture>,
}

impl Log {
    /// The fingerprint of the calls' kinds and lengths, in order, 0 with no call.
    pub(crate) const fn schedule(&self) -> u64 {
        self.schedule
    }
}

/// One iteration's calls, each slice laid out in one buffer at its source's offset mod 64, so a
/// replay reads them at the alignment the arm wrote them from.
#[derive(Default)]
pub struct Capture {
    bytes: Vec<u8>,
    calls: Vec<(Kind, usize, usize)>,
}

/// The cache-line size a replayed slice keeps its source's offset within.
const LINE: usize = 64;

impl Capture {
    fn push(&mut self, kind: Kind, bytes: &[u8]) {
        let start = self.bytes.len().next_multiple_of(LINE) + bytes.as_ptr().addr() % LINE;
        self.bytes.resize(start, 0);
        self.bytes.extend_from_slice(bytes);
        self.calls.push((kind, start, bytes.len()));
    }

    /// The buffer's size, which the run's slice cap covers.
    pub(crate) const fn size(&self) -> usize {
        self.bytes.len()
    }

    /// The captured calls into `sink`, in order, with the same kinds and lengths.
    #[inline(never)]
    fn play(&self, sink: &mut Sink) {
        for &(kind, start, len) in &self.calls {
            let bytes = &self.bytes[start..start + len];
            match kind {
                Kind::Record => sink.record(bytes),
                Kind::Stream => sink.stream(bytes),
            }
        }
    }
}

/// A sink-only arm's iteration: the source's captured calls, replayed. It holds the source's
/// iteration so whatever that keeps alive, its threads included, lives as long as in the arm.
pub struct Replay {
    capture: Capture,
    _source: SunkIteration,
}

impl Replay {
    pub(crate) const fn new(capture: Capture, source: SunkIteration) -> Self {
        Self {
            capture,
            _source: source,
        }
    }

    /// The replay as a returned-path iteration, which owns the whole replay, the source included.
    pub(crate) fn iteration(self) -> SunkIteration {
        Box::new(move |_, sink| self.play(sink))
    }

    fn play(&self, sink: &mut Sink) {
        self.capture.play(sink);
    }
}

impl Sink {
    pub(crate) fn new(arm: &str, expect: Option<u64>) -> Self {
        Self {
            arm: arm.to_owned(),
            expect,
            iteration: 0,
            digest: 0,
            log: None,
        }
    }

    /// Fold one record: its length as a little-endian u64, then its bytes, because a record boundary
    /// is part of the output.
    #[inline(never)]
    pub fn record(&mut self, bytes: &[u8]) {
        if self.log.is_some() {
            self.note(Kind::Record, bytes);
        }
        let len = (bytes.len() as u64).to_le_bytes();
        self.digest = xxh3_64_with_seed(&len, self.digest);
        self.digest = xxh3_64_with_seed(bytes, self.digest);
    }

    /// Fold bytes of a byte-stream output, which has no record boundaries.
    #[inline(never)]
    pub fn stream(&mut self, bytes: &[u8]) {
        if self.log.is_some() {
            self.note(Kind::Stream, bytes);
        }
        self.digest = xxh3_64_with_seed(bytes, self.digest);
    }

    #[cold]
    #[inline(never)]
    fn note(&mut self, kind: Kind, bytes: &[u8]) {
        let Some(log) = self.log.as_deref_mut() else {
            return;
        };
        let mut call = [0_u8; 9];
        call[0] = kind as u8;
        call[1..].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        log.schedule = xxh3_64_with_seed(&call, log.schedule);
        if let Some(copy) = log.copy.as_mut() {
            copy.push(kind, bytes);
        }
    }

    /// Note the call schedule of the iterations until [`Sink::take_log`], copying the calls too when
    /// `copy`. The counted iterations never log.
    pub(crate) fn start_log(&mut self, copy: bool) {
        self.log = Some(Box::new(Log {
            schedule: 0,
            copy: copy.then(Capture::default),
        }));
    }

    /// What the sink logged, and the calls it copied, ending the log.
    pub(crate) fn take_log(&mut self) -> Option<(Log, Option<Capture>)> {
        self.log.take().map(|mut log| {
            let copy = log.copy.take();
            (*log, copy)
        })
    }

    /// Check every later iteration against `digest`, for an arm with no committed digest whose warm
    /// iteration set what its counted ones must match.
    pub(crate) const fn expect_each(&mut self, digest: u64) {
        self.expect = Some(digest);
    }

    /// Reset the digest for the next iteration, numbered from 1.
    pub(crate) const fn begin(&mut self) {
        self.iteration += 1;
        self.digest = 0;
    }

    /// Reset the digest for the warm iteration, numbered 0 so the counted ones still start at 1.
    pub(crate) const fn begin_warm(&mut self) {
        self.iteration = 0;
        self.digest = 0;
    }

    /// The iteration's digest, which must be the one the arm expects where it expects one.
    ///
    /// # Panics
    ///
    /// When it isn't, naming the arm and the iteration.
    pub(crate) fn finish(&self) -> u64 {
        if let Some(expect) = self.expect {
            assert!(
                self.digest == expect,
                "{}: iteration {}: the sink holds digest {}, and the arm expects {expect}",
                self.arm,
                self.iteration,
                self.digest,
            );
        }
        self.digest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two records and a stream chunk, from buffers at chosen offsets.
    fn calls(sink: &mut Sink, source: &[u8]) {
        sink.record(&source[3..5]);
        sink.stream(&source[70..73]);
        sink.record(&source[0..0]);
    }

    #[test]
    fn a_replay_makes_the_calls_the_source_made_at_its_alignment() {
        let source: Vec<u8> = (0..128).collect();
        let mut sink = Sink::new("a", None);
        sink.start_log(true);
        sink.begin_warm();
        calls(&mut sink, &source);
        let digest = sink.finish();
        let (log, capture) = sink.take_log().expect("a log");
        let capture = capture.expect("the copied calls");
        let starts: Vec<usize> = capture.calls.iter().map(|&(_, start, _)| start).collect();
        let base = source.as_ptr().addr();
        let want = [(base + 3) % LINE, (base + 70) % LINE, base % LINE];
        assert_eq!(
            starts.iter().map(|s| s % LINE).collect::<Vec<usize>>(),
            want
        );
        assert!(capture.size() >= 70, "each slice on its own line");
        let mut replayed = Sink::new("a-sink", Some(digest));
        replayed.start_log(false);
        replayed.begin_warm();
        capture.play(&mut replayed);
        assert_eq!(replayed.finish(), digest);
        let (replay_log, copied) = replayed.take_log().expect("a log");
        assert_eq!(
            (replay_log.schedule(), copied.is_none()),
            (log.schedule(), true)
        );
        assert!(replayed.take_log().is_none(), "the log ended");
    }

    /// The proof bench's `out` digest, which the C xxHash 0.8.2 gave for the same folds.
    #[test]
    fn the_sink_folds_as_the_reference_xxh3_does() {
        let mut sink = Sink::new("out", Some(0x2c86_b837_0f13_1bb1));
        sink.begin();
        sink.record(b"proof");
        sink.stream(b"out");
        assert_eq!(sink.finish(), 0x2c86_b837_0f13_1bb1);
    }

    #[test]
    fn the_schedule_tells_apart_the_same_bytes_in_other_calls() {
        let schedule = |play: &dyn Fn(&mut Sink)| {
            let mut sink = Sink::new("a", None);
            sink.start_log(false);
            play(&mut sink);
            sink.take_log().expect("a log").0.schedule()
        };
        let one = schedule(&|sink| sink.stream(b"abcd"));
        let two = schedule(&|sink| {
            sink.stream(b"ab");
            sink.stream(b"cd");
        });
        let record = schedule(&|sink| sink.record(b"abcd"));
        let other_bytes = schedule(&|sink| sink.stream(b"wxyz"));
        assert_eq!(schedule(&|_| {}), 0);
        assert_eq!(
            one, other_bytes,
            "the schedule is kinds and lengths, never bytes"
        );
        assert!(one != two && one != record && two != record);
    }
}
