use super::helpers::{glob::Glob, walk, Workspace};
use super::write_file::{line_count, WriteReport, MAX_EDIT_BYTES};
use super::{
    normalize_host_path, normalize_relative_path, protected, Arguments, PreparedCall, ToolCall,
    ToolSchema, APPLY_REPLACEMENT, INVALID, PREVIEW_REPLACEMENT, SEARCH_CODE,
};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_FILE: u64 = 2 * 1024 * 1024;
const SCAN_BUDGET: u64 = 256 * 1024 * 1024;
const OUTPUT_BUDGET: usize = super::search_files::MAX_OUTPUT_BYTES;
const BATCH: usize = 32;
const LANGUAGES: &[&str] = &["python", "rust", "c", "cpp", "verilog", "systemverilog"];

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Literal,
    Regex,
    Structural,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    kind: Option<Kind>,
    pattern: String,
    language: Option<String>,
    selector: Option<String>,
    inside: Option<String>,
    metavariable_prefix: Option<String>,
    replacement: Option<String>,
    glob: Option<String>,
    limit: Option<usize>,
}

pub(super) fn schema(name: &'static str, directory: &str) -> ToolSchema {
    let mut properties = json!({
        "path":{"type":"string","description":directory},
        "pattern":{"type":"string","minLength":1},
        "language":{"type":"string","enum":LANGUAGES},
        "selector":{"type":"string","description":"ast-grep node kind that selects the part of a contextual pattern to match, for example call_expression for the C pattern emit($X); in every statement position"},
        "metavariable_prefix":{"type":"string","enum":["$","µ"],"description":"HDL grammar patterns only. Use µNAME for captures when matching a literal uppercase system task such as $DISPLAY."},
        "inside":{"type":"string","description":"Require a matching ancestor of this syntax node kind, for example impl_item for Rust methods. Applies to structural search and preview."},
        "glob":{"type":"string","description":"File glob within the scope"},
        "limit":{"type":"integer","minimum":1,"maximum":500}
    });
    let (description, required) = if name == SEARCH_CODE {
        ("Find structural patterns in source code. Returns exact matched source and 1-based start and exclusive end positions (UTF-16 columns) in file order.", vec!["pattern", "language"])
    } else if name == APPLY_REPLACEMENT {
        properties["kind"] = json!({"type":"string","enum":["literal","regex","structural"]});
        properties["replacement"] = json!({"type":"string","description":"Literal text, regex replacement with $1 or ${name} captures, or an ast-grep rewrite"});
        ("Apply literal, regex, or structural replacements across matched files under path. Validates all target files (including protected paths and symlinks) before writing atomically, and returns a unified diff summary. Structural replacements require a language.", vec!["kind", "pattern", "replacement"])
    } else {
        properties["kind"] = json!({"type":"string","enum":["literal","regex","structural"]});
        properties["replacement"] = json!({"type":"string","description":"Literal text, regex replacement with $1 or ${name} captures, or an ast-grep rewrite"});
        ("Preview replacements as a unified diff. Source files are read only. Structural previews require a language.", vec!["kind", "pattern", "replacement"])
    };
    ToolSchema {
        name,
        description: description.into(),
        parameters: json!({
            "type":"object", "properties":properties, "required":required, "additionalProperties":false
        }),
    }
}

