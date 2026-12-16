//! UI-free, HTTP-free agent runtime contracts, conversation messages,
//! approval exchange types, wire protocol descriptors, and deterministic ports.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod backend;
mod message;
mod protocol;
mod trace;

pub use backend::{
    ApprovalReply, ApprovalRequest, ChatRequest, CompletionBackend, ProposedAction, RecordingReply,
    ResponseEvent, ToolDecision,
};
pub use message::{
    ChatMessage, NativeReplay, ToolCall, ToolPayload, TranscriptRole, MODEL_CUT_PREFIX,
};
pub use protocol::Protocol;
pub use trace::{JsonlFileTraceSink, NoopTraceSink, TraceEvent, TraceSink};

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Coarse failure classification for callers deciding recovery or UI prompts.
/// Never carries upstream text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ErrorKind {
    /// Unclassified.
    #[default]
    Other,
    /// A credential is missing, expired, rejected, or misconfigured.
    Auth,
    /// Operator policy or an approval denied the operation.
    Policy,
    /// Network, TLS, timeout, or an HTTP status that is not a protocol fault.
    Transport,
    /// The remote spoke the protocol incorrectly, or truncated it.
    Protocol,
    /// A local size, count, or round limit was reached.
    Limit,
}

/// Closed set of front ends or runtimes that initiate a turn or audit entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Tui,
    Exec,
    Serve,
    Delegate,
}

impl Origin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Exec => "exec",
            Self::Serve => "serve",
            Self::Delegate => "delegate",
        }
    }

    /// Decode an incoming service-wire `origin` field; unknown or absent
    /// values default to `Serve`.
    pub fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("exec") => Self::Exec,
            Some("tui") => Self::Tui,
            _ => Self::Serve,
        }
    }
}

/// Who is running a turn, for the audit log and run-id correlation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub origin: Origin,
    pub run_id: Option<String>,
}

impl Default for Caller {
    fn default() -> Self {
        Self {
            origin: Origin::Tui,
            run_id: None,
        }
    }
}

/// Reasoning display level stored in `<state>/thinking`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingLevel {
    Default,
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Max,
}

impl ThinkingLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "default" => Some(Self::Default),
            "off" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Minimal,
            Self::Minimal => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Max,
            Self::Max => Self::Default,
            Self::Default => Self::Off,
        }
    }
}

/// Gateway and model, already split on the first slash of a selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub gateway: String,
    pub model: String,
}

pub fn parse_selection(text: &str) -> Selection {
    let text = text.trim();
    match text.split_once('/') {
        Some((gateway, model)) => Selection {
            gateway: gateway.to_string(),
            model: model.to_string(),
        },
        None => Selection {
            gateway: text.to_string(),
            model: String::new(),
        },
    }
}

/// Injectable clock port enabling deterministic simulation testing (DST)
/// of turn deadlines, reconnect backoffs, and checkpoints.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn unix_seconds(&self) -> u64;
}

/// Real OS clock implementation used in production.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_selection_splits_on_first_slash() {
        let sel = parse_selection(" local/vendor/model ");
        assert_eq!(sel.gateway, "local");
        assert_eq!(sel.model, "vendor/model");
    }

    #[test]
    fn thinking_level_cycles_and_round_trips() {
        let mut level = ThinkingLevel::Default;
        for expected in ["default", "off", "minimal", "low", "medium", "high", "max"] {
            assert_eq!(level.as_str(), expected);
            assert_eq!(ThinkingLevel::parse(expected), Some(level));
            level = level.next();
        }
        assert_eq!(level, ThinkingLevel::Default);
    }

    #[test]
    fn origin_wire_decoding_defaults_unknown_to_serve() {
        assert_eq!(Origin::from_wire(Some("exec")), Origin::Exec);
        assert_eq!(Origin::from_wire(Some("tui")), Origin::Tui);
        assert_eq!(Origin::from_wire(Some("other")), Origin::Serve);
        assert_eq!(Origin::from_wire(None), Origin::Serve);
    }
}
