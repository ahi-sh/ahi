//! From a `ChatMessage` to styled paragraphs: markdown for assistant text,
//! a header row plus diff or stream blocks for tool results, plain text with
//! link targets for everything else. Pure: the only outside input is the
//! `exists` probe that decides whether a file reference is clickable.

use std::rc::Rc;

use ratatui_core::style::Style;
use unicode_width::UnicodeWidthStr;

use super::render::{RowSpan, Styled, Target};
use super::{diff, highlight, links, markdown, theme, ChatMessage, ToolPayload, TranscriptRole};
use crate::tools;
use ahi_durable::ToolDetail;

/// Non-diff previews stop here; edit diffs retain every hunk.
const MAX_BODY_ROWS: usize = 200;
/// Stream previews under a command header.
const MAX_STREAM_ROWS: usize = 40;
const MAX_LINE_CHARS: usize = 400;

pub(crate) struct Options<'a> {
    pub(crate) appearance: &'a crate::chat::appearance::Appearance,
    pub(crate) markdown: bool,
    pub(crate) expanded_tools: bool,
    /// Whether a relative path names a real file in the workspace.
    pub(crate) exists: &'a dyn Fn(&str) -> bool,
}

#[cfg(test)]
impl Options<'static> {
    /// No markdown, no file targets: what layout tests use.
    pub(crate) const PLAIN: Options<'static> = Options {
        markdown: false,
        expanded_tools: true,
        appearance: &crate::chat::appearance::Appearance::DEFAULT,
        exists: &|_| false,
    };
}

/// The paragraphs of one message, in order. Empty for tool-only turns.
pub(crate) fn paragraphs(message: &ChatMessage, options: &Options, width: usize) -> Vec<Styled> {
    if message.text.is_empty() && message.tool.is_some() && message.detail.is_none() {
        return Vec::new();
    }
    match message.display_role() {
        TranscriptRole::Tool { exit_code } => tool_result(message, exit_code, options),
        TranscriptRole::Assistant if options.markdown => {
            let mut out = Vec::new();
            markdown_blocks(&message.text, &mut out, options, width);
            out
        }
        TranscriptRole::Notice if crate::chat::header::is_header(&message.text) => message
            .text
            .split('\n')
            .enumerate()
            .map(|(index, line)| {
                let mut styled = Styled::default();
                match crate::chat::header::WORDMARK.get(index) {
                    Some(mark) if line.starts_with(mark) => {
                        styled.push(mark, theme::heading());
                        styled.push(&line[mark.len()..], theme::dim());
                    }
                    _ => {
                        if crate::chat::header::SETUP_LINES.contains(&line)
                            || line.starts_with("Skills")
                            || line.starts_with("Skill: ")
                        {
                            let pad = width.saturating_sub(line.width()) / 2;
                            styled.push(&" ".repeat(pad), Style::default());
                        }
                        styled.push(line, theme::dim());
                    }
                }
                annotate_links(&mut styled, options, false);
                styled
            })
            .collect(),
        TranscriptRole::Notice if message.elapsed.is_some() && message.tool.is_none() => {
            // A turn footer: dim, right-aligned.
            let pad = width.saturating_sub(message.text.chars().count());
            let mut styled = Styled::default();
            styled.push(&" ".repeat(pad), Style::default());
            styled.push(&message.text, theme::dim());
            vec![styled]
        }
        _ => message
            .text
            .split('\n')
            .map(|line| {
                let mut styled = Styled::plain(line);
                annotate_links(&mut styled, options, true);
                styled
            })
            .collect(),
    }
}

/// Add URL and file-reference targets to ranges of `styled.text` that are
/// not already inside a span (code spans and existing links are skipped).
fn annotate_links(styled: &mut Styled, options: &Options, files: bool) {
    let covered: Vec<(usize, usize)> = styled.spans.iter().map(|s| (s.start, s.end)).collect();
    let free = |start: usize, end: usize| !covered.iter().any(|(s, e)| start < *e && *s < end);
    let text = styled.text.clone();
    for range in links::urls(&text) {
        if free(range.start, range.end) {
            styled.spans.push(RowSpan {
                start: range.start,
                end: range.end,
                style: theme::link(),
            });
            styled.targets.push(super::render::RowTarget {
                start: range.start,
                end: range.end,
                target: Target::Url(text[range].to_string()),
            });
        }
    }
    if files {
        for file in links::file_refs(&text) {
            let (start, end) = (file.range.start, file.range.end);
            if free(start, end)
                && !styled
                    .targets
                    .iter()
                    .any(|t| start < t.end && t.start < end)
                && (options.exists)(&file.path)
            {
                styled.spans.push(RowSpan {
                    start,
                    end,
                    style: theme::file_ref(),
                });
                styled.targets.push(super::render::RowTarget {
                    start,
                    end,
                    target: Target::File {
                        path: file.path,
                        line: file.line,
                        column: file.column,
                    },
                });
            }
        }
    }
    styled.spans.sort_by_key(|s| s.start);
    styled.targets.sort_by_key(|t| t.start);
}

// --- markdown ---------------------------------------------------------------

