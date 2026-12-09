//! UI-independent agent runtime contracts, conversation messages, operator
//! authority resolution, thinking settings, and completion backends.
//!
//! Nothing in `agent` may import `chat` or `tui`. Headless `exec`, `service`,
//! `session`, `delegation`, and the interactive `chat` screen all share this
//! layer.

pub(crate) mod authority;
pub(crate) mod backend;
pub(crate) mod message;
pub(crate) mod thinking;

pub(crate) use authority::{check_actions_file, operator_authority, saved_selection};
pub(crate) use message::{
    ChatMessage, NativeReplay, ToolPayload, TranscriptRole, MODEL_CUT_PREFIX,
};
pub(crate) use thinking::ThinkingLevel;
