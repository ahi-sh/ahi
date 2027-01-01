//! `search_files`: lines matching a regular expression or literal across the
//! text files under a directory. Output is `path:line:text`, files in sorted
//! order, lines ascending, bounded by match count and bytes.
//!
//! Files are scanned in parallel. On macOS/Linux candidates are opened
//! descriptor-relatively without following symlinks. The regex runs over the buffer; line
//! numbers come from counting newlines between hits. Each thread renders its
//! hits straight into one buffer per file, so merging is a concatenation in
//! file order and the output never depends on how the work was split.

use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

use regex::bytes::{Regex, RegexBuilder};

use super::helpers::{glob::Glob, walk, ReadCursor, Workspace};

#[cfg(test)]
mod tests;

pub(super) const DEFAULT_LIMIT: usize = 100;
pub(super) const MAX_LIMIT: usize = 500;
/// Output cap; the same as `read_file`.
pub(super) const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Files larger than this are skipped and counted.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Total bytes read across one call before the search stops.
const SCAN_BUDGET: u64 = 256 * 1024 * 1024;
/// A matched line longer than this is cut.
const MAX_LINE_CHARS: usize = 240;
/// Bytes sniffed for NUL to classify a file as binary.
const SNIFF: usize = 8 * 1024;
/// Files per thread below which one thread is used.
const CHUNK: usize = 64;
/// Most lines of context shown on each side of a match.
pub(super) const MAX_CONTEXT: usize = 5;

pub(super) struct Query<'a> {
    pub(super) extract: Option<&'a str>,
    pub(super) cancel: &'a AtomicBool,
    pub(super) pattern: &'a str,
    pub(super) literal: bool,
    pub(super) ignore_case: bool,
    pub(super) glob: Option<&'a str>,
    pub(super) compiled_glob: Option<&'a Glob>,
    pub(super) limit: usize,
    /// Lines shown before and after each match, `path:line-text`, with
    /// `--` between groups that are not adjacent. Zero keeps the output to
    /// matches alone. Context never counts toward `limit`.
    pub(super) context: usize,
}