fn markdown_blocks(text: &str, out: &mut Vec<Styled>, options: &Options, width: usize) {
    for parsed in markdown::parse(text) {
        let source: Rc<str> = Rc::from(&text[parsed.source.clone()]);
        // Code is shown as written: no link or file scanning inside it.
        let is_code = matches!(parsed.block, markdown::Block::Code { .. });
        let mut block_rows = Vec::new();
        match parsed.block {
            markdown::Block::Blank => block_rows.push(Styled::default()),
            markdown::Block::Heading { level, runs } => {
                let mut styled = Styled::default();
                let mut level_marks = String::new();
                if level >= 3 {
                    level_marks.push_str(&"#".repeat(level as usize));
                    level_marks.push(' ');
                }
                styled.push(&level_marks, theme::heading());
                push_runs(&mut styled, &runs, theme::heading());
                block_rows.push(styled);
            }
            markdown::Block::Paragraph { runs } => {
                let mut styled = Styled::default();
                push_runs(&mut styled, &runs, Style::default());
                block_rows.push(styled);
            }
            markdown::Block::Quote { runs } => {
                let mut styled = Styled::default();
                styled.push("▎ ", theme::quote_bar());
                styled.hang = 2;
                push_runs(&mut styled, &runs, theme::italic());
                block_rows.push(styled);
            }
            markdown::Block::ListItem {
                depth,
                marker,
                runs,
            } => {
                let mut styled = Styled::default();
                styled.push(&"  ".repeat(depth as usize), Style::default());
                styled.push(&marker, theme::list_marker());
                styled.push(" ", Style::default());
                // Wrapped text lines up under the item's text, not its marker.
                styled.hang = UnicodeWidthStr::width(styled.text.as_str());
                push_runs(&mut styled, &runs, Style::default());
                block_rows.push(styled);
            }
            markdown::Block::Rule => {
                let mut styled = Styled::default();
                styled.push(&"─".repeat(width.clamp(1, 200)), theme::rule());
                block_rows.push(styled);
            }
            markdown::Block::Code {
                lang,
                lines,
                closed: _,
            } => code_block(lang.as_deref(), &lines, &mut block_rows),
            markdown::Block::Table {
                header,
                align,
                rows,
            } => table(&header, &align, &rows, width, &mut block_rows),
        }
        for mut styled in block_rows {
            styled.source = Some(source.clone());
            if !is_code {
                annotate_links(&mut styled, options, true);
            }
            out.push(styled);
        }
    }
}

fn push_runs(styled: &mut Styled, runs: &[markdown::Run], base: Style) {
    for run in runs {
        let mut style = base;
        if run.bold {
            style = style.patch(theme::bold());
        }
        if run.italic {
            style = style.patch(theme::italic());
        }
        if run.strike {
            style = style.patch(theme::strike());
        }
        if run.code {
            style = style.patch(theme::inline_code());
        }
        match &run.link {
            Some(url) => styled.push_target(
                &run.text,
                style.patch(theme::link()),
                Target::Url(url.clone()),
            ),
            None => styled.push(&run.text, style),
        }
    }
}

fn code_block(lang: Option<&str>, lines: &[String], out: &mut Vec<Styled>) {
    let body: Rc<str> = Rc::from(lines.join("\n"));
    let mut header = Styled {
        style: Some(theme::code_block()),
        ..Styled::default()
    };
    header.push(lang.unwrap_or("code"), theme::code_header());
    header.push("  ", Style::default());
    header.push_target("copy", theme::code_header(), Target::Copy(body));
    out.push(header);
    let language = lang.and_then(highlight::language);
    for line in lines.iter().take(MAX_BODY_ROWS) {
        let mut styled = Styled {
            style: Some(theme::code_block()),
            ..Styled::default()
        };
        push_highlighted(&mut styled, language, &clip(&expand_tabs(line)));
        out.push(styled);
    }
    if lines.len() > MAX_BODY_ROWS {
        let mut styled = Styled {
            style: Some(theme::code_block()),
            ..Styled::default()
        };
        styled.push(
            &format!("… {} more lines", lines.len() - MAX_BODY_ROWS),
            theme::dim(),
        );
        out.push(styled);
    }
}

fn push_highlighted(styled: &mut Styled, language: Option<highlight::Language>, line: &str) {
    match language {
        Some(language) => {
            for (range, token) in highlight::tokens(language, line) {
                styled.push(&line[range], theme::token(token));
            }
        }
        None => styled.push(line, Style::default()),
    }
}

fn expand_tabs(line: &str) -> String {
    if !line.contains('\t') {
        return line.to_string();
    }
    let mut out = String::new();
    let mut column = 0;
    for ch in line.chars() {
        if ch == '\t' {
            let spaces = 4 - column % 4;
            out.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
        } else {
            out.push(ch);
            column += 1;
        }
    }
    out
}

fn clip(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_string(),
    }
}

fn table(
    header: &[Vec<markdown::Run>],
    align: &[markdown::Align],
    rows: &[Vec<Vec<markdown::Run>>],
    width: usize,
    out: &mut Vec<Styled>,
) {
    let cell_text =
        |runs: &[markdown::Run]| runs.iter().map(|r| r.text.as_str()).collect::<String>();
    let columns = header
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let mut widths = vec![0; columns];
    for row in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)) {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell_text(cell).width());
        }
    }
    let total: usize = widths.iter().sum::<usize>() + 3 * columns.saturating_sub(1);
    if total > width {
        // Too wide to align: pipe rows as text so nothing is lost.
        for row in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)) {
            let mut styled = Styled::default();
            for (i, cell) in row.iter().enumerate() {
                if i > 0 {
                    styled.push(" | ", theme::dim());
                }
                push_runs(&mut styled, cell, Style::default());
            }
            out.push(styled);
        }
        return;
    }
    let emit = |row: &[Vec<markdown::Run>], base: Style| -> Styled {
        let mut styled = Styled::default();
        for (i, column_width) in widths.iter().enumerate() {
            if i > 0 {
                styled.push(" │ ", theme::dim());
            }
            let cell = row.get(i).map(Vec::as_slice).unwrap_or(&[]);
            let text_width = cell_text(cell).width();
            let pad = column_width.saturating_sub(text_width);
            let (left, right) = match align.get(i) {
                Some(markdown::Align::Right) => (pad, 0),
                Some(markdown::Align::Center) => (pad / 2, pad - pad / 2),
                _ => (0, pad),
            };
            styled.push(&" ".repeat(left), Style::default());
            push_runs(&mut styled, cell, base);
            styled.push(&" ".repeat(right), Style::default());
        }
        styled
    };
    out.push(emit(header, theme::bold()));
    let mut rule = Styled::default();
    for (i, w) in widths.iter().enumerate() {
        if i > 0 {
            rule.push("─┼─", theme::dim());
        }
        rule.push(&"─".repeat(*w), theme::dim());
    }
    out.push(rule);
    for row in rows {
        out.push(emit(row, Style::default()));
    }
}

