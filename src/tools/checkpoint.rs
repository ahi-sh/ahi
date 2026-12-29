//! `workspace_checkpoint`: ephemeral in-session workspace snapshots and instant
//! rollback without touching Git `HEAD`, index, or commit history.
//!
//! `edit_files` also records an automatic checkpoint before applying edits so
//! any multi-file refactor can be inspected (`diff`) or undone (`restore`) in
//! a single tool call.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::sync::{Arc, Mutex};

use git2::{Repository, StatusOptions};
use serde::Deserialize;
use serde_json::{json, Value};

use super::helpers::Workspace;
use super::write_file::{line_count, read_text, WriteReport};
use super::{protected, Arguments, PreparedCall, ToolCall, ToolFailure, ToolSchema, INVALID};
use crate::tool_policy::normalize_relative_path;

pub(crate) const WORKSPACE_CHECKPOINT: &str = "workspace_checkpoint";

const MAX_CHECKPOINTS: usize = 16;
const MAX_CHECKPOINT_FILES: usize = 128;
const MAX_CHECKPOINT_BYTES: usize = 16 * 1024 * 1024;
const MAX_STORE_BYTES: usize = 32 * 1024 * 1024;
const MAX_DIFF_BYTES: usize = 48 * 1024;

#[derive(Debug, Clone)]
struct Checkpoint {
    id: String,
    label: String,
    /// Map from workspace-relative path to `Some(original_bytes)` or `None` if
    /// the file did not exist when the checkpoint was recorded.
    files: BTreeMap<String, Option<Vec<u8>>>,
    total_bytes: usize,
}

#[derive(Default, Debug)]
struct StoreInner {
    next_id: usize,
    checkpoints: VecDeque<Checkpoint>,
    total_bytes: usize,
}

/// Live session's in-memory workspace checkpoint store (clonable handle like `Scratch`).
#[derive(Clone, Default, Debug)]
pub(crate) struct CheckpointStore(Arc<Mutex<StoreInner>>);

impl CheckpointStore {
    /// Record a checkpoint directly from pre-read snapshots (used by `edit_files`
    /// right before applying a transaction). Returns the checkpoint ID (`cp-N`).
    pub(super) fn record_snapshot(
        &self,
        label: impl Into<String>,
        files: BTreeMap<String, Option<Vec<u8>>>,
    ) -> Option<String> {
        let total_bytes: usize = files
            .values()
            .map(|opt| opt.as_ref().map_or(0, Vec::len))
            .sum();
        if files.is_empty()
            || files.len() > MAX_CHECKPOINT_FILES
            || total_bytes > MAX_CHECKPOINT_BYTES
        {
            return None;
        }
        let mut inner = self.0.lock().ok()?;
        inner.next_id += 1;
        let id = format!("cp-{}", inner.next_id);
        let cp = Checkpoint {
            id: id.clone(),
            label: label.into(),
            files,
            total_bytes,
        };
        inner.total_bytes = inner.total_bytes.saturating_add(cp.total_bytes);
        inner.checkpoints.push_back(cp);
        while inner.checkpoints.len() > MAX_CHECKPOINTS || inner.total_bytes > MAX_STORE_BYTES {
            if let Some(evicted) = inner.checkpoints.pop_front() {
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.total_bytes);
            } else {
                break;
            }
        }
        Some(id)
    }

    fn get(&self, id: &str) -> Result<Checkpoint, &'static str> {
        let inner = self.0.lock().map_err(|_| "checkpoint store unavailable")?;
        inner
            .checkpoints
            .iter()
            .find(|cp| cp.id == id)
            .cloned()
            .ok_or("checkpoint id not found in this session")
    }

    fn list(&self) -> Result<Vec<Value>, &'static str> {
        let inner = self.0.lock().map_err(|_| "checkpoint store unavailable")?;
        Ok(inner
            .checkpoints
            .iter()
            .map(|cp| {
                json!({
                    "id": cp.id,
                    "label": cp.label,
                    "files": cp.files.keys().collect::<Vec<_>>(),
                    "file_count": cp.files.len(),
                    "bytes": cp.total_bytes,
                })
            })
            .collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Operation {
    Save { label: String, paths: Vec<String> },
    List,
    Diff { id: String },
    Restore { id: String, paths: Vec<String> },
}

impl Operation {
    pub(super) fn extra_paths(&self) -> &[String] {
        match self {
            Self::Save { paths, .. } | Self::Restore { paths, .. } => paths,
            Self::List | Self::Diff { .. } => &[],
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArgs {
    operation: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    paths: Option<Vec<String>>,
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema {
        name: WORKSPACE_CHECKPOINT.into(),
        description: "Save, list, diff, or restore lightweight in-session workspace file checkpoints without modifying Git HEAD or history. `edit_files` also creates checkpoints automatically before applying edits. Use `save` (with explicit `paths` or defaulting to dirty Git files) before risky refactors, `diff` to inspect changes since a checkpoint, and `restore` for instant rollback. Governed by file_write policy; protected paths are never modified.".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation"],
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["save", "list", "diff", "restore"],
                    "description": "Checkpoint operation."
                },
                "label": {
                    "type": "string",
                    "description": "Short human label for `save` (optional)."
                },
                "id": {
                    "type": "string",
                    "description": "Checkpoint ID such as 'cp-1' (required for `diff` and `restore`)."
                },
                "paths": {
                    "type": "array",
                    "maxItems": 128,
                    "items": {"type": "string"},
                    "description": "Workspace-relative file paths to snapshot (`save`, optional if inside a dirty Git repo) or selectively roll back (`restore`, optional — defaults to all files in the checkpoint)."
                }
            }
        }),
    }
}

