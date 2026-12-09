//! `read_file`: a UTF-8 text file as numbered lines, `N | text`, one page at
//! a time. The numbers are what `edit_lines` hunks address, so the model
//! never counts lines itself. Pages are bounded twice: by lines (a default
//! of 250, at most 1000) and by bytes (64 KiB, prefixes included). Every
//! page is framed with `[lines a-b of N]`, and when the file goes on, the
//! tail names the next `offset` so the model can continue without
//! rereading.

use std::fmt::Write;
use std::io::{BufRead, BufReader};

use super::helpers::Workspace;

pub(super) const DEFAULT_LIMIT: usize = 250;
pub(super) const MAX_LIMIT: usize = 1000;
/// Output cap, prefixes included.
pub(super) const MAX_BYTES: usize = 64 * 1024;
/// Bound the scan needed to count lines and validate UTF-8.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// `offset` is a 1-based first line; `limit` a number of lines, clamped to
/// `MAX_LIMIT` and defaulting to `DEFAULT_LIMIT`. Returns the page and the
/// number of file lines it holds.
pub(super) fn run(
    workspace: &Workspace,
    relative: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<(String, usize), &'static str> {
    let opened = workspace.open_read(relative)?;
    if opened.size > MAX_FILE_BYTES {
        return Err("file is larger than 64 MiB");
    }
    let first = offset.unwrap_or(1).max(1);
    let wanted = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let mut reader = BufReader::with_capacity(64 * 1024, opened.file);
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
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        let width = line_number.ilog10() as usize + 1;
        let row_bytes = body_bytes + text.len() + (page.len() + 1) * (width + " | \n".len());
        if row_bytes > MAX_BYTES {
            stopped_by_cap = true;
            continue;
        }
        body_bytes += text.len();
        page.push(text.to_string());
    }
    let total = line_number;
    if first > total.max(1) {
        return Err("offset is past the end of the file");
    }
    if total == 0 {
        return Ok(("[empty file]\n".into(), 0));
    }
    while !page.is_empty() {
        let shown = page.len();
        let last = first + shown - 1;
        let width = last.ilog10() as usize + 1;
        let header = format!("[lines {first}-{last} of {total}]\n");
        let remaining = total - last;
        let footer = match remaining {
            0 => String::new(),
            1 => format!("[1 more line; continue with offset={}]", last + 1),
            _ => format!(
                "[{remaining} more lines; continue with offset={}]",
                last + 1
            ),
        };
        let size = header.len() + body_bytes + shown * (width + " | \n".len()) + footer.len();
        if size <= MAX_BYTES {
            let mut out = String::with_capacity(size);
            out.push_str(&header);
            for (number, text) in (first..=last).zip(&page) {
                writeln!(out, "{number:>width$} | {text}").expect("writing to String");
            }
            out.push_str(&footer);
            return Ok((out, shown));
        }
        let Some(dropped) = page.pop() else {
            break;
        };
        body_bytes -= dropped.len();
    }
    Err("requested line exceeds the 64 KiB page limit with framing; skip it with a later offset")
}
