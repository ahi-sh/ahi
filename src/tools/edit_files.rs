//! `edit_files`: transactional multi-file editing (up to 16 files in one call).
//!
//! Two-phase commit:
//! 1. **Validate & compute in memory** — checks every path (no duplicates, no
//!    protected files, no symlinks, valid UTF-8 <= 8 MiB) and computes every
//!    transformed file buffer BEFORE writing a single byte on disk. If any
//!    edit fails, zero files are modified.
//! 2. **Auto-checkpoint & atomic apply** — records an in-session undo
//!    checkpoint in `workspace.checkpoints` before applying files atomically,
//!    and rolls back already-written files if an OS write error occurs mid-batch.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use super::edit_lines::{self, Hunk, RawHunk};
use super::helpers::Workspace;
use super::write_file::{line_count, read_text, WriteReport, MAX_WRITE_BYTES};
use super::{protected, Arguments, PreparedCall, ToolCall, ToolFailure, ToolSchema, INVALID};
use crate::tool_policy::{normalize_host_path, normalize_relative_path};

pub(crate) const EDIT_FILES: &str = "edit_files";
pub(super) const MAX_BATCH_EDITS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileOp {
    Replace {
        old: String,
        new: String,
        replace_all: bool,
    },
    Lines {
        hunks: Vec<Hunk>,
    },
    Write {
        content: String,
        overwrite: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileEdit {
    pub(super) path: String,
    pub(super) op: FileOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchEdit {
    pub(super) edits: Vec<FileEdit>,
    pub(super) dry_run: bool,
    pub(super) label: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFileEdit {
    path: String,
    #[serde(default)]
    old: Option<String>,
    #[serde(default)]
    new: Option<String>,
    #[serde(default)]
    replace_all: Option<bool>,
    #[serde(default)]
    hunks: Option<Vec<RawHunk>>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    overwrite: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArgs {
    edits: Vec<RawFileEdit>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    label: Option<String>,
}

pub(super) fn schema(host_paths: bool) -> ToolSchema {
    let path_desc = if host_paths {
        "Workspace-relative path or plain absolute host path."
    } else {
        "Workspace-relative file path."
    };
    ToolSchema {
        name: EDIT_FILES.into(),
        description: "Transactionally edit, patch, or create up to 16 UTF-8 files in one call. All edits are validated and computed in memory before any byte is written (all succeed or zero files change), and an automatic in-session undo checkpoint is recorded before committing. Each entry uses exactly one mode: exact literal (`old` + `new`, optional `replace_all`), line-range `hunks` (`start_line`, optional `end_line`, `new`), or whole-file `content` (optional `overwrite`). Pass `dry_run: true` to validate and preview without writing.".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["edits"],
            "properties": {
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_BATCH_EDITS,
                    "description": "1 to 16 distinct file edits applied together as one atomic transaction.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["path"],
                        "properties": {
                            "path": {"type": "string", "description": path_desc},
                            "old": {"type": "string", "description": "Exact existing text to replace (literal mode)."},
                            "new": {"type": "string", "description": "Replacement text (literal mode)."},
                            "replace_all": {"type": "boolean", "description": "Replace every occurrence of `old` instead of requiring uniqueness."},
                            "hunks": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 64,
                                "description": "Non-overlapping 1-based line hunks addressing the original file.",
                                "items": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "required": ["start_line", "new"],
                                    "properties": {
                                        "start_line": {"type": "integer", "minimum": 1},
                                        "end_line": {"type": "integer", "minimum": 1},
                                        "new": {"type": "string"}
                                    }
                                }
                            },
                            "content": {"type": "string", "description": "Full file content (create or replace mode)."},
                            "overwrite": {"type": "boolean", "description": "With `content`, true replaces an existing file; false (default) creates a new file."}
                        }
                    }
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Validate and preview all edits without modifying disk (default false)."
                },
                "label": {
                    "type": "string",
                    "description": "Optional label for the automatic pre-edit undo checkpoint."
                }
            }
        }),
    }
}

