//! Shared append-only JSON-lines execution audit log (`audit.log`).
//! No file contents and no environment values are ever written.

use std::io::Write;
use std::path::Path;

use serde_json::json;

use crate::error::{Error, Result};

/// One file change made by a chat tool. Hashes, never contents.
pub struct WriteEvent<'a> {
    /// Which front end ran the turn: `tui`, `exec`, or `serve`.
    pub origin: &'a str,
    /// The turn's run id, so a result and this log can be joined.
    pub run_id: Option<&'a str>,
    pub tool: &'a str,
    pub repo: &'a Path,
    /// Workspace-relative path.
    pub path: &'a str,
    pub outcome: &'a str,
    /// SHA-256 of the file before and after, as hex; `None` when absent.
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
    pub lines_added: usize,
    pub lines_removed: usize,
}

/// Append one `write` line to `audit.log`.
pub fn append_write(state_dir: &Path, event: &WriteEvent<'_>) -> Result<()> {
    append_line(
        state_dir,
        json!({
            "time": now(),
            "command": "tool",
            "origin": event.origin,
            "run_id": event.run_id,
            "tool": event.tool,
            "repo": event.repo.display().to_string(),
            "path": event.path,
            "outcome": event.outcome,
            "before": event.before,
            "after": event.after,
            "lines_added": event.lines_added,
            "lines_removed": event.lines_removed,
        }),
    )
}

/// One program run by a chat tool. The argv is recorded because it is the
/// grant; output is not.
pub struct CommandEvent<'a> {
    pub origin: &'a str,
    pub run_id: Option<&'a str>,
    pub repo: &'a Path,
    pub argv: &'a [String],
    /// Workspace-relative working directory; empty is the root.
    pub cwd: &'a str,
    pub outcome: &'a str,
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
    /// Environment names passed to the process. No values.
    pub env_names: &'a [String],
}

/// Append one `command` line to `audit.log`.
pub fn append_command(state_dir: &Path, event: &CommandEvent<'_>) -> Result<()> {
    append_line(
        state_dir,
        json!({
            "time": now(),
            "command": "tool",
            "origin": event.origin,
            "run_id": event.run_id,
            "tool": "run_command",
            "repo": event.repo.display().to_string(),
            "argv": event.argv,
            "cwd": event.cwd,
            "outcome": event.outcome,
            "exit_code": event.exit_code,
            "duration_ms": event.duration_ms,
            "env": event.env_names,
        }),
    )
}

/// One task handed to a worker by the `delegate` tool. The worker's
/// session and run ids are the join to its own record; the task text and
/// the answer are never logged.
pub struct DelegateEvent<'a> {
    pub origin: &'a str,
    pub run_id: Option<&'a str>,
    pub repo: &'a Path,
    /// The connect command that was run, resolved for the label.
    pub via: &'a [String],
    pub worker: &'a str,
    pub session: &'a str,
    pub worker_run_id: &'a str,
    pub outcome: &'a str,
    pub status: &'a str,
    pub effects: &'a str,
    pub duration_ms: u128,
}

pub struct SkillEvent<'a> {
    pub origin: &'a str,
    pub run_id: Option<&'a str>,
    pub repo: &'a Path,
    pub name: &'a str,
    pub root: &'a str,
    pub file: Option<&'a str>,
    pub outcome: &'a str,
    pub sha256: &'a str,
    pub bytes: usize,
}

pub fn append_skill(state_dir: &Path, event: &SkillEvent<'_>) -> Result<()> {
    append_line(
        state_dir,
        json!({
            "time": now(),
            "command": "tool",
            "origin": event.origin,
            "run_id": event.run_id,
            "tool": "load_skill",
            "repo": event.repo.display().to_string(),
            "name": event.name,
            "root": event.root,
            "file": event.file,
            "outcome": event.outcome,
            "sha256": event.sha256,
            "bytes": event.bytes,
        }),
    )
}

pub fn append_delegate(state_dir: &Path, event: &DelegateEvent<'_>) -> Result<()> {
    append_line(
        state_dir,
        json!({
            "time": now(),
            "command": "tool",
            "origin": event.origin,
            "run_id": event.run_id,
            "tool": "delegate",
            "repo": event.repo.display().to_string(),
            "via": event.via,
            "worker": event.worker,
            "session": event.session,
            "worker_run_id": event.worker_run_id,
            "outcome": event.outcome,
            "status": event.status,
            "effects": event.effects,
            "duration_ms": event.duration_ms,
        }),
    )
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

pub(crate) fn append_line(state_dir: &Path, line: serde_json::Value) -> Result<()> {
    crate::directories::create_private_dir(state_dir)
        .map_err(|err| Error::new(format!("failed to create audit directory: {err}")))?;
    let mut file = crate::directories::private_file()
        .create(true)
        .append(true)
        .open(state_dir.join("audit.log"))
        .map_err(|err| Error::new(format!("failed to open audit log: {err}")))?;
    writeln!(file, "{line}")
        .map_err(|err| Error::new(format!("failed to write audit log: {err}")))?;
    Ok(())
}
