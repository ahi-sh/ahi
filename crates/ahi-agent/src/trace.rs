//! Correlated structured JSONL tracing port for `ahi-agent` and `ahi serve`.
//!
//! Each [`TraceEvent`] correlates lifecycle milestones by `session_id`,
//! `run_id`, and `call_id` using timestamps from [`crate::Clock`]. Callers
//! default to [`NoopTraceSink`] (zero I/O) or opt in to [`JsonlFileTraceSink`]
//! (e.g., via `AHI_TRACE_JSONL`) or an in-memory sink in deterministic tests.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One correlated runtime lifecycle trace record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub unix_seconds: u64,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

impl TraceEvent {
    pub fn new(unix_seconds: u64, event: impl Into<String>) -> Self {
        Self {
            unix_seconds,
            event: event.into(),
            session_id: None,
            run_id: None,
            call_id: None,
            detail: Value::Null,
        }
    }

    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_run(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_call(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = Some(call_id.into());
        self
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }
}

/// Sink for structured runtime trace events. Implementations must never panic
/// or fail a turn on I/O errors.
pub trait TraceSink: Send + Sync {
    fn emit(&self, event: TraceEvent);
}

/// Default zero-overhead sink that discards trace events.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopTraceSink;

impl TraceSink for NoopTraceSink {
    fn emit(&self, _event: TraceEvent) {}
}

/// Append-only JSONL trace sink backed by a single owner-writable file.
pub struct JsonlFileTraceSink {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl JsonlFileTraceSink {
    pub fn open(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        Ok(Self {
            path,
            file: Mutex::new(Some(file)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl TraceSink for JsonlFileTraceSink {
    fn emit(&self, event: TraceEvent) {
        let Ok(line) = serde_json::to_string(&event) else {
            return;
        };
        if let Ok(mut guard) = self.file.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = writeln!(file, "{line}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trace_event_round_trips_and_jsonl_sink_appends_valid_lines() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "ahi-agent-trace-{}-{nanos}.jsonl",
            std::process::id()
        ));
        let sink = JsonlFileTraceSink::open(&path).unwrap();
        let event = TraceEvent::new(1_700_000_000, "turn.tool_result")
            .with_session("sess-1")
            .with_run("run-1")
            .with_call("call-1")
            .with_detail(json!({"tool": "read_file", "exit_code": 0}));
        sink.emit(event.clone());
        drop(sink);

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        let decoded: TraceEvent = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(decoded, event);
        let _ = std::fs::remove_file(&path);
    }
}