// --- tool results -----------------------------------------------------------

fn tool_result(message: &ChatMessage, exit_code: i32, options: &Options) -> Vec<Styled> {
    let (name, model_content) = match &message.tool {
        Some(ToolPayload::Result { name, content, .. }) => (name.as_str(), content.as_str()),
        _ => ("", ""),
    };
    let cut = message.text.strip_prefix(super::MODEL_CUT_PREFIX);
    let mut lines = cut.unwrap_or(&message.text).split('\n');
    let first = lines.next().unwrap_or("");
    // The first line of `output` is `tool target` or `tool target: reason`.
    let (target, reason) = {
        let rest = first.strip_prefix(name).unwrap_or(first).trim_start();
        match rest.split_once(": ").filter(|_| {
            exit_code != 0 && !matches!(message.detail, Some(ToolDetail::Command { .. }))
        }) {
            Some((target, reason)) => (target.to_string(), Some(reason.to_string())),
            None => (rest.to_string(), None),
        }
    };
    let mut out = Vec::new();
    let mut header = Styled::default();
    let outcome = theme::tool_header(exit_code);
    header.push(if exit_code == 0 { "✓ " } else { "× " }, outcome);
    header.push(name, outcome);
    header.push(" ", Style::default());
    if (options.exists)(&target) && !target.is_empty() && target != "." {
        header.push_target(
            &target,
            theme::file_ref(),
            Target::File {
                path: target.clone(),
                line: None,
                column: None,
            },
        );
    } else {
        header.push(&target, Style::default());
    }
    let mut summary: Vec<String> = Vec::new();
    let mut preview = Vec::new();
    match &message.detail {
        Some(ToolDetail::Write { before, after }) => {
            let hunks = diff::unified(before.as_deref(), after, 3);
            let (added, removed) = hunks.iter().fold((0, 0), |(a, r), hunk| {
                hunk.lines.iter().fold((a, r), |(a, r), line| match line {
                    diff::HunkLine::Added { .. } => (a + 1, r),
                    diff::HunkLine::Removed { .. } => (a, r + 1),
                    diff::HunkLine::Context { .. } => (a, r),
                })
            });
            if before.is_none() {
                summary.push("created".into());
            }
            summary.push(format!("+{added} -{removed}"));
            if !options.expanded_tools {
                for (prefix, text, style) in hunks.iter().flat_map(|h| &h.lines).filter_map(|line| match line {
                    diff::HunkLine::Added {text,..} => Some(("+",text,options.appearance.theme.diff_added())),
                    diff::HunkLine::Removed {text,..} => Some(("−",text,options.appearance.theme.diff_removed())),
                    _=>None,
                }).take(2) {
                    let mut row = Styled::default();
                    let snippet: String = text.chars().filter(|c| !c.is_control()).take(100).collect();
                    row.push(&format!("{prefix} {snippet}"),style);
                    preview.push(row);
                }
            }
        }
        Some(ToolDetail::Command {
            argv, exit_code, ..
        }) => {
            header.push(" ", Style::default());
            header.push(&tools::render_argv(argv), Style::default());
            summary.push(match exit_code {
                Some(code) => format!("exit {code}"),
                None => "killed".into(),
            });
        }
        Some(ToolDetail::Search {
            pattern,
            literal,
            glob,
            matches,
        }) => {
            summary.push(if *literal {
                format!("\"{pattern}\"")
            } else {
                format!("/{pattern}/")
            });
            if let Some(glob) = glob {
                summary.push(format!("in {glob}"));
            }
            summary.push(format!(
                "{matches} match{}",
                if *matches == 1 { "" } else { "es" }
            ));
        }
        Some(ToolDetail::Find { pattern, matches }) => {
            summary.push(pattern.clone());
            summary.push(format!(
                "{matches} match{}",
                if *matches == 1 { "" } else { "es" }
            ));
        }
        Some(ToolDetail::Read {
            offset,
            limit,
            lines,
            ..
        }) => {
            let start = offset.unwrap_or(1);
            summary.push(match (offset.is_some() || limit.is_some(), *lines) {
                (true, 1) => format!("line {start}"),
                (true, n) if n > 1 => format!("lines {start}–{}", start.saturating_add(n - 1)),
                (_, 1) => "1 line".to_string(),
                _ => format!("{lines} lines"),
            });
        }
        Some(ToolDetail::Omitted { reason }) => summary.push(match reason {
            ahi_durable::ToolOmissionReason::DetailTooLarge {} => format!(
                "Tool preview exceeded the {} KiB session-detail limit; the result and duration were retained.",
                ahi_durable::MAX_TOOL_DETAIL_BYTES / 1024
            ),
            ahi_durable::ToolOmissionReason::Legacy(message) => message.clone(),
        }),
        None => {}
    }
    if cut.is_some() {
        summary.push("model received truncated result (turn budget)".into());
    }
    if let Some(reason) = &reason {
        summary.push(reason.clone());
    } else if exit_code == tools_exit_denied() && name != tools::RUN_COMMAND {
        summary.push("denied".into());
    } else if exit_code != 0 && matches!(message.detail, None | Some(ToolDetail::Omitted { .. })) {
        summary.push(format!("exit {exit_code}"));
    }
    if let Some(elapsed) = message.elapsed {
        summary.push(theme::duration(elapsed));
    }
    for part in summary {
        header.push(" · ", theme::dim());
        let style = if part.starts_with("exit ") || part == "killed" {
            outcome
        } else {
            theme::dim()
        };
        header.push(&part, style);
    }
    out.push(header);
    if !options.expanded_tools {
        out.extend(preview);
        return out;
    }

    match &message.detail {
        Some(ToolDetail::Write { before, after }) => {
            diff_rows(
                before.as_deref(),
                after,
                &target,
                &options.appearance.theme,
                &mut out,
            );
        }
        Some(ToolDetail::Command {
            stdout,
            stderr,
            stdout_cut,
            stderr_cut,
            exit_code,
            ..
        }) => {
            stream_rows("stdout", stdout, *stdout_cut, None, &mut out);
            let style = (exit_code != &Some(0)).then(|| options.appearance.theme.diff_removed());
            stream_rows("stderr", stderr, *stderr_cut, style, &mut out);
            if stdout.is_empty() && stderr.is_empty() {
                let mut styled = Styled::default();
                styled.push("(no output)", theme::dim());
                out.push(styled);
            }
        }
        Some(ToolDetail::Search { .. }) => {
            for line in lines {
                out.push(search_row(line, options));
            }
        }
        Some(ToolDetail::Read { lines: 0, .. }) => {
            let mut row = Styled::default();
            row.push("(empty file)", theme::dim());
            out.push(row);
        }
        Some(ToolDetail::Read {
            offset,
            limit,
            lines: count,
            numbered,
        }) => {
            let language = target.rsplit('.').next().and_then(highlight::language);
            // Whole-file content is verbatim, including anything that *looks*
            // like a paging notice. Only inspect framing for a requested page
            // or a byte-capped read with more rows than actual file lines.
            let framed = offset.is_some()
                || limit.is_some()
                || (lines
                    .clone()
                    .next()
                    .is_some_and(|s| s.starts_with("[lines "))
                    && model_content.lines().count() > *count);
            if cut.is_some() && offset.is_none() && limit.is_none() {
                // Can't infer byte paging from a truncated payload. Display
                // the local preview without inventing source positions.
                out.extend(lines.map(Styled::plain));
            } else if *numbered {
                // The model saw `N | text`; the gutter shows the same N, so
                // the prefix the tool added is taken off, nothing else.
                // Records from before the flag hold verbatim bodies and take
                // the branch below.
                let first = offset.unwrap_or(1);
                let width = first
                    .saturating_add(count.saturating_sub(1))
                    .to_string()
                    .len();
                let stripped: Vec<String> = lines
                    .enumerate()
                    .map(|(index, line)| {
                        let prefix =
                            (index > 0).then(|| tools::read_file::prefix(first + index - 1, width));
                        match prefix {
                            Some(prefix) if line.starts_with(prefix.as_str()) => {
                                line[prefix.len()..].to_string()
                            }
                            // A blank source line, should a copy have lost the
                            // prefix's trailing space.
                            Some(prefix) if line == prefix.trim_end() => String::new(),
                            _ => line.to_string(),
                        }
                    })
                    .collect();
                read_rows(
                    stripped.iter().map(String::as_str),
                    first,
                    *count,
                    true,
                    language,
                    &mut out,
                );
            } else {
                read_rows(
                    lines,
                    offset.unwrap_or(1),
                    *count,
                    framed,
                    language,
                    &mut out,
                );
            }
        }
        _ => {
            for line in lines {
                let mut styled = Styled::plain(line);
                annotate_links(&mut styled, options, true);
                out.push(styled);
            }
        }
    }
    out
}

