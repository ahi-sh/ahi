//! Synchronous delegation to an unattended child of the active workspace session.

use crate::tool_policy::WORKSPACE_DELEGATION_SELECTOR;
use serde_json::Value;
use std::sync::atomic::AtomicBool;

pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 600;
pub(crate) use crate::agent::runtime::MAX_TIMEOUT_SECS;
pub(crate) const MAX_PROMPT_BYTES: usize = 1024 * 1024;
/// How much of the worker's answer reaches the model.
const MAX_ANSWER_BYTES: usize = 64 * 1024;
/// A worker's error message kept for the model.
const MAX_ERROR_BYTES: usize = 4 * 1024;

/// What a delegation did, for the audit log and the ledger. Never the
/// prompt or the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationReport {
    pub(crate) via: Vec<String>,
    pub(crate) worker: String,
    /// The worker session, which is the task id the model may continue.
    pub(crate) session: String,
    pub(crate) run_id: String,
    /// `ok`, `failed`, `cancelled`, `timeout`.
    pub(crate) status: String,
    /// The worker's `effects`: `none`, `some`, or `unknown`.
    pub(crate) effects: String,
    pub(crate) duration_ms: u128,
}

pub(crate) struct Outcome {
    pub(crate) content: String,
    pub(crate) report: DelegationReport,
}

pub(crate) fn configuration_error() -> Option<&'static str> {
    if std::env::var_os("AHI_DELEGATE_VIA").is_some() {
        Some("AHI_DELEGATE_VIA is incompatible with local delegation")
    } else if std::env::var_os("AHI_DELEGATE_REX_SERVER").is_some() {
        Some("AHI_DELEGATE_REX_SERVER is incompatible with local delegation")
    } else {
        None
    }
}

pub(crate) trait LocalDelegator: Send + Sync {
    fn execute(
        &self,
        prompt: &str,
        task: Option<&str>,
        timeout_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<Outcome, &'static str>;
}

pub(super) fn run(
    local: Option<&dyn LocalDelegator>,
    prompt: &str,
    task: Option<&str>,
    timeout_secs: u64,
    cancel: &AtomicBool,
) -> Result<Outcome, &'static str> {
    if let Some(error) = configuration_error() {
        return Err(error);
    }
    local
        .ok_or("local delegation requires a recorded parent session")?
        .execute(prompt, task, timeout_secs, cancel)
}

pub(crate) fn outcome(session: &str, run_id: &str, doc: &Value, duration_ms: u128) -> Outcome {
    let worker = WORKSPACE_DELEGATION_SELECTOR;
    let status = doc["status"].as_str().unwrap_or("failed").to_string();
    let effects = doc["effects"].as_str().unwrap_or("unknown").to_string();
    let mut content = format!("task {session} on {worker}: {status}\n");
    if status == "ok" {
        let text = doc["text"].as_str().unwrap_or_default();
        let mut cut = text.len().min(MAX_ANSWER_BYTES);
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        content.push_str(&text[..cut]);
        if cut < text.len() {
            content.push_str("\n[answer truncated]");
        }
    } else if let Some(message) = doc["error"]["message"].as_str() {
        let mut cut = message.len().min(MAX_ERROR_BYTES);
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        content.push_str(&format!(
            "{}: {}{}",
            doc["error"]["kind"].as_str().unwrap_or("error"),
            &message[..cut],
            if cut < message.len() {
                " [truncated]"
            } else {
                ""
            }
        ));
    }
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&format!("effects: {effects}"));
    Outcome {
        content,
        report: DelegationReport {
            via: vec!["local".into()],
            worker: worker.to_string(),
            session: session.to_string(),
            run_id: run_id.to_string(),
            status,
            effects,
            duration_ms,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    #[test]
    fn the_result_names_the_task_the_status_and_the_effects() {
        let ok = outcome(
            "s1",
            "r1",
            &json!({"status": "ok", "text": "done", "effects": "some"}),
            5,
        );
        assert_eq!(
            ok.content,
            "task s1 on local:workspace: ok\ndone\neffects: some"
        );
        assert_eq!(ok.report.effects, "some");
        assert_eq!(ok.report.via, ["local"]);
        let failed = outcome(
            "s1",
            "r1",
            &json!({"status": "failed", "error": {"kind": "transport", "message": "down"}}),
            5,
        );
        assert_eq!(
            failed.content,
            "task s1 on local:workspace: failed\ntransport: down\neffects: unknown"
        );
        let unconfirmed = outcome(
            "s1",
            "r1",
            &json!({
                "status": "cancelled", "effects": "unknown",
                "error": {"kind": "turn", "message": "the worker did not confirm the cancel"},
            }),
            5,
        );
        assert_eq!(
            unconfirmed.content,
            "task s1 on local:workspace: cancelled\nturn: the worker did not confirm the cancel\neffects: unknown"
        );
        assert_eq!(unconfirmed.report.status, "cancelled");
        let long = outcome(
            "s1",
            "r1",
            &json!({"status": "failed", "error": {"kind": "turn", "message": "x".repeat(MAX_ERROR_BYTES + 1)}}),
            5,
        );
        assert!(long.content.contains(" [truncated]"));
        assert!(long.content.len() < MAX_ERROR_BYTES + 100);
    }
}