pub(super) fn prepare(call: &ToolCall, host_paths: bool) -> Result<PreparedCall, &'static str> {
    let raw: RawArgs = super::deserialize_arguments(&call.arguments)?;
    if raw.edits.is_empty() || raw.edits.len() > MAX_BATCH_EDITS {
        return Err("edits must contain between 1 and 16 file entries");
    }

    let mut seen = BTreeSet::new();
    let mut edits = Vec::with_capacity(raw.edits.len());
    let mut total_bytes = 0usize;

    for entry in raw.edits {
        let path = if host_paths && std::path::Path::new(&entry.path).is_absolute() {
            normalize_host_path(&entry.path)
                .ok_or("an absolute path must be spelled plainly, without `.` or `..`")?
        } else {
            normalize_relative_path(&entry.path)
                .ok_or("path must be relative to the working directory, without `..`")?
        };
        if path.is_empty() {
            return Err("each edit entry must name a file path");
        }
        if protected(&path) {
            return Err("path is protected and may not be changed by the model");
        }
        if !seen.insert(path.clone()) {
            return Err("duplicate path in edit_files batch; combine edits for one file into a single entry");
        }

        let mode_count = usize::from(entry.old.is_some() || entry.new.is_some())
            + usize::from(entry.hunks.is_some())
            + usize::from(entry.content.is_some());
        if mode_count != 1 {
            return Err(
                "each edit entry must use exactly one mode: (old + new), hunks, or content",
            );
        }

        let op = if entry.old.is_some() || entry.new.is_some() {
            if entry.overwrite.is_some() {
                return Err("overwrite only applies to content mode");
            }
            let old = entry.old.ok_or("literal edit requires `old`")?;
            let new = entry.new.ok_or("literal edit requires `new`")?;
            if old.is_empty() || old.contains('\0') || new.contains('\0') {
                return Err("old must be non-empty text without NUL, and new must not contain NUL");
            }
            total_bytes = total_bytes.saturating_add(new.len());
            FileOp::Replace {
                old,
                new,
                replace_all: entry.replace_all.unwrap_or(false),
            }
        } else if let Some(raw_hunks) = entry.hunks {
            if entry.replace_all.is_some() || entry.overwrite.is_some() {
                return Err("hunks mode does not accept replace_all or overwrite");
            }
            let hunks = edit_lines::validate(raw_hunks)?;
            total_bytes = total_bytes.saturating_add(edit_lines::replacement_bytes(&hunks));
            FileOp::Lines { hunks }
        } else {
            if entry.replace_all.is_some() {
                return Err("content mode does not accept replace_all");
            }
            let content = entry.content.ok_or(INVALID)?;
            if content.contains('\0') {
                return Err("content must not contain NUL bytes");
            }
            total_bytes = total_bytes.saturating_add(content.len());
            FileOp::Write {
                content,
                overwrite: entry.overwrite.unwrap_or(false),
            }
        };

        if total_bytes > MAX_WRITE_BYTES {
            return Err("combined edit_files payload exceeds 8 MiB");
        }
        edits.push(FileEdit { path, op });
    }

    let primary = edits[0].path.clone();
    let label = raw.label.map(|l| l.chars().take(80).collect());
    Ok(PreparedCall {
        tool: EDIT_FILES,
        path: primary,
        arguments: Arguments::EditBatch(Box::new(BatchEdit {
            edits,
            dry_run: raw.dry_run,
            label,
        })),
    })
}

pub(super) fn detail(batch: &BatchEdit) -> String {
    let prefix = if batch.dry_run { "dry-run " } else { "" };
    format!(
        "{prefix}{} file{}",
        batch.edits.len(),
        if batch.edits.len() == 1 { "" } else { "s" }
    )
}

struct PlannedWrite {
    rel_path: String,
    disk_path: PathBuf,
    existed: bool,
    before_bytes: Option<Arc<[u8]>>,
    after_bytes: Vec<u8>,
    added: usize,
    removed: usize,
    summary_line: String,
    hunk_headers: String,
}

