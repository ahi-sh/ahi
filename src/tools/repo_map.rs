//! `inspect_repo`: single-call repository and document orientation primitive.
//!
//! Collapses the typical 5–8 serial discovery turns (directory listing, manifest
//! reads, Markdown doc heading inspection, Git branch/commit check, and optional
//! top-level symbol map) into one bounded 64 KiB read-only JSON snapshot.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use git2::{Repository, StatusOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::helpers::{walk, Workspace};
use super::list_dir::{format_human_size, quick_file_line_count};
use super::source_navigation::document::outline_markdown_str;
use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, INSPECT_REPO, INVALID,
};

const MAX_OUTPUT_BYTES: usize = super::search_files::MAX_OUTPUT_BYTES;
const MAX_TREE_ENTRIES: usize = 200;
const MAX_DOCS: usize = 32;
const MAX_MANIFESTS: usize = 16;
const MAX_SYMBOL_FILES: usize = 40;
const MAX_READ_BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    #[serde(default = "default_depth")]
    depth: usize,
    #[serde(default = "default_true")]
    include_docs: bool,
    #[serde(default = "default_true")]
    include_manifests: bool,
    #[serde(default = "default_true")]
    include_git: bool,
    #[serde(default)]
    include_symbols: bool,
}

fn default_depth() -> usize {
    2
}

fn default_true() -> bool {
    true
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema {
        name: INSPECT_REPO,
        description: "Get a compact single-call orientation snapshot of a repository or subdirectory: gitignore-aware directory tree with line/byte sizes, detected project manifests (Cargo.toml, pyproject.toml, package.json, ahi.ip.toml, justfile), Markdown document index (titles and H2 sections with line ranges), read-only Git branch/recent commits, and optional top-level public symbol map. Output is capped at 64 KiB.".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative directory to orient within; defaults to '.'"},
                "depth": {"type": "integer", "minimum": 1, "maximum": 4, "description": "Directory tree depth (default 2, max 4)"},
                "include_docs": {"type": "boolean", "description": "Index Markdown docs with titles and H2 headings (default true)"},
                "include_manifests": {"type": "boolean", "description": "Summarize detected manifests and build files (default true)"},
                "include_git": {"type": "boolean", "description": "Include read-only Git branch, dirty count, and last 5 commits (default true)"},
                "include_symbols": {"type": "boolean", "description": "Include compact top-level symbol map for source files under path (default false)"}
            }
        }),
    }
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let mut raw = call.arguments.clone();
    let path = match raw.remove("path") {
        None => String::new(),
        Some(Value::String(p)) => normalize_relative_path(&p).ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let query: Query = serde_json::from_value(Value::Object(raw)).map_err(|_| INVALID)?;
    if !(1..=4).contains(&query.depth) {
        return Err("depth must be between 1 and 4");
    }
    Ok(PreparedCall {
        tool: INSPECT_REPO,
        path,
        arguments: Arguments::RepoMap(Box::new(query)),
    })
}

#[derive(Serialize)]
struct DocHeading {
    heading: String,
    start_line: usize,
    end_line: usize,
}

#[derive(Serialize)]
struct DocSummary {
    path: String,
    lines: usize,
    title: Option<String>,
    sections: Vec<DocHeading>,
}

#[derive(Serialize)]
struct ManifestSummary {
    kind: &'static str,
    path: String,
    summary: Value,
}

#[derive(Serialize)]
struct GitSummary {
    branch: String,
    dirty_entries: usize,
    recent_commits: Vec<String>,
}

#[derive(Serialize)]
struct FileSymbols {
    path: String,
    symbols: Vec<String>,
}

#[derive(Serialize)]
struct RepoSnapshot {
    path: String,
    total_files_scanned: usize,
    tree_truncated: bool,
    tree: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    manifests: Vec<ManifestSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    docs: Vec<DocSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<GitSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    symbols: Vec<FileSymbols>,
}