pub(super) fn prepare(
    call: &ToolCall,
    tool: &'static str,
    host_paths: bool,
) -> Result<PreparedCall, &'static str> {
    let mut raw = call.arguments.clone();
    let path = match raw.remove("path") {
        None => String::new(),
        Some(Value::String(path)) if host_paths && Path::new(&path).is_absolute() => {
            normalize_host_path(&path).ok_or("invalid absolute directory path")?
        }
        Some(Value::String(path)) => {
            normalize_relative_path(&path).ok_or("expected a workspace-relative directory")?
        }
        _ => return Err(INVALID),
    };
    let mut query: Query = serde_json::from_value(Value::Object(raw)).map_err(|_| INVALID)?;
    if query.pattern.is_empty()
        || query.pattern.len() > 512
        || query.limit.is_some_and(|n| !(1..=500).contains(&n))
    {
        return Err("pattern must be 1 to 512 bytes and limit must be 1 to 500");
    }
    if tool == SEARCH_CODE {
        if query.replacement.is_some() || query.kind.is_some() {
            return Err(INVALID);
        }
        query.kind = Some(Kind::Structural);
    } else if !matches!(tool, PREVIEW_REPLACEMENT | APPLY_REPLACEMENT)
        || query.kind.is_none()
        || query.replacement.as_ref().is_none_or(|s| s.len() > 8192)
    {
        return Err("a replacement of at most 8 KiB and a match kind are required");
    }
    if tool == APPLY_REPLACEMENT && !path.is_empty() && protected(&path) {
        return Err("path is protected: AGENTS.md, ahi policy files, hook configuration, .gitignore, .git, .agents/skills, and .ahi/skills are never written by file tools");
    }
    if let Some(language) = &query.language {
        if !LANGUAGES.contains(&language.as_str()) {
            return Err("unsupported language");
        }
    } else if query.kind == Some(Kind::Structural) {
        return Err("structural patterns require a language");
    }
    if query.glob.as_ref().is_some_and(|g| Glob::new(g).is_none()) {
        return Err("invalid glob pattern");
    }
    if let Some(prefix) = &query.metavariable_prefix {
        if query.kind != Some(Kind::Structural)
            || !matches!(query.language.as_deref(), Some("verilog" | "systemverilog"))
            || !matches!(prefix.as_str(), "$" | "µ")
        {
            return Err("metavariable_prefix requires a Verilog or SystemVerilog structural pattern and either $ or µ");
        }
    }
    for kind in [query.selector.as_deref(), query.inside.as_deref()]
        .into_iter()
        .flatten()
    {
        if query.kind != Some(Kind::Structural) {
            return Err("selector and inside apply only to structural patterns");
        }
        let name = if matches!(query.language.as_deref(), Some("verilog" | "systemverilog")) {
            kind.strip_prefix('$').unwrap_or(kind)
        } else {
            kind
        };
        if !name.starts_with(|c: char| c.is_ascii_lowercase())
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            || name.len() > 64
        {
            return Err("selector and inside require a syntax node kind such as call_expression");
        }
    }
    let arguments = if tool == APPLY_REPLACEMENT {
        Arguments::ApplyReplacement(query)
    } else {
        Arguments::CodeSearch(query)
    };
    Ok(PreparedCall {
        tool,
        path,
        arguments,
    })
}

pub(super) struct SourceMatch {
    pub(super) file: usize,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) replacement: Option<String>,
}

fn language_matches(path: &str, language: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match language {
        "python" => matches!(ext, "py" | "pyi"),
        "rust" => ext == "rs",
        "c" => matches!(ext, "c" | "h"),
        "cpp" => matches!(
            ext,
            "cpp" | "cxx" | "cc" | "C" | "c++" | "h" | "hpp" | "hxx" | "hh"
        ),
        "verilog" => matches!(ext, "v" | "vh"),
        "systemverilog" => matches!(ext, "sv" | "svh" | "v" | "vh"),
        _ => false,
    }
}

impl Query {
    pub(super) fn kind_label(&self) -> &'static str {
        match self.kind {
            Some(Kind::Literal) => "literal",
            Some(Kind::Regex) => "regex",
            Some(Kind::Structural) => "structural",
            None => "pattern",
        }
    }

    fn text_regex(&self) -> Result<Option<Regex>, &'static str> {
        if self.kind == Some(Kind::Structural) {
            return Ok(None);
        }
        let pattern = if self.kind == Some(Kind::Literal) {
            regex::escape(&self.pattern)
        } else {
            self.pattern.clone()
        };
        RegexBuilder::new(&pattern)
            .multi_line(true)
            .crlf(true)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .build()
            .map(Some)
            .map_err(|_| "invalid regular expression")
    }

    fn text_matches(
        &self,
        files: &[(String, String)],
        re: &Regex,
        limit: usize,
    ) -> Result<Vec<SourceMatch>, &'static str> {
        let mut matches = Vec::new();
        let replacement = self.replacement.as_deref().ok_or(INVALID)?;
        let mut expanded_bytes = 0;
        let captures = if self.kind == Some(Kind::Regex) {
            replacement.matches('$').count()
        } else {
            0
        };
        for (file, (_, source)) in files.iter().enumerate() {
            for found in re.captures_iter(source) {
                let range = found.get(0).ok_or(INVALID)?;
                if replacement.len() + captures * range.len() > MAX_FILE as usize {
                    return Err("replacement expansion exceeds the per-file size limit");
                }
                let mut expanded = String::new();
                if captures == 0 {
                    expanded.push_str(replacement)
                } else {
                    found.expand(replacement, &mut expanded)
                }
                expanded_bytes += expanded.len();
                if expanded_bytes > MAX_FILE as usize {
                    return Err("replacement preview exceeds the per-file size limit");
                }
                matches.push(SourceMatch {
                    file,
                    start: range.start(),
                    end: range.end(),
                    replacement: Some(expanded),
                });
                if matches.len() == limit {
                    return Ok(matches);
                }
            }
        }
        Ok(matches)
    }
}