pub(super) fn run(
    workspace: &Workspace,
    batch: &BatchEdit,
) -> Result<(String, Option<WriteReport>), ToolFailure> {
    // Phase 1: Validate every file and compute every new buffer in memory.
    let mut planned = Vec::with_capacity(batch.edits.len());
    for entry in &batch.edits {
        if protected(&entry.path) {
            return Err(ToolFailure {
                message: format!("{}: path is protected", entry.path),
                ran: None,
            });
        }
        let (disk_path, exists) =
            workspace
                .resolve_for_write(&entry.path)
                .map_err(|msg| ToolFailure {
                    message: format!("{}: {msg}", entry.path),
                    ran: None,
                })?;

        match &entry.op {
            FileOp::Replace {
                old,
                new,
                replace_all,
            } => {
                if !exists {
                    return Err(ToolFailure {
                        message: format!("{}: file does not exist", entry.path),
                        ran: None,
                    });
                }
                let text = read_text(&disk_path).map_err(|msg| ToolFailure {
                    message: format!("{}: {msg}", entry.path),
                    ran: None,
                })?;
                let (after, matches) = match super::edit_file::replace_single_pass(
                    &text,
                    old.as_str(),
                    new.as_str(),
                    *replace_all,
                ) {
                    Ok(ok) => ok,
                    Err(0) => {
                        return Err(ToolFailure {
                            message: format!("{}: old text not found", entry.path),
                            ran: None,
                        });
                    }
                    Err(matches) => {
                        return Err(ToolFailure {
                            message: format!(
                                "{}: old text matched {matches} times; include more context or set replace_all",
                                entry.path
                            ),
                            ran: None,
                        });
                    }
                };
                let added = line_count(new) * matches;
                let removed = line_count(old) * matches;
                planned.push(PlannedWrite {
                    rel_path: entry.path.clone(),
                    disk_path,
                    existed: true,
                    before_bytes: Some(Arc::from(text.into_bytes())),
                    after_bytes: after.into_bytes(),
                    added,
                    removed,
                    summary_line: format!(
                        "{}: replaced {matches} occurrence{} (+{added} -{removed} lines)",
                        entry.path,
                        if matches == 1 { "" } else { "s" }
                    ),
                    hunk_headers: String::new(),
                });
            }
            FileOp::Lines { hunks } => {
                if !exists {
                    return Err(ToolFailure {
                        message: format!("{}: file does not exist", entry.path),
                        ran: None,
                    });
                }
                let text = read_text(&disk_path).map_err(|msg| ToolFailure {
                    message: format!("{}: {msg}", entry.path),
                    ran: None,
                })?;
                let (after, headers, added, removed) = edit_lines::apply_in_memory(&text, hunks)
                    .map_err(|err| ToolFailure {
                        message: format!("{}: {}", entry.path, err.message),
                        ran: None,
                    })?;
                planned.push(PlannedWrite {
                    rel_path: entry.path.clone(),
                    disk_path,
                    existed: true,
                    before_bytes: Some(Arc::from(text.into_bytes())),
                    after_bytes: after.into_bytes(),
                    added,
                    removed,
                    summary_line: format!(
                        "{}: {} hunk{} (+{added} -{removed} lines)",
                        entry.path,
                        hunks.len(),
                        if hunks.len() == 1 { "" } else { "s" }
                    ),
                    hunk_headers: headers,
                });
            }
            FileOp::Write { content, overwrite } => {
                let lines = line_count(content);
                if !*overwrite {
                    if exists {
                        return Err(ToolFailure {
                            message: format!(
                                "{}: file exists; set overwrite: true to replace it",
                                entry.path
                            ),
                            ran: None,
                        });
                    }
                    planned.push(PlannedWrite {
                        rel_path: entry.path.clone(),
                        disk_path,
                        existed: false,
                        before_bytes: None,
                        after_bytes: content.as_bytes().to_vec(),
                        added: lines,
                        removed: 0,
                        summary_line: format!("{}: create ({lines} lines)", entry.path),
                        hunk_headers: String::new(),
                    });
                } else {
                    if !exists {
                        return Err(ToolFailure {
                            message: format!(
                                "{}: file does not exist; overwrite applies to an existing file",
                                entry.path
                            ),
                            ran: None,
                        });
                    }
                    let before_text = read_text(&disk_path).map_err(|msg| ToolFailure {
                        message: format!("{}: {msg}", entry.path),
                        ran: None,
                    })?;
                    let removed = line_count(&before_text);
                    planned.push(PlannedWrite {
                        rel_path: entry.path.clone(),
                        disk_path,
                        existed: true,
                        before_bytes: Some(Arc::from(before_text.into_bytes())),
                        after_bytes: content.as_bytes().to_vec(),
                        added: lines,
                        removed,
                        summary_line: format!(
                            "{}: replace ({lines} lines, was {removed})",
                            entry.path
                        ),
                        hunk_headers: String::new(),
                    });
                }
            }
        }
    }

    let total_added: usize = planned.iter().map(|p| p.added).sum();
    let total_removed: usize = planned.iter().map(|p| p.removed).sum();

    if batch.dry_run {
        let mut out = format!(
            "dry-run ok: {} file{} validated (+{total_added} -{total_removed} lines); no files modified\n",
            planned.len(),
            if planned.len() == 1 { "" } else { "s" }
        );
        for item in &planned {
            let _ = writeln!(out, "- {}", item.summary_line);
            if !item.hunk_headers.is_empty() {
                out.push_str(&item.hunk_headers);
            }
        }
        return Ok((out, None));
    }

    // Record an automatic in-session undo checkpoint before writing any bytes.
    let mut snapshot_map: BTreeMap<String, Option<Arc<[u8]>>> = BTreeMap::new();
    for item in &planned {
        // Checkpoints store workspace-relative paths only.
        if !std::path::Path::new(&item.rel_path).is_absolute() {
            snapshot_map.insert(item.rel_path.clone(), item.before_bytes.clone());
        }
    }
    let cp_label = batch
        .label
        .clone()
        .unwrap_or_else(|| format!("auto before edit_files ({} files)", planned.len()));
    let checkpoint_id = workspace
        .checkpoints
        .record_snapshot(cp_label, snapshot_map);

    // Phase 2: Atomic per-file writes with automatic rollback if any write fails.
    let mut committed: Vec<usize> = Vec::with_capacity(planned.len());
    let mut last_report: Option<WriteReport> = None;

    for (idx, item) in planned.iter().enumerate() {
        let write_res: Result<WriteReport, &'static str> = if item.existed {
            let before = item.before_bytes.as_deref().unwrap_or(&[]);
            WriteReport::replace(
                &item.disk_path,
                before,
                &item.after_bytes,
                item.added,
                item.removed,
            )
        } else {
            if let Some(parent) = item.disk_path.parent() {
                if fs::create_dir_all(parent).is_err() {
                    rollback(&planned, &committed);
                    return Err(ToolFailure {
                        message: format!(
                            "{}: cannot create parent directory (transaction rolled back)",
                            item.rel_path
                        ),
                        ran: None,
                    });
                }
            }
            crate::execution::fs::create_new(&item.disk_path, &item.after_bytes)
                .map_err(|_| "cannot create file")
                .map(|()| WriteReport {
                    before: None,
                    after: format!("created:{}", item.rel_path),
                    lines_added: item.added,
                    lines_removed: 0,
                })
        };

        match write_res {
            Ok(rep) => {
                committed.push(idx);
                last_report = Some(rep);
            }
            Err(msg) => {
                rollback(&planned, &committed);
                return Err(ToolFailure {
                    message: format!("{}: {msg} (transaction rolled back)", item.rel_path),
                    ran: None,
                });
            }
        }
    }

    let aggregate = last_report.map(|mut rep| {
        rep.lines_added = total_added;
        rep.lines_removed = total_removed;
        rep
    });

    let mut out = format!(
        "applied {} file edit{} (+{total_added} -{total_removed} lines)",
        planned.len(),
        if planned.len() == 1 { "" } else { "s" }
    );
    if let Some(id) = checkpoint_id {
        let _ = write!(
            out,
            " [undo checkpoint: {id}; use workspace_checkpoint restore to revert]"
        );
    }
    out.push('\n');
    for item in &planned {
        let _ = writeln!(out, "- {}", item.summary_line);
        if !item.hunk_headers.is_empty() {
            out.push_str(&item.hunk_headers);
        }
    }
    Ok((out, aggregate))
}

fn rollback(planned: &[PlannedWrite], committed: &[usize]) {
    for &idx in committed.iter().rev() {
        let item = &planned[idx];
        if let Some(orig) = &item.before_bytes {
            let _ = crate::execution::fs::atomic_replace(&item.disk_path, orig);
        } else {
            let _ = fs::remove_file(&item.disk_path);
        }
    }
}
