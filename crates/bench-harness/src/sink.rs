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

use xxhash_rust::xxh3::xxh3_64_with_seed;

/// One iteration's output digest: xxh3-64 over each record, seeded with 0 for the first and with the
/// previous value after. It folds into a fixed-size digest and never allocates.
pub struct Sink {
    arm: String,
    expect: Option<u64>,
    iteration: usize,
    digest: u64,
}

impl Sink {
    pub(crate) fn new(arm: &str, expect: Option<u64>) -> Self {
        Self {
            arm: arm.to_owned(),
            expect,
            iteration: 0,
            digest: 0,
        }
    }

    /// Fold one record: its length as a little-endian u64, then its bytes, because a record boundary
    /// is part of the output.
    #[inline(never)]
    pub fn record(&mut self, bytes: &[u8]) {
        let len = (bytes.len() as u64).to_le_bytes();
        self.digest = xxh3_64_with_seed(&len, self.digest);
        self.digest = xxh3_64_with_seed(bytes, self.digest);
    }

    /// Fold bytes of a byte-stream output, which has no record boundaries. Each call folds as one
    /// piece, so the same bytes in other pieces give another digest.
    #[inline(never)]
    pub fn stream(&mut self, bytes: &[u8]) {
        self.digest = xxh3_64_with_seed(bytes, self.digest);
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

    /// The iteration's digest, which must be the arm's committed one where it has one.
    ///
    /// # Panics
    ///
    /// When it isn't, naming the arm and the iteration.
    pub(crate) fn finish(&self) -> u64 {
        if let Some(expect) = self.expect {
            assert!(
                self.digest == expect,
                "{}: iteration {}: the sink holds digest {}, and the arm commits {expect}",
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

    /// The digest the C xxHash 0.8.2 gave for the same folds.
    #[test]
    fn the_sink_folds_as_the_reference_xxh3_does() {
        let mut sink = Sink::new("out", Some(0x2c86_b837_0f13_1bb1));
        sink.begin();
        sink.record(b"proof");
        sink.stream(b"out");
        assert_eq!(sink.finish(), 0x2c86_b837_0f13_1bb1);
    }
}
