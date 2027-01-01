//! Fixed, read-only Git operations on single files and sets of files.
//!
//! `libgit2` reads the repository directly: no shell, git executable, pager,
//! hooks, external filters, or textconv commands.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::Ordering;

use git2::{BlameOptions, DiffFormat, DiffOptions, Repository, StatusOptions};

use super::*;

const CAP: usize = 32_768;
const MAX_PATHS: usize = 64;
const MAX_FILE_HISTORY_PATHS: usize = 32;
const MAX_BLAME_LINES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    Status {
        #[serde(default)]
        paths: Vec<String>,
    },
    Diff {
        #[serde(default)]
        staged: bool,
        #[serde(default)]
        base: Option<String>,
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        stat_only: bool,
        #[serde(default)]
        paths: Vec<String>,
    },
    Log {
        #[serde(default = "default_count")]
        count: usize,
        #[serde(default)]
        rev: Option<String>,
        #[serde(default)]
        include_files: bool,
        #[serde(default)]
        paths: Vec<String>,
    },
    Show {
        #[serde(default)]
        rev: Option<String>,
        #[serde(default)]
        stat_only: bool,
        #[serde(default)]
        paths: Vec<String>,
    },
    FileHistory {
        #[serde(default)]
        paths: Vec<String>,
    },
    Blame {
        #[serde(default = "default_start_line")]
        start_line: usize,
        #[serde(default)]
        end_line: Option<usize>,
    },
    Impact {
        #[serde(default)]
        base: Option<String>,
    },
}

fn default_count() -> usize {
    10
}

fn default_start_line() -> usize {
    1
}

impl Operation {
    pub(super) fn extra_paths(&self) -> &[String] {
        match self {
            Self::Status { paths }
            | Self::Diff { paths, .. }
            | Self::Log { paths, .. }
            | Self::Show { paths, .. }
            | Self::FileHistory { paths } => paths,
            Self::Blame { .. } | Self::Impact { .. } => &[],
        }
    }

    fn extra_paths_mut(&mut self) -> Option<&mut Vec<String>> {
        match self {
            Self::Status { paths }
            | Self::Diff { paths, .. }
            | Self::Log { paths, .. }
            | Self::Show { paths, .. }
            | Self::FileHistory { paths } => Some(paths),
            Self::Blame { .. } | Self::Impact { .. } => None,
        }
    }
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema {
        name: "git_inspect".into(),
        description: "Inspect this workspace Git repository without running external commands or hooks. Supports single `path` or multi-file `paths[]` (up to 64 literal workspace paths, not globs). Operations: `status` (branch and changed paths), `diff` (staged, unstaged, or `base`/`target` ref diff with optional `stat_only`), `log` (recent commits with optional `rev` range and `include_files`), `show` (commit metadata + diffstat/patch), `file_history` (batch status + last-modified commit summary across up to 32 files in one call), `blame` (bounded line attribution for a file), and `impact` (maps changed files to affected workspace Cargo packages, transitive dependents, and targeted fast test commands).".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation"],
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["status", "diff", "log", "show", "file_history", "blame", "impact"]
                },
                "path": {"type": "string", "description": "Single literal workspace-relative file or directory path"},
                "paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "maxItems": MAX_PATHS,
                    "description": "Set of literal workspace-relative file or directory paths (up to 64; up to 32 for file_history)"
                },
                "staged": {"type": "boolean", "description": "diff only: inspect staged index changes"},
                "base": {"type": "string", "description": "diff only: base Git ref/commit (e.g. main, HEAD~3)"},
                "target": {"type": "string", "description": "diff only: optional target Git ref/commit to compare against base"},
                "stat_only": {"type": "boolean", "description": "diff/show: return compact file-level +/- diffstat instead of full patch"},
                "count": {"type": "integer", "minimum": 1, "maximum": 50, "description": "log only: maximum commits (default 10)"},
                "rev": {"type": "string", "description": "log/show: commit ref or A..B range (default HEAD)"},
                "include_files": {"type": "boolean", "description": "log only: include changed file paths under each commit"},
                "start_line": {"type": "integer", "minimum": 1, "description": "blame only: 1-based first line (default 1)"},
                "end_line": {"type": "integer", "minimum": 1, "description": "blame only: 1-based last line inclusive (max 200 lines per call)"}
            }
        }),
    }
}

