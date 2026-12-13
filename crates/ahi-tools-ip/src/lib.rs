#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! Bounded, read-only LLM harness-tool wrapper over `ahi-ip`.
//!
//! Exposes `ip_graph`, `ip_check`, and `ip_emit_preview` for agent inspection
//! without ever writing files or accessing the network.

use std::path::Path;

use ahi_ip::{
    emit_target, resolve_manifest, verify_lockfile, CheckReport, EmitOptions, EmitTarget,
    EmittedOutput, IpError, IpLockfile, LockVerifyReport, ResolveOptions, LOCKFILE_NAME,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Maximum serialized output size returned to an LLM tool caller.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Compact IP core dependency graph summary returned by [`ip_graph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpGraphSummary {
    pub root_core: String,
    pub top_module: Option<String>,
    pub core_count: usize,
    pub source_file_count: usize,
    pub include_dirs: Vec<String>,
    pub defines: std::collections::BTreeMap<String, String>,
    pub cores: Vec<IpCoreNode>,
    pub ordered_files: Vec<IpFileEntry>,
    pub collision_count: usize,
    pub warnings: Vec<String>,
}

/// One core node in [`IpGraphSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpCoreNode {
    pub name: String,
    pub version: String,
    pub standard: String,
    pub active_features: Vec<String>,
    pub dependencies: Vec<String>,
    pub file_count: usize,
}

/// One compilation-ordered file in [`IpGraphSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpFileEntry {
    pub core: String,
    pub role: String,
    pub path: String,
}

/// Combined manifest/namespace/lockfile check result returned by [`ip_check`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpCheckOutput {
    pub check: CheckReport,
    pub lockfile: Option<LockVerifyReport>,
}

/// Resolve an `ahi.ip.toml` manifest and return a bounded summary of its
/// topological core graph and compilation-ordered files.
pub fn ip_graph(
    manifest_path: &Path,
    features: &[String],
    include_sim: bool,
    include_formal: bool,
) -> Result<IpGraphSummary, IpError> {
    ip_graph_in_root(manifest_path, features, include_sim, include_formal, None)
}

/// Workspace-confined variant of [`ip_graph`]: every resolved manifest, source,
/// constraint, and include directory must canonicalize inside `boundary_root`.
pub fn ip_graph_in_root(
    manifest_path: &Path,
    features: &[String],
    include_sim: bool,
    include_formal: bool,
    boundary_root: Option<&Path>,
) -> Result<IpGraphSummary, IpError> {
    let graph = resolve_manifest(
        manifest_path,
        &ResolveOptions {
            features: features.to_vec(),
            include_sim,
            include_formal,
            boundary_root: boundary_root.map(Path::to_path_buf),
            ..Default::default()
        },
    )?;
    let cores = graph
        .cores
        .iter()
        .map(|c| IpCoreNode {
            name: c.name.clone(),
            version: c.version.clone(),
            standard: c.standard.clone(),
            active_features: c.active_features.clone(),
            dependencies: c.dependencies.clone(),
            file_count: c.files.len(),
        })
        .collect();
    let ordered_files = graph
        .ordered_sources
        .iter()
        .map(|f| IpFileEntry {
            core: f.core.clone(),
            role: format!("{:?}", f.role).to_ascii_lowercase(),
            path: f.display_path.clone(),
        })
        .collect();
    Ok(IpGraphSummary {
        root_core: graph.root_core,
        top_module: graph.top_module,
        core_count: graph.cores.len(),
        source_file_count: graph.ordered_sources.len(),
        include_dirs: graph.include_dirs,
        defines: graph.defines,
        cores,
        ordered_files,
        collision_count: graph.collisions.len(),
        warnings: graph.warnings,
    })
}

/// Validate an `ahi.ip.toml` manifest, DAG, SystemVerilog global namespace, and
/// (when present or explicitly provided) its `ahi.ip.lock` SHA-256 lockfile.
pub fn ip_check(
    manifest_path: &Path,
    features: &[String],
    lockfile_path: Option<&Path>,
) -> Result<IpCheckOutput, IpError> {
    ip_check_in_root(manifest_path, features, lockfile_path, None)
}

