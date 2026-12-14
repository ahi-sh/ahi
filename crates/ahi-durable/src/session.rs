//! Durable session schema: header, entries, message payloads, turn outcomes,
//! and JSONL serialization.
//!
//! This module is UI-free and transport-free. Runtime front ends convert
//! [`StoredMessage`] to and from their in-memory conversation types.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{ToolPresentation, MAX_TOOL_DETAIL_BYTES};

/// Version of the line format. A header naming a newer schema is refused,
/// never read with guesses.
pub const SCHEMA: u32 = 1;

/// Optional lineage metadata linking a sub-agent session back to its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLineage {
    /// Parent session ID that spawned this worker session.
    pub parent_session: String,
    /// Parent turn `run_id` that spawned this worker, when started during a turn.
    pub parent_run: Option<String>,
    /// Short operator-facing worker/task label (e.g. "reviewer", "tests").
    pub label: Option<String>,
}

/// The first line of a session: where, when, and with what it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub id: String,
    pub started: String,
    pub host: String,
    pub cwd: String,
    pub gateway: String,
    pub model: String,
    /// The thinking level at the start; `thinking_change` entries follow.
    pub thinking: String,
    pub ahi_version: String,
    pub schema: u32,
    /// Present for sub-agent sessions spawned from a parent session.
    pub lineage: Option<ChildLineage>,
}

impl Header {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("type".into(), json!("session"));
        object.insert("schema".into(), json!(self.schema));
        object.insert("id".into(), json!(self.id));
        object.insert("started".into(), json!(self.started));
        object.insert("host".into(), json!(self.host));
        object.insert("cwd".into(), json!(self.cwd));
        object.insert("gateway".into(), json!(self.gateway));
        object.insert("model".into(), json!(self.model));
        object.insert("thinking".into(), json!(self.thinking));
        object.insert("ahi_version".into(), json!(self.ahi_version));
        if let Some(lineage) = &self.lineage {
            object.insert("parent_session".into(), json!(lineage.parent_session));
            if let Some(parent_run) = &lineage.parent_run {
                object.insert("parent_run".into(), json!(parent_run));
            }
            if let Some(label) = &lineage.label {
                object.insert("label".into(), json!(label));
            }
        }
        Value::Object(object)
    }

    pub fn from_json(value: &Value) -> Result<Self, StoreError> {
        if value["type"] != "session" {
            return Err(StoreError::Corrupt(
                "the first line is not a session header".into(),
            ));
        }
        let schema = value["schema"]
            .as_u64()
            .ok_or_else(|| StoreError::Corrupt("header has no schema".into()))?;
        if schema > u64::from(SCHEMA) {
            return Err(StoreError::Schema(format!(
                "session schema {schema} is newer than this ahi reads ({SCHEMA})"
            )));
        }
        let text = |key: &str| -> Result<String, StoreError> {
            value[key]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| StoreError::Corrupt(format!("header lacks `{key}`")))
        };
        let id = text("id")?;
        if !valid_id(&id) {
            return Err(StoreError::Corrupt(format!(
                "header id `{id}` is not a session id"
            )));
        }
        let lineage = match value.get("parent_session").and_then(Value::as_str) {
            Some(parent_session) => {
                if !valid_id(parent_session) {
                    return Err(StoreError::Corrupt(format!(
                        "header parent_session `{parent_session}` is not a session id"
                    )));
                }
                let parent_run = match value.get("parent_run").and_then(Value::as_str) {
                    Some(run_id) => {
                        if !valid_run_id(run_id) {
                            return Err(StoreError::Corrupt(format!(
                                "header parent_run `{run_id}` is not a run id"
                            )));
                        }
                        Some(run_id.to_string())
                    }
                    None => None,
                };
                let label = value
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                Some(ChildLineage {
                    parent_session: parent_session.to_string(),
                    parent_run,
                    label,
                })
            }
            None => None,
        };
        Ok(Self {
            id,
            started: text("started")?,
            host: text("host").unwrap_or_default(),
            cwd: text("cwd").unwrap_or_default(),
            gateway: text("gateway")?,
            model: text("model")?,
            thinking: text("thinking").unwrap_or_else(|_| "off".into()),
            ahi_version: text("ahi_version").unwrap_or_default(),
            schema: schema as u32,
            lineage,
        })
    }
}