fn valid_rev(rev: &str) -> bool {
    !rev.is_empty()
        && rev.len() <= 256
        && !rev.starts_with('-')
        && !rev.bytes().any(|b| b.is_ascii_control() || b == b' ')
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let path = match call.arguments.get("path") {
        None => String::new(),
        Some(Value::String(s)) => normalize_relative_path(s).ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let mut op: Operation = super::deserialize_arguments_without(&call.arguments, "path")?;

    if let Some(paths) = op.extra_paths_mut() {
        if paths.len() > MAX_PATHS {
            return Err("paths may contain at most 64 entries");
        }
        for p in paths.iter_mut() {
            let norm = normalize_relative_path(p)
                .filter(|s| !s.is_empty())
                .ok_or("paths must contain non-empty workspace-relative paths")?;
            *p = norm;
        }
    }

    match &op {
        Operation::Log { count, rev, .. } => {
            if !(1..=50).contains(count) {
                return Err(INVALID);
            }
            if rev.as_deref().is_some_and(|r| !valid_rev(r)) {
                return Err("invalid Git revision specification");
            }
        }
        Operation::Diff {
            base,
            target,
            staged,
            ..
        } => {
            if target.is_some() && base.is_none() {
                return Err("diff target requires a base revision");
            }
            if *staged && target.is_some() {
                return Err("diff staged cannot be combined with target revision");
            }
            if base.as_deref().is_some_and(|r| !valid_rev(r))
                || target.as_deref().is_some_and(|r| !valid_rev(r))
            {
                return Err("invalid Git revision specification");
            }
        }
        Operation::Show { rev, .. } => {
            if rev.as_deref().is_some_and(|r| !valid_rev(r)) {
                return Err("invalid Git revision specification");
            }
        }
        Operation::FileHistory { paths } => {
            let total = paths.len() + usize::from(!path.is_empty());
            if total == 0 || total > MAX_FILE_HISTORY_PATHS {
                return Err("file_history requires between 1 and 32 workspace-relative paths");
            }
        }
        Operation::Blame {
            start_line,
            end_line,
        } => {
            if path.is_empty() {
                return Err("blame requires a single workspace-relative file `path`");
            }
            if *start_line == 0 {
                return Err(INVALID);
            }
            if let Some(end) = *end_line {
                if end < *start_line || end - *start_line + 1 > MAX_BLAME_LINES {
                    return Err("blame line range must be valid and at most 200 lines");
                }
            }
        }
        Operation::Impact { base } => {
            if base.as_deref().is_some_and(|r| !valid_rev(r)) {
                return Err("invalid Git revision specification");
            }
        }
        Operation::Status { .. } => {}
    }

    Ok(PreparedCall {
        tool: "git_inspect",
        path,
        arguments: Arguments::Inspect(op),
    })
}

fn collect_filter_paths<'a>(path: &'a str, extra: &'a [String]) -> Vec<&'a str> {
    let mut all = Vec::with_capacity(extra.len() + 1);
    if !path.is_empty() {
        all.push(path);
    }
    for p in extra {
        if !all.contains(&p.as_str()) {
            all.push(p.as_str());
        }
    }
    all
}

fn resolve_commit<'a>(repo: &'a Repository, rev: &str) -> Result<git2::Commit<'a>, &'static str> {
    repo.revparse_single(rev)
        .and_then(|obj| obj.peel_to_commit())
        .map_err(|_| "cannot resolve Git revision")
}

fn resolve_tree<'a>(repo: &'a Repository, rev: &str) -> Result<git2::Tree<'a>, &'static str> {
    repo.revparse_single(rev)
        .and_then(|obj| obj.peel_to_tree())
        .map_err(|_| "cannot resolve Git revision tree")
}

fn filter_oids(tree: Option<&git2::Tree<'_>>, filters: &[&str]) -> Vec<Option<git2::Oid>> {
    filters
        .iter()
        .map(|&p| tree.and_then(|t| t.get_path(Path::new(p)).ok().map(|e| e.id())))
        .collect()
}

