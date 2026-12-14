//! Durable sessions: thin runtime bridge over [`ahi_durable`].
//!
//! All durable schema types (`Header`, `Entry`, `Kind`, `StoredMessage`,
//! `Role`, `Status`, `Turn`, `Settings`, `StoreError`) and the lock-guarded
//! JSONL store (`Store`, `ReadSession`, `HeldSession`, `Summary`) live in
//! `crates/ahi-durable`. This module adds runtime ID/timestamp/host
//! construction, `Directories` integration, and `ChatMessage` replay.

pub mod commands;
pub(crate) mod recorder;
#[cfg(test)]
mod store;

pub use ahi_durable::{
    valid_id, valid_run_id, ChildLineage, ChildTask, ChildTaskStatus, Entry, Header, HeldSession,
    Kind, ReadSession, Role, Settings, Status, Store, StoreError, StoredMessage, StoredToolCall,
    StoredToolPayload, Turn, SCHEMA,
};
#[cfg(test)]
pub use ahi_durable::{Summary, SESSION_BUDGET};

use crate::agent::ChatMessage;
#[cfg(test)]
use crate::agent::ToolPayload;
use crate::directories::Directories;
use crate::harness::Protocol;

/// Construct a new session header populated with runtime metadata (fresh v4
/// UUID, current UTC RFC 3339 timestamp, hostname, and `ahi` version).
pub fn new_header(cwd: &str, gateway: &str, model: &str, thinking: &str) -> Header {
    Header {
        id: uuid(),
        started: crate::util::rfc3339::now(),
        host: host(),
        cwd: cwd.to_string(),
        gateway: gateway.to_string(),
        model: model.to_string(),
        thinking: thinking.to_string(),
        ahi_version: crate::VERSION.to_string(),
        schema: SCHEMA,
        lineage: None,
    }
}

/// Construct a child sub-agent session header linked back to its parent session.
pub fn new_child_header(
    cwd: &str,
    gateway: &str,
    model: &str,
    thinking: &str,
    lineage: ChildLineage,
) -> Header {
    let mut header = new_header(cwd, gateway, model, thinking);
    header.lineage = Some(lineage);
    header
}

/// Open the durable session store under `<state>/sessions`.
pub(crate) fn open_store(state: &Directories) -> Store {
    Store::open_dir(state.state.join("sessions"))
}

/// Append `kinds` to a held session using the current UTC RFC 3339 timestamp.
pub(crate) fn append_now(
    session: &mut HeldSession,
    parent: Option<u64>,
    kinds: Vec<Kind>,
) -> Result<&[Entry], StoreError> {
    session.append_at(parent, crate::util::rfc3339::now(), kinds)
}

/// Convert a durable [`StoredMessage`] back to a runtime [`ChatMessage`],
/// keeping provider-native replay blocks only for `protocol`.
pub(crate) fn stored_to_chat(message: &StoredMessage, protocol: Option<Protocol>) -> ChatMessage {
    ChatMessage::from_stored(message, protocol)
}

/// Renderable transcript messages (active path interleaved with model switches
/// and folded child-task cards).
pub(crate) fn display_messages(session: &ReadSession) -> Vec<ChatMessage> {
    session
        .display_entries()
        .into_iter()
        .filter_map(|entry| match &entry.kind {
            Kind::Message(m) => Some(stored_to_chat(m, None)),
            Kind::ModelChange { gateway, model } => Some(ChatMessage::model_change(gateway, model)),
            Kind::ChildTask(task) => Some(ChatMessage::new(
                crate::agent::message::TranscriptRole::Notice,
                format_child_task(task),
            )),
            _ => None,
        })
        .collect()
}

/// Compact one-line summary of a durable [`ChildTask`] for parent transcripts.
pub(crate) fn format_child_task(task: &ChildTask) -> String {
    let mut line = format!(
        "worker [{}] {} — session {}",
        task.label,
        task.status.as_str(),
        task.child_session
    );
    if let Some(run_id) = &task.child_run {
        line.push_str(&format!(" (run {run_id})"));
    }
    if let Some(effects) = &task.effects {
        line.push_str(&format!(" · effects: {effects}"));
    }
    if !task.summary.is_empty() {
        line.push_str(&format!(" · {}", task.summary));
    }
    if let Some(detail) = &task.detail {
        if !detail.is_empty() {
            line.push_str(&format!(" ({detail})"));
        }
    }
    line
}

/// Active-branch conversation messages ready for inference under `protocol`.
pub(crate) fn active_messages(
    session: &ReadSession,
    protocol: Option<Protocol>,
) -> Vec<ChatMessage> {
    session
        .path_to_root(session.active_parent())
        .into_iter()
        .filter_map(|entry| match &entry.kind {
            Kind::Message(message) => Some(stored_to_chat(message, protocol)),
            _ => None,
        })
        .collect()
}

