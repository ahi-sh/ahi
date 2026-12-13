use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, Workspace, INVALID,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::atomic::AtomicBool;

pub(super) mod document;
mod hardware;
mod native;
mod python;
mod rust;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum SourceLanguage {
    Python,
    Rust,
    C,
    Cpp,
    Verilog,
    Systemverilog,
    Markdown,
    Toml,
    Yaml,
}

/// One declaration in a source-order outline across all supported languages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OutlineDeclaration {
    pub(super) kind: String,
    pub(super) name: String,
    pub(super) parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) module: Option<String>,
    pub(super) path: String,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
}

/// Typed contract returned by every language's outline analyzer.
///
/// Using a shared struct instead of untyped `serde_json::Value` guarantees that
/// every language emits `path`, `declarations`, and consistent 1-based line
/// spans for both `outline` and `read_symbol`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OutlineReport {
    pub(super) path: String,
    pub(super) declarations: Vec<OutlineDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) next_offset: Option<usize>,
    /// Populated by server-side filtered analyzers (e.g. Python `read_symbol`)
    /// so missing-symbol diagnostics still list available declarations without
    /// hitting the 64 KiB outline page cap.
    #[serde(default, skip_serializing)]
    pub(super) available_symbols: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Outline,
    TraceEntryPoint,
    ReadSymbol,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    operation: Operation,
    language: SourceLanguage,
    source: Option<String>,
    config: Option<String>,
    select: Option<String>,
    symbol: Option<String>,
    entry: Option<usize>,
    offset: Option<std::num::NonZeroUsize>,
    #[serde(default)]
    argv: Vec<String>,
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema{name:"inspect_source",description:"Outline declarations or document sections in source order, read a named declaration/heading directly with numbered lines, or trace a selected invocation to its entry point. Supports code (python, rust, c, cpp, verilog, systemverilog) and structured documents (markdown, toml, yaml).".into(),
        parameters:json!({"type":"object","additionalProperties":false,"required":["operation","language"],"properties":{
            "operation":{"type":"string","enum":["outline","trace_entry_point","read_symbol"]},"language":{"type":"string","enum":["python","rust","c","cpp","verilog","systemverilog","markdown","toml","yaml"]},
            "path":{"type":"string","description":"Workspace-relative scope directory."},"source":{"type":"string","description":"File below scope; required for outline and read_symbol."},
            "config":{"type":"string","description":"Project manifest, compile database or HDL configuration."},
            "select":{"type":"string","description":"Configured script, executable or target name."},"symbol":{"type":"string","description":"Callable, entry symbol, declaration name (or parent::name / parent.name / Markdown heading or slug for read_symbol), or instance."},
            "entry":{"type":"integer","minimum":0,"description":"Compilation database entry index."},
            "offset":{"type":"integer","minimum":1,"description":"First declaration in an outline page. Resume with next_offset."},
            "argv":{"type":"array","items":{"type":"string"},"description":"Selected launch, link or simulation invocation."}
        }})}
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let mut raw = call.arguments.clone();
    let path = match raw.remove("path") {
        None => String::new(),
        Some(Value::String(p)) => normalize_relative_path(&p).ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let mut query: Query = serde_json::from_value(Value::Object(raw)).map_err(|_| INVALID)?;
    for field in [&mut query.source, &mut query.config].into_iter().flatten() {
        *field = normalize_relative_path(field)
            .filter(|p| !p.is_empty())
            .ok_or(INVALID)?;
    }
    if matches!(query.operation, Operation::Outline | Operation::ReadSymbol)
        && query.source.is_none()
    {
        return Err("outline and read_symbol require a source file below the selected directory");
    }
    if query.operation == Operation::ReadSymbol
        && query.symbol.as_deref().is_none_or(|s| s.trim().is_empty())
    {
        return Err("read_symbol requires a non-empty symbol name");
    }
    if matches!(
        query.language,
        SourceLanguage::Markdown | SourceLanguage::Toml | SourceLanguage::Yaml
    ) && query.operation == Operation::TraceEntryPoint
    {
        return Err("trace_entry_point does not apply to markdown, toml, or yaml documents; use outline or read_symbol");
    }
    if query.operation != Operation::Outline && query.offset.is_some() {
        return Err("offset applies only to source outlines");
    }
    Ok(PreparedCall {
        tool: "inspect_source",
        path,
        arguments: Arguments::SourceNavigation(Box::new(query)),
    })
}