fn commit_changed_files(
    repo: &Repository,
    tree: Option<&git2::Tree<'_>>,
    parent_tree: Option<&git2::Tree<'_>>,
    filters: &[&str],
) -> Vec<String> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    let mut opts = DiffOptions::new();
    opts.ignore_submodules(true).disable_pathspec_match(true);
    for &p in filters {
        if opts.pathspec(p).is_err() {
            return Vec::new();
        }
    }
    let Ok(diff) = repo.diff_tree_to_tree(parent_tree, Some(tree), Some(&mut opts)) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for delta in diff.deltas().take(32) {
        if let Some(p) = delta.new_file().path().or_else(|| delta.old_file().path()) {
            files.push(p.to_string_lossy().replace('\\', "/"));
        }
    }
    files
}

fn append_diff_stat(
    diff: &git2::Diff,
    append: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<(), &'static str> {
    let stats = diff.stats().map_err(|_| "cannot compute Git diffstat")?;
    let buf = stats
        .to_buf(git2::DiffStatsFormat::FULL, 100)
        .map_err(|_| "cannot format Git diffstat")?;
    let _ = append(buf.as_str().unwrap_or("").as_bytes());
    Ok(())
}

pub(super) fn run(
    ws: &Workspace,
    path: &str,
    op: &Operation,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let filters = collect_filter_paths(path, op.extra_paths());
    if ws.overlaps_state(path) || filters.iter().any(|p| ws.overlaps_state(p)) {
        return Err("Git inspection overlaps ahi's private directories");
    }
    let repo = Repository::open(ws.root()).map_err(|_| "workspace is not a Git working tree")?;
    if repo
        .workdir()
        .and_then(|p| p.canonicalize().ok())
        .as_deref()
        != Some(ws.root())
    {
        return Err("Git working tree must be the workspace root");
    }

    if matches!(op, Operation::FileHistory { .. }) {
        return run_file_history(&repo, &filters, cancel);
    }
    if let Operation::Impact { base } = op {
        return run_impact(ws, &repo, base.as_deref());
    }

    let mut out = Vec::new();
    let mut cut = false;
    let mut append = |s: &[u8]| {
        let n = s.len().min(CAP - out.len());
        out.extend_from_slice(&s[..n]);
        cut |= n != s.len();
        !cut && !cancel.load(Ordering::Relaxed)
    };

    match op {
        Operation::Status { .. } => {
            let mut opts = StatusOptions::new();
            opts.no_refresh(true)
                .update_index(false)
                .include_untracked(true)
                .exclude_submodules(true)
                .disable_pathspec_match(true);
            for &p in &filters {
                opts.pathspec(p).map_err(|_| "invalid Git pathspec")?;
            }
            let head = repo.head().ok();
            append(
                format!(
                    "branch {}\n",
                    head.as_ref()
                        .map(|h| h.shorthand().unwrap_or("(non-UTF-8 branch)"))
                        .unwrap_or("(unborn)")
                )
                .as_bytes(),
            );
            for entry in repo
                .statuses(Some(&mut opts))
                .map_err(|_| "cannot inspect Git status")?
                .iter()
            {
                if !append(
                    format!(
                        "{:?} {}\n",
                        entry.status(),
                        String::from_utf8_lossy(entry.path_bytes())
                    )
                    .as_bytes(),
                ) {
                    break;
                }
            }
        }
        Operation::Diff {
            staged,
            base,
            target,
            stat_only,
            ..
        } => {
            let mut opts = DiffOptions::new();
            opts.ignore_submodules(true).disable_pathspec_match(true);
            for &p in &filters {
                opts.pathspec(p).map_err(|_| "invalid Git pathspec")?;
            }
            let diff = match (base.as_deref(), target.as_deref()) {
                (Some(b), Some(t)) => {
                    let b_tree = resolve_tree(&repo, b)?;
                    let t_tree = resolve_tree(&repo, t)?;
                    repo.diff_tree_to_tree(Some(&b_tree), Some(&t_tree), Some(&mut opts))
                }
                (Some(b), None) if *staged => {
                    let b_tree = resolve_tree(&repo, b)?;
                    repo.diff_tree_to_index(Some(&b_tree), None, Some(&mut opts))
                }
                (Some(b), None) => {
                    let b_tree = resolve_tree(&repo, b)?;
                    repo.diff_tree_to_workdir_with_index(Some(&b_tree), Some(&mut opts))
                }
                (None, _) if *staged => {
                    let tree = match repo.head() {
                        Ok(h) => Some(h.peel_to_tree().map_err(|_| "cannot read HEAD tree")?),
                        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
                        Err(_) => return Err("cannot read HEAD"),
                    };
                    repo.diff_tree_to_index(tree.as_ref(), None, Some(&mut opts))
                }
                (None, _) => repo.diff_index_to_workdir(None, Some(&mut opts)),
            }
            .map_err(|_| "cannot inspect Git diff")?;

            if *stat_only {
                append_diff_stat(&diff, &mut append)?;
            } else {
                let printed = diff.print(DiffFormat::Patch, |_, _, line| {
                    let c = line.origin();
                    if matches!(c, '+' | '-' | ' ') && !append(&[c as u8]) {
                        return false;
                    }
                    append(line.content())
                });
                if printed.is_err() && !cut {
                    return Err("Git diff stopped");
                }
            }
        }
        Operation::Log {
            count,
            rev,
            include_files,
            ..
        } => {
            let (start_commit, stop_oid) = match rev.as_deref() {
                Some(spec) => {
                    if let Some((base_ref, head_ref)) = spec.split_once("..") {
                        let base = resolve_commit(&repo, base_ref)?.id();
                        let tip = if head_ref.is_empty() {
                            resolve_commit(&repo, "HEAD")?
                        } else {
                            resolve_commit(&repo, head_ref)?
                        };
                        (Some(tip), Some(base))
                    } else {
                        (Some(resolve_commit(&repo, spec)?), None)
                    }
                }
                None => {
                    let tip = match repo.head() {
                        Ok(h) => Some(h.peel_to_commit().map_err(|_| "cannot read HEAD commit")?),
                        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
                        Err(_) => return Err("cannot read HEAD"),
                    };
                    (tip, None)
                }
            };

            let need_trees = !filters.is_empty() || *include_files;
            let mut commit = start_commit;
            let mut cur_tree = if need_trees {
                commit.as_ref().and_then(|c| c.tree().ok())
            } else {
                None
            };
            let mut cur_oids = if !filters.is_empty() {
                filter_oids(cur_tree.as_ref(), &filters)
            } else {
                Vec::new()
            };
            let mut found = 0;
            for _ in 0..1000 {
                let Some(c) = commit else { break };
                if stop_oid == Some(c.id()) {
                    break;
                }
                let parent = if c.parent_count() > 0 {
                    Some(c.parent(0).map_err(|_| "cannot read commit parent")?)
                } else {
                    None
                };
                let parent_tree = if need_trees {
                    parent.as_ref().and_then(|p| p.tree().ok())
                } else {
                    None
                };
                let (touches, prev_oids) = if filters.is_empty() {
                    (true, Vec::new())
                } else if cur_tree.is_none() {
                    (false, filter_oids(parent_tree.as_ref(), &filters))
                } else if cur_tree.as_ref().map(git2::Tree::id)
                    == parent_tree.as_ref().map(git2::Tree::id)
                {
                    (false, cur_oids)
                } else {
                    let prev_oids = filter_oids(parent_tree.as_ref(), &filters);
                    let changed = cur_oids != prev_oids;
                    (changed, prev_oids)
                };
                if touches {
                    found += 1;
                    let line = format!(
                        "{} {}\n",
                        c.id(),
                        c.summary()
                            .unwrap_or(Some("(non-UTF-8 summary)"))
                            .unwrap_or("")
                    );
                    if !append(line.as_bytes()) {
                        break;
                    }
                    if *include_files {
                        let changed = commit_changed_files(
                            &repo,
                            cur_tree.as_ref(),
                            parent_tree.as_ref(),
                            &filters,
                        );
                        for f in changed {
                            if !append(format!("  {f}\n").as_bytes()) {
                                break;
                            }
                        }
                    }
                    if found == *count {
                        break;
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("Git inspection cancelled");
                }
                commit = parent;
                cur_tree = parent_tree;
                cur_oids = prev_oids;
            }
        }
        Operation::Show { rev, stat_only, .. } => {
            let target_rev = rev.as_deref().unwrap_or("HEAD");
            let commit = resolve_commit(&repo, target_rev)?;
            let author = commit.author();
            let header = format!(
                "commit {}\nauthor {} <{}>\ntime {}\n\n{}\n",
                commit.id(),
                author.name().unwrap_or("?"),
                author.email().unwrap_or("?"),
                commit.time().seconds(),
                commit.message().unwrap_or("").trim_end(),
            );
            let _ = append(header.as_bytes());
            let _ = append(b"\n");

            let tree = commit.tree().map_err(|_| "cannot read commit tree")?;
            let parent_tree = if commit.parent_count() > 0 {
                Some(
                    commit
                        .parent(0)
                        .and_then(|p| p.tree())
                        .map_err(|_| "cannot read parent tree")?,
                )
            } else {
                None
            };
            let mut opts = DiffOptions::new();
            opts.ignore_submodules(true).disable_pathspec_match(true);
            for &p in &filters {
                opts.pathspec(p).map_err(|_| "invalid Git pathspec")?;
            }
            let diff = repo
                .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))
                .map_err(|_| "cannot diff commit")?;

            append_diff_stat(&diff, &mut append)?;
            if !*stat_only {
                let _ = append(b"\n");
                let printed = diff.print(DiffFormat::Patch, |_, _, line| {
                    let c = line.origin();
                    if matches!(c, '+' | '-' | ' ') && !append(&[c as u8]) {
                        return false;
                    }
                    append(line.content())
                });
                if printed.is_err() && !cut {
                    return Err("Git show stopped");
                }
            }
        }
        Operation::Blame {
            start_line,
            end_line,
        } => {
            let max_line = end_line.unwrap_or_else(|| start_line.saturating_add(99));
            let mut opts = BlameOptions::new();
            opts.min_line(*start_line).max_line(max_line);
            let blame = repo
                .blame_file(Path::new(path), Some(&mut opts))
                .map_err(|_| "cannot compute Git blame for path")?;
            let mut commit_summaries: BTreeMap<git2::Oid, String> = BTreeMap::new();
            for hunk in blame.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Git inspection cancelled");
                }
                let oid = hunk.final_commit_id();
                let short = oid.to_string();
                let short = &short[..short.len().min(7)];
                let sig = hunk.final_signature();
                let author = sig.as_ref().and_then(|s| s.name().ok()).unwrap_or("?");
                let summary = commit_summaries
                    .entry(oid)
                    .or_insert_with(|| {
                        repo.find_commit(oid)
                            .ok()
                            .and_then(|c| c.summary().ok().flatten().map(str::to_owned))
                            .unwrap_or_default()
                    })
                    .as_str();
                let start = hunk.final_start_line();
                let end = start.saturating_add(hunk.lines_in_hunk()).saturating_sub(1);
                let row = format!("L{start}-L{end} | {short} | {author} | {summary}\n");
                if !append(row.as_bytes()) {
                    break;
                }
            }
        }
        Operation::FileHistory { .. } | Operation::Impact { .. } => unreachable!("handled above"),
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("Git inspection cancelled");
    }
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if cut {
        text.push_str("\n[output truncated]");
    }
    Ok(text)
}

