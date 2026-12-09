//! UI-independent agent runtime wiring: operator authority, thinking-file
//! persistence, and concrete HTTP/service/tool-loop backends.
//!
//! Pure agent contracts (`Origin`, `Caller`, `ChatMessage`, `ThinkingLevel`,
//! `CompletionBackend`, `ResponseEvent`, `ApprovalRequest`) live in `ahi-agent`.

pub(crate) mod authority;
pub(crate) mod backend;
pub(crate) mod message;
pub(crate) mod thinking;

pub(crate) use ahi_agent::Origin;
pub(crate) use authority::{check_actions_file, operator_authority, saved_selection};
pub(crate) use message::{
    ChatMessage, NativeReplay, ToolPayload, TranscriptRole, MODEL_CUT_PREFIX,
};
pub(crate) use thinking::ThinkingLevel;
