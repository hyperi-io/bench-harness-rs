// Project:   bench-harness
// File:      crates/cargo-bench-harness/src/run/proof.rs
// Purpose:   The harness's proof bench: the counter's floor, and setup work kept out of the count
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! The harness's proof bench. Its `bare` arm reads the counter's floor on this host, and its
//! `burnt` arm does known work in setup, which must not reach the count.

use serde::Serialize;

use super::Invocations;
use super::gungraun::{self, key_of};
use crate::bundle::PROOF;
use crate::bundle::open::Target;
use crate::cargo::HARNESSES;
use crate::error::Error;
use crate::record::SideRun;

/// The proof's arms.
pub const PROOF_FILTER: &str = "*::setup_only::*";
/// Instructions `burnt` may read off `bare` before a host has no proof reading.
pub const PROOF_TOLERANCE: u64 = 256;

/// What the harness's proof bench says of this run's host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Proof {
    /// Setup work stays out of the count here.
    Confirmed {
        /// `bare`'s count, the counter's floor.
        counter_floor: u64,
        /// `burnt`'s count, within [`PROOF_TOLERANCE`] of it.
        burnt_floor: u64,
    },
    /// The repo isn't on the harness, so its rows stand.
    Inapplicable {
        /// The warning.
        note: String,
    },
    /// No proof reading, so every verdict is inconclusive.
    Unconfirmed {
        /// Why.
        note: String,
    },
}

/// Runs the proof bench of the `after` side and reads its two arms.
///
/// # Errors
///
/// A signal arrived while it ran. Any other failure leaves the run unconfirmed.
pub fn proof(after: &Target, log: &mut Invocations<'_>) -> Result<Proof, Error> {
    if let Some(manifest) = &after.manifest {
        if let Some(note) = manifest.proof_error.clone() {
            return Ok(Proof::Unconfirmed { note });
        }
        if manifest.harness.is_none() {
            return Ok(Proof::Inapplicable {
                note: format!(
                    "{} is not on {}: no setup proof",
                    manifest.repo,
                    HARNESSES.join(" or ")
                ),
            });
        }
    }
    match read(after, log) {
        Ok(proof) => Ok(proof),
        Err(Error::Interrupted(signal)) => Err(Error::Interrupted(signal)),
        Err(why) => Ok(Proof::Unconfirmed {
            note: format!("no setup proof reading: {why}"),
        }),
    }
}

/// Reads both arms, any reason there's no reading an error.
fn read(after: &Target, log: &mut Invocations<'_>) -> Result<Proof, Error> {
    let exe = after
        .proof
        .as_ref()
        .ok_or_else(|| "no proof bench, and a prebuilt pair names one with --proof".to_owned())?;
    let mut run = SideRun::new();
    let bench = after.gungraun(exe, PROOF)?;
    gungraun::read(
        &mut run,
        (&after.side, PROOF),
        bench,
        Some(PROOF_FILTER),
        log,
    )?;
    let (bare, burnt) = (count(&run, "bare")?, count(&run, "burnt")?);
    let apart = bare.abs_diff(burnt);
    if apart > PROOF_TOLERANCE {
        return Err(Error::Failed(format!(
            "burnt {burnt}, bare {bare}, {apart} apart, over {PROOF_TOLERANCE}"
        )));
    }
    Ok(Proof::Confirmed {
        counter_floor: bare,
        burnt_floor: burnt,
    })
}

/// The count of the proof's `arm`: one row, one iteration, over 0.
fn count(run: &SideRun, arm: &str) -> Result<u64, String> {
    let suffix = format!("::setup_only::{arm}");
    let found: Vec<_> = run
        .iter()
        .filter(|(id, arm)| arm.value.is_some() && key_of(id, arm).ends_with(&suffix))
        .map(|(_, arm)| arm)
        .collect();
    let [row] = found.as_slice() else {
        return Err(format!("{} setup_only {arm} rows", found.len()));
    };
    if row.n().is_none_or(|n| n.get() != 1) {
        return Err(format!("setup_only {arm} doesn't run n 1"));
    }
    let value = row.value.unwrap_or_default();
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("setup_only {arm} counted {value}"));
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a finite count over 0"
    )]
    Ok(value.round() as u64)
}
