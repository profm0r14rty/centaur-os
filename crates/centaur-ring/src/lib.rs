//! Submission/completion ring layout, codecs, and ordering model.
//!
//! This crate is shared by the Chiron kernel and host tests. It contains no
//! kernel dependencies:
//!
//! * [`layout`] validates the SQ/CQ geometry and computes page-aligned offsets.
//! * [`sqe`] and [`cqe`] are explicit little-endian codecs for the 64-byte and
//!   16-byte entries.
//! * [`index`] is the free-running index arithmetic, including wraparound.
//! * the `loom` module (test builds with `--cfg loom`) model-checks the
//!   single-producer/single-consumer publication order.
//!
//! The kernel copies an SQE into a private `[u8; 64]` before calling
//! [`sqe::Sqe::decode`], so the codec itself never touches user memory.

#![no_std]
// The loom model is enabled with `RUSTFLAGS="--cfg loom"`, which Cargo cannot
// know about when it computes the lint configuration.
#![allow(unexpected_cfgs)]
#![deny(missing_docs)]

extern crate alloc;

pub mod cqe;
pub mod index;
pub mod layout;
#[cfg(all(test, loom))]
mod loom_model;
pub mod sqe;