pub(super) fn run(
    workspace: &Workspace,
    directory: &Path,
    relative: &str,
    query: &Query<'_>,
) -> Result<(String, usize), &'static str> {
    if !directory.is_dir() {
        return Err("not a directory");
    }
    if query.pattern.is_empty() || query.pattern.len() > 512 {
        return Err("pattern must be 1 to 512 bytes");
    }
    let source = if query.literal {
        regex::escape(query.pattern)
    } else {
        query.pattern.to_string()
    };
    let regex = RegexBuilder::new(&source)
        .case_insensitive(query.ignore_case)
        .multi_line(true)
        .crlf(true)
        .size_limit(1 << 20)
        .dfa_size_limit(1 << 20)
        .build()
        .map_err(|_| "invalid regular expression")?;
    let owned_glob = match (query.compiled_glob, query.glob) {
        (Some(_), _) => None,
        (None, Some(glob)) => Some(Glob::new(glob).ok_or("invalid glob pattern")?),
        (None, None) => None,
    };
    let glob = query.compiled_glob.or(owned_glob.as_ref());
    let limit = query.limit.clamp(1, MAX_LIMIT);
    let tree = walk::walk(workspace, directory, relative)?;
    // Candidate names in sorted order. Enumeration filters observed symlinks
    // and ahi's directories; opening must still handle later replacements.
    let files: Vec<&str> = tree
        .files()
        .filter(|path| match glob {
            Some(glob) => glob.matches(walk::below(path, relative)),
            None => true,
        })
        .collect();

    let context = query.context.min(MAX_CONTEXT);
    let budget = AtomicU64::new(SCAN_BUDGET);
    let render_cap = limit.saturating_add(context);
    if let Some(expression) = query.extract {
        let extract = RegexBuilder::new(expression)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .build()
            .map_err(|_| "invalid extraction regex")?;
        let mut scanner = Scanner::new(workspace, &regex, &budget, context, render_cap);
        return scanner.extract(&files, &extract, limit, query.cancel);
    }
    let threads = workspace.parallelism.min(16);
    let chunks: Vec<ChunkResult> = if files.len() <= CHUNK || threads == 1 {
        let mut scanner = Scanner::new(workspace, &regex, &budget, context, render_cap);
        vec![scanner.scan_chunk(&files, query.cancel)]
    } else {
        let per_thread = files.len().div_ceil(threads).max(CHUNK);
        thread::scope(|scope| {
            let handles: Vec<_> = files
                .chunks(per_thread)
                .map(|chunk| {
                    let regex = &regex;
                    let budget = &budget;
                    let cancel = query.cancel;
                    scope.spawn(move || {
                        let mut scanner =
                            Scanner::new(workspace, regex, budget, context, render_cap);
                        scanner.scan_chunk(chunk, cancel)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or_default())
                .collect()
        })
    };
    if chunks.iter().any(|c| c.cancelled) || query.cancel.load(Ordering::Relaxed) {
        return Err("cancelled");
    }

    let mut out = String::new();
    let mut matches = 0usize;
    let mut shown = 0usize;
    let mut skipped = 0usize;
    let mut exhausted = false;
    'chunks: for chunk in chunks {
        skipped += chunk.skipped;
        for hits in chunk.hits {
            matches += hits.total_matches;
            let mut start = 0usize;
            let mut remaining_context = 0;
            for (end, kind) in hits.rows {
                let end = end as usize;
                let line = &hits.rendered[start..end];
                start = end;
                if shown == limit {
                    if remaining_context == 0 || kind == Row::Separator {
                        break;
                    }
                    remaining_context -= 1;
                }
                if out.len() + line.len() + 1 > MAX_OUTPUT_BYTES {
                    exhausted = true;
                    break 'chunks;
                }
                if !out.is_empty() {
                    out.push('\n');
                }
                if let Row::Match { delimiter } = kind {
                    if shown == limit {
                        let (prefix, rest) = line.split_at(delimiter as usize);
                        out.push_str(prefix);
                        out.push('-');
                        out.push_str(&rest[1..]);
                        continue;
                    }
                    shown += 1;
                    remaining_context = context;
                }
                out.push_str(line);
            }
        }
        if chunk.exhausted {
            exhausted = true;
            break;
        }
    }
    if matches == 0 && !exhausted {
        out.push_str("[no matches]");
    } else if matches > shown {
        out.push_str(&format!(
            "\n[{} more {} not shown; raise limit or narrow the path, glob, or pattern]",
            matches - shown,
            if matches - shown == 1 {
                "match"
            } else {
                "matches"
            }
        ));
    }
    if exhausted {
        out.push_str("\n[search stopped at the output or read budget; narrow the path or glob]");
    }
    if skipped > 0 {
        out.push_str(&format!("\n[{skipped} binary or oversized files skipped]"));
    }
    Ok((out, shown))
}

/// What one output row is, so the limit counts matches alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    /// `path:line:text`
    Match { delimiter: u32 },
    /// `path:line-text`, a line near a match.
    Context,
    /// `--`, between two groups of a file that are not adjacent.
    Separator,
}

/// A file's rows, pre-rendered in one buffer, with the end offset and kind
/// of each. Structure of arrays: no per-hit allocation.
#[derive(Default)]
struct Hits {
    rendered: String,
    rows: Vec<(u32, Row)>,
    total_matches: usize,
}

#[derive(Default)]
struct ChunkResult {
    hits: Vec<Hits>,
    skipped: usize,
    exhausted: bool,
    cancelled: bool,
}

impl Hits {
    fn push(&mut self, path: &str, number: usize, line: &[u8], is_match: bool) {
        let delimiter = format_row(&mut self.rendered, path, number, line, is_match);
        let kind = match delimiter {
            Some(delimiter) => Row::Match { delimiter },
            None => Row::Context,
        };
        self.rows.push((self.rendered.len() as u32, kind));
    }

    fn separate(&mut self) {
        self.rendered.push_str("--");
        self.rows.push((self.rendered.len() as u32, Row::Separator));
    }
}

fn format_row(
    out: &mut String,
    path: &str,
    number: usize,
    line: &[u8],
    is_match: bool,
) -> Option<u32> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end();
    let start = out.len();
    out.push_str(path);
    out.push(':');
    let _ = write!(out, "{number}");
    let delimiter = if is_match {
        let delimiter = (out.len() - start) as u32;
        out.push(':');
        Some(delimiter)
    } else {
        out.push('-');
        None
    };
    if text.len() <= MAX_LINE_CHARS {
        out.push_str(text);
    } else if let Some((cutoff, _)) = text.char_indices().nth(MAX_LINE_CHARS) {
        out.push_str(&text[..cutoff]);
        out.push_str("...");
    } else {
        out.push_str(text);
    }
    delimiter
}

fn display_path(relative: &str) -> std::borrow::Cow<'_, str> {
    if relative.contains([':', '"']) || relative.chars().any(char::is_control) {
        serde_json::to_string(relative)
            .expect("strings serialize as JSON")
            .into()
    } else {
        relative.into()
    }
}