/// One line after the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Position in the file, from 1. Unique and increasing within a session.
    pub seq: u64,
    /// `None` for an entry hanging off the header.
    pub parent: Option<u64>,
    pub timestamp: String,
    pub kind: Kind,
}

/// What an entry records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Incremental recovery data, not another assistant message for replay.
    TextCheckpoint {
        delta: String,
    },
    /// Emitted after the OS has spawned a command, not when it is approved.
    CommandStarted {
        call_id: String,
    },
    /// Recorded immediately before one tool call runs, for every tool. The
    /// per-call counterpart of a batch's `calls` message: an entry of this
    /// kind with no matching tool result means the call was cut off. Whether
    /// a rerun is safe is the tool's replay-safety declaration, not recorded
    /// here; the model-visible `name` is.
    ToolStarted {
        call_id: String,
        name: String,
    },
    /// A submission's durable intent, recorded in the same atomic append as
    /// its operator prompt and before any work runs. Exactly-once submissions
    /// key on `run_id`; a `turn` entry carrying the same id closes it.
    Submission {
        run_id: String,
        prompt_sha256: String,
    },
    Message(StoredMessage),
    Turn(Turn),
    ModelChange {
        gateway: String,
        model: String,
    },
    ThinkingChange {
        level: String,
    },
    /// The model read a skill: which, from which root, which file, and the
    /// hash and size of what it saw. Written after the tool result it
    /// accompanies, so `--resume` replays what the model saw and the record
    /// says where it came from.
    SkillLoad {
        name: String,
        root: String,
        file: Option<String>,
        sha256: String,
        bytes: usize,
    },
    /// Durable lifecycle update for a delegated child worker task linked to
    /// this parent session. Append-only: later entries with the same `task_id`
    /// supersede earlier state when folded for display.
    ChildTask(ChildTask),
    /// An entry type this ahi does not know, kept whole: a newer ahi wrote
    /// it. It holds its place in the sequence, says nothing to the model,
    /// and is written back unchanged by `export` and `import`.
    Unknown(Value),
}

/// Lifecycle state of a delegated child worker task recorded in its parent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildTaskStatus {
    /// Submission recorded before the worker acknowledged a run ID.
    Submitted,
    /// Worker acknowledged and is running `child_run`.
    Running,
    /// Operator requested explicit cancellation; awaiting terminal report.
    CancelRequested,
    /// Submission outcome could not be confirmed (no run ID saved).
    Unknown,
    /// Observation connection was lost (not proof of failure).
    Disconnected,
    /// Worker finished cleanly.
    Ok,
    /// Worker failed.
    Failed,
    /// Worker cancelled.
    Cancelled,
    /// Worker timed out.
    Timeout,
}

impl ChildTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Running => "running",
            Self::CancelRequested => "cancel_requested",
            Self::Unknown => "unknown",
            Self::Disconnected => "disconnected",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "submitted" => Some(Self::Submitted),
            "running" => Some(Self::Running),
            "cancel_requested" => Some(Self::CancelRequested),
            "unknown" => Some(Self::Unknown),
            "disconnected" => Some(Self::Disconnected),
            "ok" => Some(Self::Ok),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "timeout" => Some(Self::Timeout),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Ok | Self::Failed | Self::Cancelled | Self::Timeout
        )
    }
}

/// Durable task-link entry in a parent session referencing a local or remote
/// child worker session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildTask {
    /// Stable identifier for this delegated task within the parent session.
    pub task_id: String,
    /// Short worker or task label (e.g. "reviewer", "docs", "local").
    pub label: String,
    /// Short operator-facing task summary (never raw secrets or full transcripts).
    pub summary: String,
    /// Worker's durable session ID.
    pub child_session: String,
    /// Worker's acknowledged run ID, once known.
    pub child_run: Option<String>,
    /// Explicit remote connector template/label when remote; `None` for local `Service` sub-agents.
    pub connector: Option<String>,
    /// Current lifecycle status.
    pub status: ChildTaskStatus,
    /// Worker's reported effects (`none`, `some`, `unknown`), once terminal.
    pub effects: Option<String>,
    /// Optional short terminal note or error message.
    pub detail: Option<String>,
}

/// Wire-agnostic tool call stored in a session record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Map<String, Value>,
}

