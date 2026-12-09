//! UI-independent workspace trust, mode resolution, policy file validation,
//! and saved model-selection loading.

use std::path::{Path, PathBuf};

use crate::directories::Directories;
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

/// Resolve the operator's effective execution mode and policy for `root`
/// given the persisted workspace trust records under `state`.
pub(crate) fn operator_authority(
    root: &Path,
    state: &Path,
) -> Result<(ExecutionMode, ActionPolicy)> {
    let installed = crate::tool_policy::load(root, &crate::tool_policy::BUILTIN)?;
    let trusted = is_workspace_trusted(state, root);
    let mode = default_workspace_mode(installed.as_ref(), trusted);
    let policy = crate::tool_policy::from_installed_policy(installed, &mode)?;
    Ok((mode, policy))
}

/// Validate an explicit `--tools` policy file before any screen or turn starts,
/// so a typo fails at startup instead of on every turn.
pub(crate) fn check_actions_file(path: &Path) -> Result<()> {
    crate::tool_policy::load_file(path, &crate::tool_policy::BUILTIN).map(drop)
}

/// The model the picker last saved on this host (`<state>/selection`), as
/// `gateway/model`, if any.
pub(crate) fn saved_selection(state: &Directories) -> Option<String> {
    let text = std::fs::read_to_string(state.state.join("selection")).ok()?;
    let line = text.trim();
    (!line.is_empty() && line.contains('/')).then(|| line.to_string())
}
