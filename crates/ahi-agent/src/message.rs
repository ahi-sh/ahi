//! Conversation message and tool-exchange types shared across the agent
//! runtime, session persistence, and terminal chat presentation.

use std::time::Duration;

use ahi_durable::{
    Role, StoredMessage, StoredNativeReplay, StoredToolCall, StoredToolPayload, ToolDetail,
};
use serde_json::{Map, Value};

use crate::Protocol;

/// A parsed model tool call. Parsing does not authorize execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Map<String, Value>,
}

/// One transcript entry sent to a backend, or a local notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: TranscriptRole,
    /// What the screen shows. For a tool result this is a bounded preview.
    pub text: String,
    /// Structured tool exchange replayed to the model on later requests.
    pub tool: Option<ToolPayload>,
    /// Screen-only structure of a tool result (diff texts, command streams,
    /// query). Never sent to a model.
    pub detail: Option<ToolDetail>,
    /// How long a tool call ran, for its header row.
    pub elapsed: Option<Duration>,
}

/// Provider-native output captured at a terminal event and replayed verbatim
/// to the protocol that produced it: Responses output items or Anthropic
/// thinking blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeReplay {
    pub protocol: Protocol,
    pub items: Vec<Value>,
}

/// The model-facing half of a tool exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPayload {
    /// Calls requested by the assistant, or local loads requested explicitly
    /// by the operator. Native blocks are present only for provider output.
    Calls {
        calls: Vec<ToolCall>,
        native: Option<NativeReplay>,
    },
    /// The `role: "tool"` reply to one call.
    Result {
        call_id: String,
        name: String,
        content: String,
    },
}

/// Prefix of a *presentation* whose local capture exceeds the bytes passed
/// back to the model. Kept in display text so old JSONL stays readable.
pub const MODEL_CUT_PREFIX: &str = "[model-facing tool result truncated by the turn budget]\n";

impl ChatMessage {
    pub fn model_change(gateway: &str, model: &str) -> Self {
        Self::new(
            TranscriptRole::Notice,
            format!("Switched model to {gateway}/{model}"),
        )
    }

    /// A command can be delivered successfully but exit unsuccessfully.
    pub fn display_role(&self) -> TranscriptRole {
        match (&self.role, &self.detail) {
            (
                TranscriptRole::Tool { exit_code: 0 },
                Some(ToolDetail::Command { exit_code, .. }),
            ) => TranscriptRole::Tool {
                exit_code: exit_code.unwrap_or(-1),
            },
            _ => self.role,
        }
    }

    pub fn new(role: TranscriptRole, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            tool: None,
            detail: None,
            elapsed: None,
        }
    }

    /// Reconstruct a runtime [`ChatMessage`] from a durable [`StoredMessage`].
    /// Native replay items are preserved only when their recorded protocol
    /// matches `protocol`.
    pub fn from_stored(stored: &StoredMessage, protocol: Option<Protocol>) -> Self {
        let role = match stored.role {
            Role::Operator => TranscriptRole::Operator,
            Role::Assistant => TranscriptRole::Assistant,
            Role::Tool { exit_code } => TranscriptRole::Tool { exit_code },
        };
        let mut message = Self::new(role, stored.text.clone());
        if let Some(presentation) = &stored.presentation {
            message.detail = presentation.detail.clone();
            message.elapsed = Some(presentation.elapsed);
        }
        message.tool = stored.tool.as_ref().map(|payload| match payload {
            StoredToolPayload::Calls { calls, native } => ToolPayload::Calls {
                calls: calls
                    .iter()
                    .map(|call| ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .collect(),
                native: native.as_ref().and_then(|native| {
                    let parsed = Protocol::parse(&native.protocol)?;
                    (protocol == Some(parsed)).then(|| NativeReplay {
                        protocol: parsed,
                        items: native.items.clone(),
                    })
                }),
            },
            StoredToolPayload::Result {
                call_id,
                name,
                content,
            } => ToolPayload::Result {
                call_id: call_id.clone(),
                name: name.clone(),
                content: content.clone(),
            },
        });
        message
    }
}

impl From<ToolCall> for StoredToolCall {
    fn from(call: ToolCall) -> Self {
        Self {
            id: call.id,
            name: call.name,
            arguments: call.arguments,
        }
    }
}

impl From<NativeReplay> for StoredNativeReplay {
    fn from(native: NativeReplay) -> Self {
        Self {
            protocol: native.protocol.as_str().to_string(),
            items: native.items,
        }
    }
}

impl From<ToolPayload> for StoredToolPayload {
    fn from(payload: ToolPayload) -> Self {
        match payload {
            ToolPayload::Calls { calls, native } => Self::Calls {
                calls: calls.into_iter().map(Into::into).collect(),
                native: native.map(Into::into),
            },
            ToolPayload::Result {
                call_id,
                name,
                content,
            } => Self::Result {
                call_id,
                name,
                content,
            },
        }
    }
}

/// Who produced a transcript line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptRole {
    Operator,
    Assistant,
    Notice,
    /// A notice about an interrupted or failed operation, drawn highlighted.
    Alert,
    Tool {
        exit_code: i32,
    },
}

impl TranscriptRole {
    /// Screen-only rows: never sent to a model.
    pub const fn is_notice(self) -> bool {
        matches!(self, Self::Notice | Self::Alert)
    }
}