pub(super) fn run(
    workspace: &Workspace,
    path: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let directory = workspace.resolve(path)?;
    if !directory.is_dir() {
        return Err("not a directory");
    }
    let tree = walk::walk(workspace, &directory, path)?;
    let glob = query.glob.as_deref().and_then(Glob::new);
    let mut candidates = tree.files().filter(|file| {
        glob.as_ref()
            .is_none_or(|g| g.matches(walk::below(file, path)))
            && query
                .language
                .as_ref()
                .is_none_or(|l| language_matches(file, l))
    });
    let regex = query.text_regex()?;
    let analyzer_language = query.language.as_deref().filter(|language| {
        regex.is_none()
            && !(matches!(*language, "verilog" | "systemverilog")
                && query.selector.is_none()
                && query.inside.is_none()
                && query.metavariable_prefix.is_none()
                && super::hdl::syntax::is_instance_pattern(&query.pattern))
    });
    let grammar_configuration = match analyzer_language {
        Some("verilog" | "systemverilog") => Some(super::hdl_grammar::configuration(
            workspace.root(),
            &directory,
            &query.pattern,
            query.replacement.as_deref(),
            query.metavariable_prefix.as_deref().unwrap_or("$"),
        )?),
        _ => None,
    };
    let request = analyzer_language.map(|language| super::structural_search::Request {
        language,
        pattern: &query.pattern,
        selector: query.selector.as_deref(),
        inside: query.inside.as_deref(),
        grammar_configuration: grammar_configuration.as_deref(),
        search_directory: &directory,
        replacement: query.replacement.as_deref(),
    });
    let parsed = if let Some(request) = &request {
        super::structural_search::check(request, workspace.root(), cancel)?
    } else {
        None
    };
    let mut budget = SCAN_BUDGET;
    let mut remaining = query.limit.unwrap_or(100);
    let mut out = String::new();
    let mut skipped = 0;
    let mut truncated = false;
    loop {
        let mut files = Vec::new();
        for name in candidates.by_ref() {
            if cancel.load(Ordering::Relaxed) {
                return Err("search cancelled");
            }
            let Ok(open) = workspace.open_read(name) else {
                skipped += 1;
                continue;
            };
            if open.size > MAX_FILE {
                skipped += 1;
                continue;
            }
            if open.size > budget {
                truncated = true;
                break;
            }
            let mut bytes = Vec::new();
            open.file
                .take(MAX_FILE.min(budget) + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "cannot read search input")?;
            if bytes.len() as u64 > budget {
                truncated = true;
                break;
            }
            budget -= bytes.len() as u64;
            if bytes.len() as u64 > MAX_FILE || bytes.contains(&0) {
                skipped += 1;
                continue;
            }
            let Ok(source) = String::from_utf8(bytes) else {
                skipped += 1;
                continue;
            };
            files.push((name.to_owned(), source));
            if files.len() == BATCH {
                break;
            }
        }
        if files.is_empty() {
            break;
        }
        let mut hits = if let Some(regex) = &regex {
            query.text_matches(&files, regex, remaining + 1)?
        } else if let Some(request) = &request {
            super::structural_search::matches(
                &files,
                request,
                remaining + 1,
                workspace.root(),
                cancel,
            )?
        } else {
            super::hdl::matches(
                &files,
                &query.pattern,
                query.replacement.as_deref(),
                remaining + 1,
                cancel,
            )?
        };
        if hits.len() > remaining {
            hits.truncate(remaining);
            truncated = true;
        }
        remaining -= hits.len();
        'files: for group in hits.chunk_by(|a, b| a.file == b.file) {
            let (name, source) = files
                .get(group[0].file)
                .ok_or("invalid search result file")?;
            let space = OUTPUT_BUDGET.saturating_sub(160 + out.len());
            if query.replacement.is_some() {
                let mut after = String::new();
                let mut offset = 0;
                for hit in group {
                    let unchanged = source
                        .get(offset..hit.start)
                        .ok_or("overlapping or invalid rewrite ranges")?;
                    after.push_str(unchanged);
                    after.push_str(
                        hit.replacement
                            .as_deref()
                            .ok_or("missing replacement from parser")?,
                    );
                    offset = hit.end;
                }
                after.push_str(source.get(offset..).ok_or("invalid rewrite range")?);
                if &after == source {
                    continue;
                }
                let name = Some(Path::new(name));
                let mut patch = git2::Patch::from_buffers(
                    source.as_bytes(),
                    name,
                    after.as_bytes(),
                    name,
                    None,
                )
                .map_err(|_| "cannot generate diff")?;
                if patch.size(true, true, true) > space {
                    truncated = true;
                    break;
                }
                let buffer = patch.to_buf().map_err(|_| "cannot render diff")?;
                let diff = buffer.as_str().map_err(|_| "diff is not UTF-8")?;
                if diff.len() > space {
                    truncated = true;
                    break;
                }
                out.push_str(diff);
            } else {
                let lines: Vec<_> = std::iter::once(0)
                    .chain(source.match_indices('\n').map(|(i, _)| i + 1))
                    .collect();
                let position = |offset| {
                    let line = lines.partition_point(|&n| n <= offset);
                    [
                        line,
                        source[lines[line - 1]..offset].encode_utf16().count() + 1,
                    ]
                };
                for hit in group {
                    let matched = source
                        .get(hit.start..hit.end)
                        .ok_or("invalid match range")?;
                    if matched.len() > OUTPUT_BUDGET {
                        truncated = true;
                        break 'files;
                    }
                    let row=json!({"path":name,"start":position(hit.start),"end":position(hit.end),"source":matched}).to_string();
                    if out.len() + row.len() + 160 >= OUTPUT_BUDGET {
                        truncated = true;
                        break 'files;
                    }
                    out.push_str(&row);
                    out.push('\n');
                }
            }
        }
        if truncated {
            break;
        }
    }
    if out.is_empty() && !truncated {
        out.push_str(if query.replacement.is_some() {
            "[no changes"
        } else {
            "[no matches"
        });
        if let Some(kind) = &parsed {
            out.push_str(&format!("; the pattern parses as {kind}"));
        }
        out.push_str("]\n");
    }
    if truncated {
        out.push_str("[results truncated; narrow the path, glob, or pattern]\n");
    }
    if skipped > 0 {
        out.push_str(&format!(
            "[{skipped} unreadable, binary, or oversized files skipped]\n"
        ));
    }
    Ok(out.trim_end_matches('\n').to_owned())
}

