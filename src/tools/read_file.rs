//! `read_file`: a UTF-8 text file as numbered lines, `N | text`, one page at
//! a time. The numbers are what `edit_lines` hunks address, so the model
//! never counts lines itself. Pages are bounded twice: by lines (a default
//! of 250, at most 1000) and by bytes (64 KiB, prefixes included). Every
//! page starts with `[lines a-b of N]`.

use serde::Deserialize;
use std::fmt::Write;
use std::io::{BufRead, BufReader};

use super::helpers::Workspace;

pub(super) const DEFAULT_LIMIT: usize = 250;
pub(super) const MAX_LIMIT: usize = 1000;
/// Maximum number of line slices returned in a single `read_file` call.
pub(super) const MAX_SLICES: usize = 16;
/// Maximum number of files returned in a single `read_files` batch call.
pub(super) const MAX_BATCH_FILES: usize = 16;
/// Output cap, prefixes included.
pub(super) const MAX_BYTES: usize = 64 * 1024;
/// Bound the scan needed to count lines and validate UTF-8.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// A requested 1-based line slice for multi-slice `read_file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadSlice {
    pub(super) offset: usize,
    pub(super) limit: Option<usize>,
}

/// Raw JSON representation of one slice entry before validation.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawReadSlice {
    pub(super) offset: u64,
    pub(super) limit: Option<u64>,
}

/// Validated file entry for `read_files` batch reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchReadItem {
    pub(super) path: String,
    pub(super) offset: Option<usize>,
    pub(super) limit: Option<usize>,
    pub(super) slices: Option<Vec<ReadSlice>>,
}

/// Raw JSON entry for `read_files`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawBatchReadItem {
    pub(super) path: String,
    pub(super) offset: Option<u64>,
    pub(super) limit: Option<u64>,
    pub(super) slices: Option<Vec<RawReadSlice>>,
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
    read_page(workspace, relative, offset, limit, MAX_BYTES, false)
}

pub(super) fn read_page(
    workspace: &Workspace,
    relative: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    budget: usize,
    suggest_search: bool,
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
        if row_bytes > budget {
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
        let mut footer = String::new();
        let mut size = header.len() + body_bytes + shown * (width + " | \n".len());
        if last < total && budget < MAX_BYTES && shown < wanted {
            footer = format!(
                "[file output truncated to fit batch budget, next offset={}]",
                last + 1
            );
            size += footer.len();
        }
        if size <= budget {
            const HINT: &str = "[Consecutive pages. For a specific fact, use search_files with context_lines instead of reading further pages.]";
            if suggest_search
                && total > DEFAULT_LIMIT
                && last < total
                && size + HINT.len() <= budget
            {
                footer.push_str(HINT);
                size += HINT.len();
            }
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
    Err(line_too_long(budget))
}

fn line_too_long(budget: usize) -> &'static str {
    if budget < MAX_BYTES {
        "requested line exceeds the per-file batch budget"
    } else {
        "requested line exceeds the 64 KiB page limit with framing; skip it with a later offset"
    }
}

/// Read up to `MAX_SLICES` line ranges from one regular UTF-8 file in a single
/// pass, honoring the shared 64 KiB output cap across all slices.
pub(super) fn run_slices(
    workspace: &Workspace,
    relative: &str,
    slices: &[ReadSlice],
    budget: usize,
) -> Result<(String, usize), &'static str> {
    if slices.is_empty() || slices.len() > MAX_SLICES {
        return Err("slices must contain between 1 and 16 line ranges");
    }
    let opened = workspace.open_read(relative)?;
    if opened.size > MAX_FILE_BYTES {
        return Err("file is larger than 64 MiB");
    }
    // Validate UTF-8 and collect lines in one pass. Only lines that fall inside
    // at least one requested slice are retained in memory so large files stay
    // bounded.
    let windows: Vec<(usize, usize)> = slices
        .iter()
        .map(|s| {
            let first = s.offset.max(1);
            let wanted = s.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
            let last = first.saturating_add(wanted - 1);
            (first, last)
        })
        .collect();
    let mut reader = BufReader::with_capacity(64 * 1024, opened.file);
    let mut raw = Vec::new();
    let mut line_number = 0usize;
    let mut kept: std::collections::BTreeMap<usize, String> = std::collections::BTreeMap::new();
    let mut kept_bytes = 0usize;
    // Allow generous headroom over MAX_BYTES while buffering needed lines.
    const MAX_KEPT_BYTES: usize = MAX_BYTES * 4;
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
        let needed = windows
            .iter()
            .any(|&(first, last)| line_number >= first && line_number <= last);
        if needed && kept_bytes < MAX_KEPT_BYTES {
            let clean = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(text);
            kept_bytes = kept_bytes.saturating_add(clean.len());
            kept.insert(line_number, clean.to_string());
        }
    }
    let total = line_number;
    if total == 0 {
        return Ok(("[empty file]\n".into(), 0));
    }
    for &(first, _) in &windows {
        if first > total {
            return Err("slice offset is past the end of the file");
        }
    }

    let mut out = String::new();
    let mut total_lines_shown = 0usize;
    let mut truncated = false;
    let truncation = if budget < MAX_BYTES {
        "[file output truncated to fit batch budget]"
    } else {
        "[slices truncated at 64 KiB cap]"
    };

    for (idx, &(first, req_last)) in windows.iter().enumerate() {
        let clamped_last = req_last.min(total);
        let width = clamped_last.ilog10() as usize + 1;
        let sep = if idx == 0 { "" } else { "\n" };
        let mut slice_lines: Vec<(usize, &str)> = Vec::new();
        for n in first..=clamped_last {
            if let Some(text) = kept.get(&n) {
                slice_lines.push((n, text.as_str()));
            } else {
                truncated = true;
                break;
            }
        }
        let mut fitted = Vec::new();
        let header_max = format!("[lines {first}-{clamped_last} of {total}]\n").len();
        let mut used = out.len() + sep.len() + header_max + truncation.len();
        for (n, text) in slice_lines {
            let line_len = width + " | \n".len() + text.len();
            if used + line_len > budget {
                truncated = true;
                break;
            }
            used += line_len;
            fitted.push((n, text));
        }
        if fitted.is_empty() {
            if out.is_empty() {
                return Err(line_too_long(budget));
            }
            truncated = true;
            break;
        }
        let last_shown = fitted.last().map_or(first, |(n, _)| *n);
        out.push_str(sep);
        writeln!(out, "[lines {first}-{last_shown} of {total}]").expect("writing to String");
        for (n, text) in &fitted {
            writeln!(out, "{n:>width$} | {text}").expect("writing to String");
        }
        total_lines_shown += fitted.len();
        if truncated {
            break;
        }
    }
    if truncated {
        out.push_str(truncation);
    }
    Ok((out, total_lines_shown))
}