fn run_file_history(
    repo: &Repository,
    filters: &[&str],
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    // 1. Collect current working-tree status per requested path.
    let mut status_opts = StatusOptions::new();
    status_opts
        .no_refresh(true)
        .update_index(false)
        .include_untracked(true)
        .exclude_submodules(true)
        .disable_pathspec_match(true);
    for &p in filters {
        status_opts
            .pathspec(p)
            .map_err(|_| "invalid Git pathspec")?;
    }
    let mut statuses: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(list) = repo.statuses(Some(&mut status_opts)) {
        for entry in list.iter() {
            let p = String::from_utf8_lossy(entry.path_bytes()).into_owned();
            statuses.insert(p, format!("{:?}", entry.status()));
        }
    }

    // 2. Walk up to 500 first-parent commits once and attribute changes to each path.
    let mut commit_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut last_commits: BTreeMap<&str, Value> = BTreeMap::new();
    let mut commit = match repo.head() {
        Ok(h) => Some(h.peel_to_commit().map_err(|_| "cannot read HEAD commit")?),
        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
        Err(_) => return Err("cannot read HEAD"),
    };
    let mut cur_tree = commit.as_ref().and_then(|c| c.tree().ok());
    let mut cur_oids = filter_oids(cur_tree.as_ref(), filters);
    for _ in 0..500 {
        if cancel.load(Ordering::Relaxed) {
            return Err("Git inspection cancelled");
        }
        let Some(c) = commit else { break };
        let parent = if c.parent_count() > 0 {
            Some(c.parent(0).map_err(|_| "cannot read commit parent")?)
        } else {
            None
        };
        let parent_tree = parent.as_ref().and_then(|p| p.tree().ok());
        let prev_oids =
            if cur_tree.as_ref().map(git2::Tree::id) == parent_tree.as_ref().map(git2::Tree::id) {
                cur_oids
            } else {
                let prev_oids = filter_oids(parent_tree.as_ref(), filters);
                if cur_tree.is_some() {
                    for ((&p, cur), prev) in filters.iter().zip(&cur_oids).zip(&prev_oids) {
                        if cur != prev {
                            *commit_counts.entry(p).or_insert(0) += 1;
                            last_commits.entry(p).or_insert_with(|| {
                                let full = c.id().to_string();
                                let short = &full[..full.len().min(7)];
                                json!({
                                    "hash": short,
                                    "time": c.time().seconds(),
                                    "summary": c.summary().ok().flatten().unwrap_or(""),
                                })
                            });
                        }
                    }
                }
                prev_oids
            };
        commit = parent;
        cur_tree = parent_tree;
        cur_oids = prev_oids;
    }

    let rows: Vec<Value> = filters
        .iter()
        .map(|&p| {
            json!({
                "path": p,
                "status": statuses.get(p).cloned().unwrap_or_else(|| "CLEAN".to_owned()),
                "recent_commit_count": commit_counts.get(p).copied().unwrap_or(0),
                "last_commit": last_commits.get(p).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let payload = json!({ "files": rows });
    let text = payload.to_string();
    if text.len() > CAP {
        return Err("file_history output exceeds 32 KiB; pass fewer paths");
    }
    Ok(text)
}

fn run_impact(
    ws: &Workspace,
    repo: &Repository,
    base: Option<&str>,
) -> Result<String, &'static str> {
    let mut changed: BTreeSet<String> = BTreeSet::new();
    // 1. Collect working-tree + staged + untracked files.
    let mut status_opts = StatusOptions::new();
    status_opts
        .no_refresh(true)
        .update_index(false)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .exclude_submodules(true);
    if let Ok(statuses) = repo.statuses(Some(&mut status_opts)) {
        for entry in statuses.iter() {
            let p = String::from_utf8_lossy(entry.path_bytes()).into_owned();
            if !p.is_empty() && !ws.overlaps_state(&p) {
                changed.insert(p);
            }
        }
    }
    // 2. Optionally include files changed since `base` revision up to HEAD.
    if let Some(base_rev) = base {
        let base_tree = resolve_tree(repo, base_rev)?;
        let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
        let mut opts = DiffOptions::new();
        opts.ignore_submodules(true);
        if let Ok(diff) =
            repo.diff_tree_to_tree(Some(&base_tree), head_tree.as_ref(), Some(&mut opts))
        {
            for delta in diff.deltas() {
                if let Some(p) = delta.new_file().path().or_else(|| delta.old_file().path()) {
                    let s = p.to_string_lossy().replace('\\', "/");
                    if !s.is_empty() && !ws.overlaps_state(&s) {
                        changed.insert(s);
                    }
                }
            }
        }
    }

    // 3. Parse root + workspace member Cargo.toml manifests (pure local read, zero subprocesses).
    let mut pkg_roots: Vec<(String, String)> = Vec::new(); // (rel_dir, package_name)
    let mut deps_by_pkg: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Ok(root_toml) = read_small_manifest(ws, "Cargo.toml") {
        let mut member_dirs: BTreeSet<String> = BTreeSet::new();
        if let Some(members) = root_toml
            .get("workspace")
            .and_then(|w| w.get("members"))
            .and_then(toml::Value::as_array)
        {
            for m in members {
                if let Some(s) = m.as_str() {
                    let clean = if s == "." { "" } else { s.trim_matches('/') };
                    member_dirs.insert(clean.to_owned());
                }
            }
        }
        if root_toml.get("package").is_some() {
            member_dirs.insert(String::new());
        }
        for dir in member_dirs {
            let owned_doc;
            let doc = if dir.is_empty() {
                &root_toml
            } else {
                let manifest_path = format!("{dir}/Cargo.toml");
                let Ok(parsed) = read_small_manifest(ws, &manifest_path) else {
                    continue;
                };
                owned_doc = parsed;
                &owned_doc
            };
            if let Some(name) = doc
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(toml::Value::as_str)
            {
                pkg_roots.push((dir.clone(), name.to_owned()));
                let mut deps = Vec::new();
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(tbl) = doc.get(section).and_then(toml::Value::as_table) {
                        deps.extend(tbl.keys().cloned());
                    }
                }
                deps_by_pkg.insert(name.to_owned(), deps);
            }
        }
    }
    // Longest directory prefix first so `crates/ahi-policy` wins over root `""`.
    pkg_roots.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let mut direct_packages: BTreeSet<String> = BTreeSet::new();
    let mut integration_tests: BTreeSet<String> = BTreeSet::new();
    let mut python_tests: BTreeSet<String> = BTreeSet::new();
    let mut hdl_files: Vec<String> = Vec::new();

    for file in &changed {
        if let Some(rest) = file.strip_prefix("tests/") {
            if let Some(stem) = rest.strip_suffix(".rs") {
                if !stem.contains('/') {
                    integration_tests.insert(stem.to_owned());
                }
            }
        }
        if file.ends_with(".py") && (file.contains("test") || file.starts_with("tests/")) {
            python_tests.insert(file.clone());
        }
        if file.ends_with(".sv") || file.ends_with(".v") || file.ends_with("ahi.ip.toml") {
            hdl_files.push(file.clone());
        }
        for (dir, pkg) in &pkg_roots {
            if crate::tool_policy::path_within(dir, file) {
                direct_packages.insert(pkg.clone());
                break;
            }
        }
    }

    // Compute transitive reverse dependents within workspace packages.
    let mut reverse_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (pkg, deps) in &deps_by_pkg {
        for dep in deps {
            if deps_by_pkg.contains_key(dep) {
                reverse_deps
                    .entry(dep.clone())
                    .or_default()
                    .push(pkg.clone());
            }
        }
    }
    let mut transitive_dependents: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = direct_packages.iter().cloned().collect();
    while let Some(cur) = queue.pop() {
        if let Some(rdeps) = reverse_deps.get(&cur) {
            for dep in rdeps {
                if !direct_packages.contains(dep) && transitive_dependents.insert(dep.clone()) {
                    queue.push(dep.clone());
                }
            }
        }
    }

    // Build concrete fast targeted verification commands.
    let mut suggested_commands: Vec<String> = Vec::new();
    for pkg in &direct_packages {
        suggested_commands.push(format!("cargo test -p {pkg} --lib --locked"));
    }
    for test_target in &integration_tests {
        suggested_commands.push(format!("cargo test --locked --test {test_target}"));
    }
    for py in &python_tests {
        suggested_commands.push(format!("python3 -m unittest {py}"));
    }
    if !direct_packages.is_empty() || !transitive_dependents.is_empty() {
        suggested_commands.push("cargo test --locked --test architecture".to_owned());
    }

    let payload = json!({
        "base": base,
        "changed_file_count": changed.len(),
        "changed_files": changed.iter().take(128).collect::<Vec<_>>(),
        "direct_packages": direct_packages.into_iter().collect::<Vec<_>>(),
        "transitive_dependents": transitive_dependents.into_iter().collect::<Vec<_>>(),
        "integration_tests": integration_tests.into_iter().collect::<Vec<_>>(),
        "hdl_files": hdl_files,
        "suggested_fast_checks": suggested_commands,
    });
    serde_json::to_string_pretty(&payload).map_err(|_| "cannot serialize impact report")
}

fn read_small_manifest(ws: &Workspace, rel: &str) -> Result<toml::Value, &'static str> {
    use std::io::Read;
    let opened = ws.open_read(rel)?;
    if opened.size > 512 * 1024 {
        return Err("manifest too large");
    }
    let mut text = String::new();
    opened
        .file
        .take(512 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "cannot read manifest")?;
    toml::from_str(&text).map_err(|_| "invalid TOML")
}
