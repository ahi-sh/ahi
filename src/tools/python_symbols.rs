use std::io::Read;
use std::process::Command;
use std::sync::atomic::AtomicBool;

use serde_json::json;

use super::helpers::{analysis, analysis_program, Workspace};
use super::symbol_lookup::{Operation, Query};

const TY_UNAVAILABLE: &str =
    "Python analysis unavailable: place the ty executable on the operator PATH outside the repository. See `ahi tools setup`.";

pub(super) fn run(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<String, &'static str> {
    let ty = analysis_program(workspace.root(), "ty").ok_or(TY_UNAVAILABLE)?;
    let program = analysis_program(workspace.root(), "python3")
        .or_else(|| analysis_program(workspace.root(), "python"))
        .ok_or("Python analysis unavailable: place a Python 3 interpreter on the operator PATH outside the repository. See `ahi tools setup`.")?;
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
        .env("TY_UV", "off")
        .args(["-I", "-S", "-B", "-c", include_str!("python_symbols.py")])
        .arg(request.to_string())
        .arg(ty);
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
        Some(2) => return Err(TY_UNAVAILABLE),
        Some(3) => {
            return Err("Python analysis unavailable: no scoped symbol resolves at that position")
        }
        Some(4) => return Err("Python analysis response exceeds 16 MiB; narrow the selected directory"),
        _ => {
            return Err(
                "Python analysis failed; check source encoding and that the operator ty executable supports ty server",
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