fn normalize_paths(raw: Option<Vec<String>>) -> Result<Vec<String>, &'static str> {
    let Some(list) = raw else {
        return Ok(Vec::new());
    };
    if list.len() > MAX_CHECKPOINT_FILES {
        return Err("paths may list at most 128 files");
    }
    let mut out = Vec::with_capacity(list.len());
    for p in list {
        let norm = normalize_relative_path(&p)
            .ok_or("path must be relative to the working directory, without `..`")?;
        if norm.is_empty() {
            return Err("checkpoint paths must name files, not the workspace root");
        }
        if protected(&norm) {
            return Err("path is protected and cannot be included in a checkpoint");
        }
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    Ok(out)
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let raw: RawArgs =
        serde_json::from_value(Value::Object(call.arguments.clone())).map_err(|_| INVALID)?;
    let op = match raw.operation.as_str() {
        "save" => {
            if raw.id.is_some() {
                return Err("save does not accept id");
            }
            let paths = normalize_paths(raw.paths)?;
            let label = raw
                .label
                .unwrap_or_else(|| "manual".to_owned())
                .chars()
                .take(80)
                .collect();
            Operation::Save { label, paths }
        }
        "list" => {
            if raw.id.is_some() || raw.label.is_some() || raw.paths.is_some() {
                return Err("list does not accept id, label, or paths");
            }
            Operation::List
        }
        "diff" => {
            if raw.label.is_some() || raw.paths.is_some() {
                return Err("diff only accepts id");
            }
            let id = raw.id.ok_or("diff requires checkpoint id")?;
            if id.trim().is_empty() {
                return Err("checkpoint id cannot be empty");
            }
            Operation::Diff { id }
        }
        "restore" => {
            if raw.label.is_some() {
                return Err("restore does not accept label");
            }
            let id = raw.id.ok_or("restore requires checkpoint id")?;
            if id.trim().is_empty() {
                return Err("checkpoint id cannot be empty");
            }
            let paths = normalize_paths(raw.paths)?;
            Operation::Restore { id, paths }
        }
        _ => return Err("unsupported workspace_checkpoint operation"),
    };
    let primary_path = op.extra_paths().first().cloned().unwrap_or_default();
    Ok(PreparedCall {
        tool: WORKSPACE_CHECKPOINT,
        path: primary_path,
        arguments: Arguments::Checkpoint(op),
    })
}