/// A `read_file` body: every file line behind its line number, wrapped text
/// lined up under the code, and the tool's own bracketed or ellipsis notes
/// (`[lines 3-9 of 40]`, `… 5 more lines`) dim and unnumbered.
fn read_rows<'a>(
    lines: impl Iterator<Item = &'a str>,
    first: usize,
    count: usize,
    framed: bool,
    language: Option<highlight::Language>,
    out: &mut Vec<Styled>,
) {
    let lines: Vec<&str> = lines.collect();
    let page_end = lines.first().filter(|_| framed).and_then(|line| {
        let range = line
            .strip_prefix("[lines ")?
            .strip_suffix(']')?
            .split_once(" of ")?
            .0;
        let (start, end) = range.split_once('-')?;
        (start.parse::<usize>().ok()? == first)
            .then(|| end.parse::<usize>().ok())
            .flatten()
    });
    let begin = usize::from(page_end.is_some());
    let body = page_end.map_or(count, |end| end.saturating_sub(first).saturating_add(1));
    let data = begin
        ..begin
            .saturating_add(body)
            .min(crate::chat::backend::PREVIEW_LINES);
    let digits = first
        .saturating_add(data.len().saturating_sub(1))
        .to_string()
        .len();
    let mut number = first;
    for (index, line) in lines.iter().enumerate() {
        let mut styled = Styled::default();
        if !data.contains(&index) {
            styled.push(&clip(line), theme::dim());
        } else {
            styled.push(&format!("{number:>digits$} "), theme::gutter());
            styled.hang = digits + 1;
            push_highlighted(&mut styled, language, &clip(&expand_tabs(line)));
            number = number.saturating_add(1);
        }
        out.push(styled);
    }
}

fn tools_exit_denied() -> i32 {
    126
}

/// `path:line:text` from `search_files`, with the prefix clickable.
fn search_row(line: &str, options: &Options) -> Styled {
    let mut styled = Styled::default();
    let location = || {
        let (path, suffix) = if line.starts_with('"') {
            let mut json = serde_json::Deserializer::from_str(line).into_iter::<String>();
            let path = json.next()?.ok()?;
            (path, line.get(json.byte_offset()..)?.strip_prefix(':')?)
        } else {
            let (path, suffix) = line.split_once(':')?;
            // Old transcripts may have unquoted colons in paths. Never link
            // to a shorter, unrelated path if another line number fits.
            if let Some((before_last_colon, _)) = suffix.rsplit_once(':') {
                if before_last_colon
                    .split(':')
                    .skip(1)
                    .any(|field| field.parse::<usize>().is_ok())
                {
                    return None;
                }
            }
            (path.to_string(), suffix)
        };
        // `line:text` is a match; `line-text` a context line around one.
        let digits = suffix
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(suffix.len());
        let (number, rest) = suffix.split_at(digits);
        let separator = rest.chars().next().filter(|c| matches!(c, ':' | '-'))?;
        let text = &rest[1..];
        let number = number.parse().ok()?;
        (number > 0 && (options.exists)(&path)).then_some((path, number, separator, text))
    };
    if let Some((path, number, separator, text)) = location() {
        styled.push_target(
            &line[..line.len() - text.len() - 1],
            theme::file_ref(),
            Target::File {
                path,
                line: Some(number),
                column: None,
            },
        );
        styled.push(&separator.to_string(), theme::dim());
        styled.push(
            &clip(text),
            if separator == ':' {
                Style::default()
            } else {
                theme::dim()
            },
        );
    } else {
        styled.push(
            &clip(line),
            if line.starts_with('[') || line == "--" {
                theme::dim()
            } else {
                Style::default()
            },
        );
    }
    styled
}

