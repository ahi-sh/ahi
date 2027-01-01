//! Structured compiler & test diagnostic parser for `run_command` when
//! `structured_output: true` is requested.
//!
//! Converts noisy build/test stdout+stderr (Rust `cargo --message-format=json`,
//! human `rustc`/`clippy`, `cargo test`, `pytest`/`ruff`/`mypy`, `verilator`/
//! `iverilog`/`yosys`, and generic `file:line:col: error:` lines) into a compact,
//! deduplicated JSON diagnostic packet with auto-inlined ±3 numbered source
//! context lines from the workspace so the model can diagnose and fix failures
//! in a single round-trip.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use serde::Serialize;
use serde_json::{json, Value};

use super::helpers::Workspace;
use super::protected;
use crate::tool_policy::normalize_relative_path;

const MAX_DIAGNOSTICS: usize = 40;
const MAX_FAILING_TESTS: usize = 25;
const MAX_CONTEXT_SITES: usize = 15;
const MAX_CONTEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const CONTEXT_RADIUS: usize = 3;
const MAX_RAW_TAIL_CHARS: usize = 4_000;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct Diagnostic {
    pub(super) severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) column: Option<usize>,
    pub(super) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) help: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) suggested_replacement: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) context: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct FailingTest {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) line: Option<usize>,
    pub(super) reason: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) context: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(super) struct SummaryCounts {
    pub(super) errors: usize,
    pub(super) warnings: usize,
    pub(super) tests_passed: usize,
    pub(super) tests_failed: usize,
    pub(super) tests_ignored: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct StructuredReport {
    pub(super) exit_code: Option<i32>,
    pub(super) duration_ms: u128,
    pub(super) ok: bool,
    pub(super) parser: &'static str,
    pub(super) summary: SummaryCounts,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) diagnostics: Vec<Diagnostic>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) failing_tests: Vec<FailingTest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) raw_tail: Option<String>,
}

/// Parse stdout + stderr from a command run into a compact structured report,
/// enriching unique workspace error locations with ±3 numbered context lines.
pub(super) fn format_structured(
    workspace: &Workspace,
    exit_code: Option<i32>,
    duration_ms: u128,
    stdout: &str,
    stderr: &str,
) -> String {
    let mut report = parse_raw(exit_code, duration_ms, stdout, stderr);
    attach_source_context(workspace, &mut report);
    serde_json::to_string_pretty(&report).unwrap_or_else(|_| {
        json!({
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "ok": exit_code == Some(0),
        })
        .to_string()
    })
}

type DiagKey = (
    String,
    Option<String>,
    Option<String>,
    Option<usize>,
    String,
);