/// Provider-native replay items tagged with the serialized protocol name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredNativeReplay {
    pub protocol: String,
    pub items: Vec<Value>,
}

/// Stored model tool exchange carried on a [`StoredMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredToolPayload {
    Calls {
        calls: Vec<StoredToolCall>,
        native: Option<StoredNativeReplay>,
    },
    Result {
        call_id: String,
        name: String,
        content: String,
    },
}

/// A transcript message as stored: role, text, and the tool exchange the
/// model must see again. For a tool result `text` is the bounded preview
/// the screen shows and `tool` carries the content the model saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub role: Role,
    pub text: String,
    pub tool: Option<StoredToolPayload>,
    /// Human-facing metadata, separate from model-facing tool content.
    pub presentation: Option<ToolPresentation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Operator,
    Assistant,
    Tool { exit_code: i32 },
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Failed,
    Cancelled,
    Timeout,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "ok" => Some(Self::Ok),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "timeout" => Some(Self::Timeout),
            _ => None,
        }
    }
}

/// One turn's outcome, written last in its branch. `result` holds what a
/// caller may need to answer a repeated submission without a model call:
/// the origin, an error, usage. The answer text is the assistant message
/// before this line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub run_id: String,
    pub status: Status,
    /// Hex SHA-256 of the prompt that started the turn.
    pub prompt_sha256: String,
    pub result: Value,
}

