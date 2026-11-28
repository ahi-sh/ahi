//! `view_file`: a UTF-8 text file as numbered lines, `N | text`, one page at
//! a time. The numbers are what `edit_lines` hunks address, so the model
//! never counts lines itself. Pages are bounded twice: by lines (a default
//! of 250, at most 1000) and by bytes (the same 64 KiB as `read_file`). The
//! tail names the next `offset`, exactly as `read_file` does.
//!
//! `read_file` keeps returning the file's bytes verbatim; this tool adds
//! framing to every page, so the two never look alike in a transcript.

use std::io::{BufRead, BufReader};

use super::helpers::Workspace;

pub(super) const DEFAULT_LIMIT: usize = 250;
pub(super) const MAX_LIMIT: usize = 1000;
/// Output cap, prefixes included; the same as `read_file`.
pub(super) const MAX_BYTES: usize = super::read_file::MAX_BYTES;
/// Bound the scan needed to count lines and validate UTF-8.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// The prefix of line `number` in a page whose widest number has `width`
/// digits. One function, used by the renderer too, so the transcript strips
/// exactly what the model saw.
pub(crate) fn prefix(number: usize, width: usize) -> String {
    format!("{number:>width$} | ")
}

/// `offset` is a 1-based first line; `limit` a number of lines, clamped to
/// `MAX_LIMIT` and defaulting to `DEFAULT_LIMIT`. Returns the page and the
/// number of file lines it holds.
pub(super) fn run(
    workspace: &Workspace,
    relative: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<(String, usize), &'static str> {
    let opened = workspace
        .open_read(relative)
        .map_err(|message| match message {
            "not a regular file" => "not a regular file; a directory is listed with list_dir",
            other => other,
        })?;
    if opened.size > MAX_FILE_BYTES {
        return Err("file is larger than 64 MiB");
    }
    let first = offset.unwrap_or(1).max(1);
    let wanted = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let mut reader = BufReader::with_capacity(64 * 1024, opened.file);
    // The page's lines without their terminators, then the count of lines
    // in the file. Lines past the window are only counted.
    let mut page: Vec<String> = Vec::new();
    let mut raw = Vec::new();
    let mut line_number = 0usize;
    let mut body_bytes = 0usize;
    let mut stopped_by_cap = false;
    loop {
        raw.clear();
        let read = reader
            .read_until(b'\n', &mut raw)
            .map_err(|_| "cannot read file")?;
        if read == 0 {
            break;
        }
        line_number += 1;
        if raw.contains(&0) {
            return Err("file is not UTF-8 text");
        }
        let text = std::str::from_utf8(&raw).map_err(|_| "file is not UTF-8 text")?;
        if line_number < first || line_number - first >= wanted || stopped_by_cap {
            continue;
        }
        let text = text.strip_suffix('\n').unwrap_or(text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        // Reserve the widest prefix this page could need, so the exact
        // trim below only ever removes whole trailing lines.
        let reserve = prefix(first + wanted - 1, 0).len() + 1;
        if body_bytes + text.len() + reserve > MAX_BYTES {
            if page.is_empty() {
                return Err("requested line exceeds 64 KiB; skip it with a later offset or narrow the search with search_files");
            }
            stopped_by_cap = true;
            continue;
        }
        body_bytes += text.len() + reserve;
        page.push(text.to_string());
    }
    let total = line_number;
    if first > total.max(1) {
        return Err("offset is past the end of the file");
    }
    if total == 0 {
        return Ok(("[empty file]\n".into(), 0));
    }
    let shown = page.len();
    let last = first + shown - 1;
    let width = last.to_string().len();
    let mut out = String::with_capacity(body_bytes + 128);
    out.push_str(&format!("[lines {first}-{last} of {total}]\n"));
    for (index, text) in page.iter().enumerate() {
        out.push_str(&prefix(first + index, width));
        out.push_str(text);
        out.push('\n');
    }
    if last < total {
        out.push_str(&format!(
            "[{} more {}; continue with offset={}]",
            total - last,
            if total - last == 1 { "line" } else { "lines" },
            last + 1
        ));
    }
    Ok((out, shown))
}