pub(super) fn run(
    workspace: &Workspace,
    op: &Operation,
) -> Result<(String, Option<WriteReport>), ToolFailure> {
    match op {
        Operation::Save { label, paths } => {
            let target_paths = if paths.is_empty() {
                discover_dirty_git_paths(workspace)?
            } else {
                paths.clone()
            };
            if target_paths.is_empty() {
                return Err("no dirty files found to checkpoint; pass explicit `paths`".into());
            }
            if target_paths.len() > MAX_CHECKPOINT_FILES {
                return Err("too many files to checkpoint (max 128); pass explicit `paths`".into());
            }
            let mut snapshots: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
            let mut total_bytes = 0usize;
            for rel in &target_paths {
                if protected(rel) || workspace.overlaps_state(rel) {
                    return Err("checkpoint path is protected or overlaps ahi state".into());
                }
                let (disk, exists) = workspace.resolve_for_write(rel)?;
                if exists {
                    let (_, bytes) = read_text(&disk)?;
                    total_bytes = total_bytes.saturating_add(bytes.len());
                    if total_bytes > MAX_CHECKPOINT_BYTES {
                        return Err("checkpoint exceeds 16 MiB total cap".into());
                    }
                    snapshots.insert(rel.clone(), Some(bytes));
                } else {
                    snapshots.insert(rel.clone(), None);
                }
            }
            let id = workspace
                .checkpoints
                .record_snapshot(label.clone(), snapshots)
                .ok_or("cannot store checkpoint")?;
            let payload = json!({
                "id": id,
                "label": label,
                "file_count": target_paths.len(),
                "files": target_paths,
                "bytes": total_bytes,
            });
            let out = serde_json::to_string_pretty(&payload)
                .map_err(|_| ToolFailure::from("cannot serialize checkpoint response"))?;
            Ok((out, None))
        }
        Operation::List => {
            let entries = workspace.checkpoints.list()?;
            let payload = json!({ "checkpoints": entries });
            let out = serde_json::to_string_pretty(&payload)
                .map_err(|_| ToolFailure::from("cannot serialize checkpoint list"))?;
            Ok((out, None))
        }
        Operation::Diff { id } => {
            let cp = workspace.checkpoints.get(id)?;
            let mut out = String::new();
            let mut changed_files = 0usize;
            for (rel, saved) in &cp.files {
                let current = workspace
                    .resolve_for_write(rel)
                    .ok()
                    .and_then(|(disk, exists)| {
                        exists
                            .then(|| read_text(&disk).ok().map(|(t, _)| t))
                            .flatten()
                    });
                let saved_text = saved
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(b).into_owned());
                if saved_text == current {
                    continue;
                }
                changed_files += 1;
                let _ = writeln!(out, "=== {rel} ===");
                match (saved_text.as_deref(), current.as_deref()) {
                    (Some(old), Some(new)) => {
                        append_compact_diff(&mut out, old, new);
                    }
                    (None, Some(new)) => {
                        let _ = writeln!(out, "(created since {id}: {} lines)", line_count(new));
                        for (i, line) in new.lines().take(20).enumerate() {
                            let _ = writeln!(out, "+{:>4} | {line}", i + 1);
                        }
                    }
                    (Some(old), None) => {
                        let _ =
                            writeln!(out, "(deleted since {id}: was {} lines)", line_count(old));
                    }
                    (None, None) => {}
                }
                if out.len() >= MAX_DIFF_BYTES {
                    out.truncate(MAX_DIFF_BYTES);
                    out.push_str("\n[diff truncated at 48 KiB]");
                    break;
                }
            }
            if changed_files == 0 {
                Ok((
                    format!("no changes since checkpoint {id} ({})", cp.label),
                    None,
                ))
            } else {
                Ok((out, None))
            }
        }
        Operation::Restore { id, paths } => {
            let cp = workspace.checkpoints.get(id)?;
            let targets: Vec<String> = if paths.is_empty() {
                cp.files.keys().cloned().collect()
            } else {
                for p in paths {
                    if !cp.files.contains_key(p) {
                        return Err(ToolFailure {
                            message: format!("path `{p}` is not recorded in checkpoint `{id}`"),
                            ran: None,
                        });
                    }
                }
                paths.clone()
            };

            // Validate every target before modifying any file on disk.
            let mut resolved = Vec::with_capacity(targets.len());
            for rel in &targets {
                if protected(rel) || workspace.overlaps_state(rel) {
                    return Err("cannot restore protected path or ahi state".into());
                }
                let (disk, _) = workspace.resolve_for_write(rel)?;
                let saved = cp.files.get(rel).cloned().flatten();
                resolved.push((rel.clone(), disk, saved));
            }

            let mut restored_files = 0usize;
            let mut removed_files = 0usize;
            let mut total_added = 0usize;
            let mut total_removed = 0usize;
            let mut last_report: Option<WriteReport> = None;

            for (_rel, disk, saved) in &resolved {
                let current_bytes = disk
                    .symlink_metadata()
                    .ok()
                    .and_then(|_| read_text(disk).ok().map(|(_, b)| b));
                match (saved, current_bytes) {
                    (Some(orig), Some(cur)) if orig == &cur => {}
                    (Some(orig), Some(cur)) => {
                        let added = line_count(&String::from_utf8_lossy(orig));
                        let removed = line_count(&String::from_utf8_lossy(&cur));
                        let rep = WriteReport::replace(disk, &cur, orig, added, removed)?;
                        total_added += added;
                        total_removed += removed;
                        restored_files += 1;
                        last_report = Some(rep);
                    }
                    (Some(orig), None) => {
                        if let Some(parent) = disk.parent() {
                            fs::create_dir_all(parent)
                                .map_err(|_| ToolFailure::from("cannot create parent directory"))?;
                        }
                        crate::execution::fs::create_new(disk, orig).map_err(|_| {
                            ToolFailure::from("cannot recreate file from checkpoint")
                        })?;
                        let added = line_count(&String::from_utf8_lossy(orig));
                        total_added += added;
                        restored_files += 1;
                        last_report = Some(WriteReport {
                            before: None,
                            after: format!("restored:{id}"),
                            lines_added: total_added,
                            lines_removed: total_removed,
                        });
                    }
                    (None, Some(cur)) => {
                        fs::remove_file(disk).map_err(|_| {
                            ToolFailure::from("cannot remove file created after checkpoint")
                        })?;
                        let removed = line_count(&String::from_utf8_lossy(&cur));
                        total_removed += removed;
                        removed_files += 1;
                        last_report = Some(WriteReport {
                            before: Some(format!("removed:{id}")),
                            after: String::new(),
                            lines_added: total_added,
                            lines_removed: total_removed,
                        });
                    }
                    (None, None) => {}
                }
            }

            let aggregate = last_report.map(|mut r| {
                r.lines_added = total_added;
                r.lines_removed = total_removed;
                r
            });
            let summary = format!(
                "restored checkpoint {id} ({}): {restored_files} file(s) restored, {removed_files} created file(s) removed",
                cp.label
            );
            Ok((summary, aggregate))
        }
    }
}