/// Pure parser (no filesystem IO), suitable for unit tests and fuzzing.
pub(super) fn parse_raw(
    exit_code: Option<i32>,
    duration_ms: u128,
    stdout: &str,
    stderr: &str,
) -> StructuredReport {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut failing_tests: Vec<FailingTest> = Vec::new();
    let mut summary = SummaryCounts::default();
    let mut seen_diags: BTreeSet<DiagKey> = BTreeSet::new();
    let mut parser: &'static str = "generic";

    let mut error_count = 0usize;
    let mut warning_count = 0usize;
    let mut push_diag = |diag: Diagnostic| {
        match diag.severity.as_str() {
            "error" => error_count += 1,
            "warning" => warning_count += 1,
            _ => {}
        }
        let key = (
            diag.severity.clone(),
            diag.code.clone(),
            diag.file.clone(),
            diag.line,
            diag.message.clone(),
        );
        if seen_diags.insert(key) && diagnostics.len() < MAX_DIAGNOSTICS {
            diagnostics.push(diag);
        }
    };

    // 1. Try Cargo JSON lines (`--message-format=json`) on stdout first.
    let mut saw_cargo_json = false;
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if !line.starts_with('{') || !line.contains("\"reason\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        saw_cargo_json = true;
        if let Some(msg) = val.get("message") {
            let level = msg.get("level").and_then(Value::as_str).unwrap_or("note");
            if level != "error" && level != "warning" {
                continue;
            }
            let message = msg
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if message.starts_with("aborting due to")
                || message.contains("generated") && message.contains("warning")
            {
                continue;
            }
            let code = msg
                .get("code")
                .and_then(|c| c.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let spans = msg.get("spans").and_then(Value::as_array);
            let primary = spans
                .and_then(|arr| {
                    arr.iter()
                        .find(|s| s.get("is_primary") == Some(&Value::Bool(true)))
                })
                .or_else(|| spans.and_then(|arr| arr.first()));
            let file = primary
                .and_then(|s| s.get("file_name"))
                .and_then(Value::as_str)
                .map(clean_rel_path);
            let line_no = primary
                .and_then(|s| s.get("line_start"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let column = primary
                .and_then(|s| s.get("column_start"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let suggested_replacement = primary
                .and_then(|s| s.get("suggested_replacement"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    msg.get("children")
                        .and_then(Value::as_array)
                        .and_then(|children| {
                            children.iter().find_map(|child| {
                                child.get("spans").and_then(Value::as_array).and_then(|sp| {
                                    sp.iter().find_map(|s| {
                                        s.get("suggested_replacement")
                                            .and_then(Value::as_str)
                                            .filter(|r| !r.is_empty())
                                            .map(str::to_owned)
                                    })
                                })
                            })
                        })
                });
            let help = msg
                .get("children")
                .and_then(Value::as_array)
                .and_then(|children| {
                    children.iter().find_map(|c| {
                        let lv = c.get("level").and_then(Value::as_str)?;
                        if lv == "help" || lv == "note" {
                            c.get("message").and_then(Value::as_str).map(str::to_owned)
                        } else {
                            None
                        }
                    })
                });
            push_diag(Diagnostic {
                severity: level.to_owned(),
                code,
                file,
                line: line_no,
                column,
                message,
                help,
                suggested_replacement,
                context: Vec::new(),
            });
        }
    }
    if saw_cargo_json {
        parser = "cargo-json";
    }

    let combined: Cow<'_, str> = if stdout.is_empty() {
        Cow::Borrowed(stderr)
    } else if stderr.is_empty() {
        Cow::Borrowed(stdout)
    } else {
        Cow::Owned(format!("{stdout}\n{stderr}"))
    };
    let clean_combined = strip_ansi(&combined);
    let lines: Vec<&str> = clean_combined.lines().collect();

    // 2. Human rustc / clippy diagnostics (if cargo-json didn't already parse them).
    if !saw_cargo_json {
        let mut i = 0;
        while i < lines.len() {
            let trimmed = lines[i].trim_start();
            if let Some((severity, code, message)) = parse_rustc_header(trimmed) {
                if !message.starts_with("aborting due to")
                    && !message.starts_with("could not compile")
                    && !(message.contains("warning emitted")
                        || message.contains("warnings emitted"))
                {
                    parser = "rustc";
                    let mut file = None;
                    let mut line_no = None;
                    let mut col = None;
                    let mut help = None;
                    let mut j = i + 1;
                    while j < lines.len() && j <= i + 12 {
                        let sub = lines[j].trim();
                        if sub.is_empty() || parse_rustc_header(sub).is_some() {
                            break;
                        }
                        if file.is_none() {
                            if let Some(loc) = sub.strip_prefix("--> ") {
                                let (f, l, c) = parse_file_line_col(loc);
                                file = f;
                                line_no = l;
                                col = c;
                            }
                        }
                        if help.is_none() {
                            if let Some(h) = sub
                                .strip_prefix("= help: ")
                                .or_else(|| sub.strip_prefix("help: "))
                            {
                                help = Some(h.trim().to_owned());
                            }
                        }
                        j += 1;
                    }
                    push_diag(Diagnostic {
                        severity: severity.to_owned(),
                        code,
                        file,
                        line: line_no,
                        column: col,
                        message: message.to_owned(),
                        help,
                        suggested_replacement: None,
                        context: Vec::new(),
                    });
                }
            }
            i += 1;
        }
    }

    // 3. `cargo test` failure blocks & test summary counts.
    parse_cargo_test(&lines, &mut summary, &mut failing_tests, &mut parser);

    // 4. `pytest` / `ruff` / `mypy` / `verilator` / `yosys` / generic diagnostics.
    parse_other_tools(
        &lines,
        &mut summary,
        &mut failing_tests,
        &mut push_diag,
        &mut parser,
    );
    drop(push_diag);
    summary.errors = error_count;
    summary.warnings = warning_count;

    let ok = exit_code == Some(0);
    let raw_tail =
        if diagnostics.is_empty() && failing_tests.is_empty() && (!ok || summary.tests_passed == 0)
        {
            let mut tail = String::new();
            let src = if !stderr.trim().is_empty() && !stdout.trim().is_empty() {
                format!("stdout:\n{}\n\nstderr:\n{}", stdout.trim(), stderr.trim())
            } else if !stderr.trim().is_empty() {
                stderr.trim().to_owned()
            } else {
                stdout.trim().to_owned()
            };
            let stripped = strip_ansi(&src);
            let char_count = stripped.chars().count();
            if char_count > MAX_RAW_TAIL_CHARS {
                let skip = char_count - MAX_RAW_TAIL_CHARS;
                tail.push_str("...[truncated head]\n");
                tail.extend(stripped.chars().skip(skip));
            } else {
                tail = stripped.into_owned();
            }
            if tail.is_empty() {
                None
            } else {
                Some(tail)
            }
        } else {
            None
        };

    StructuredReport {
        exit_code,
        duration_ms,
        ok,
        parser,
        summary,
        diagnostics,
        failing_tests,
        raw_tail,
    }
}

fn parse_rustc_header(line: &str) -> Option<(&'static str, Option<String>, &str)> {
    for (prefix, sev) in [("error", "error"), ("warning", "warning")] {
        if let Some(rest) = line.strip_prefix(prefix) {
            if let Some(after_bracket) = rest.strip_prefix('[') {
                let (code, tail) = after_bracket.split_once("]: ")?;
                return Some((sev, Some(code.to_owned()), tail.trim()));
            }
            if let Some(tail) = rest.strip_prefix(": ") {
                return Some((sev, None, tail.trim()));
            }
        }
    }
    None
}

fn parse_cargo_test(
    lines: &[&str],
    summary: &mut SummaryCounts,
    failing_tests: &mut Vec<FailingTest>,
    parser: &mut &'static str,
) {
    let mut i = 0;
    let mut seen_tests = BTreeSet::new();
    while i < lines.len() {
        let line = lines[i].trim();
        // `test result: FAILED. 10 passed; 2 failed; 1 ignored; ...`
        if let Some(rest) = line.strip_prefix("test result:") {
            *parser = "cargo-test";
            for part in rest.split(';') {
                let tokens: Vec<&str> = part.split_whitespace().collect();
                for w in tokens.windows(2) {
                    if let Ok(n) = w[0].parse::<usize>() {
                        match w[1] {
                            "passed" => summary.tests_passed += n,
                            "failed" => summary.tests_failed += n,
                            "ignored" => summary.tests_ignored += n,
                            _ => {}
                        }
                    }
                }
            }
        }
        // `---- foo::bar stdout ----`
        if let Some(rest) = line.strip_prefix("---- ") {
            if let Some(name) = rest.strip_suffix(" stdout ----") {
                *parser = "cargo-test";
                let mut file = None;
                let mut line_no = None;
                let mut reason_lines = Vec::new();
                let mut j = i + 1;
                while j < lines.len() {
                    let sub = lines[j].trim();
                    if sub.starts_with("---- ") || sub == "failures:" {
                        break;
                    }
                    if let Some(pos) = sub.find("panicked at ") {
                        let loc_part = &sub[pos + "panicked at ".len()..];
                        let loc_part = loc_part.trim_end_matches(':');
                        let (f, l, _) = parse_file_line_col(loc_part);
                        file = f;
                        line_no = l;
                    }
                    if !sub.is_empty()
                        && !sub.starts_with("note: run with")
                        && reason_lines.len() < 4
                    {
                        reason_lines.push(sub.to_owned());
                    }
                    j += 1;
                }
                if seen_tests.insert(name.to_owned()) && failing_tests.len() < MAX_FAILING_TESTS {
                    failing_tests.push(FailingTest {
                        name: name.to_owned(),
                        file,
                        line: line_no,
                        reason: reason_lines.join(" | "),
                        context: Vec::new(),
                    });
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
}

fn parse_other_tools(
    lines: &[&str],
    summary: &mut SummaryCounts,
    failing_tests: &mut Vec<FailingTest>,
    push_diag: &mut impl FnMut(Diagnostic),
    parser: &mut &'static str,
) {
    let mut seen_tests: BTreeSet<String> = failing_tests.iter().map(|t| t.name.clone()).collect();
    for &raw in lines {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // Verilator: `%Error-WIDTH: rtl/top.sv:42:10: Operator ASSIGN ...`
        if line.starts_with("%Error") || line.starts_with("%Warning") {
            let sev = if line.starts_with("%Error") {
                "error"
            } else {
                "warning"
            };
            if let Some((head, rest)) = line.split_once(": ") {
                *parser = "verilator";
                let code = head.split_once('-').map(|(_, c)| c.to_owned());
                let (file, line_no, col, msg) = split_location_and_message(rest);
                push_diag(Diagnostic {
                    severity: sev.to_owned(),
                    code,
                    file,
                    line: line_no,
                    column: col,
                    message: msg,
                    help: None,
                    suggested_replacement: None,
                    context: Vec::new(),
                });
                continue;
            }
        }
        // Yosys: `ERROR: ...`
        if let Some(msg) = line.strip_prefix("ERROR: ") {
            if *parser == "generic" {
                *parser = "yosys";
            }
            push_diag(Diagnostic {
                severity: "error".to_owned(),
                code: None,
                file: None,
                line: None,
                column: None,
                message: msg.trim().to_owned(),
                help: None,
                suggested_replacement: None,
                context: Vec::new(),
            });
            continue;
        }
        // pytest short summary: `FAILED tests/test_a.py::test_x - AssertionError: ...`
        if let Some(rest) = line.strip_prefix("FAILED ") {
            if rest.contains("::") {
                *parser = "pytest";
                let (test_id, reason) = rest
                    .split_once(" - ")
                    .map_or((rest, "failed"), |(a, b)| (a.trim(), b.trim()));
                let file = test_id.split("::").next().map(clean_rel_path);
                if seen_tests.insert(test_id.to_owned()) && failing_tests.len() < MAX_FAILING_TESTS
                {
                    summary.tests_failed += 1;
                    failing_tests.push(FailingTest {
                        name: test_id.to_owned(),
                        file,
                        line: None,
                        reason: reason.to_owned(),
                        context: Vec::new(),
                    });
                }
                continue;
            }
        }
        // Generic `path:line[:col]: error|warning: message` (mypy, pyright, iverilog, clang, gcc, ruff)
        if let Some((file, line_no, col, severity, message)) = parse_colon_diagnostic(line) {
            if *parser == "generic" {
                *parser = "colon-diagnostics";
            }
            push_diag(Diagnostic {
                severity,
                code: None,
                file: Some(file),
                line: Some(line_no),
                column: col,
                message,
                help: None,
                suggested_replacement: None,
                context: Vec::new(),
            });
        }
    }
}

fn split_location_and_message(
    rest: &str,
) -> (Option<String>, Option<usize>, Option<usize>, String) {
    if let Some((loc, msg)) = rest.split_once(": ") {
        let (f, l, c) = parse_file_line_col(loc);
        if f.is_some() && l.is_some() {
            return (f, l, c, msg.trim().to_owned());
        }
    }
    (None, None, None, rest.trim().to_owned())
}

fn parse_colon_diagnostic(line: &str) -> Option<(String, usize, Option<usize>, String, String)> {
    // Require something like `path/to/file.ext:12:34: error: msg` or `file.py:12: error: msg`
    let (file_raw, rest) = line.split_once(':')?;
    if file_raw.is_empty() || file_raw.contains(' ') || !file_raw.contains('.') {
        return None;
    }
    let (line_s, rest) = rest.split_once(':')?;
    let line_no: usize = line_s.trim().parse().ok()?;
    let (col, tail) = if let Some((maybe_col, after)) = rest.split_once(':') {
        if let Ok(c) = maybe_col.trim().parse::<usize>() {
            (Some(c), after.trim())
        } else {
            (None, rest.trim())
        }
    } else {
        (None, rest.trim())
    };
    let (sev, msg) = if let Some(m) = tail
        .strip_prefix("error:")
        .or_else(|| tail.strip_prefix("Error:"))
    {
        ("error", m.trim())
    } else {
        let m = tail
            .strip_prefix("warning:")
            .or_else(|| tail.strip_prefix("Warning:"))?;
        ("warning", m.trim())
    };
    Some((
        clean_rel_path(file_raw),
        line_no,
        col,
        sev.to_owned(),
        msg.to_owned(),
    ))
}

fn parse_file_line_col(loc: &str) -> (Option<String>, Option<usize>, Option<usize>) {
    let trimmed = loc.trim();
    let mut parts = trimmed.rsplitn(3, ':');
    let p1 = parts.next();
    let p2 = parts.next();
    let p3 = parts.next();
    match (p3, p2, p1) {
        (Some(f), Some(l), Some(c)) if l.parse::<usize>().is_ok() && c.parse::<usize>().is_ok() => {
            (Some(clean_rel_path(f)), l.parse().ok(), c.parse().ok())
        }
        (None, Some(f), Some(l)) if l.parse::<usize>().is_ok() => {
            (Some(clean_rel_path(f)), l.parse().ok(), None)
        }
        (Some(f1), Some(f2), Some(l)) if l.parse::<usize>().is_ok() => (
            Some(clean_rel_path(&format!("{f1}:{f2}"))),
            l.parse().ok(),
            None,
        ),
        _ => (None, None, None),
    }
}

fn clean_rel_path(raw: &str) -> String {
    let s = raw.trim().replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_owned()
}

fn strip_ansi(input: &str) -> Cow<'_, str> {
    if !input.contains('\x1b') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

struct IndexedFile {
    text: String,
    /// Byte start offset of each 0-based line.
    starts: Vec<usize>,
}

impl IndexedFile {
    fn from_text(text: String) -> Self {
        let mut starts = Vec::new();
        if !text.is_empty() {
            starts.push(0);
            for nl in memchr::memchr_iter(b'\n', text.as_bytes()) {
                if nl + 1 < text.len() {
                    starts.push(nl + 1);
                }
            }
        }
        Self { text, starts }
    }

    fn len(&self) -> usize {
        self.starts.len()
    }

    fn line(&self, one_based: usize) -> &str {
        let idx = one_based - 1;
        let start = self.starts[idx];
        let end = self.starts.get(idx + 1).copied().unwrap_or(self.text.len());
        let slice = &self.text[start..end];
        slice
            .strip_suffix("\r\n")
            .or_else(|| slice.strip_suffix('\n'))
            .unwrap_or(slice)
    }
}

fn attach_source_context(workspace: &Workspace, report: &mut StructuredReport) {
    let mut cache: BTreeMap<String, Option<IndexedFile>> = BTreeMap::new();
    let mut sites_used = 0usize;

    let mut fetch_context = |file: &str, line_no: usize| -> Vec<String> {
        if sites_used >= MAX_CONTEXT_SITES || line_no == 0 {
            return Vec::new();
        }
        let Some(norm) = normalize_relative_path(file) else {
            return Vec::new();
        };
        if norm.is_empty() || protected(&norm) || workspace.overlaps_state(&norm) {
            return Vec::new();
        }
        let indexed_opt = cache.entry(norm.clone()).or_insert_with(|| {
            let mut opened = workspace.open_read(&norm).ok()?;
            if opened.size > MAX_CONTEXT_FILE_BYTES {
                return None;
            }
            let mut bytes = Vec::with_capacity(opened.size as usize);
            opened.file.read_to_end(&mut bytes).ok()?;
            if memchr::memchr(0, &bytes).is_some() {
                return None;
            }
            let text = String::from_utf8(bytes).ok()?;
            Some(IndexedFile::from_text(text))
        });
        let Some(indexed) = indexed_opt.as_ref() else {
            return Vec::new();
        };
        if line_no > indexed.len() {
            return Vec::new();
        }
        sites_used += 1;
        let start = line_no.saturating_sub(CONTEXT_RADIUS).max(1);
        let end = (line_no + CONTEXT_RADIUS).min(indexed.len());
        (start..=end)
            .map(|n| {
                let marker = if n == line_no { '>' } else { ' ' };
                format!("{marker}{n:>4} | {}", indexed.line(n))
            })
            .collect()
    };

    for diag in &mut report.diagnostics {
        if diag.severity == "error" {
            if let (Some(f), Some(l)) = (diag.file.as_deref(), diag.line) {
                diag.context = fetch_context(f, l);
            }
        }
    }
    for fail in &mut report.failing_tests {
        if let (Some(f), Some(l)) = (fail.file.as_deref(), fail.line) {
            fail.context = fetch_context(f, l);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_json_deduplicates_and_extracts_suggested_fix() {
        let json_line = json!({
            "reason": "compiler-message",
            "message": {
                "level": "error",
                "message": "mismatched types",
                "code": {"code": "E0308"},
                "spans": [{
                    "file_name": "src/lib.rs",
                    "line_start": 10,
                    "column_start": 5,
                    "is_primary": true,
                    "suggested_replacement": "42u32"
                }],
                "children": [{"level": "help", "message": "try converting the type"}]
            }
        })
        .to_string();
        let stdout = format!("{json_line}\n{json_line}\n");
        let rep = parse_raw(Some(101), 350, &stdout, "");
        assert_eq!(rep.parser, "cargo-json");
        assert!(!rep.ok);
        assert_eq!(rep.diagnostics.len(), 1);
        assert_eq!(rep.diagnostics[0].code.as_deref(), Some("E0308"));
        assert_eq!(rep.diagnostics[0].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(rep.diagnostics[0].line, Some(10));
        assert_eq!(
            rep.diagnostics[0].suggested_replacement.as_deref(),
            Some("42u32")
        );
    }

    #[test]
    fn parses_human_rustc_cargo_test_pytest_and_verilator() {
        let stderr = "\
\x1b[1;31merror[E0425]\x1b[0m: cannot find value `foo` in this scope
 --> src/main.rs:14:9
  |
14 |     foo();
  |     ^^^ not found in this scope
  = help: consider importing `crate::foo`
";
        let rep = parse_raw(Some(101), 120, "", stderr);
        assert_eq!(rep.parser, "rustc");
        assert_eq!(rep.diagnostics.len(), 1);
        assert_eq!(rep.diagnostics[0].code.as_deref(), Some("E0425"));
        assert_eq!(rep.diagnostics[0].file.as_deref(), Some("src/main.rs"));
        assert_eq!(rep.diagnostics[0].line, Some(14));
        assert_eq!(
            rep.diagnostics[0].help.as_deref(),
            Some("consider importing `crate::foo`")
        );

        let test_out = "\
---- math::tests::adds stdout ----
thread 'math::tests::adds' panicked at src/math.rs:22:9:
assertion `left == right` failed
  left: 3
 right: 4
failures:
    math::tests::adds
test result: FAILED. 5 passed; 1 failed; 2 ignored; 0 measured
";
        let trep = parse_raw(Some(101), 90, test_out, "");
        assert_eq!(trep.summary.tests_passed, 5);
        assert_eq!(trep.summary.tests_failed, 1);
        assert_eq!(trep.summary.tests_ignored, 2);
        assert_eq!(trep.failing_tests.len(), 1);
        assert_eq!(trep.failing_tests[0].file.as_deref(), Some("src/math.rs"));
        assert_eq!(trep.failing_tests[0].line, Some(22));

        let verilator = "%Error-WIDTHEXPAND: rtl/alu.sv:31:12: Operator ADD expects 16 bits\n";
        let vrep = parse_raw(Some(1), 40, "", verilator);
        assert_eq!(vrep.parser, "verilator");
        assert_eq!(vrep.diagnostics[0].code.as_deref(), Some("WIDTHEXPAND"));
        assert_eq!(vrep.diagnostics[0].file.as_deref(), Some("rtl/alu.sv"));
        assert_eq!(vrep.diagnostics[0].line, Some(31));

        let pytest = "FAILED tests/test_dsp.py::test_fft - AssertionError: peak mismatch\n";
        let prep = parse_raw(Some(1), 50, pytest, "");
        assert_eq!(prep.parser, "pytest");
        assert_eq!(prep.failing_tests.len(), 1);
        assert_eq!(
            prep.failing_tests[0].file.as_deref(),
            Some("tests/test_dsp.py")
        );
    }
}
