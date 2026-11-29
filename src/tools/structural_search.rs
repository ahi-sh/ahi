use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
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

const BROKEN: &str = "the structural pattern contains a syntax error in this language; write a whole statement or expression, or set selector to the node kind to match, such as call_expression";
const UNPARSED: &str = "ast-grep could not parse the structural pattern or selector";
const UNAVAILABLE: &str =
    "structural analysis unavailable: ast-grep is required on the operator PATH. See `ahi tools setup`.";

struct Staging {
    program: PathBuf,
    private: tempfile::TempDir,
    config: PathBuf,
}

impl Staging {
    fn prepare(workspace_root: &Path) -> Result<Self, &'static str> {
        let program = analysis_program(workspace_root, "ast-grep").ok_or(UNAVAILABLE)?;
        let private = analysis::temporary_directory(workspace_root)?;
        let config = private.path().join("sgconfig.yml");
        fs::write(&config, "ruleDirs: []\n")
            .map_err(|_| "cannot prepare ast-grep configuration")?;
        Ok(Self {
            program,
            private,
            config,
        })
    }

    fn command(&self, language: &str, pattern: &str, selector: Option<&str>) -> Command {
        let mut command = Command::new(&self.program);
        command
            .current_dir(self.private.path())
            .env_clear()
            .args(["run", "--threads=1", "--config"])
            .arg(&self.config)
            .arg(format!("--lang={language}"))
            .arg(format!("--pattern={pattern}"));
        if let Some(selector) = selector {
            command.arg(format!("--selector={selector}"));
        }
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
        command
    }
}

fn extension(language: &str) -> Result<&'static str, &'static str> {
    match language {
        "rust" => Ok("rs"),
        "python" => Ok("py"),
        "c" => Ok("c"),
        "cpp" => Ok("cpp"),
        "verilog" | "systemverilog" => {
            Err("ast-grep has no built-in Verilog or SystemVerilog parser")
        }
        _ => Err("unsupported structural search language"),
    }
}

/// Interpret ast-grep's `--debug-query=pattern` report. Reject a pattern
/// ast-grep refused or parsed with an error node. Otherwise return the
/// root node kind when the report names one, and nothing when the report
/// has an unexpected shape, so an unfamiliar ast-grep still searches.
fn interpret(status: Option<i32>, report: &str) -> Result<Option<String>, &'static str> {
    if status == Some(8) {
        return Err(UNPARSED);
    }
    let mut lines = report
        .lines()
        .skip_while(|line| !line.starts_with("Debug Pattern:"))
        .skip(1);
    let kind = lines
        .next()
        .and_then(|line| line.split_whitespace().next())
        .map(str::to_owned);
    if matches!(kind.as_deref(), Some("ERROR" | "MISSING"))
        || report
            .lines()
            .any(|line| line.starts_with("Warning: Pattern contains an ERROR node"))
        || lines
            .take_while(|line| !line.is_empty())
            .any(|line| matches!(line.split_whitespace().next(), Some("ERROR" | "MISSING")))
    {
        return Err(BROKEN);
    }
    Ok(kind)
}

/// Parse the pattern on its own and return the node kind it parsed as.
/// ast-grep only warns about error nodes and then matches little or
/// nothing, so a pattern containing one is rejected here.
pub(super) fn check(
    language: &str,
    pattern: &str,
    selector: Option<&str>,
    workspace_root: &Path,
    cancel: &AtomicBool,
) -> Result<Option<String>, &'static str> {
    extension(language)?;
    let staging = Staging::prepare(workspace_root)?;
    let mut command = staging.command(language, pattern, selector);
    command.arg("--debug-query=pattern").arg(".");
    let (status, report) = analysis::run_stderr(command, cancel, |stderr| {
        let mut text = String::new();
        stderr
            .take(64 * 1024)
            .read_to_string(&mut text)
            .map_err(|_| UNPARSED)?;
        Ok(text)
    })?;
    interpret(status.code(), &report)
}

/// One ast-grep query over staged copies of the selected files.
pub(super) struct Request<'a> {
    pub(super) language: &'a str,
    pub(super) pattern: &'a str,
    pub(super) selector: Option<&'a str>,
    pub(super) replacement: Option<&'a str>,
    pub(super) limit: usize,
}

pub(super) fn matches(
    files: &[(String, String)],
    request: &Request<'_>,
    workspace_root: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<SourceMatch>, &'static str> {
    let Request {
        language,
        pattern,
        selector,
        replacement,
        limit,
    } = *request;
    let extension = extension(language)?;
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let staging = Staging::prepare(workspace_root)?;
    let mut command = staging.command(language, pattern, selector);
    command.arg("--json=stream");
    if let Some(replacement) = replacement {
        command.arg(format!("--rewrite={replacement}"));
    }
    command.arg("--");
    for (index, (_, source)) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("structural search cancelled");
        }
        let name = format!("{index}.{extension}");
        fs::write(staging.private.path().join(&name), source)
            .map_err(|_| "cannot stage source for structural search")?;
        command.arg(name);
    }
    let (status, results) = analysis::run(command, cancel, |stdout| {
        collect(stdout, files, replacement.is_some(), limit)
    })?;
    match status.code() {
        Some(0) => Ok(results),
        Some(1) if results.is_empty() => Ok(results),
        Some(8) => Err(UNPARSED),
        _ => Err("ast-grep could not execute the structural query; check its language, pattern and rewrite"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INCOMPLETE_C: &str =
        "Debug Pattern:\nmacro_type_specifier\n  identifier emit\n  (\n  MetaVar $X\n  )\n\n";
    const CALL: &str = "Debug Pattern:\ncall\n  identifier emit\n  argument_list\n    (\n    MetaVar $$$A\n    )\n\n";
    const BROKEN_C: &str = "Debug Pattern:\nERROR\n  if\n  (\n\nWarning: Pattern contains an ERROR node and may cause unexpected results.\nHelp: ast-grep parsed the pattern but it matched nothing in this run.\n";
    const NESTED: &str = "Debug Pattern:\nexpression_statement\n  ERROR\n    identifier emit\n";
    const REFUSED: &str = "Error: Cannot parse query as a valid pattern.\nHelp: The pattern either fails to parse or contains error.\n";

    #[test]
    fn pattern_reports_name_the_kind_or_the_fault() {
        assert_eq!(
            interpret(Some(1), INCOMPLETE_C),
            Ok(Some("macro_type_specifier".to_owned()))
        );
        assert_eq!(interpret(Some(0), CALL), Ok(Some("call".to_owned())));
        assert_eq!(interpret(Some(0), BROKEN_C), Err(BROKEN));
        assert_eq!(interpret(Some(1), NESTED), Err(BROKEN));
        assert_eq!(interpret(Some(8), REFUSED), Err(UNPARSED));
    }

    #[test]
    fn rust_string_contents_are_not_parser_warnings() {
        let report = "Debug Pattern:\nmacro_invocation\n  token_tree\n    string_literal\n      string_content Pattern contains an ERROR node\n";
        assert_eq!(
            interpret(Some(1), report),
            Ok(Some("macro_invocation".into()))
        );
    }

    #[test]
    fn unfamiliar_reports_do_not_block_the_search() {
        assert_eq!(interpret(Some(1), ""), Ok(None));
        assert_eq!(
            interpret(Some(2), "unknown option --debug-query\n"),
            Ok(None)
        );
        assert_eq!(interpret(None, "Debug Pattern:\n"), Ok(None));
    }
}
