mod index;
mod rust;
use super::{normalize_relative_path, Arguments, PreparedCall, ToolCall, Workspace, INVALID};
use serde::Deserialize;
use serde_json::Value;
use std::sync::atomic::AtomicBool;
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Operation {
    Definition,
    References,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    pub(super) operation: Operation,
    pub(super) file: String,
    pub(super) line: u32,
    pub(super) column: u32,
    #[serde(default = "default_language")]
    pub(super) language: String,
    pub(super) features: Option<Vec<String>>,
    pub(super) target: Option<String>,
    pub(super) config: Option<String>,
    pub(super) source: Option<String>,
    pub(super) select: Option<String>,
    #[serde(default = "default_limit")]
    pub(super) limit: usize,
}

fn default_language() -> String {
    "rust".into()
}

fn default_limit() -> usize {
    50
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let mut raw = call.arguments.clone();
    let scope = match raw.remove("path") {
        None => String::new(),
        Some(Value::String(path)) => normalize_relative_path(&path).ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let mut query: Query = serde_json::from_value(Value::Object(raw)).map_err(|_| INVALID)?;
    query.file = normalize_relative_path(&query.file)
        .filter(|path| !path.is_empty())
        .ok_or("file must be a relative source path inside the selected directory")?;
    if query.language == "rust" && !query.file.ends_with(".rs") {
        return Err("expected a Rust source (.rs) file");
    }
    if query.target.as_deref().is_some_and(|name| {
        query.language != "rust"
            || name.is_empty()
            || name.len() > 128
            || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
            || name.ends_with(".json")
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    }) {
        return Err("target must be a built-in Rust target triple");
    }
    if query.language == "python" && !query.file.ends_with(".py") && !query.file.ends_with(".pyi") {
        return Err("expected a Python source (.py or .pyi) file");
    }
    if query.config.is_some() || query.source.is_some() || query.select.is_some() {
        if !matches!(
            query.language.as_str(),
            "c" | "cpp" | "verilog" | "systemverilog"
        ) {
            return Err("target selection applies to C, C++, Verilog and SystemVerilog sources");
        }
        for selected in [&mut query.config, &mut query.source].into_iter().flatten() {
            *selected = normalize_relative_path(selected)
                .filter(|path| !path.is_empty())
                .ok_or(INVALID)?;
        }
        if query
            .select
            .as_ref()
            .is_some_and(|name| name.is_empty() || name.chars().any(char::is_control))
        {
            return Err(INVALID);
        }
    }
    if query.features.as_ref().is_some_and(|names| {
        query.language != "rust"
            || names.len() > 256
            || names.iter().any(|name| {
                name.is_empty() || name.len() > 256 || name.chars().any(char::is_control)
            })
    }) {
        return Err("features must be a list of Rust feature names");
    }
    if query.line == 0 || query.column == 0 || !(1..=100).contains(&query.limit) {
        return Err(INVALID);
    }
    Ok(PreparedCall {
        tool: "lookup_symbol",
        path: scope,
        arguments: Arguments::Symbol(query),
    })
}

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    match query.language.as_str() {
        "rust" => rust::run(workspace, scope, query, cancel),
        "python" => super::python_symbols::run(workspace, scope, query, cancel),
        "c" | "cpp" => super::native_symbols::run(workspace, scope, query, cancel),
        "verilog" | "systemverilog" => super::hdl::lookup(workspace, scope, query, cancel),
        _ => Err("semantic analysis unavailable for this language"),
    }
}
