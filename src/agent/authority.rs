//! Workspace trust, mode resolution, and policy file validation.

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::tool_policy::{ActionPolicy, ExecutionMode};

pub(crate) fn workspace_mode(name: String) -> ExecutionMode {
    if name == "plan" {
        ExecutionMode::ReadOnly
    } else {
        ExecutionMode::Named(name)
    }
}

pub(crate) fn workspace_trust_path(state: &Path, root: &Path) -> PathBuf {
    state
        .join("workspace-trust")
        .join(crate::session::sha256_hex(
            root.to_string_lossy().as_bytes(),
        ))
}

pub(crate) fn is_workspace_trusted(state: &Path, root: &Path) -> bool {
    std::fs::read_to_string(workspace_trust_path(state, root))
        .is_ok_and(|text| text == root.to_string_lossy())
}

pub(crate) fn default_workspace_mode(
    installed: Option<&ActionPolicy>,
    trusted: bool,
) -> ExecutionMode {
    if let Some(policy) = installed {
        policy
            .default_mode
            .clone()
            .map_or(ExecutionMode::Policy, workspace_mode)
    } else if trusted {
        ExecutionMode::ReadWrite
    } else {
        ExecutionMode::ReadOnly
    }
}

/// Validate an explicit `--tools` policy file before any screen or turn starts,
/// so a typo fails at startup instead of on every turn.
pub(crate) fn check_actions_file(path: &Path, config_dir: Option<&Path>) -> Result<()> {
    crate::tool_policy::load_file_with_config_dir(path, config_dir, &crate::tool_policy::BUILTIN)
        .map(drop)
}