/// Read up to `MAX_BATCH_FILES` files in one bounded call, sharing the 64 KiB
/// output budget fairly across files so one large file early in the list cannot
/// starve later files. Unused budget carries forward.
pub(super) fn run_batch(
    workspace: &Workspace,
    items: &[BatchReadItem],
    max_bytes_per_file: Option<usize>,
) -> Result<(String, usize), &'static str> {
    if items.is_empty() || items.len() > MAX_BATCH_FILES {
        return Err("files must contain between 1 and 16 entries");
    }
    let user_cap = max_bytes_per_file.map(|n| n.clamp(1024, MAX_BYTES));
    let mut out = String::new();
    let mut total_lines = 0usize;
    let total_files = items.len();
    let tail_reserve = 64usize;

    for (idx, item) in items.iter().enumerate() {
        let remaining_files = total_files - idx;
        let remaining_budget = MAX_BYTES.saturating_sub(out.len() + tail_reserve);
        let sep = if idx == 0 { "" } else { "\n\n" };
        let header = format!("=== {} ===\n", item.path);
        if remaining_budget <= sep.len() + header.len() + 64 {
            out.push_str("\n[batch truncated at 64 KiB cap; narrow file list or offsets]");
            break;
        }
        // Guarantee fair share to remaining files while letting unused bytes carry forward.
        let fair_share = (remaining_budget / remaining_files).max(1024);
        let file_budget = user_cap
            .map_or(fair_share, |cap| cap.min(fair_share))
            .min(remaining_budget.saturating_sub(sep.len() + header.len()));

        out.push_str(sep);
        out.push_str(&header);

        let read_res = match &item.slices {
            Some(slices) => run_slices(workspace, &item.path, slices, file_budget),
            None => read_page(
                workspace,
                &item.path,
                item.offset,
                item.limit,
                file_budget,
                false,
            ),
        };
        match read_res {
            Ok((content, lines)) => {
                total_lines += lines;
                out.push_str(content.trim_end_matches('\n'));
            }
            Err(err) => {
                out.push_str(&format!("[error: {err}]"));
            }
        }
    }

    Ok((out, total_lines))
}