struct PendingWrite {
    rel_path: String,
    disk_path: PathBuf,
    before: String,
    after: String,
    replacements: usize,
    lines_added: usize,
    lines_removed: usize,
}

/// Apply literal, regex, or structural replacements across matched files under
/// `path`. Validates every target file (workspace containment, protected-path
/// exclusions, non-symlink regular file, size cap, non-overlapping rewrites)
/// in memory before writing any file atomically.
pub(super) fn apply(
    workspace: &Workspace,
    path: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<(String, Option<WriteReport>), &'static str> {
    let directory = workspace.resolve(path)?;
    if !directory.is_dir() {
        return Err("not a directory");
    }
    let tree = walk::walk(workspace, &directory, path)?;
    let glob = query.glob.as_deref().and_then(Glob::new);
    let mut candidates = tree.files().filter(|file| {
        glob.as_ref()
            .is_none_or(|g| g.matches(walk::below(file, path)))
            && query
                .language
                .as_ref()
                .is_none_or(|l| language_matches(file, l))
    });
    let regex = query.text_regex()?;
    let analyzer_language = query.language.as_deref().filter(|language| {
        regex.is_none()
            && !(matches!(*language, "verilog" | "systemverilog")
                && query.selector.is_none()
                && query.inside.is_none()
                && query.metavariable_prefix.is_none()
                && super::hdl::syntax::is_instance_pattern(&query.pattern))
    });
    let grammar_configuration = match analyzer_language {
        Some("verilog" | "systemverilog") => Some(super::hdl_grammar::configuration(
            workspace.root(),
            &directory,
            &query.pattern,
            query.replacement.as_deref(),
            query.metavariable_prefix.as_deref().unwrap_or("$"),
        )?),
        _ => None,
    };
    let request = analyzer_language.map(|language| super::structural_search::Request {
        language,
        pattern: &query.pattern,
        selector: query.selector.as_deref(),
        inside: query.inside.as_deref(),
        grammar_configuration: grammar_configuration.as_deref(),
        search_directory: &directory,
        replacement: query.replacement.as_deref(),
    });
    let parsed = if let Some(request) = &request {
        super::structural_search::check(request, workspace.root(), cancel)?
    } else {
        None
    };

    let mut budget = SCAN_BUDGET;
    let mut remaining = query.limit.unwrap_or(500);
    let mut skipped = 0usize;
    let mut limit_reached = false;
    let mut pending: Vec<PendingWrite> = Vec::new();

    loop {
        let mut files = Vec::new();
        for name in candidates.by_ref() {
            if cancel.load(Ordering::Relaxed) {
                return Err("replacement cancelled");
            }
            let Ok(open) = workspace.open_read(name) else {
                skipped += 1;
                continue;
            };
            if open.size > MAX_FILE {
                skipped += 1;
                continue;
            }
            if open.size > budget {
                return Err(
                    "replacement scan exceeded budget; narrow path or glob before applying",
                );
            }
            let mut bytes = Vec::new();
            open.file
                .take(MAX_FILE.min(budget) + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "cannot read replacement input")?;
            if bytes.len() as u64 > budget {
                return Err(
                    "replacement scan exceeded budget; narrow path or glob before applying",
                );
            }
            budget -= bytes.len() as u64;
            if bytes.len() as u64 > MAX_FILE || bytes.contains(&0) {
                skipped += 1;
                continue;
            }
            let Ok(source) = String::from_utf8(bytes) else {
                skipped += 1;
                continue;
            };
            files.push((name.to_owned(), source));
            if files.len() == BATCH {
                break;
            }
        }
        if files.is_empty() {
            break;
        }
        let mut hits = if let Some(regex) = &regex {
            query.text_matches(&files, regex, remaining + 1)?
        } else if let Some(request) = &request {
            super::structural_search::matches(
                &files,
                request,
                remaining + 1,
                workspace.root(),
                cancel,
            )?
        } else {
            super::hdl::matches(
                &files,
                &query.pattern,
                query.replacement.as_deref(),
                remaining + 1,
                cancel,
            )?
        };
        if hits.len() > remaining {
            hits.truncate(remaining);
            limit_reached = true;
        }
        remaining -= hits.len();

        for group in hits.chunk_by(|a, b| a.file == b.file) {
            let (name, source) = files
                .get(group[0].file)
                .ok_or("invalid replacement result file")?;
            let mut after = String::new();
            let mut offset = 0;
            for hit in group {
                let unchanged = source
                    .get(offset..hit.start)
                    .ok_or("overlapping or invalid rewrite ranges")?;
                after.push_str(unchanged);
                after.push_str(
                    hit.replacement
                        .as_deref()
                        .ok_or("missing replacement from parser")?,
                );
                offset = hit.end;
            }
            after.push_str(source.get(offset..).ok_or("invalid rewrite range")?);
            if &after == source {
                continue;
            }
            if protected(name) {
                return Err("replacement matched a protected path; narrow path or glob");
            }
            if after.len() as u64 > MAX_EDIT_BYTES || after.contains('\0') {
                return Err("rewritten file exceeds 8 MiB or contains NUL");
            }
            let (disk_path, exists) = workspace.resolve_for_write(name)?;
            if !exists {
                return Err("matched file no longer exists");
            }
            let before_lines = line_count(source);
            let after_lines = line_count(&after);
            pending.push(PendingWrite {
                rel_path: name.clone(),
                disk_path,
                before: source.clone(),
                after,
                replacements: group.len(),
                lines_added: after_lines.saturating_sub(before_lines),
                lines_removed: before_lines.saturating_sub(after_lines),
            });
        }
        if limit_reached {
            break;
        }
    }

    if pending.is_empty() {
        let mut out = String::from("[no changes");
        if let Some(kind) = &parsed {
            out.push_str(&format!("; the pattern parses as {kind}"));
        }
        out.push(']');
        if skipped > 0 {
            out.push_str(&format!(
                "\n[{skipped} unreadable, binary, or oversized files skipped]"
            ));
        }
        return Ok((out, None));
    }

    // All targets validated in memory; apply atomically file by file.
    let mut before_hasher = Sha256::new();
    let mut after_hasher = Sha256::new();
    let mut total_replacements = 0usize;
    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut diffs = String::new();
    let mut diff_truncated = false;

    for write in &pending {
        crate::execution::fs::atomic_replace(&write.disk_path, write.after.as_bytes())
            .map_err(|_| "cannot write replacement target file")?;
        before_hasher.update(write.rel_path.as_bytes());
        before_hasher.update(b"\0");
        before_hasher.update(write.before.as_bytes());
        after_hasher.update(write.rel_path.as_bytes());
        after_hasher.update(b"\0");
        after_hasher.update(write.after.as_bytes());
        total_replacements += write.replacements;
        total_added += write.lines_added;
        total_removed += write.lines_removed;

        if !diff_truncated {
            let space = OUTPUT_BUDGET.saturating_sub(256 + diffs.len());
            let name = Some(Path::new(&write.rel_path));
            if let Ok(mut patch) = git2::Patch::from_buffers(
                write.before.as_bytes(),
                name,
                write.after.as_bytes(),
                name,
                None,
            ) {
                if patch.size(true, true, true) <= space {
                    if let Ok(buffer) = patch.to_buf() {
                        if let Ok(text) = buffer.as_str() {
                            if text.len() <= space {
                                diffs.push_str(text);
                            } else {
                                diff_truncated = true;
                            }
                        }
                    }
                } else {
                    diff_truncated = true;
                }
            }
        }
    }

    let hex = |digest: [u8; 32]| -> String {
        let mut s = String::with_capacity(64);
        for b in digest {
            s.push_str(&format!("{b:02x}"));
        }
        s
    };
    let report = WriteReport {
        before: Some(hex(before_hasher.finalize().into())),
        after: hex(after_hasher.finalize().into()),
        lines_added: total_added,
        lines_removed: total_removed,
    };

    let files_word = if pending.len() == 1 { "file" } else { "files" };
    let repl_word = if total_replacements == 1 {
        "replacement"
    } else {
        "replacements"
    };
    let mut out = format!(
        "applied {total_replacements} {repl_word} across {} {files_word}\n",
        pending.len()
    );
    out.push_str(&diffs);
    if diff_truncated {
        out.push_str("[diff output truncated; all replacements above were applied]\n");
    }
    if limit_reached {
        out.push_str("[match limit reached; re-run to inspect remaining matches]\n");
    }
    if skipped > 0 {
        out.push_str(&format!(
            "[{skipped} unreadable, binary, or oversized files skipped]\n"
        ));
    }
    Ok((out.trim_end_matches('\n').to_owned(), Some(report)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(tool: &'static str, arguments: Value) -> Result<PreparedCall, &'static str> {
        let call = ToolCall {
            id: "1".into(),
            name: tool.into(),
            arguments: arguments.as_object().unwrap().clone(),
        };
        prepare(&call, tool, false)
    }

    #[test]
    fn selector_names_an_ast_grep_node_kind() {
        let search = |selector: &str| {
            prepared(
                SEARCH_CODE,
                json!({"path":"src","language":"c","pattern":"emit($X);","selector":selector}),
            )
        };
        assert!(search("call_expression").is_ok());
        for invalid in ["", "Call", "call expression", "call-expression", "_x"] {
            assert!(search(invalid).is_err(), "{invalid:?}");
        }
        assert!(search(&"a".repeat(65)).is_err());
        assert!(prepared(
            PREVIEW_REPLACEMENT,
            json!({"path":"src","kind":"structural","language":"cpp","pattern":"$X->emit($Y);","selector":"call_expression","replacement":"$X->record($Y)"}),
        )
        .is_ok());
        assert!(prepared(
            SEARCH_CODE,
            json!({"path":"src","language":"verilog","pattern":"Child $I();","selector":"module_instantiation"}),
        ).is_ok());
        assert!(prepared(
            PREVIEW_REPLACEMENT,
            json!({"path":"src","kind":"regex","pattern":"emit","replacement":"record","selector":"call_expression"}),
        ).is_err());
    }
}
