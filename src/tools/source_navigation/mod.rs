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
    ToolSchema{name:"inspect_source",description:"Outline declarations in source order or trace a selected invocation to its entry point. Reports one-based line ranges, configuration evidence and unresolved dispatch.".into(),
        parameters:json!({"type":"object","additionalProperties":false,"required":["operation","language"],"properties":{
            "operation":{"type":"string","enum":["outline","trace_entry_point"]},"language":{"type":"string","enum":["python","rust","c","cpp","verilog","systemverilog"]},
            "path":{"type":"string","description":"Workspace-relative scope directory."},"source":{"type":"string","description":"File below scope; required for outline."},
            "config":{"type":"string","description":"Project manifest, compile database or HDL configuration."},
            "select":{"type":"string","description":"Configured script, executable or target name."},"symbol":{"type":"string","description":"Optional callable, entry symbol or instance."},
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
    if query.operation == Operation::Outline && query.source.is_none() {
        return Err("outline requires a source file below the selected directory");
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