impl Entry {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("seq".into(), json!(self.seq));
        object.insert("parent".into(), json!(self.parent));
        object.insert("time".into(), json!(self.timestamp));
        match &self.kind {
            Kind::Message(message) => {
                object.insert("type".into(), json!("message"));
                let (role, exit_code) = match message.role {
                    Role::Operator => ("operator", None),
                    Role::Assistant => ("assistant", None),
                    Role::Tool { exit_code } => ("tool", Some(exit_code)),
                };
                object.insert("role".into(), json!(role));
                if let Some(code) = exit_code {
                    object.insert("exit_code".into(), json!(code));
                }
                object.insert("text".into(), json!(message.text));
                if let Some(presentation) = &message.presentation {
                    object.insert("presentation".into(), json!(presentation));
                }
                match &message.tool {
                    Some(StoredToolPayload::Calls { calls, native }) => {
                        object.insert(
                            "calls".into(),
                            Value::Array(
                                calls
                                    .iter()
                                    .map(|call| {
                                        json!({
                                            "id": call.id,
                                            "name": call.name,
                                            "arguments": Value::Object(call.arguments.clone()),
                                        })
                                    })
                                    .collect(),
                            ),
                        );
                        if let Some(native) = native {
                            object.insert(
                                "native".into(),
                                json!({
                                    "protocol": native.protocol,
                                    "items": native.items,
                                }),
                            );
                        }
                    }
                    Some(StoredToolPayload::Result {
                        call_id,
                        name,
                        content,
                    }) => {
                        object.insert(
                            "result".into(),
                            json!({"call_id": call_id, "name": name, "content": content}),
                        );
                    }
                    None => {}
                }
            }
            Kind::TextCheckpoint { delta } => {
                object.insert("type".into(), json!("text_checkpoint"));
                object.insert("delta".into(), json!(delta));
            }
            Kind::CommandStarted { call_id } => {
                object.insert("type".into(), json!("command_started"));
                object.insert("call_id".into(), json!(call_id));
            }
            Kind::ToolStarted { call_id, name } => {
                object.insert("type".into(), json!("tool_started"));
                object.insert("call_id".into(), json!(call_id));
                object.insert("name".into(), json!(name));
            }
            Kind::Submission {
                run_id,
                prompt_sha256,
            } => {
                object.insert("type".into(), json!("submission"));
                object.insert("run_id".into(), json!(run_id));
                object.insert("prompt_sha256".into(), json!(prompt_sha256));
            }
            Kind::Turn(turn) => {
                object.insert("type".into(), json!("turn"));
                object.insert("run_id".into(), json!(turn.run_id));
                object.insert("status".into(), json!(turn.status.as_str()));
                object.insert("prompt_sha256".into(), json!(turn.prompt_sha256));
                object.insert("result".into(), turn.result.clone());
            }
            Kind::ModelChange { gateway, model } => {
                object.insert("type".into(), json!("model_change"));
                object.insert("gateway".into(), json!(gateway));
                object.insert("model".into(), json!(model));
            }
            Kind::ThinkingChange { level } => {
                object.insert("type".into(), json!("thinking_change"));
                object.insert("level".into(), json!(level));
            }
            Kind::SkillLoad {
                name,
                root,
                file,
                sha256,
                bytes,
            } => {
                object.insert("type".into(), json!("skill_load"));
                object.insert("name".into(), json!(name));
                object.insert("root".into(), json!(root));
                if let Some(file) = file {
                    object.insert("file".into(), json!(file));
                }
                object.insert("sha256".into(), json!(sha256));
                object.insert("bytes".into(), json!(bytes));
            }
            Kind::ChildTask(task) => {
                object.insert("type".into(), json!("child_task"));
                object.insert("task_id".into(), json!(task.task_id));
                object.insert("label".into(), json!(task.label));
                object.insert("summary".into(), json!(task.summary));
                object.insert("child_session".into(), json!(task.child_session));
                if let Some(child_run) = &task.child_run {
                    object.insert("child_run".into(), json!(child_run));
                }
                if let Some(connector) = &task.connector {
                    object.insert("connector".into(), json!(connector));
                }
                object.insert("status".into(), json!(task.status.as_str()));
                if let Some(effects) = &task.effects {
                    object.insert("effects".into(), json!(effects));
                }
                if let Some(detail) = &task.detail {
                    object.insert("detail".into(), json!(detail));
                }
            }
            Kind::Unknown(original) => return original.clone(),
        }
        Value::Object(object)
    }

    pub fn from_json(value: &Value) -> Result<Self, StoreError> {
        let corrupt = |what: &str| StoreError::Corrupt(format!("entry lacks `{what}`"));
        let text = |key: &str| value[key].as_str().map(str::to_string);
        let seq = value["seq"].as_u64().ok_or_else(|| corrupt("seq"))?;
        let parent = value["parent"].as_u64();
        let timestamp = text("time").unwrap_or_default();
        let kind = match value["type"].as_str() {
            Some("message") => {
                let role = match (value["role"].as_str(), value["exit_code"].as_i64()) {
                    (Some("operator"), _) => Role::Operator,
                    (Some("assistant"), _) => Role::Assistant,
                    (Some("tool"), code) => Role::Tool {
                        exit_code: code.ok_or_else(|| corrupt("exit_code"))? as i32,
                    },
                    _ => return Err(corrupt("role")),
                };
                let tool = if let Some(calls) = value["calls"].as_array() {
                    let calls = calls
                        .iter()
                        .map(|call| {
                            Ok(StoredToolCall {
                                id: call["id"]
                                    .as_str()
                                    .ok_or_else(|| corrupt("call id"))?
                                    .into(),
                                name: call["name"]
                                    .as_str()
                                    .ok_or_else(|| corrupt("call name"))?
                                    .into(),
                                arguments: call["arguments"]
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                            })
                        })
                        .collect::<Result<Vec<_>, StoreError>>()?;
                    let native = value.get("native").and_then(|native| {
                        Some(StoredNativeReplay {
                            protocol: native["protocol"].as_str()?.to_string(),
                            items: native["items"].as_array()?.clone(),
                        })
                    });
                    Some(StoredToolPayload::Calls { calls, native })
                } else {
                    match value.get("result") {
                        Some(result) => Some(StoredToolPayload::Result {
                            call_id: result["call_id"]
                                .as_str()
                                .ok_or_else(|| corrupt("result call_id"))?
                                .into(),
                            name: result["name"]
                                .as_str()
                                .ok_or_else(|| corrupt("result name"))?
                                .into(),
                            content: result["content"]
                                .as_str()
                                .ok_or_else(|| corrupt("result content"))?
                                .into(),
                        }),
                        None => None,
                    }
                };
                let presentation = value
                    .get("presentation")
                    .map(|value| {
                        if !matches!(role, Role::Tool { .. }) {
                            return Err(StoreError::Corrupt(
                                "presentation belongs to a tool message".into(),
                            ));
                        }
                        if value["detail"].to_string().len() > MAX_TOOL_DETAIL_BYTES {
                            return Err(StoreError::Corrupt(
                                "tool presentation exceeds the 512 KiB detail limit".into(),
                            ));
                        }
                        serde_json::from_value(value.clone()).map_err(|err| {
                            StoreError::Corrupt(format!("invalid tool presentation: {err}"))
                        })
                    })
                    .transpose()?;
                Kind::Message(StoredMessage {
                    role,
                    text: text("text").ok_or_else(|| corrupt("text"))?,
                    tool,
                    presentation,
                })
            }
            Some("text_checkpoint") => Kind::TextCheckpoint {
                delta: text("delta").ok_or_else(|| corrupt("delta"))?,
            },
            Some("command_started") => Kind::CommandStarted {
                call_id: text("call_id").ok_or_else(|| corrupt("call_id"))?,
            },
            Some("tool_started") => Kind::ToolStarted {
                call_id: text("call_id").ok_or_else(|| corrupt("call_id"))?,
                name: text("name").ok_or_else(|| corrupt("name"))?,
            },
            Some("submission") => Kind::Submission {
                run_id: text("run_id").ok_or_else(|| corrupt("run_id"))?,
                prompt_sha256: text("prompt_sha256").unwrap_or_default(),
            },
            Some("turn") => Kind::Turn(Turn {
                run_id: text("run_id").ok_or_else(|| corrupt("run_id"))?,
                status: value["status"]
                    .as_str()
                    .and_then(Status::parse)
                    .ok_or_else(|| corrupt("status"))?,
                prompt_sha256: text("prompt_sha256").unwrap_or_default(),
                result: value.get("result").cloned().unwrap_or(Value::Null),
            }),
            Some("model_change") => Kind::ModelChange {
                gateway: text("gateway").ok_or_else(|| corrupt("gateway"))?,
                model: text("model").ok_or_else(|| corrupt("model"))?,
            },
            Some("thinking_change") => Kind::ThinkingChange {
                level: text("level").ok_or_else(|| corrupt("level"))?,
            },
            Some("skill_load") => Kind::SkillLoad {
                name: text("name").ok_or_else(|| corrupt("name"))?,
                root: text("root").ok_or_else(|| corrupt("root"))?,
                file: text("file"),
                sha256: text("sha256").ok_or_else(|| corrupt("sha256"))?,
                bytes: value["bytes"].as_u64().ok_or_else(|| corrupt("bytes"))? as usize,
            },
            Some("child_task") => Kind::ChildTask(ChildTask {
                task_id: text("task_id").ok_or_else(|| corrupt("task_id"))?,
                label: text("label").ok_or_else(|| corrupt("label"))?,
                summary: text("summary").unwrap_or_default(),
                child_session: text("child_session").ok_or_else(|| corrupt("child_session"))?,
                child_run: text("child_run"),
                connector: text("connector"),
                status: value["status"]
                    .as_str()
                    .and_then(ChildTaskStatus::parse)
                    .ok_or_else(|| corrupt("status"))?,
                effects: text("effects"),
                detail: text("detail"),
            }),
            // A type a newer ahi wrote: kept whole, in its place.
            Some(_) => Kind::Unknown(value.clone()),
            None => return Err(corrupt("type")),
        };
        Ok(Self {
            seq,
            parent,
            timestamp,
            kind,
        })
    }
}

/// Why a session could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The file could not be read or written.
    Io(String),
    /// The header names a schema this ahi does not read.
    Schema(String),
    /// A line is not what the schema says.
    Corrupt(String),
    /// No such session.
    NotFound(String),
    /// A session with this id exists and the two histories differ.
    Conflict(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message)
            | Self::Schema(message)
            | Self::Corrupt(message)
            | Self::NotFound(message)
            | Self::Conflict(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for StoreError {}

/// The settings in force on a session's active path: the header's, then
/// whatever `model_change` and `thinking_change` entries say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub gateway: String,
    pub model: String,
    pub thinking: String,
}

/// A session id is a lower-case hyphenated UUID and nothing else, so an id
/// from a command line or a file can name a path inside the store and
/// nowhere else.
pub fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase(),
        })
}

/// A caller-chosen run id: 1 to 64 letters, digits, `-`, or `_`. It names
/// a thread and an ask id and is written into the record, so nothing else
/// is accepted, from the command line or the wire.
pub fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}
