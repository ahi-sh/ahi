//! Atomic line edits address the original file. Only hunk coordinates are
//! returned to the model. The local transcript receives both file versions.

use std::fmt::Write;
use std::path::Path;

use super::write_file::{read_text, WriteReport, WriteTexts};
use super::ToolFailure;

pub(super) const MAX_HUNKS: usize = 64;

/// One hunk as the model sends it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawHunk {
    start_line: u64,
    end_line: Option<u64>,
    new: String,
}

/// A validated inclusive 1-based line range and its replacement text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hunk {
    start: usize,
    end: usize,
    replacement: String,
    added: usize,
}

impl Hunk {
    fn removed(&self) -> usize {
        self.end - self.start + 1
    }
}

/// Lines added and removed across every hunk, for the approval prompt.
pub(super) fn counts(hunks: &[Hunk]) -> (usize, usize) {
    hunks.iter().fold((0, 0), |(added, removed), hunk| {
        (added + hunk.added, removed + hunk.removed())
    })
}

/// Total replacement payload size in bytes across all hunks.
pub(super) fn replacement_bytes(hunks: &[Hunk]) -> usize {
    hunks.iter().fold(0usize, |acc, hunk| {
        acc.saturating_add(hunk.replacement.len())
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
            added: hunk.new.lines().count(),
            replacement: hunk.new,
        });
    }
    hunks.sort_by_key(|hunk| (hunk.start, hunk.end));
    if hunks.windows(2).any(|pair| pair[1].start <= pair[0].end) {
        return Err("hunks overlap; give each line to one hunk only");
    }
    Ok(hunks)
}

/// Pure in-memory hunk application (returns `(after, hunk_headers, added, removed)`).
pub(super) fn apply_in_memory(
    text: &str,
    hunks: &[Hunk],
) -> Result<(String, String, usize, usize), ToolFailure> {
    let total = super::write_file::line_count(text);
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
    let (added, removed) = counts(hunks);
    let mut headers = String::new();
    let mut after = String::with_capacity(text.len());
    let mut remaining = text;
    let mut old_line = 1;
    let mut new_line = 1;
    let mut ending = "\n";
    let mut last_ending_bytes = 0;
    for hunk in hunks {
        let unchanged_count = hunk.start - old_line;
        let unchanged = take_lines(&mut remaining, unchanged_count);
        if !unchanged.is_empty() {
            after.push_str(unchanged);
            ending = line_ending(unchanged).unwrap_or(ending);
            last_ending_bytes = ending.len();
        }
        let removed_slice = take_lines(&mut remaining, hunk.removed());
        let mut original_lines = removed_slice.split_inclusive('\n');
        for line in hunk.replacement.lines() {
            if let Some(separator) = original_lines.next().and_then(line_ending) {
                ending = separator;
            }
            after.push_str(line);
            after.push_str(ending);
            last_ending_bytes = ending.len();
        }
        new_line += unchanged_count;
        let anchor = new_line - usize::from(hunk.added == 0);
        writeln!(
            headers,
            "@@ -{},{} +{},{} @@",
            hunk.start,
            hunk.removed(),
            anchor,
            hunk.added
        )
        .expect("writing to a String is infallible");
        old_line = hunk.end + 1;
        new_line += hunk.added;
    }
    after.push_str(remaining);
    if remaining.is_empty() && !text.ends_with('\n') {
        after.truncate(after.len() - last_ending_bytes);
    }
    Ok((after, headers, added, removed))
}

pub(super) fn run(
    path: &Path,
    hunks: &[Hunk],
) -> Result<(String, WriteReport, WriteTexts), ToolFailure> {
    let text = read_text(path)?;
    let (after, headers, added, removed) = apply_in_memory(&text, hunks)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut content = format!(
        "edited {name}: {} hunk{}, +{added} -{removed} lines\n",
        hunks.len(),
        if hunks.len() == 1 { "" } else { "s" }
    );
    content.push_str(&headers);
    let report = WriteReport::replace(path, text.as_bytes(), after.as_bytes(), added, removed)?;
    Ok((
        content,
        report,
        WriteTexts {
            before: Some(text),
            after,
        },
    ))
}

fn take_lines<'a>(remaining: &mut &'a str, count: usize) -> &'a str {
    if count == 0 || remaining.is_empty() {
        return "";
    }
    let bytes = memchr::memchr_iter(b'\n', remaining.as_bytes())
        .nth(count - 1)
        .map_or(remaining.len(), |nl| nl + 1);
    let (lines, rest) = remaining.split_at(bytes);
    *remaining = rest;
    lines
}

fn line_ending(text: &str) -> Option<&'static str> {
    if text.ends_with("\r\n") {
        Some("\r\n")
    } else if text.ends_with('\n') {
        Some("\n")
    } else {
        None
    }
}