fn evidence_path(scope: &str, path: &str) -> String {
    if scope.is_empty() {
        path.to_owned()
    } else {
        format!("{scope}/{path}")
    }
}

fn read_source(workspace: &Workspace, scope: &str, path: &str) -> Result<String, &'static str> {
    let name = normalize_relative_path(path)
        .filter(|p| !p.is_empty())
        .ok_or("invalid source path below the inspection directory")?;
    let operand = evidence_path(scope, &name);
    let input = workspace.open_read(&operand)?;
    let mut text = String::new();
    const LIMIT: u64 = 4 * 1024 * 1024;
    if input.size > LIMIT {
        return Err("source navigation input exceeds 4 MiB");
    }
    input
        .file
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|_| "cannot read UTF-8 source")?;
    if text.len() as u64 > LIMIT {
        return Err("source navigation input exceeds 4 MiB");
    }
    Ok(text)
}

fn collect_outline(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    filter_symbol: Option<&str>,
    cancel: &AtomicBool,
) -> Result<OutlineReport, &'static str> {
    match query.language {
        SourceLanguage::Python => python::outline(workspace, scope, query, filter_symbol, cancel),
        SourceLanguage::Rust => rust::outline_file(workspace, scope, query),
        SourceLanguage::C | SourceLanguage::Cpp => {
            native::outline_file(workspace, scope, query, cancel)
        }
        SourceLanguage::Verilog | SourceLanguage::Systemverilog => {
            hardware::outline_file(workspace, scope, query)
        }
        SourceLanguage::Markdown => document::outline_markdown(workspace, scope, query),
        SourceLanguage::Toml => document::outline_toml(workspace, scope, query),
        SourceLanguage::Yaml => document::outline_yaml(workspace, scope, query),
    }
}

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    match query.operation {
        Operation::ReadSymbol => run_read_symbol(workspace, scope, query, cancel),
        Operation::Outline => {
            let mut report = collect_outline(workspace, scope, query, None, cancel)?;
            if report.offset.is_none() {
                page_outline(&mut report, query.offset.map_or(1, |n| n.get()))?;
            }
            let text = serde_json::to_string(&report).map_err(|_| "cannot serialize outline")?;
            if text.len() > super::search_files::MAX_OUTPUT_BYTES {
                return Err("source outline exceeds 64 KiB; select a narrower target or symbol");
            }
            Ok(text)
        }
        Operation::TraceEntryPoint => {
            let result = match query.language {
                SourceLanguage::Python => python::trace_entry(workspace, scope, query, cancel)?,
                SourceLanguage::Rust => rust::trace_entry(workspace, scope, query)?,
                SourceLanguage::C | SourceLanguage::Cpp => {
                    native::trace_entry(workspace, scope, query, cancel)?
                }
                SourceLanguage::Verilog | SourceLanguage::Systemverilog => {
                    hardware::trace_entry(workspace, scope, query, cancel)?
                }
                SourceLanguage::Markdown | SourceLanguage::Toml | SourceLanguage::Yaml => {
                    return Err("trace_entry_point does not apply to documents");
                }
            };
            let text = result.to_string();
            if text.len() > super::search_files::MAX_OUTPUT_BYTES {
                return Err("source trace exceeds 64 KiB; select a narrower target or symbol");
            }
            Ok(text)
        }
    }
}

