//! Backend contract for one completion turn and operator approval exchange.

use std::sync::mpsc::{Receiver, Sender};

use ahi_durable::{ToolDetail, ToolRecord};
use ahi_policy::ExecutionMode;

use crate::{ChatMessage, ErrorKind, NativeReplay, Selection, ThinkingLevel, ToolCall};

/// What a caller asks a completion backend to complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    pub mode: ExecutionMode,
    pub skills: Vec<String>,
    pub selection: Selection,
    pub thinking: ThinkingLevel,
    pub messages: Vec<ChatMessage>,
}

/// One streaming result from a backend. Not `Clone`: an approval's reply
/// channel must have exactly one owner, so dropping it denies the batch.
#[derive(Debug, PartialEq)]
pub enum ResponseEvent {
    TextDelta(String),
    /// Ephemeral, bounded stdout from a running tool, never assistant text.
    CommandStdout {
        call_id: String,
        bytes: Vec<u8>,
    },
    CommandStarted {
        call_id: String,
    },
    /// Validated requests only. This event never grants execution authority.
    ToolCallsRequested {
        calls: Vec<ToolCall>,
        native: Option<NativeReplay>,
    },
    /// Reply only after all preceding records have been synchronized.
    ConfirmRecording(RecordingReply),
    /// Confirm a logical provider request before sending its body.
    ProviderAttempt(RecordingReply),
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: Option<u64>,
        cost_usd: Option<f64>,
    },
    ContextWindow(u64),
    /// Calls that rules alone did not decide. Dropping `reply` denies the batch.
    ToolApprovalRequested(ApprovalRequest),
    /// Emitted after EVERY tool call returns, before the assistant continues.
    ToolCallReturned,
    /// The outcome of one requested call.
    ToolResult {
        call_id: String,
        tool: String,
        /// Bounded preview for the transcript.
        output: String,
        /// The `role: "tool"` content sent back to the model.
        content: String,
        exit_code: i32,
        /// Screen-only structure: diff texts, command streams, query.
        detail: Option<ToolDetail>,
        /// Wall time of the call itself, approval excluded.
        elapsed: std::time::Duration,
        /// What the call did to the world, for a caller's ledger.
        record: Option<Box<ToolRecord>>,
    },
    Completed,
    /// A completion that could not be produced.
    Failed {
        message: String,
        kind: ErrorKind,
    },
    /// A gateway could not be reached and another connection attempt follows.
    Reconnecting {
        attempt: u8,
        attempts: u8,
    },
}

/// Completes one turn without blocking the caller.
pub trait CompletionBackend {
    fn submit(&mut self, request: ChatRequest) -> Receiver<ResponseEvent>;

    fn cancel(&mut self) {}

    fn switch_model(
        &mut self,
        _previous: &Selection,
        _next: &Selection,
        _thinking: &str,
    ) -> Result<(), String> {
        Ok(())
    }

    fn cancel_on_exit(&mut self) -> Result<(), String> {
        self.cancel();
        Ok(())
    }

    fn reset(&mut self) {}

    fn session_id(&self) -> Option<&str> {
        None
    }
}

#[derive(Debug)]
pub struct RecordingReply(Sender<Result<(), String>>);

impl RecordingReply {
    pub fn new(sender: Sender<Result<(), String>>) -> Self {
        Self(sender)
    }

    pub fn send(self, result: Result<(), String>) {
        let _ = self.0.send(result);
    }
}

impl PartialEq for RecordingReply {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

/// One call awaiting the operator, described by its prepared (normalized)
/// action, never by the model's raw arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedAction {
    pub call_id: String,
    pub tool: String,
    pub target: String,
    /// Workspace-relative prefix a session grant would cover; `""` is the root.
    pub grant_prefix: String,
    /// What the call would do, from its arguments alone.
    pub detail: String,
}

/// The operator's answer for one proposed action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDecision {
    Approve,
    /// Approve, and grant this tool under `grant_prefix` for the session.
    ApproveForSession,
    Deny,
    /// Denied because no human is attending the turn.
    Unattended,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub batch: u64,
    pub calls: Vec<ProposedAction>,
    pub reply: ApprovalReply,
}

/// The only path by which an operator decision reaches the backend. Model
/// output and tool results travel on the response channel, never this one.
pub struct ApprovalReply {
    batch: u64,
    sender: Sender<Vec<ToolDecision>>,
}

impl ApprovalReply {
    pub fn new(batch: u64, sender: Sender<Vec<ToolDecision>>) -> Self {
        Self { batch, sender }
    }

    pub fn send(self, decisions: Vec<ToolDecision>) {
        let _ = self.sender.send(decisions);
    }
}

impl std::fmt::Debug for ApprovalReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ApprovalReply({})", self.batch)
    }
}

impl PartialEq for ApprovalReply {
    fn eq(&self, other: &Self) -> bool {
        self.batch == other.batch
    }
}

impl Eq for ApprovalReply {}