fn read_small_text(workspace: &Workspace, rel_path: &str) -> Option<String> {
    let open = workspace.open_read(rel_path).ok()?;
    if open.size > MAX_READ_BYTES {
        return None;
    }
    let mut text = String::new();
    open.file
        .take(MAX_READ_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_READ_BYTES || text.contains('\0') {
        return None;
    }
    Some(text)
}

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<String, &'static str> {
    let dir = workspace.resolve(scope)?;
    if !dir.is_dir() {
        return Err("not a directory");
    }
    let walked = walk::walk(workspace, &dir, scope)?;
    let all_files: Vec<&str> = walked.files().collect();

    // 1. Bounded directory tree up to `query.depth` with size/line annotations.
    let mut tree_entries: BTreeSet<(String, bool)> = BTreeSet::new();
    for &file in &all_files {
        let below = walk::below(file, scope);
        let parts: Vec<&str> = below.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        for d in 1..parts.len().min(query.depth) {
            tree_entries.insert((format!("{}/", parts[..d].join("/")), true));
        }
        if parts.len() <= query.depth {
            tree_entries.insert((below.to_owned(), false));
        } else {
            tree_entries.insert((format!("{}/", parts[..query.depth].join("/")), true));
        }
    }
    let tree_truncated = tree_entries.len() > MAX_TREE_ENTRIES;
    let tree: Vec<String> = tree_entries
        .into_iter()
        .take(MAX_TREE_ENTRIES)
        .map(|(entry, is_dir)| {
            if is_dir {
                entry
            } else {
                let full = dir.join(&entry);
                if let Some((lines, size)) = quick_file_line_count(&full) {
                    format!("{entry} ({lines}L, {})", format_human_size(size))
                } else {
                    entry
                }
            }
        })
        .collect();

    // 2. Project manifests.
    let mut manifests = Vec::new();
    if query.include_manifests {
        for &file in &all_files {
            if manifests.len() >= MAX_MANIFESTS {
                break;
            }
            let below = walk::below(file, scope);
            let depth = below.split('/').count();
            if depth > query.depth.max(2) {
                continue;
            }
            let fname = Path::new(file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if let Some(m) = summarize_manifest(workspace, file, fname) {
                manifests.push(m);
            }
        }
    }

    // 3. Markdown documentation index (prioritizing root README/AGENTS and docs/).
    let mut docs = Vec::new();
    if query.include_docs {
        let mut md_files: Vec<&str> = all_files
            .iter()
            .copied()
            .filter(|f| {
                Path::new(f)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            })
            .collect();
        md_files.sort_by_key(|f| {
            let lower = f.to_ascii_lowercase();
            let priority = if lower == "readme.md" || lower == "agents.md" {
                0
            } else if lower.starts_with("docs/") {
                1
            } else {
                2
            };
            (priority, *f)
        });
        for file in md_files.into_iter().take(MAX_DOCS) {
            if let Some(text) = read_small_text(workspace, file) {
                let lines = text.lines().count();
                let outline = outline_markdown_str(file, &text);
                let title = outline
                    .declarations
                    .iter()
                    .find(|d| d.kind == "h1")
                    .map(|d| d.name.clone());
                let sections = outline
                    .declarations
                    .iter()
                    .filter(|d| d.kind == "h2")
                    .take(12)
                    .map(|d| DocHeading {
                        heading: d.name.clone(),
                        start_line: d.start_line,
                        end_line: d.end_line,
                    })
                    .collect();
                docs.push(DocSummary {
                    path: file.to_owned(),
                    lines,
                    title,
                    sections,
                });
            }
        }
    }

    // 4. Read-only Git summary (only when inside a git repo without overlapping state).
    let git = if query.include_git && !workspace.overlaps_state(scope) {
        read_git_summary(workspace.root())
    } else {
        None
    };

    // 5. Optional compact top-level symbol map.
    let mut symbols = Vec::new();
    if query.include_symbols {
        for &file in &all_files {
            if symbols.len() >= MAX_SYMBOL_FILES {
                break;
            }
            let ext = Path::new(file)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            if !matches!(ext, "rs" | "sv" | "v" | "py") {
                continue;
            }
            if let Some(text) = read_small_text(workspace, file) {
                let syms = extract_compact_symbols(ext, &text);
                if !syms.is_empty() {
                    symbols.push(FileSymbols {
                        path: file.to_owned(),
                        symbols: syms,
                    });
                }
            }
        }
    }

    let mut snapshot = RepoSnapshot {
        path: if scope.is_empty() {
            ".".to_owned()
        } else {
            scope.to_owned()
        },
        total_files_scanned: all_files.len(),
        tree_truncated,
        tree,
        manifests,
        docs,
        git,
        symbols,
    };

    // Fit cleanly inside the 64 KiB cap by shedding optional sections before failing.
    let mut rendered = serde_json::to_string(&snapshot).map_err(|_| "cannot serialize repo map")?;
    while rendered.len() > MAX_OUTPUT_BYTES {
        if !snapshot.symbols.is_empty() {
            let new_len = snapshot.symbols.len() / 2;
            snapshot.symbols.truncate(new_len);
        } else if snapshot.docs.len() > 8 {
            let new_len = snapshot.docs.len() / 2;
            snapshot.docs.truncate(new_len);
        } else if snapshot.tree.len() > 40 {
            let new_len = snapshot.tree.len() / 2;
            snapshot.tree.truncate(new_len);
            snapshot.tree_truncated = true;
        } else {
            return Err("inspect_repo output exceeds 64 KiB; pass a narrower path or depth=1");
        }
        rendered = serde_json::to_string(&snapshot).map_err(|_| "cannot serialize repo map")?;
    }

    Ok(rendered)
}

fn summarize_manifest(
    workspace: &Workspace,
    rel_path: &str,
    fname: &str,
) -> Option<ManifestSummary> {
    match fname {
        "Cargo.toml" => {
            let text = read_small_text(workspace, rel_path)?;
            let doc: toml::Value = toml::from_str(&text).ok()?;
            let name = doc
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(toml::Value::as_str);
            let version = doc
                .get("package")
                .and_then(|p| p.get("version"))
                .and_then(toml::Value::as_str);
            let members: Vec<&str> = doc
                .get("workspace")
                .and_then(|w| w.get("members"))
                .and_then(toml::Value::as_array)
                .map(|arr| arr.iter().filter_map(toml::Value::as_str).collect())
                .unwrap_or_default();
            let features: Vec<&str> = doc
                .get("features")
                .and_then(toml::Value::as_table)
                .map(|t| t.keys().map(String::as_str).collect())
                .unwrap_or_default();
            Some(ManifestSummary {
                kind: "cargo",
                path: rel_path.to_owned(),
                summary: json!({
                    "name": name,
                    "version": version,
                    "workspace_members": members,
                    "features": features,
                }),
            })
        }
        "ahi.ip.toml" => {
            let text = read_small_text(workspace, rel_path)?;
            let doc: toml::Value = toml::from_str(&text).ok()?;
            let pkg = doc.get("package");
            Some(ManifestSummary {
                kind: "ahi_ip",
                path: rel_path.to_owned(),
                summary: json!({
                    "name": pkg.and_then(|p| p.get("name")).and_then(toml::Value::as_str),
                    "version": pkg.and_then(|p| p.get("version")).and_then(toml::Value::as_str),
                    "top": pkg.and_then(|p| p.get("top")).and_then(toml::Value::as_str),
                }),
            })
        }
        "pyproject.toml" => {
            let text = read_small_text(workspace, rel_path)?;
            let doc: toml::Value = toml::from_str(&text).ok()?;
            let proj = doc.get("project");
            Some(ManifestSummary {
                kind: "pyproject",
                path: rel_path.to_owned(),
                summary: json!({
                    "name": proj.and_then(|p| p.get("name")).and_then(toml::Value::as_str),
                    "version": proj.and_then(|p| p.get("version")).and_then(toml::Value::as_str),
                }),
            })
        }
        "package.json" => {
            let text = read_small_text(workspace, rel_path)?;
            let doc: Value = serde_json::from_str(&text).ok()?;
            let scripts: Vec<&str> = doc
                .get("scripts")
                .and_then(Value::as_object)
                .map(|m| m.keys().map(String::as_str).take(16).collect())
                .unwrap_or_default();
            Some(ManifestSummary {
                kind: "npm",
                path: rel_path.to_owned(),
                summary: json!({
                    "name": doc.get("name").and_then(Value::as_str),
                    "version": doc.get("version").and_then(Value::as_str),
                    "scripts": scripts,
                }),
            })
        }
        "justfile" | "Justfile" => {
            let text = read_small_text(workspace, rel_path)?;
            let recipes: Vec<String> = text
                .lines()
                .filter_map(|line| {
                    if line.starts_with([' ', '\t', '#', '[']) || line.trim().is_empty() {
                        return None;
                    }
                    let (lhs, _) = line.split_once(':')?;
                    if lhs.contains('=') {
                        return None;
                    }
                    let name = lhs.split_whitespace().next()?;
                    Some(name.to_owned())
                })
                .take(24)
                .collect();
            Some(ManifestSummary {
                kind: "justfile",
                path: rel_path.to_owned(),
                summary: json!({ "recipes": recipes }),
            })
        }
        _ => None,
    }
}

fn read_git_summary(root: &Path) -> Option<GitSummary> {
    let repo = Repository::open(root).ok()?;
    if repo
        .workdir()
        .and_then(|p| p.canonicalize().ok())
        .as_deref()
        != Some(root)
    {
        return None;
    }
    let branch = repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().ok().map(str::to_owned))
        .unwrap_or_else(|| "(unborn)".to_owned());
    let mut opts = StatusOptions::new();
    opts.no_refresh(true)
        .update_index(false)
        .include_untracked(true)
        .exclude_submodules(true);
    let dirty_entries = repo.statuses(Some(&mut opts)).ok().map_or(0, |s| s.len());

    let mut recent_commits = Vec::new();
    let mut commit = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    for _ in 0..5 {
        let Some(c) = commit else { break };
        let short = c.id().to_string();
        let short = &short[..short.len().min(7)];
        let summary = c.summary().ok().flatten().unwrap_or("").to_owned();
        recent_commits.push(format!("{short} {summary}"));
        commit = if c.parent_count() > 0 {
            c.parent(0).ok()
        } else {
            None
        };
    }

    Some(GitSummary {
        branch,
        dirty_entries,
        recent_commits,
    })
}

