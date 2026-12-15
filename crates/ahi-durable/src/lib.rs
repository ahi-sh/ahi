//! Durable session storage, execution records, and effect accounting shared by
//! `ahi`'s tool executor, chat TUI, headless runner, and session service.
//!
//! This crate is UI-free, HTTP-free, and forbids `unsafe` code.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod ledger;
mod ownership;
mod transaction;
pub use transaction::{Submission, UnresolvedCall};
pub mod session;
pub mod store;
mod tool_presentation;
mod tool_record;

pub use ledger::Ledger;
pub use session::{
    valid_id, valid_run_id, ChildLineage, ChildTask, ChildTaskStatus, Entry, Header, Kind, Role,
    Settings, Status, StoreError, StoredMessage, StoredNativeReplay, StoredToolCall,
    StoredToolPayload, Turn, SCHEMA,
};
pub use store::{HeldSession, ReadSession, Store, Summary, SESSION_BUDGET};
pub use tool_presentation::{
    ToolDetail, ToolOmissionReason, ToolPresentation, MAX_TOOL_DETAIL_BYTES,
};
pub use tool_record::ToolRecord;
