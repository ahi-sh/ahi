use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;

use super::code_search::SourceMatch;
use super::helpers::{analysis, analysis_program};

const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAX_REPLACEMENT_BYTES: usize = 8 * 1024 * 1024;
const INVALID_RESULT: &str = "ast-grep returned an invalid source range or match";

#[derive(Deserialize)]
struct Offsets {
    start: usize,
    end: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Range {
    byte_offset: Offsets,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    file: String,
    range: Range,
    replacement: Option<String>,
    replacement_offsets: Option<Offsets>,
}

fn collect(
    stdout: impl Read,
    files: &[(String, String)],
    rewrite: bool,
    limit: usize,
) -> Result<Vec<SourceMatch>, &'static str> {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut selected = BTreeMap::<_, SourceMatch>::new();
    let mut replacement_bytes = 0;
    loop {
        line.clear();
        let bytes = reader
            .by_ref()
            .take((MAX_RECORD_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
            .map_err(|_| "cannot read ast-grep output")?;
        if bytes == 0 {
            break;
        }
        if bytes > MAX_RECORD_BYTES {
            return Err("ast-grep match metadata exceeds 8 MiB; narrow the structural pattern");
        }
        let record: Record = serde_json::from_slice(&line).map_err(|_| INVALID_RESULT)?;
        let file: usize = Path::new(&record.file)
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse().ok())
            .ok_or(INVALID_RESULT)?;
        let offsets = if rewrite {
            record.replacement_offsets.ok_or(INVALID_RESULT)?
        } else {
            record.range.byte_offset
        };
        let Offsets { start, end } = offsets;
        let (_, source) = files.get(file).ok_or(INVALID_RESULT)?;
        if source.get(start..end).is_none() || record.replacement.is_some() != rewrite {
            return Err(INVALID_RESULT);
        }
        let key = (file, start, end);
        if selected.contains_key(&key) {
            continue;
        }
        if selected.len() == limit {
            if selected
                .last_key_value()
                .is_none_or(|(last, _)| key >= *last)
            {
                continue;
            }
            if let Some((_, removed)) = selected.pop_last() {
                replacement_bytes -= removed.replacement.as_ref().map_or(0, String::len);
            }
        }
        replacement_bytes += record.replacement.as_ref().map_or(0, String::len);
        if replacement_bytes > MAX_REPLACEMENT_BYTES {
            return Err(
                "structural replacements exceed 8 MiB; narrow the search or reduce its limit",
            );
        }
        let result = SourceMatch {
            file,
            start,
            end,
            replacement: record.replacement,
        };
        selected.insert(key, result);
    }
    Ok(selected.into_values().collect())
}

pub(super) fn matches(
    files: &[(String, String)],
    language: &str,
    pattern: &str,
    replacement: Option<&str>,
    limit: usize,
    workspace_root: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<SourceMatch>, &'static str> {
    let extension = match language {
        "rust" => "rs",
        "python" => "py",
        "c" => "c",
        "cpp" => "cpp",
        "verilog" | "systemverilog" => {
            return Err("ast-grep has no built-in Verilog or SystemVerilog parser")
        }
        _ => return Err("unsupported structural search language"),
    };
    let program = analysis_program(workspace_root, "ast-grep")
        .ok_or("structural analysis unavailable: ast-grep is required on the operator PATH. See `ahi tools setup`.")?;
    let private = analysis::temporary_directory(workspace_root)?;
    let config = private.path().join("sgconfig.yml");
    fs::write(&config, "ruleDirs: []\n").map_err(|_| "cannot prepare ast-grep configuration")?;
    let mut command = Command::new(program);
    command
        .current_dir(private.path())
        .env_clear()
        .args(["run", "--json=stream", "--threads=1", "--config"])
        .arg(config)
        .arg(format!("--lang={language}"))
        .arg(format!("--pattern={pattern}"));
    for name in [
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(replacement) = replacement {
        command.arg(format!("--rewrite={replacement}"));
    }
    command.arg("--");
    for (index, (_, source)) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("structural search cancelled");
        }
        let name = format!("{index}.{extension}");
        fs::write(private.path().join(&name), source)
            .map_err(|_| "cannot stage source for structural search")?;
        command.arg(name);
    }
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let (status, results) = analysis::run(command, cancel, |stdout| {
        collect(stdout, files, replacement.is_some(), limit)
    })?;
    match status.code() {
        Some(0) => Ok(results),
        Some(1) if results.is_empty() => Ok(results),
        Some(8) => Err("ast-grep could not parse the structural pattern"),
        _ => Err("ast-grep could not execute the structural query; check its language, pattern and rewrite"),
    }
}