fn extract_compact_symbols(ext: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    match ext {
        "rs" => {
            if let Ok(file) = syn::parse_file(text) {
                for item in file.items {
                    if out.len() >= 16 {
                        break;
                    }
                    let label = match item {
                        syn::Item::Struct(s) => Some(format!("struct {}", s.ident)),
                        syn::Item::Enum(e) => Some(format!("enum {}", e.ident)),
                        syn::Item::Trait(t) => Some(format!("trait {}", t.ident)),
                        syn::Item::Fn(f) => Some(format!("fn {}", f.sig.ident)),
                        syn::Item::Mod(m) => Some(format!("mod {}", m.ident)),
                        _ => None,
                    };
                    if let Some(l) = label {
                        out.push(l);
                    }
                }
            }
        }
        "py" => {
            for line in text.lines() {
                if out.len() >= 16 {
                    break;
                }
                if let Some(rest) = line
                    .strip_prefix("def ")
                    .or_else(|| line.strip_prefix("async def "))
                    .or_else(|| line.strip_prefix("class "))
                {
                    let kind = if line.starts_with("class ") {
                        "class"
                    } else {
                        "def"
                    };
                    let name = rest
                        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .next()
                        .unwrap_or("");
                    if !name.is_empty() {
                        out.push(format!("{kind} {name}"));
                    }
                }
            }
        }
        "sv" | "v" => {
            #[cfg(feature = "tools-hdl")]
            {
                let scanned = ahi_tools_hdl::scan_sv_source(text);
                for u in scanned.units.into_iter().take(16) {
                    out.push(format!("{} {}", u.kind.as_str(), u.name));
                }
            }
            #[cfg(not(feature = "tools-hdl"))]
            {
                for line in text.lines() {
                    if out.len() >= 16 {
                        break;
                    }
                    let t = line.trim();
                    for kw in ["module ", "package ", "interface "] {
                        if let Some(rest) = t.strip_prefix(kw) {
                            let name = rest
                                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                                .next()
                                .unwrap_or("");
                            if !name.is_empty() {
                                out.push(format!("{}{name}", kw));
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}