/// The start of the line before the one starting at `start`, if any.
fn previous_line_start(buffer: &[u8], start: usize) -> Option<usize> {
    let end = start.checked_sub(1)?;
    Some(memchr::memrchr(b'\n', &buffer[..end]).map_or(0, |i| i + 1))
}

/// The end (exclusive, at the newline or the buffer's end) of the line
/// starting at `start`.
fn line_end(buffer: &[u8], start: usize) -> usize {
    memchr::memchr(b'\n', &buffer[start..]).map_or(buffer.len(), |i| start + i)
}

enum FileResult {
    /// Not a regular file, binary, oversized, or unreadable.
    Skipped,
    /// The read budget ran out before this file.
    Exhausted,
    Clean,
    Hits(Hits),
}

/// Per-thread scanner: the file buffer and open directory-handle cursor are
/// reused across sorted candidate files.
struct Scanner<'a> {
    cursor: ReadCursor<'a>,
    regex: &'a Regex,
    budget: &'a AtomicU64,
    context: usize,
    render_cap: usize,
    buffer: Vec<u8>,
    filled: usize,
}

impl<'a> Scanner<'a> {
    fn new(
        workspace: &'a Workspace,
        regex: &'a Regex,
        budget: &'a AtomicU64,
        context: usize,
        render_cap: usize,
    ) -> Self {
        Self {
            cursor: workspace.read_cursor(),
            regex,
            budget,
            context,
            render_cap,
            buffer: Vec::new(),
            filled: 0,
        }
    }

