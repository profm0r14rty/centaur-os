//! Submission/completion ring layout, codecs, and ordering model.
//!
//! This crate is shared by the Chiron kernel and host tests. It contains no
//! kernel dependencies:
//!
//! * [`layout`] validates the SQ/CQ geometry and computes page-aligned offsets.
//! * [`sqe`] and [`cqe`] are explicit little-endian codecs for the 64-byte and
//!   16-byte entries.
//! * [`index`] is the free-running index arithmetic, including wraparound.
//! * [`state`] is the pending-operation state machine, [`stash`] is the bounded
//!   completion FIFO every context posts through, and [`link`] is the linked
//!   chain bookkeeping.
//! * the `loom` module (test builds with `--cfg loom`) model-checks the
//!   single-producer/single-consumer publication order, the cancel/complete
//!   race, and a multi-producer stash.
//!
//! The kernel copies an SQE into a private `[u8; 64]` before calling
//! [`sqe::Sqe::decode`], so the codec itself never touches user memory.

#![no_std]
// The loom model is enabled with `RUSTFLAGS="--cfg loom"`, which Cargo cannot
// know about when it computes the lint configuration.
#![allow(unexpected_cfgs)]
#![deny(missing_docs)]

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

extern crate alloc;

pub mod cqe;
pub mod index;
pub mod layout;
pub mod link;
pub mod sqe;
pub mod stash;
pub mod state;

#[cfg(all(test, loom))]
mod loom_model;