fn stream_rows(label: &str, text: &str, cut: bool, style: Option<Style>, out: &mut Vec<Styled>) {
    if text.is_empty() {
        return;
    }
    let mut head = Styled {
        style,
        ..Styled::default()
    };
    head.push(label, theme::stream_label());
    out.push(head);
    let lines: Vec<&str> = text.lines().collect();
    for line in lines.iter().take(MAX_STREAM_ROWS) {
        let mut styled = Styled {
            style,
            ..Styled::default()
        };
        styled.push("  ", Style::default());
        styled.push(&clip(&expand_tabs(line)), Style::default());
        out.push(styled);
    }
    if lines.len() > MAX_STREAM_ROWS || cut {
        let mut styled = Styled {
            style,
            ..Styled::default()
        };
        let more = lines.len().saturating_sub(MAX_STREAM_ROWS);
        styled.push(
            &match (more, cut) {
                (0, true) => "  … output truncated".to_string(),
                (_, true) => format!("  … {more} more captured lines; output truncated"),
                (_, false) => format!("  … {more} more lines"),
            },
            theme::dim(),
        );
        out.push(styled);
    }
}

fn diff_rows(
    before: Option<&str>,
    after: &str,
    path: &str,
    colors: &crate::chat::appearance::Theme,
    out: &mut Vec<Styled>,
) {
    let hunks = diff::unified(before, after, 3);
    let language = path.rsplit('.').next().and_then(highlight::language);
    let digits = hunks
        .iter()
        .map(|h| (h.old_start + h.old_count).max(h.new_start + h.new_count))
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let gutter = |old: Option<usize>, new: Option<usize>| {
        let cell = |n: Option<usize>| match n {
            Some(n) => format!("{n:>digits$}"),
            None => " ".repeat(digits),
        };
        format!("{} {} ", cell(old), cell(new))
    };
    for hunk in &hunks {
        let mut head = Styled::default();
        head.push(
            &format!(
                "@@ -{},{} +{},{} @@",
                hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
            ),
            theme::diff_hunk(),
        );
        out.push(head);
        for line in &hunk.lines {
            let (row_style, marker, old, new, text, emphasis, strong) = match line {
                diff::HunkLine::Context { old, new, text } => (
                    None,
                    ' ',
                    Some(*old),
                    Some(*new),
                    text,
                    &Vec::new(),
                    Style::default(),
                ),
                diff::HunkLine::Removed {
                    old,
                    text,
                    emphasis,
                } => (
                    Some(colors.diff_removed()),
                    '-',
                    Some(*old),
                    None,
                    text,
                    emphasis,
                    colors.diff_removed_emphasis(),
                ),
                diff::HunkLine::Added {
                    new,
                    text,
                    emphasis,
                } => (
                    Some(colors.diff_added()),
                    '+',
                    None,
                    Some(*new),
                    text,
                    emphasis,
                    colors.diff_added_emphasis(),
                ),
            };
            let mut styled = Styled {
                style: row_style,
                ..Styled::default()
            };
            styled.push(&gutter(old, new), theme::gutter());
            styled.push(&marker.to_string(), Style::default());
            styled.hang = UnicodeWidthStr::width(styled.text.as_str());
            let content_start = styled.text.len();
            let source = text.trim_end_matches('\r');
            let text = expand_tabs(source);
            if row_style.is_some() {
                // Changed lines use the diff foreground; context retains syntax colors.
                styled.push(&text, Style::default());
            } else {
                push_highlighted(&mut styled, language, &text);
            }
            // Emphasis overrides the token color's background only; merge
            // by splitting spans is overkill: emphasised ranges are pushed
            // as extra spans that patch over, so they must come after.
            // The ranges index the line as written. Tab expansion rewrites
            // it, so they apply only to the same bytes.
            for range in emphasis.iter().filter(|_| text == source) {
                if range.end <= text.len() {
                    styled.spans.push(RowSpan {
                        start: content_start + range.start,
                        end: content_start + range.end,
                        style: strong,
                    });
                }
            }
            out.push(styled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::transcript::render::RowTarget;
    use crate::tools::ToolCall;
    use std::time::Duration;

    fn exists(path: &str) -> bool {
        matches!(path, "src/main.rs" | "Cargo.toml" | "docs/a.md")
    }

    fn options() -> Options<'static> {
        Options {
            markdown: true,
            expanded_tools: true,
            appearance: &crate::chat::appearance::Appearance::DEFAULT,
            exists: &exists,
        }
    }

    fn texts(paragraphs: &[Styled]) -> Vec<&str> {
        paragraphs.iter().map(|p| p.text.as_str()).collect()
    }

    fn targets(paragraph: &Styled) -> Vec<&Target> {
        paragraph.targets.iter().map(|t| &t.target).collect()
    }

    fn assistant(text: &str) -> ChatMessage {
        ChatMessage::new(TranscriptRole::Assistant, text)
    }

    #[test]
    fn markdown_renders_headings_lists_quotes_code_and_rules() {
        let text =
            "# Title\n\nSome **bold** and `code` text.\n\n- one\n  - two\n\n> quoted\n\n---\n";
        let out = paragraphs(&assistant(text), &options(), 40);
        assert_eq!(
            texts(&out),
            vec![
                "Title",
                "",
                "Some bold and code text.",
                "",
                "• one",
                "  • two",
                "",
                "▎ quoted",
                "",
                &"─".repeat(40),
            ]
        );
        // The heading is accent and bold; markers are gone from the text but
        // the raw markdown rides along for a raw copy.
        assert_eq!(out[0].spans[0].style, theme::heading());
        assert_eq!(out[0].source.as_deref(), Some("# Title\n"));
        let bold = out[2]
            .spans
            .iter()
            .find(|s| &out[2].text[s.start..s.end] == "bold")
            .unwrap();
        assert_eq!(bold.style, theme::bold());
        let code = out[2]
            .spans
            .iter()
            .find(|s| &out[2].text[s.start..s.end] == "code")
            .unwrap();
        assert_eq!(code.style, theme::inline_code());
        assert_eq!(out[4].source.as_deref(), Some("- one\n"));
    }

    #[test]
    fn plain_mode_shows_markdown_as_written() {
        let out = paragraphs(
            &assistant("# Title\n**bold**"),
            &Options {
                markdown: false,
                expanded_tools: true,
                appearance: &crate::chat::appearance::Appearance::DEFAULT,
                exists: &exists,
            },
            40,
        );
        assert_eq!(texts(&out), vec!["# Title", "**bold**"]);
        assert!(out.iter().all(|p| p.spans.is_empty() && p.source.is_none()));
    }

    #[test]
    fn fenced_code_has_a_header_with_a_copy_target_and_highlighted_rows() {
        let text = "```rust\nfn main() {\n\tlet x = 1; // hi\n}\n```\n";
        let out = paragraphs(&assistant(text), &options(), 40);
        assert_eq!(out[0].text, "rust  copy");
        assert_eq!(
            targets(&out[0]),
            vec![&Target::Copy(Rc::from(
                "fn main() {\n\tlet x = 1; // hi\n}"
            ))]
        );
        assert_eq!(out[1].text, "fn main() {");
        assert_eq!(out[2].text, "    let x = 1; // hi");
        assert!(out[1..4]
            .iter()
            .all(|p| p.style == Some(theme::code_block())));
        let keyword = out[1]
            .spans
            .iter()
            .find(|s| &out[1].text[s.start..s.end] == "fn")
            .unwrap();
        assert_eq!(keyword.style, theme::token(highlight::Token::Keyword));
        let comment = out[2]
            .spans
            .iter()
            .find(|s| &out[2].text[s.start..s.end] == "// hi")
            .unwrap();
        assert_eq!(comment.style, theme::token(highlight::Token::Comment));
        // Code is never scanned for file references or links.
        let out = paragraphs(&assistant("```\nsee src/main.rs\n```"), &options(), 40);
        assert!(out[1].targets.is_empty());
    }

    #[test]
    fn unterminated_fence_mid_stream_is_already_a_code_block() {
        let out = paragraphs(&assistant("```sh\necho hi"), &options(), 40);
        assert_eq!(texts(&out), vec!["sh  copy", "echo hi"]);
        assert_eq!(out[1].style, Some(theme::code_block()));
    }

    #[test]
    fn links_and_file_references_become_targets_in_prose_and_plain_rows() {
        let out = paragraphs(
            &assistant("See [docs](https://example.com/d) and https://a.b/c. Then src/main.rs:12 and nope.rs"),
            &options(),
            80,
        );
        assert_eq!(
            out[0].text,
            "See docs and https://a.b/c. Then src/main.rs:12 and nope.rs"
        );
        assert_eq!(
            targets(&out[0]),
            vec![
                &Target::Url("https://example.com/d".into()),
                &Target::Url("https://a.b/c".into()),
                &Target::File {
                    path: "src/main.rs".into(),
                    line: Some(12),
                    column: None,
                },
            ]
        );
        let operator = ChatMessage::new(TranscriptRole::Operator, "open Cargo.toml please");
        let out = paragraphs(&operator, &options(), 80);
        assert_eq!(
            targets(&out[0]),
            vec![&Target::File {
                path: "Cargo.toml".into(),
                line: None,
                column: None,
            }]
        );
    }

    #[test]
    fn tables_align_when_they_fit_and_fall_back_to_pipes() {
        let text = "| a | bb |\n|---|---:|\n| 1 | 22 |\n";
        let out = paragraphs(&assistant(text), &options(), 40);
        assert_eq!(texts(&out), vec!["a │ bb", "──┼───", "1 │ 22"]);
        let out = paragraphs(&assistant(text), &options(), 4);
        assert_eq!(texts(&out), vec!["a | bb", "1 | 22"]);
    }

    fn tool(name: &str, output: &str, exit_code: i32, detail: Option<ToolDetail>) -> ChatMessage {
        let mut message = ChatMessage::new(TranscriptRole::Tool { exit_code }, output);
        message.tool = Some(ToolPayload::Result {
            call_id: "c".into(),
            name: name.into(),
            content: String::new(),
        });
        message.detail = detail;
        message.elapsed = Some(Duration::from_millis(3800));
        message
    }

    #[test]
    fn a_verbatim_file_can_contain_both_kinds_of_notices() {
        let text = "[lines 1-1 of 7]\nordinary\n… 2 more lines";
        let mut read = tool(
            "read_file",
            &format!("read_file a.txt\n{text}"),
            0,
            Some(ToolDetail::Read {
                offset: None,
                limit: None,
                lines: 3,
                numbered: false,
            }),
        );
        if let Some(ToolPayload::Result { content, .. }) = &mut read.tool {
            *content = text.into();
        }
        assert_eq!(
            &texts(&paragraphs(&read, &options(), 80))[1..],
            ["1 [lines 1-1 of 7]", "2 ordinary", "3 … 2 more lines"]
        );
    }

    #[test]
    fn numbered_pages_lose_the_tools_prefix_and_keep_the_gutter() {
        let text = "[lines 9-11 of 12]\n 9 | fn main() {}\n10 |\n11 | // 12 | looks numbered\n[1 more line; continue with offset=12]";
        let view = tool(
            "read_file",
            &format!("read_file src/main.rs\n{text}"),
            0,
            Some(ToolDetail::Read {
                offset: Some(9),
                limit: Some(3),
                lines: 3,
                numbered: true,
            }),
        );
        assert_eq!(
            texts(&paragraphs(&view, &options(), 80)),
            [
                "✓ read_file src/main.rs · lines 9–11 · 3.8s",
                "[lines 9-11 of 12]",
                " 9 fn main() {}",
                "10 ",
                "11 // 12 | looks numbered",
                "[1 more line; continue with offset=12]"
            ]
        );
    }

    #[test]
    fn search_context_rows_link_like_matches_and_read_dim() {
        let opts = Options {
            exists: &|path| path == "notes.txt",
            ..options()
        };
        let context = search_row("notes.txt:8-fn ctx(): yes", &opts);
        assert_eq!(
            targets(&context),
            [&Target::File {
                path: "notes.txt".into(),
                line: Some(8),
                column: None
            }]
        );
        assert_eq!(context.text, "notes.txt:8-fn ctx(): yes");
        assert!(targets(&search_row("--", &opts)).is_empty());
    }

    #[test]
    fn search_links_to_the_quoted_path_not_its_existing_prefix() {
        let opts = Options {
            exists: &|path| matches!(path, "notes" | "notes:2:old.txt"),
            ..options()
        };
        let row = search_row(r#""notes:2:old.txt":7:needle"#, &opts);
        assert_eq!(
            targets(&row),
            [&Target::File {
                path: "notes:2:old.txt".into(),
                line: Some(7),
                column: None
            }]
        );
        let legacy = search_row("notes:2:old.txt:7:needle", &opts);
        assert_eq!(legacy.text, "notes:2:old.txt:7:needle");
        assert!(targets(&legacy).is_empty());
    }

    #[test]
    fn local_command_capture_is_labelled_even_when_collapsed_after_a_model_budget_cut() {
        let msg = tool(
            "run_command",
            &format!(
                "{}run_command .\nlocal tail",
                super::super::MODEL_CUT_PREFIX
            ),
            0,
            Some(ToolDetail::Command {
                argv: vec!["fixture".into()],
                exit_code: Some(0),
                stdout: "local tail".into(),
                stderr: String::new(),
                stdout_cut: false,
                stderr_cut: false,
            }),
        );
        for expanded in [false, true] {
            let rows = paragraphs(
                &msg,
                &Options {
                    expanded_tools: expanded,
                    ..options()
                },
                120,
            );
            assert!(rows[0]
                .text
                .contains("model received truncated result (turn budget)"));
            assert_eq!(rows.iter().any(|r| r.text.contains("local tail")), expanded);
        }
    }

    #[test]
    fn expanded_read_preserves_colons_in_paths_and_numbers_literal_ellipsis_lines() {
        let read = tool(
            "read_file",
            "read_file notes: daily.txt\n…work in progress",
            0,
            Some(ToolDetail::Read {
                offset: None,
                limit: None,
                lines: 1,
                numbered: false,
            }),
        );
        assert_eq!(
            texts(&paragraphs(&read, &options(), 80)),
            [
                "✓ read_file notes: daily.txt · 1 line · 3.8s",
                "1 …work in progress"
            ]
        );
    }

    #[test]
    fn tool_headers_follow_one_grammar() {
        let read = tool(
            "read_file",
            "read_file src/main.rs\nfn main() {}",
            0,
            Some(ToolDetail::Read {
                offset: Some(10),
                limit: Some(2),
                lines: 1,
                numbered: false,
            }),
        );
        let out = paragraphs(&read, &options(), 80);
        assert_eq!(
            texts(&out),
            vec![
                "✓ read_file src/main.rs · line 10 · 3.8s",
                "10 fn main() {}"
            ]
        );
        assert!(matches!(
            targets(&out[0])[..],
            [Target::File { ref path, line: None, .. }] if path == "src/main.rs"
        ));
        let keyword = out[1]
            .spans
            .iter()
            .find(|s| &out[1].text[s.start..s.end] == "fn");
        assert!(
            keyword.is_some(),
            "read bodies are highlighted by extension"
        );

        let denied = tool("read_file", "read_file secret: denied by rule x", 126, None);
        assert_eq!(
            texts(&paragraphs(&denied, &options(), 80)),
            vec!["× read_file secret · denied by rule x · 3.8s"]
        );

        let run = tool(
            "run_command",
            "run_command .\nexit 1",
            0,
            Some(ToolDetail::Command {
                argv: vec!["cargo".into(), "test".into(), "a b".into()],
                exit_code: Some(1),
                stdout: "out line".into(),
                stderr: "bad\nworse".into(),
                stdout_cut: false,
                stderr_cut: true,
            }),
        );
        let out = paragraphs(&run, &options(), 80);
        assert_eq!(
            texts(&out),
            vec![
                "× run_command . cargo test 'a b' · exit 1 · 3.8s",
                "stdout",
                "  out line",
                "stderr",
                "  bad",
                "  worse",
                "  … output truncated",
            ]
        );
        assert_eq!(
            out[3].style,
            Some(options().appearance.theme.diff_removed())
        );

        let search = tool(
            "search_files",
            "search_files src\nsrc/main.rs:3:fn main() {}\nother/x.rs:1:zzz\n[2 more matches not shown]",
            0,
            Some(ToolDetail::Search {
                pattern: "main".into(),
                literal: true,
                glob: Some("*.rs".into()),
                matches: 2,
            }),
        );
        let out = paragraphs(&search, &options(), 80);
        assert_eq!(
            out[0].text,
            "✓ search_files src · \"main\" · in *.rs · 2 matches · 3.8s"
        );
        assert_eq!(
            targets(&out[1]),
            vec![&Target::File {
                path: "src/main.rs".into(),
                line: Some(3),
                column: None,
            }]
        );
        assert!(
            targets(&out[2]).is_empty(),
            "unknown files are not clickable"
        );
        assert_eq!(out[3].spans[0].style, theme::dim());
    }

    #[test]
    fn an_omitted_preview_explains_the_limit_and_keeps_the_failure_and_duration() {
        let message = tool(
            "run_command",
            "run_command .",
            1,
            Some(ToolDetail::Omitted {
                reason: ahi_durable::ToolOmissionReason::Legacy("preview not retained".into()),
            }),
        );
        let out = paragraphs(&message, &options(), 80);
        assert_eq!(
            out.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            ["× run_command . · preview not retained · exit 1 · 3.8s"]
        );
    }

    #[test]
    fn edit_diffs_keep_all_changed_lines_and_long_text_with_configured_colors() {
        use crate::chat::appearance::{Appearance, Padding};
        use ratatui_core::style::Color;
        let appearance = Appearance {
            padding: Padding::default(),
            theme: toml::from_str("[diff]\nadded = '#010203'\nremoved = '#040506'\n").unwrap(),
        };
        let options = Options {
            appearance: &appearance,
            ..options()
        };
        let before = (0..240).map(|n| format!("old {n}\n")).collect::<String>();
        let mut after = (0..239).map(|n| format!("new {n}\n")).collect::<String>();
        after.push_str(&format!("{}TAIL\n", "x".repeat(500)));
        let message = tool(
            "edit_file",
            "edit_file src/main.rs",
            0,
            Some(ToolDetail::Write {
                before: Some(before),
                after,
            }),
        );
        let out = paragraphs(&message, &options, 80);
        assert_eq!(
            out.iter()
                .filter(|row| row.style.is_some_and(|s| s.fg == Some(Color::Rgb(1, 2, 3))))
                .count(),
            240
        );
        assert_eq!(
            out.iter()
                .filter(|row| row.style.is_some_and(|s| s.fg == Some(Color::Rgb(4, 5, 6))))
                .count(),
            240
        );
        let last = &out.last().unwrap().text;
        assert!(last.starts_with("    240 +"), "{last}");
        assert!(last.ends_with("xxxxxTAIL"));
        assert!(last.len() > 500);
        assert!(!out.iter().any(|row| row.text.contains("more lines")));
    }

    #[test]
    fn edits_render_a_unified_diff_with_gutter_markers_and_emphasis() {
        let edit = tool(
            "edit_file",
            "edit_file src/main.rs\nedited main.rs",
            0,
            Some(ToolDetail::Write {
                before: Some("fn a() {\n    let x = 1;\n    x\n}\n".into()),
                after: "fn a() {\n    let y = 1;\n    y\n}\n".into(),
            }),
        );
        let out = paragraphs(&edit, &options(), 80);
        assert_eq!(
            texts(&out),
            vec![
                "✓ edit_file src/main.rs · +2 -2 · 3.8s",
                "@@ -1,4 +1,4 @@",
                "1 1  fn a() {",
                "2   -    let x = 1;",
                "3   -    x",
                "  2 +    let y = 1;",
                "  3 +    y",
                "4 4  }",
            ]
        );
        assert_eq!(
            out[3].style,
            Some(options().appearance.theme.diff_removed())
        );
        assert_eq!(out[5].style, Some(options().appearance.theme.diff_added()));
        assert_eq!(out[2].style, None);
        let strong = out[3]
            .spans
            .iter()
            .find(|s| s.style == options().appearance.theme.diff_removed_emphasis())
            .expect("the changed word is emphasised");
        assert_eq!(&out[3].text[strong.start..strong.end], "x");

        let created = tool(
            "write_file",
            "write_file docs/a.md\ncreated a.md",
            0,
            Some(ToolDetail::Write {
                before: None,
                after: "# A\n".into(),
            }),
        );
        assert_eq!(
            texts(&paragraphs(&created, &options(), 80)),
            vec![
                "✓ write_file docs/a.md · created · +1 -0 · 3.8s",
                "@@ -0,0 +1,1 @@",
                "  1 +# A",
            ]
        );
    }

    #[test]
    fn tool_only_assistant_turns_render_nothing_and_footers_right_align() {
        let mut calls = assistant("");
        calls.tool = Some(ToolPayload::Calls {
            calls: vec![ToolCall {
                id: "a".into(),
                name: "read_file".into(),
                arguments: serde_json::Map::new(),
            }],
            native: None,
        });
        assert!(paragraphs(&calls, &options(), 80).is_empty());

        let mut footer = ChatMessage::new(TranscriptRole::Notice, "done in 12s · 14:02");
        footer.elapsed = Some(Duration::from_secs(12));
        let out = paragraphs(&footer, &options(), 30);
        assert_eq!(
            out[0].text,
            format!("{}done in 12s · 14:02", " ".repeat(11))
        );
        assert_eq!(out[0].spans.last().unwrap().style, theme::dim());
    }

    #[test]
    fn startup_setup_is_centered_at_the_render_width() {
        let text = crate::chat::header::text(120, "m", "g", "medium", "ahi", false);
        let message = ChatMessage::new(TranscriptRole::Notice, text);
        for width in [40, 80, 120] {
            let out = paragraphs(&message, &options(), width);
            let wizard = &out[6].text;
            let expected = "Wizard: ahi tools init --interactive --write";
            assert_eq!(wizard.trim_start(), expected);
            assert_eq!(wizard.len() - expected.len(), width.saturating_sub(43) / 2);
        }
    }

    #[test]
    fn startup_header_paints_the_wordmark() {
        let text = crate::chat::header::text(100, "m", "g", "medium", "ahi", true);
        let out = paragraphs(
            &ChatMessage::new(TranscriptRole::Notice, text),
            &options(),
            100,
        );
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].spans[0].style, theme::heading());
        assert_eq!(
            &out[0].text[out[0].spans[0].start..out[0].spans[0].end],
            crate::chat::header::WORDMARK[0]
        );
        let _: Vec<&RowTarget> = out[3].targets.iter().collect();
    }
}