/// A caller-visible run id: sixteen hex digits from the OS.
pub fn run_id() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    crate::util::hex(&bytes)
}

/// Hex SHA-256 of `bytes`, for `prompt_sha256`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    crate::util::hex(&sha2::Sha256::digest(bytes))
}

/// A version 4 UUID from the OS.
pub(crate) fn uuid() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    crate::util::format_uuid_v4(bytes)
}

/// The machine's name, for the header: the environment first, then the OS
/// nodename (`uname` on Unix, `hostname` elsewhere), then `unknown`. Never an error.
fn host() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                return value.trim().to_string();
            }
        }
    }
    #[cfg(unix)]
    {
        let uname = rustix::system::uname();
        let name = uname.nodename().to_string_lossy();
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(name) = std::process::Command::new("hostname")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
        {
            return name;
        }
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::NativeReplay;
    use crate::tools::ToolCall;
    use serde_json::{json, Map};

    #[test]
    fn stored_tool_presentation_survives_reopen_without_changing_model_content() {
        let value = json!({
            "type": "message", "seq": 1, "parent": null, "time": "2026-01-01T00:00:00Z",
            "role": "tool", "exit_code": 1, "text": "run_command .",
            "result": {"call_id": "c1", "name": "run_command", "content": "model result"},
            "presentation": {
                "detail": {"kind": "command", "argv": ["cargo", "test"], "exit_code": 1,
                    "stdout": "one test", "stderr": "failed", "stdout_cut": false, "stderr_cut": false},
                "elapsed": {"secs": 3, "nanos": 800000000}
            }
        });
        let entry = Entry::from_json(&value).unwrap();
        let Kind::Message(stored) = &entry.kind else {
            panic!("expected message")
        };
        let restored = stored_to_chat(stored, None);
        assert_eq!(
            restored.elapsed,
            Some(std::time::Duration::from_millis(3800))
        );
        assert_eq!(
            restored.detail,
            Some(ahi_durable::ToolDetail::Command {
                argv: vec!["cargo".into(), "test".into()],
                exit_code: Some(1),
                stdout: "one test".into(),
                stderr: "failed".into(),
                stdout_cut: false,
                stderr_cut: false,
            })
        );
        assert!(
            matches!(restored.tool, Some(ToolPayload::Result { content, .. }) if content == "model result")
        );
        assert_eq!(entry.to_json(), value);
        let mut legacy = value.clone();
        legacy.as_object_mut().unwrap().remove("presentation");
        let Kind::Message(old) = Entry::from_json(&legacy).unwrap().kind else {
            panic!("expected message")
        };
        assert_eq!(stored_to_chat(&old, None).detail, None);
        assert_eq!(stored_to_chat(&old, None).elapsed, None);

        let mut invalid = value.clone();
        invalid["role"] = json!("operator");
        assert!(Entry::from_json(&invalid).is_err());
        invalid = value;
        invalid["presentation"]["detail"]["kind"] = json!("unknown");
        assert!(Entry::from_json(&invalid).is_err());
        invalid["presentation"]["detail"] = json!({
            "kind": "write", "before": null,
            "after": "x".repeat(ahi_durable::MAX_TOOL_DETAIL_BYTES + 1),
        });
        assert!(
            matches!(Entry::from_json(&invalid), Err(StoreError::Corrupt(message))
            if message == "tool presentation exceeds the 512 KiB detail limit")
        );
    }

    #[test]
    fn tool_started_entries_round_trip_through_json() {
        let entry = Entry {
            seq: 1,
            parent: None,
            timestamp: "2026-11-12T10:00:00Z".into(),
            kind: Kind::ToolStarted {
                call_id: "c1".into(),
                name: "read_file".into(),
            },
        };
        let parsed = Entry::from_json(&entry.to_json()).expect("tool_started entry parses");
        assert_eq!(parsed, entry);
        assert_eq!(entry.to_json()["type"], json!("tool_started"));
    }

    #[test]
    fn submission_entries_round_trip_through_json() {
        let entry = Entry {
            seq: 1,
            parent: None,
            timestamp: "2026-11-12T10:00:00Z".into(),
            kind: Kind::Submission {
                run_id: "00112233aabbccdd".into(),
                prompt_sha256: "abc123".into(),
            },
        };
        let parsed = Entry::from_json(&entry.to_json()).expect("submission entry parses");
        assert_eq!(parsed, entry);
        let value = entry.to_json();
        assert_eq!(value["type"], json!("submission"));
        assert_eq!(value["run_id"], json!("00112233aabbccdd"));
    }

    #[test]
    fn entries_round_trip_through_json_and_bad_lines_are_refused() {
        let mut arguments = Map::new();
        arguments.insert("path".into(), json!("src/a.rs"));
        let entries = vec![
            Entry {
                seq: 1,
                parent: None,
                timestamp: "2026-11-11T00:00:00Z".into(),
                kind: Kind::Message(StoredMessage {
                    role: Role::Operator,
                    text: "hello".into(),
                    tool: None,
                    presentation: None,
                }),
            },
            Entry {
                seq: 2,
                parent: Some(1),
                timestamp: "2026-11-11T00:00:01Z".into(),
                kind: Kind::Message(StoredMessage {
                    role: Role::Assistant,
                    text: "reading".into(),
                    presentation: None,
                    tool: Some(
                        ToolPayload::Calls {
                            calls: vec![ToolCall {
                                id: "c1".into(),
                                name: "read_file".into(),
                                arguments,
                            }],
                            native: Some(NativeReplay {
                                protocol: Protocol::OpenAiResponses,
                                items: vec![json!({"type": "reasoning"})],
                            }),
                        }
                        .into(),
                    ),
                }),
            },
            Entry {
                seq: 3,
                parent: Some(2),
                timestamp: String::new(),
                kind: Kind::Message(StoredMessage {
                    role: Role::Tool { exit_code: 126 },
                    text: "denied".into(),
                    presentation: None,
                    tool: Some(StoredToolPayload::Result {
                        call_id: "c1".into(),
                        name: "read_file".into(),
                        content: "denied: rule".into(),
                    }),
                }),
            },
            Entry {
                seq: 4,
                parent: Some(3),
                timestamp: String::new(),
                kind: Kind::Turn(Turn {
                    run_id: "0123456789abcdef".into(),
                    status: Status::Cancelled,
                    prompt_sha256: "ab".into(),
                    result: json!({"origin": "tui"}),
                }),
            },
            Entry {
                seq: 5,
                parent: Some(4),
                timestamp: String::new(),
                kind: Kind::ModelChange {
                    gateway: "g".into(),
                    model: "m".into(),
                },
            },
            Entry {
                seq: 6,
                parent: Some(5),
                timestamp: String::new(),
                kind: Kind::ThinkingChange {
                    level: "high".into(),
                },
            },
        ];
        for entry in &entries {
            let line = entry.to_json().to_string();
            assert_eq!(
                &Entry::from_json(&serde_json::from_str(&line).unwrap()).unwrap(),
                entry
            );
        }
        // Replay items are dropped for another protocol and kept for the same.
        let Kind::Message(message) = &entries[1].kind else {
            panic!()
        };
        assert!(stored_to_chat(message, Some(Protocol::AnthropicMessages))
            .tool
            .is_some_and(|tool| matches!(tool, ToolPayload::Calls { native: None, .. })));
        assert!(stored_to_chat(message, Some(Protocol::OpenAiResponses))
            .tool
            .is_some_and(|tool| matches!(
                tool,
                ToolPayload::Calls {
                    native: Some(_),
                    ..
                }
            )));
        for bad in [
            json!({"seq": 1, "type": "message", "role": "tool", "text": "x"}),
            json!({"seq": 1, "type": "turn", "run_id": "r", "status": "won"}),
            json!({"type": "message", "role": "operator", "text": "x"}),
            json!({"seq": 1, "type": "skill_load", "name": "x", "root": "repo"}),
        ] {
            assert!(
                matches!(Entry::from_json(&bad), Err(StoreError::Corrupt(_))),
                "{bad}"
            );
        }
        // A type this ahi does not know is kept whole, not refused.
        let newer = json!({"seq": 1, "type": "note", "pitch": "c"});
        let entry = Entry::from_json(&newer).unwrap();
        assert!(matches!(&entry.kind, Kind::Unknown(kept) if kept["pitch"] == "c"));
        assert_eq!(entry.to_json(), newer);
        let header = new_header("/w", "g", "m", "low");
        let back = Header::from_json(&header.to_json()).unwrap();
        assert_eq!(back, header);
        assert!(valid_id(&header.id));
        assert!(!valid_id("../etc/passwd"));
        assert!(!valid_id(&header.id.to_uppercase()));
        let mut newer = header.to_json();
        newer["schema"] = json!(SCHEMA + 1);
        assert!(matches!(
            Header::from_json(&newer),
            Err(StoreError::Schema(_))
        ));
        assert_eq!(run_id().len(), 16);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
