//! Operator grants scoped to one process, workspace, tool, and destination.

use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Pure SSH endpoint identity bound into a `SessionGrant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshGrantScope {
    pub name: String,
    pub host: String,
    pub user: String,
    pub port: NonZeroU16,
    pub directory: String,
    pub source_mapping: Option<(PathBuf, Vec<String>)>,
}

/// An operator approval that outlives one batch: this tool, under this
/// non-empty prefix, in this workspace, for this gateway at this destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGrant {
    pub root: PathBuf,
    pub mode: super::ExecutionMode,
    pub gateway: String,
    pub destination: String,
    pub tool: String,
    /// Skill scripts and arbitrary programs are distinct command targets.
    pub skill_script: bool,
    pub ssh: Option<SshGrantScope>,
    pub prefix: String,
    /// For `run_command`, the approving rule's argv prefix: the grant is
    /// exactly as wide as the rule that asked, never the full command.
    pub argv: Vec<String>,
}

/// Held by the backend for the life of the chat process.
pub type SessionGrants = Arc<Mutex<Vec<SessionGrant>>>;
