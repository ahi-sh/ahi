//! `edit_lines`: replace whole lines of a UTF-8 file by line number, in one
//! or more hunks applied together. Line numbers address the file as it is on
//! disk when the call runs, the way `read_file` numbered it; the hunks are
//! checked for overlap before anything is read, applied bottom-to-top so no
//! hunk shifts another, and written atomically or not at all. The result is
//! a unified diff carrying the post-edit line numbers, so the model can keep
//! editing without viewing the file again.
//!
//! The file's line terminator and its final-newline state are preserved:
//! replacement lines take the file's own ending, and a file that did not
//! end with a newline still does not.

use std::path::Path;

use super::write_file::{read_text, WriteReport, WriteTexts};
use super::ToolFailure;

pub(super) const MAX_HUNKS: usize = 64;
/// Diff text returned to the model is cut here; the file is written whole.
const MAX_DIFF_BYTES: usize = 64 * 1024;

/// One hunk as the model sends it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawHunk {
    start_line: u64,
    end_line: Option<u64>,
    new: String,
}

/// A validated hunk: an inclusive 1-based line range and the lines that
/// replace it, without terminators. Empty `lines` deletes the range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) lines: Vec<String>,
}

impl Hunk {
    pub(super) fn removed(&self) -> usize {
        self.end - self.start + 1
    }

    pub(super) fn added(&self) -> usize {
        self.lines.len()
    }
}

/// Lines added and removed across every hunk, for the approval prompt.
pub(super) fn counts(hunks: &[Hunk]) -> (usize, usize) {
    hunks.iter().fold((0, 0), |(added, removed), hunk| {
        (added + hunk.added(), removed + hunk.removed())
    })
}

/// Lexical validation: one to `MAX_HUNKS` hunks, each a well-formed range
/// with text and no NUL, none overlapping another. Nothing on disk is
/// consulted; whether the ranges exist is checked at execution. Returned in
/// ascending order whatever order the model sent.
pub(super) fn validate(raw: Vec<RawHunk>) -> Result<Vec<Hunk>, &'static str> {
    if raw.is_empty() || raw.len() > MAX_HUNKS {
        return Err("edits must list 1 to 64 hunks");
    }
    let mut total_bytes = 0usize;
    let mut hunks = Vec::with_capacity(raw.len());
    for hunk in raw {
        let start = usize::try_from(hunk.start_line).map_err(|_| "start_line is too large")?;
        if start == 0 || start > 1 << 31 {
            return Err("start_line is a 1-based line number");
        }
        let end = match hunk.end_line {
            None => start,
            Some(end) => usize::try_from(end).map_err(|_| "end_line is too large")?,
        };
        if end < start {
            return Err("end_line must not be before start_line");
        }
        if end > 1 << 31 {
            return Err("end_line is too large");
        }
        if hunk.new.contains('\0') {
            return Err("new must be text without NUL");
        }
        total_bytes += hunk.new.len();
        if total_bytes > super::write_file::MAX_WRITE_BYTES {
            return Err("text is larger than 8 MiB");
        }
        hunks.push(Hunk {
            start,
            end,
            lines: split_lines(&hunk.new),
        });
    }
    hunks.sort_by_key(|hunk| (hunk.start, hunk.end));
    if hunks.windows(2).any(|pair| pair[1].start <= pair[0].end) {
        return Err("hunks overlap; give each line to one hunk only");
    }
    Ok(hunks)
}

/// The lines of a replacement text, without terminators. `"a\nb\n"` and
/// `"a\nb"` are both two lines; `""` is none. A CR before a newline is the
/// model's line ending, not content, and is dropped.
fn split_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

pub(super) fn run(
    path: &Path,
    hunks: &[Hunk],
) -> Result<(String, WriteReport, WriteTexts), ToolFailure> {
    let (text, before) = read_text(path)?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = lines.len();
    if let Some(hunk) = hunks.iter().find(|hunk| hunk.end > total) {
        return Err(ToolFailure {
            message: format!(
                "lines {}-{} are past the end of the file ({total} {}); view the file again before editing",
                hunk.start,
                hunk.end,
                if total == 1 { "line" } else { "lines" }
            ),
            ran: None,
        });
    }
    let eol = if lines.first().is_some_and(|line| line.ends_with("\r\n")) {
        "\r\n"
    } else {
        "\n"
    };
    let final_newline = text.is_empty() || text.ends_with('\n');

    // Bottom-to-top, so an earlier hunk's growth never moves a later one.
    let mut replaced: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    for hunk in hunks.iter().rev() {
        let fresh = hunk.lines.iter().map(|line| format!("{line}{eol}"));
        replaced.splice(hunk.start - 1..hunk.end, fresh);
    }
    let mut after = replaced.concat();
    if !final_newline {
        if let Some(trimmed) = after.strip_suffix(eol) {
            after.truncate(trimmed.len());
        }
    }

    let (added, removed) = counts(hunks);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut content = format!(
        "edited {name}: {} hunk{}, +{added} -{removed} lines\n",
        hunks.len(),
        if hunks.len() == 1 { "" } else { "s" }
    );
    content.push_str(&diff(&lines, hunks));
    let report = WriteReport::replace(path, &before, after.as_bytes(), added, removed)?;
    Ok((
        content,
        report,
        WriteTexts {
            before: Some(text),
            after,
        },
    ))
}

/// A unified diff of the hunks, headers with the old range and the range
/// the same lines occupy after every hunk applied, cut at `MAX_DIFF_BYTES`.
fn diff(lines: &[&str], hunks: &[Hunk]) -> String {
    let mut out = String::new();
    let mut shift = 0isize;
    for hunk in hunks {
        let new_start = (hunk.start as isize + shift) as usize;
        let mut text = format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.start,
            hunk.removed(),
            new_start,
            hunk.added()
        );
        for line in &lines[hunk.start - 1..hunk.end] {
            text.push('-');
            text.push_str(trim_eol(line));
            text.push('\n');
        }
        for line in &hunk.lines {
            text.push('+');
            text.push_str(line);
            text.push('\n');
        }
        if out.len() + text.len() > MAX_DIFF_BYTES {
            out.push_str("[diff truncated; view the file for the result]\n");
            break;
        }
        out.push_str(&text);
        shift += hunk.added() as isize - hunk.removed() as isize;
    }
    out
}

fn trim_eol(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}