    fn scan_chunk(&mut self, chunk: &[&str], cancel: &AtomicBool) -> ChunkResult {
        let mut result = ChunkResult::default();
        for (idx, &path) in chunk.iter().enumerate() {
            if idx & 15 == 0 && cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                return result;
            }
            match self.scan(path) {
                FileResult::Clean => {}
                FileResult::Skipped => result.skipped += 1,
                FileResult::Exhausted => {
                    result.exhausted = true;
                    break;
                }
                FileResult::Hits(hits) => result.hits.push(hits),
            }
        }
        result
    }

    fn load(&mut self, relative: &str) -> Result<(), FileResult> {
        let Ok(opened) = self.cursor.open_walked(relative) else {
            return Err(FileResult::Skipped);
        };
        let mut file = opened.file;
        let len = opened.size;
        if len > MAX_FILE_BYTES {
            return Err(FileResult::Skipped);
        }
        if !reserve(self.budget, len) {
            return Err(FileResult::Exhausted);
        }
        let want = len as usize;
        if self.buffer.len() < want {
            self.buffer.resize(want, 0);
        }
        // One read for the whole file; a file that grew or shrank between
        // fstat and read is read as far as it goes. Reusing the grown buffer
        // avoids zero-filling on every file while staying 100% safe Rust.
        let mut filled = 0usize;
        while filled < want {
            match file.read(&mut self.buffer[filled..want]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return Err(FileResult::Skipped),
            }
        }
        self.filled = filled;
        let buffer = &self.buffer[..filled];
        if memchr::memchr(0, &buffer[..filled.min(SNIFF)]).is_some() {
            return Err(FileResult::Skipped);
        }
        Ok(())
    }

    fn extract(
        &mut self,
        files: &[&str],
        extract: &Regex,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<(String, usize), &'static str> {
        let mut out = String::new();
        let mut row_buf = String::new();
        let mut shown = 0;
        let mut skipped = 0;
        let mut stopped = None;
        'files: for &relative in files {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled");
            }
            match self.load(relative) {
                Ok(()) => {}
                Err(FileResult::Exhausted) => {
                    stopped = Some("[read budget reached]");
                    break;
                }
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            }
            let buffer = &self.buffer[..self.filled];
            if !self.regex.is_match(buffer) {
                continue;
            }
            let path = display_path(relative);
            let lines = buffer.split_inclusive(|b| *b == b'\n').map(|line| {
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                line.strip_suffix(b"\r").unwrap_or(line)
            });
            // Look ahead only as far as the current window. Overlapping windows
            // visit each candidate once and never materialize intermediate rows.
            let mut anchors = lines.clone().enumerate().peekable();
            let mut last = None;
            for (index, line) in lines.enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled");
                }
                while let Some((number, candidate)) =
                    anchors.next_if(|(n, _)| *n <= index + self.context)
                {
                    if self.regex.is_match(candidate) {
                        last = Some(number);
                    }
                }
                if last.is_none_or(|n| n + self.context < index) {
                    continue;
                }
                let Some(value) = extract.find_iter(line).find(|m| !m.is_empty()) else {
                    continue;
                };
                row_buf.clear();
                format_row(&mut row_buf, &path, index + 1, value.as_bytes(), true);
                if shown == limit || out.len() + row_buf.len() + 128 > MAX_OUTPUT_BYTES {
                    stopped = Some("[more extractions omitted at match or output limit]");
                    break 'files;
                }
                out.push_str(&row_buf);
                out.push('\n');
                shown += 1;
            }
        }
        if let Some(reason) = stopped {
            out.push_str(reason);
        } else if shown == 0 {
            out.push_str("[no matches]");
        } else {
            out.pop();
        }
        if skipped > 0 {
            out.push_str(&format!("\n[{skipped} files skipped]"));
        }
        Ok((out, shown))
    }

    fn scan(&mut self, relative: &str) -> FileResult {
        if let Err(reason) = self.load(relative) {
            return reason;
        }
        let buffer = &self.buffer[..self.filled];
        // First the matching lines, as (number, start, end); then the rows,
        // so the context after one match never swallows the next match.
        let mut found_lines: Vec<(usize, usize, usize)> = Vec::new();
        let mut total_matches = 0usize;
        let mut line_number = 1usize;
        let mut counted_to = 0usize;
        let mut last_line_start = usize::MAX;
        let mut pos = 0usize;
        while let Some(found) = self.regex.find_at(buffer, pos) {
            let start = found.start();
            // A terminating newline doesn't create another searchable file line.
            if start == buffer.len() && (buffer.is_empty() || buffer.ends_with(b"\n")) {
                break;
            }
            let line_start = memchr::memrchr(b'\n', &buffer[..start]).map_or(0, |i| i + 1);
            let end = line_end(buffer, start);
            if line_start != last_line_start {
                last_line_start = line_start;
                total_matches += 1;
                if found_lines.len() < self.render_cap {
                    line_number += memchr::memchr_iter(b'\n', &buffer[counted_to..start]).count();
                    counted_to = start;
                    found_lines.push((line_number, line_start, end));
                }
            }
            let next = if found.end() <= end {
                end.saturating_add(1)
            } else {
                found.end().max(start.saturating_add(1))
            };
            if next > buffer.len() {
                break;
            }
            pos = next;
        }
        if total_matches == 0 {
            return FileResult::Clean;
        }
        let path = &display_path(relative);
        let mut hits = Hits {
            total_matches,
            ..Hits::default()
        };
        // The last line number rendered, so no line appears twice and a gap
        // between groups is marked.
        let mut rendered_to: Option<usize> = None;
        for (index, &(number, start, end)) in found_lines.iter().enumerate() {
            // Context before: walk back up to `context` lines, nearest first,
            // then render the ones not already shown, farthest first.
            let mut before = [0usize; MAX_CONTEXT];
            let mut before_len = 0usize;
            let mut cursor = start;
            for slot in before.iter_mut().take(self.context) {
                let Some(previous) = previous_line_start(buffer, cursor) else {
                    break;
                };
                *slot = previous;
                before_len += 1;
                cursor = previous;
            }
            let first_shown = number - before_len;
            if self.context > 0 && rendered_to.is_some_and(|last| first_shown > last + 1) {
                hits.separate();
            }
            for (back, &line_start) in before[..before_len].iter().enumerate().rev() {
                let line_number = number - back - 1;
                if rendered_to.is_some_and(|last| line_number <= last) {
                    continue;
                }
                hits.push(
                    path,
                    line_number,
                    &buffer[line_start..line_end(buffer, line_start)],
                    false,
                );
            }
            hits.push(path, number, &buffer[start..end], true);
            rendered_to = Some(number);
            // Context after, stopping short of the next match's own line.
            let next_match = found_lines.get(index + 1).map(|(n, _, _)| *n);
            let mut cursor = end;
            for ahead in 1..=self.context {
                let line_number = number + ahead;
                if next_match.is_some_and(|next| line_number >= next) {
                    break;
                }
                let line_start = cursor + 1;
                if line_start >= buffer.len() {
                    break;
                }
                let end = line_end(buffer, line_start);
                hits.push(path, line_number, &buffer[line_start..end], false);
                rendered_to = Some(line_number);
                cursor = end;
            }
        }
        FileResult::Hits(hits)
    }
}

/// Take `len` bytes from the shared budget; false when it would overdraw.
fn reserve(budget: &AtomicU64, len: u64) -> bool {
    let mut remaining = budget.load(Ordering::Relaxed);
    loop {
        if len > remaining {
            return false;
        }
        match budget.compare_exchange_weak(
            remaining,
            remaining - len,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => remaining = actual,
        }
    }
}
