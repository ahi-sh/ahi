//! Transcript formatting and layout for the terminal chat screen.
//! Core conversation message types live in `crate::agent::message`.

pub(crate) mod diff;
pub(crate) mod format;
pub(crate) mod highlight;
#[cfg(test)]
mod layout_tests;
pub(crate) mod links;
pub(crate) mod markdown;
pub(crate) mod render;
pub(crate) mod theme;

pub(crate) use crate::agent::message::{
    ChatMessage, ToolPayload, TranscriptRole, MODEL_CUT_PREFIX,
};
