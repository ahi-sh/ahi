use std::io::Read;
use std::process::Command;
use std::sync::atomic::AtomicBool;

use serde_json::json;

use super::helpers::{analysis, analysis_program, Workspace};
use super::symbol_lookup::{Operation, Query};

const UNAVAILABLE: &str =
    "Python analysis unavailable: Jedi must be installed in the operator Python 3 environment";

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let program = analysis_program(workspace.root(), "python3")
        .or_else(|| analysis_program(workspace.root(), "python"))
        .ok_or(UNAVAILABLE)?;
    let private = analysis::temporary_directory(workspace.root())?;
    let allowed = analysis::snapshot(
        workspace,
        scope,
        &private.path().join("source"),
        |file| file.ends_with(".py") || file.ends_with(".pyi"),
        cancel,
    )?;
    if !allowed.contains(&query.file) {
        return Err("Python analysis unavailable: requested source is absent or excluded");
    }
    let operation = match query.operation {
        Operation::Definition => "definition",
        Operation::References => "references",
    };
    let request = json!({
        "file": query.file, "line": query.line, "column": query.column,
        "operation": operation, "limit": query.limit,
    });
    let mut command = Command::new(program);
    command
        .current_dir(private.path())
        .env_clear()
        .env("HOME", private.path())
        .env("USERPROFILE", private.path())
        .args(["-I", "-B", "-c", include_str!("python_symbols.py")])
        .arg(request.to_string());
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let (status, bytes) = analysis::run(command, cancel, |stdout| {
        let mut bytes = Vec::new();
        stdout
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "cannot read Python analysis results")?;
        if bytes.len() > 1024 * 1024 {
            return Err("Python analysis response exceeds 1 MiB; reduce the location limit");
        }
        Ok(bytes)
    })?;
    match status.code() {
        Some(0) => (),
        Some(2) => return Err(UNAVAILABLE),
        Some(3) => {
            return Err("Python analysis unavailable: no scoped symbol resolves at that position")
        }
        _ => {
            return Err(
                "Python analysis failed; check source encoding and the operator Jedi installation",
            )
        }
    }
    let locations: Vec<(String, u32, u32, u32)> =
        serde_json::from_slice(&bytes).map_err(|_| "invalid Python analysis response")?;
    if locations.is_empty() {
        return Ok("[no references in indexed source]".into());
    }
    let mut result = String::new();
    for (index, (file, line, start, end)) in locations.into_iter().enumerate() {
        if !allowed.contains(&file) || start == 0 || line == 0 || end <= start {
            return Err("invalid Python analysis location");
        }
        let path = if scope.is_empty() {
            file
        } else {
            format!("{scope}/{file}")
        };
        let row = format!("{path}:{line}:{start}-{line}:{end}\n");
        if index >= query.limit
            || result.len() + row.len() + 32 > super::search_files::MAX_OUTPUT_BYTES
        {
            result.push_str("[additional locations omitted]");
            break;
        }
        result.push_str(&row);
    }
    Ok(result.trim_end().to_owned())
}
