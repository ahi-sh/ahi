//! Committed-state conversation views.
//!
//! A client that joins late always reads its view from storage, never from a
//! replayed event log; subscription then carries only future committed
//! entries. This mirrors the Pi Durable multiplayer model where everything a
//! UI needs is committed state.

use ahi_durable::{Entry, Kind, Role, Status, StoredToolPayload};

/// One transcript item projected from the committed record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptItem {
    /// An operator prompt.
    Operator { seq: u64, text: String },
    /// A settled assistant answer. Stream checkpoints are recovery data and
    /// never project here.
    Assistant { seq: u64, text: String },
    /// A recorded tool result.
    ToolResult {
        seq: u64,
        call_id: String,
        name: String,
        exit_code: i32,
    },
    /// A closed turn.
    TurnClosed {
        seq: u64,
        run_id: String,
        status: Status,
    },
}

/// The current view of a conversation, built entirely from committed entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationView {
    /// The durable session id of the conversation.
    pub session_id: String,
    /// The transcript in conversation order.
    pub transcript: Vec<TranscriptItem>,
    /// The last committed entry, if any.
    pub tip: Option<u64>,
    /// Work the last process left unfinished (see [`crate::runtime::UnfinishedTurn`]).
    pub unfinished: Vec<crate::runtime::UnfinishedTurn>,
}

/// Project one committed entry to a transcript item, or `None` for entries
/// that are bookkeeping (checkpoints, skill loads, child tasks).
pub fn transcript_item(entry: &Entry) -> Option<TranscriptItem> {
    match &entry.kind {
        Kind::Message(message) => match message.role {
            Role::Operator => Some(TranscriptItem::Operator {
                seq: entry.seq,
                text: message.text.clone(),
            }),
            Role::Assistant => Some(TranscriptItem::Assistant {
                seq: entry.seq,
                text: message.text.clone(),
            }),
            Role::Tool { exit_code } => match &message.tool {
                Some(StoredToolPayload::Result { call_id, name, .. }) => {
                    Some(TranscriptItem::ToolResult {
                        seq: entry.seq,
                        call_id: call_id.clone(),
                        name: name.clone(),
                        exit_code,
                    })
                }
                _ => None,
            },
        },
        Kind::Turn(turn) => Some(TranscriptItem::TurnClosed {
            seq: entry.seq,
            run_id: turn.run_id.clone(),
            status: turn.status,
        }),
        _ => None,
    }
}