fn run_read_symbol(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let target = query
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("read_symbol requires a non-empty symbol name")?;
    let mut outline_query = query.clone();
    outline_query.operation = Operation::Outline;
    outline_query.offset = None;
    let outline = collect_outline(workspace, scope, &outline_query, Some(target), cancel)?;

    let mut matches = Vec::new();
    let mut available = outline.available_symbols.clone();
    let mut truncated = false;
    let mut approx_bytes = 256usize;
    const CAP: usize = super::search_files::MAX_OUTPUT_BYTES;

    for decl in &outline.declarations {
        if available.len() < 50 && !decl.name.is_empty() {
            let label = match decl.parent.as_deref() {
                Some(p) => format!("{p}::{}", decl.name),
                None => decl.name.clone(),
            };
            available.push(label);
        }
        let is_doc = matches!(
            query.language,
            SourceLanguage::Markdown | SourceLanguage::Toml | SourceLanguage::Yaml
        );
        let exact = if is_doc {
            document::document_symbol_matches(decl, target)
        } else {
            decl.name == target
                || decl.parent.as_deref().is_some_and(|p| {
                    format!("{p}::{}", decl.name) == target
                        || format!("{p}.{}", decl.name) == target
                })
        };
        if !exact {
            continue;
        }
        if decl.start_line == 0 {
            return Err("declaration missing valid start_line");
        }
        let start = decl.start_line;
        let end = decl.end_line.max(start);
        let span_lines = end.saturating_sub(start).saturating_add(1);
        let mut limit = span_lines.min(super::read_file::MAX_LIMIT);
        let (mut content, mut shown) =
            super::read_file::run(workspace, &outline.path, Some(start), Some(limit))?;
        let mut symbol_truncated = shown < span_lines;
        let mut entry = build_symbol_entry(decl, start, end, &content, shown, symbol_truncated);
        let mut entry_len = entry.to_string().len();

        // If the very first matched symbol exceeds 64 KiB after JSON escaping,
        // shrink the line window so the model still receives the opening slice
        // plus exact `start_line`, `end_line`, and `next_offset` for `read_file`.
        if matches.is_empty() && approx_bytes + entry_len + 64 > CAP {
            while limit > 1 && approx_bytes + entry_len + 64 > CAP {
                limit = (limit / 2).max(1);
                let (smaller, smaller_shown) =
                    super::read_file::run(workspace, &outline.path, Some(start), Some(limit))?;
                content = smaller;
                shown = smaller_shown;
                symbol_truncated = shown < span_lines;
                entry = build_symbol_entry(decl, start, end, &content, shown, symbol_truncated);
                entry_len = entry.to_string().len();
            }
            if approx_bytes + entry_len + 64 > CAP {
                entry = json!({
                    "kind": decl.kind,
                    "name": decl.name,
                    "parent": decl.parent,
                    "start_line": start,
                    "end_line": end,
                    "truncated": true,
                    "next_offset": start,
                    "content": "",
                });
            }
            truncated = true;
            matches.push(entry);
            break;
        }
        if approx_bytes + entry_len + 64 > CAP {
            truncated = true;
            break;
        }
        if symbol_truncated {
            truncated = true;
        }
        approx_bytes += entry_len + 2;
        matches.push(entry);
    }

    let mut payload = json!({
        "path": outline.path,
        "symbol": target,
        "matches": matches,
    });
    if payload["matches"]
        .as_array()
        .is_some_and(|arr| arr.is_empty())
    {
        payload["available_symbols"] = json!(available);
    }
    if truncated {
        payload["truncated"] = json!(true);
    }
    let text = payload.to_string();
    if text.len() > CAP {
        return Err("read_symbol response exceeds 64 KiB; use read_file with offset/limit");
    }
    Ok(text)
}

fn build_symbol_entry(
    decl: &OutlineDeclaration,
    start: usize,
    end: usize,
    content: &str,
    shown: usize,
    symbol_truncated: bool,
) -> Value {
    let mut entry = json!({
        "kind": decl.kind,
        "name": decl.name,
        "parent": decl.parent,
        "start_line": start,
        "end_line": end,
        "content": content,
    });
    if symbol_truncated {
        entry["truncated"] = json!(true);
        entry["next_offset"] = json!(start.saturating_add(shown));
    }
    entry
}

fn page_outline(report: &mut OutlineReport, offset: usize) -> Result<(), &'static str> {
    let declarations = std::mem::take(&mut report.declarations);
    report.offset = Some(offset);
    report.next_offset = None;
    let mut used = serde_json::to_string(report)
        .map_err(|_| "cannot serialize outline header")?
        .len()
        + 32;
    let mut selected = Vec::new();
    for (index, row) in declarations.into_iter().enumerate().skip(offset - 1) {
        let row_len = serde_json::to_string(&row)
            .map_err(|_| "cannot serialize declaration")?
            .len();
        used += row_len + 1;
        if used > super::search_files::MAX_OUTPUT_BYTES {
            if selected.is_empty() {
                return Err("one source declaration exceeds the 64 KiB outline page");
            }
            report.next_offset = Some(index + 1);
            break;
        }
        selected.push(row);
    }
    report.declarations = selected;
    Ok(())
}
