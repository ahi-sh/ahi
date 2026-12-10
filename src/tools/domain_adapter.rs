//! Shared bounded IO and JSON output-cap helpers for optional domain tool
//! adapters (`inspect_signal`, `inspect_hardware`, and future `ahi-tools-*`
//! adapters).
//!
//! Centralizes the 32 MiB input artifact cap and 64 KiB model-output cap so
//! domain adapters never duplicate or drift on safety bounds.

use std::io::Read;

use serde::Serialize;

use super::helpers::Workspace;
use super::search_files::MAX_OUTPUT_BYTES;

/// Maximum input artifact size read into memory by a domain inspection tool.
pub(super) const MAX_DOMAIN_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024;

/// Read a workspace-confined binary artifact up to [`MAX_DOMAIN_ARTIFACT_BYTES`].
#[allow(dead_code)] // Used by binary-artifact domain adapters (e.g. tools-signal).
pub(super) fn read_bounded_bytes(
    workspace: &Workspace,
    rel_path: &str,
    artifact_label: &str,
) -> Result<Vec<u8>, String> {
    let open = workspace.open_read(rel_path).map_err(str::to_owned)?;
    if open.size > MAX_DOMAIN_ARTIFACT_BYTES {
        return Err(format!("{artifact_label} exceeds the 32 MiB size limit"));
    }
    let mut bytes = Vec::with_capacity(open.size.min(1024 * 1024) as usize);
    open.file
        .take(MAX_DOMAIN_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| format!("cannot read {artifact_label}"))?;
    if bytes.len() as u64 > MAX_DOMAIN_ARTIFACT_BYTES {
        return Err(format!("{artifact_label} exceeds the 32 MiB size limit"));
    }
    Ok(bytes)
}

/// Read a workspace-confined UTF-8 text artifact up to [`MAX_DOMAIN_ARTIFACT_BYTES`].
#[allow(dead_code)] // Used by text-artifact domain adapters (e.g. tools-hdl).
pub(super) fn read_bounded_text(
    workspace: &Workspace,
    rel_path: &str,
    artifact_label: &str,
) -> Result<String, String> {
    let open = workspace.open_read(rel_path).map_err(str::to_owned)?;
    if open.size > MAX_DOMAIN_ARTIFACT_BYTES {
        return Err(format!("{artifact_label} exceeds the 32 MiB size limit"));
    }
    let mut text = String::with_capacity(open.size.min(1024 * 1024) as usize);
    open.file
        .take(MAX_DOMAIN_ARTIFACT_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| format!("cannot read UTF-8 {artifact_label}"))?;
    if text.len() as u64 > MAX_DOMAIN_ARTIFACT_BYTES {
        return Err(format!("{artifact_label} exceeds the 32 MiB size limit"));
    }
    Ok(text)
}

/// Serialize a structured report to JSON while enforcing the 64 KiB tool output cap.
pub(super) fn serialize_bounded_json<T: Serialize>(
    value: &T,
    tool_name: &str,
    narrowing_hint: &str,
) -> Result<String, String> {
    let text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    if text.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "{tool_name} output exceeds 64 KiB; {narrowing_hint}"
        ));
    }
    Ok(text)
}