fn discover_dirty_git_paths(workspace: &Workspace) -> Result<Vec<String>, &'static str> {
    if workspace.overlaps_state("") {
        return Err("Git inspection overlaps ahi's private directories; pass explicit `paths`");
    }
    let repo = Repository::open(workspace.root())
        .map_err(|_| "not a Git repository; pass explicit `paths` to save a checkpoint")?;
    let mut opts = StatusOptions::new();
    opts.no_refresh(true)
        .update_index(false)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .exclude_submodules(true);
    let statuses = repo
        .statuses(Some(&mut opts))
        .map_err(|_| "cannot read Git status")?;
    let mut out = Vec::new();
    for entry in statuses.iter() {
        let raw = String::from_utf8_lossy(entry.path_bytes());
        let Some(norm) = normalize_relative_path(&raw) else {
            continue;
        };
        if norm.is_empty() || protected(&norm) || workspace.overlaps_state(&norm) {
            continue;
        }
        if let Ok((_disk, _exists)) = workspace.resolve_for_write(&norm) {
            if !out.contains(&norm) {
                out.push(norm);
            }
        }
        if out.len() >= MAX_CHECKPOINT_FILES {
            break;
        }
    }
    Ok(out)
}

fn append_compact_diff(out: &mut String, old: &str, new: &str) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }
    let _ = writeln!(
        out,
        "@@ -{},{} +{},{} @@",
        prefix + 1,
        old_end - prefix,
        prefix + 1,
        new_end - prefix
    );
    for (i, line) in old_lines[prefix..old_end].iter().take(40).enumerate() {
        let _ = writeln!(out, "-{:>4} | {line}", prefix + i + 1);
    }
    if old_end - prefix > 40 {
        let _ = writeln!(out, "... ({} more removed lines)", old_end - prefix - 40);
    }
    for (i, line) in new_lines[prefix..new_end].iter().take(40).enumerate() {
        let _ = writeln!(out, "+{:>4} | {line}", prefix + i + 1);
    }
    if new_end - prefix > 40 {
        let _ = writeln!(out, "... ({} more added lines)", new_end - prefix - 40);
    }
}
