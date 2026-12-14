//! Embeddable durable-agent runtime: a storage-as-truth harness over
//! `ahi-durable`, prototyping the Pi Durable architectural pattern for ahi
//! (see `docs/PI_DURABLE_PATTERN.md`).
//!
//! The harness opens over a store directory, holds the root conversation's
//! exclusive lock, and derives submissions, recovery, and views from the
//! committed record alone. It performs no model inference and no tool
//! execution; those are the next migration slices.

mod harness;
mod view;

pub use harness::{Runtime, Submission, UnfinishedTurn};
pub use view::{ConversationView, TranscriptItem};
