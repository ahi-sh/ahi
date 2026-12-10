use super::build_context::Language;
use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, Workspace, INVALID,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::atomic::AtomicBool;

mod hardware;
mod native;
mod python;
mod rust;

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
    language: Language,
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
    ToolSchema{name:"inspect_source",description:"Outline declarations in source order, read a named declaration's numbered source lines directly, or trace a selected invocation to its entry point. Reports one-based line ranges, configuration evidence and unresolved dispatch.".into(),
        parameters:json!({"type":"object","additionalProperties":false,"required":["operation","language"],"properties":{
            "operation":{"type":"string","enum":["outline","trace_entry_point","read_symbol"]},"language":{"type":"string","enum":["python","rust","c","cpp","verilog","systemverilog"]},
            "path":{"type":"string","description":"Workspace-relative scope directory."},"source":{"type":"string","description":"File below scope; required for outline and read_symbol."},
            "config":{"type":"string","description":"Project manifest, compile database or HDL configuration."},
            "select":{"type":"string","description":"Configured script, executable or target name."},"symbol":{"type":"string","description":"Callable, entry symbol, declaration name (or parent::name / parent.name for read_symbol), or instance."},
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

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    if query.operation == Operation::ReadSymbol {
        return run_read_symbol(workspace, scope, query, cancel);
    }
    let mut result = match query.language {
        Language::Python => python::inspect(workspace, scope, query, cancel)?,
        Language::Rust => rust::inspect(workspace, scope, query)?,
        Language::C | Language::Cpp => native::inspect(workspace, scope, query, cancel)?,
        Language::Verilog | Language::Systemverilog => {
            hardware::inspect(workspace, scope, query, cancel)?
        }
    };
    if query.operation == Operation::Outline && result.get("offset").is_none() {
        page_outline(&mut result, query.offset.map_or(1, |n| n.get()))?;
    }
    let text = result.to_string();
    if text.len() > super::search_files::MAX_OUTPUT_BYTES {
        return Err("source trace exceeds 64 KiB; select a narrower target or symbol");
    }
    Ok(text)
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
    let outline = match query.language {
        Language::Python => python::inspect(workspace, scope, &outline_query, cancel)?,
        Language::Rust => rust::inspect(workspace, scope, &outline_query)?,
        Language::C | Language::Cpp => native::inspect(workspace, scope, &outline_query, cancel)?,
        Language::Verilog | Language::Systemverilog => {
            hardware::inspect(workspace, scope, &outline_query, cancel)?
        }
    };
    let source_arg = query
        .source
        .as_deref()
        .ok_or("read_symbol requires a source file below the selected directory")?;
    let resolved_path = outline
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| evidence_path(scope, source_arg));
    let declarations = outline
        .get("declarations")
        .and_then(Value::as_array)
        .ok_or("missing outline declarations")?;

    let mut matches = Vec::new();
    let mut available = Vec::new();
    let mut truncated = false;
    let mut approx_bytes = 256usize;
    const CAP: usize = super::search_files::MAX_OUTPUT_BYTES;

    for decl in declarations {
        let name = decl.get("name").and_then(Value::as_str).unwrap_or("");
        let parent = decl.get("parent").and_then(Value::as_str);
        if available.len() < 50 && !name.is_empty() {
            let label = match parent {
                Some(p) => format!("{p}::{name}"),
                None => name.to_owned(),
            };
            available.push(label);
        }
        let exact = name == target
            || parent.is_some_and(|p| {
                format!("{p}::{name}") == target || format!("{p}.{name}") == target
            });
        if !exact {
            continue;
        }
        let start = decl
            .get("start_line")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .ok_or("declaration missing valid start_line")?;
        let end = decl
            .get("end_line")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(start)
            .max(start);
        let span_lines = end.saturating_sub(start).saturating_add(1);
        let limit = span_lines.min(super::read_file::MAX_LIMIT);
        let (content, _) =
            super::read_file::run(workspace, &resolved_path, Some(start), Some(limit))?;
        let entry = json!({
            "kind": decl.get("kind").cloned().unwrap_or(Value::Null),
            "name": name,
            "parent": parent,
            "start_line": start,
            "end_line": end,
            "content": content,
        });
        let entry_len = entry.to_string().len();
        if approx_bytes + entry_len + 64 > CAP {
            if matches.is_empty() {
                return Err("matched symbol exceeds 64 KiB; use read_file with offset/limit");
            }
            truncated = true;
            break;
        }
        approx_bytes += entry_len + 2;
        matches.push(entry);
    }

    let mut payload = json!({
        "path": resolved_path,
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

fn page_outline(result: &mut Value, offset: usize) -> Result<(), &'static str> {
    let rows = result["declarations"]
        .as_array_mut()
        .ok_or("missing outline declarations")?;
    let declarations = std::mem::take(rows);
    result["offset"] = json!(offset);
    let mut used = result.to_string().len() + 32;
    let mut selected = Vec::new();
    for (index, row) in declarations.into_iter().enumerate().skip(offset - 1) {
        used += row.to_string().len() + 1;
        if used > super::search_files::MAX_OUTPUT_BYTES {
            if selected.is_empty() {
                return Err("one source declaration exceeds the 64 KiB outline page");
            }
            result["next_offset"] = json!(index + 1);
            break;
        }
        selected.push(row);
    }
    result["declarations"] = Value::Array(selected);
    Ok(())
}