/// Workspace-confined variant of [`ip_check`].
pub fn ip_check_in_root(
    manifest_path: &Path,
    features: &[String],
    lockfile_path: Option<&Path>,
    boundary_root: Option<&Path>,
) -> Result<IpCheckOutput, IpError> {
    let graph = resolve_manifest(
        manifest_path,
        &ResolveOptions {
            features: features.to_vec(),
            include_sim: false,
            include_formal: false,
            boundary_root: boundary_root.map(Path::to_path_buf),
            ..Default::default()
        },
    )?;
    let check = graph.check_report();
    let canon_boundary = match boundary_root {
        Some(root) => Some(std::fs::canonicalize(root).map_err(|e| {
            IpError::new(format!(
                "cannot canonicalize boundary root `{}`: {e}",
                root.display()
            ))
        })?),
        None => None,
    };
    let check_lock_boundary = |path: &Path| -> Result<std::path::PathBuf, IpError> {
        let canon = std::fs::canonicalize(path).map_err(|e| {
            IpError::new(format!("cannot resolve lockfile `{}`: {e}", path.display()))
        })?;
        if let Some(boundary) = canon_boundary.as_deref() {
            if !canon.starts_with(boundary) {
                return Err(IpError::new(format!(
                    "lockfile `{}` escapes allowed root `{}`",
                    canon.display(),
                    boundary.display()
                )));
            }
        }
        Ok(canon)
    };

    let lockfile = match lockfile_path {
        Some(path) => {
            let canon = check_lock_boundary(path)?;
            let lock = IpLockfile::load(&canon)?;
            Some(verify_lockfile(&graph, &lock))
        }
        None => {
            let sibling = graph.root_dir.join(LOCKFILE_NAME);
            if sibling.exists() {
                let canon = check_lock_boundary(&sibling)?;
                if canon.is_file() {
                    let lock = IpLockfile::load(&canon)?;
                    Some(verify_lockfile(&graph, &lock))
                } else {
                    None
                }
            } else {
                None
            }
        }
    };

    Ok(IpCheckOutput { check, lockfile })
}

/// Preview an emitted `.f` / `.ys` / `.tcl` / `compile_ip.json` artifact in
/// memory without writing anything to disk.
pub fn ip_emit_preview(
    manifest_path: &Path,
    target: EmitTarget,
    features: &[String],
    include_sim: bool,
    include_formal: bool,
) -> Result<EmittedOutput, IpError> {
    ip_emit_preview_in_root(
        manifest_path,
        target,
        features,
        include_sim,
        include_formal,
        None,
    )
}

/// Workspace-confined variant of [`ip_emit_preview`].
pub fn ip_emit_preview_in_root(
    manifest_path: &Path,
    target: EmitTarget,
    features: &[String],
    include_sim: bool,
    include_formal: bool,
    boundary_root: Option<&Path>,
) -> Result<EmittedOutput, IpError> {
    let graph = resolve_manifest(
        manifest_path,
        &ResolveOptions {
            features: features.to_vec(),
            include_sim,
            include_formal,
            boundary_root: boundary_root.map(Path::to_path_buf),
            ..Default::default()
        },
    )?;
    let mut emitted = emit_target(
        &graph,
        target,
        &EmitOptions {
            target: Some(target),
            absolute_paths: false,
            fail_on_collisions: true,
        },
    )?;
    if emitted.content.len() > MAX_TOOL_OUTPUT_BYTES.saturating_sub(2048) {
        let limit = MAX_TOOL_OUTPUT_BYTES.saturating_sub(2048);
        let mut cut = limit;
        while cut > 0 && !emitted.content.is_char_boundary(cut) {
            cut -= 1;
        }
        emitted.content.truncate(cut);
        emitted
            .content
            .push_str("\n[emit preview truncated at tool output cap]");
    }
    Ok(emitted)
}

/// Serialize a JSON response while enforcing [`MAX_TOOL_OUTPUT_BYTES`].
pub fn bounded_json(value: &Value) -> Result<String, IpError> {
    let text = value.to_string();
    if text.len() <= MAX_TOOL_OUTPUT_BYTES {
        return Ok(text);
    }
    let truncated = json!({
        "truncated": true,
        "message": "IP query response exceeded 64 KiB; narrow features or inspect one core at a time"
    });
    Ok(truncated.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn read_only_wrappers_inspect_and_preview_core() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("rtl")).unwrap();
        fs::write(
            dir.path().join("rtl/alu.sv"),
            "module alu (input logic clk); endmodule\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("ahi.ip.toml"),
            "[package]\nname = \"alu\"\nversion = \"0.1.0\"\ntop = \"alu\"\n[sources]\nrtl = [\"rtl/alu.sv\"]\n",
        )
        .unwrap();
        let manifest = dir.path().join("ahi.ip.toml");

        let graph = ip_graph(&manifest, &[], false, false).unwrap();
        assert_eq!(graph.root_core, "alu");
        assert_eq!(graph.ordered_files.len(), 1);

        let check = ip_check(&manifest, &[], None).unwrap();
        assert!(check.check.ok);
        assert!(check.lockfile.is_none());

        let preview =
            ip_emit_preview(&manifest, EmitTarget::VerilatorF, &[], false, false).unwrap();
        assert!(preview.content.contains("rtl/alu.sv"));
    }
}
