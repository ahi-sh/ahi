//! Precommit hook execution audit records appended to `audit.log`.
//! Shared tool-execution audit helpers live in `crate::execution::audit`.

use std::path::Path;

use serde_json::json;

use crate::error::Result;
pub use crate::execution::audit::{
    append_command, append_delegate, append_skill, append_write, CommandEvent, DelegateEvent,
    SkillEvent, WriteEvent,
};

pub struct AuditEvent<'a> {
    pub command: &'a str,
    pub repo: &'a Path,
    pub hook_ids: &'a [String],
    pub outcome: &'a str,
    pub finding_count: usize,
    /// Local system/script hook ids that ran.
    pub local_hooks: &'a [String],
    /// Environment names passed to each local hook. No values.
    pub local_env: &'a [HookEnv<'a>],
}

pub struct HookEnv<'a> {
    pub hook: &'a str,
    pub names: &'a [String],
}

/// Append one line to `audit.log` in the state directory. The directory and
/// the log are owner-only on Unix: the log names repositories and hooks.
pub fn append(state_dir: &Path, event: &AuditEvent<'_>) -> Result<()> {
    crate::execution::audit::append_line(
        state_dir,
        json!({
            "time": crate::execution::audit::now(),
            "command": event.command,
            "repo": event.repo.display().to_string(),
            "hooks": event.hook_ids,
            "outcome": event.outcome,
            "findings": event.finding_count,
            "local_hooks": event.local_hooks,
            "local_env": event.local_env.iter().map(|item| json!({
                "hook": item.hook,
                "names": item.names,
            })).collect::<Vec<_>>(),
        }),
    )
}
