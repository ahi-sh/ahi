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

/// Closed set of front ends or runtimes that initiate a turn or audit entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Origin {
    Tui,
    Exec,
    Serve,
    Delegate,
}

impl Origin {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Exec => "exec",
            Self::Serve => "serve",
            Self::Delegate => "delegate",
        }
    }

    /// Decode an incoming service-wire `origin` field; unknown or absent
    /// values default to `Serve`.
    pub(crate) fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("exec") => Self::Exec,
            Some("tui") => Self::Tui,
            _ => Self::Serve,
        }
    }
}
