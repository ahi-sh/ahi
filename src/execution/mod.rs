//! Shared execution mechanics (environment scrubbing, atomic no-follow writes,
//! and append-only audit logging). Execution mechanics never decide
//! authorization; callers supply already-authorized work.

pub(crate) mod audit;
pub(crate) mod environment;
pub(crate) mod fs;
