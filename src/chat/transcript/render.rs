//! Terminal styling, cell-width wrapping, and scroll windows for transcript blocks.
//!
//! Rows are the source of truth for scrolling and selection. `TranscriptLayout`
//! keeps them between frames and re-lays only the messages that changed; a
//! frame then pads and styles the visible window alone.

use super::format::{self, Options};
use super::ChatMessage;
use ratatui_core::style::{Color, Style};
use ratatui_core::text::{Line, Span};
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One differently styled byte range of a row's text. Non-overlapping, ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) style: Style,
}

/// What a click or `Enter` on a byte range of a row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Url(String),
    File {
        path: String,
        line: Option<u32>,
        column: Option<u32>,
    },
    /// Copy this text (a fenced code block's body) to the clipboard.
    Copy(Rc<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowTarget {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) target: Target,
}

pub(crate) struct TranscriptRow {
    /// Rendered content with left insets, but without right-edge fill.
    /// Selection and copy omit the inset and any hanging-wrap spaces.
    pub(crate) text: String,
    /// False for a soft wrap, true for an original newline/message boundary.
    pub(crate) break_after: bool,
    /// Row background and default foreground, from the message role.
    style: Style,
    /// Styling inside the row. Empty for plain text.
    pub(crate) spans: Vec<RowSpan>,
    /// Things under the pointer. Empty for plain text.
    pub(crate) targets: Vec<RowTarget>,
    /// The source text (raw markdown) of the block this row renders, shared by
    /// every row of that block. `None` when the rendered text is the source.
    pub(crate) source: Option<Rc<str>>,
    /// Bytes of leading padding that a soft wrap added so this row lines up
    /// under its paragraph's content. Selection and copy skip them.
    pub(crate) hang: usize,
    /// Leading cells inside a colored message, excluded from copied text.
    pub(crate) inset: usize,
    /// A blank row of message padding, not a transcript newline.
    pub(crate) decoration: bool,
}

impl TranscriptRow {
    fn plain(text: String, break_after: bool, style: Style) -> Self {
        Self {
            text,
            break_after,
            style,
            spans: Vec::new(),
            targets: Vec::new(),
            source: None,
            hang: 0,
            inset: 0,
            decoration: false,
        }
    }

    /// The target whose byte range covers cell `column` of this row.
    pub(crate) fn target_at(&self, column: usize) -> Option<&Target> {
        let mut cells = 0;
        for (offset, grapheme) in self.text.grapheme_indices(true) {
            let next = cells + grapheme.width();
            if column < next {
                return self
                    .targets
                    .iter()
                    .find(|target| target.start <= offset && offset < target.end)
                    .map(|target| &target.target);
            }
            cells = next;
        }
        None
    }
}

/// One paragraph of formatted text before wrapping: rendered text with its
/// spans and targets as byte ranges, and the source it was rendered from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Styled {
    pub(crate) text: String,
    pub(crate) spans: Vec<RowSpan>,
    pub(crate) targets: Vec<RowTarget>,
    pub(crate) source: Option<Rc<str>>,
    /// Patched over the role style for every row of this paragraph, so a
    /// background (code block, diff line) covers the padding too.
    pub(crate) style: Option<Style>,
    /// Cells of padding that every soft-wrapped continuation row starts
    /// with, so wrapped text lines up under the content, not under a gutter
    /// or marker. A row too narrow for the padding and a grapheme goes without.
    pub(crate) hang: usize,
}

impl Styled {
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// Append `text` drawn with `style` (patched over the row style).
    pub(crate) fn push(&mut self, text: &str, style: Style) {
        let start = self.text.len();
        self.text.push_str(text);
        if style != Style::default() && !text.is_empty() {
            self.spans.push(RowSpan {
                start,
                end: self.text.len(),
                style,
            });
        }
    }

    /// Append `text` drawn with `style` that reacts to a click.
    pub(crate) fn push_target(&mut self, text: &str, style: Style, target: Target) {
        let start = self.text.len();
        self.push(text, style);
        if !text.is_empty() {
            self.targets.push(RowTarget {
                start,
                end: self.text.len(),
                target,
            });
        }
    }
}

/// Wrapped rows for a message list, kept up to date incrementally.
pub(crate) struct TranscriptLayout {
    hidden: Option<usize>, // active assistant message in compact view
    width: usize,
    rows: Vec<TranscriptRow>,
    /// Row index where each laid-out message begins, separator included.
    starts: Vec<usize>,
    /// Bytes of the last message that the rows cover, for append-only resumes.
    last_len: usize,
}

/// What changed since the last `sync`, as the screen tracked it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dirty {
    /// Messages from this index on may have changed in any way.
    From(usize),
    /// Only the last message changed, and only by appending text.
    AppendedLast,
}

impl TranscriptLayout {
    pub(crate) fn new() -> Self {
        Self {
            hidden: None,
            width: 0,
            rows: Vec::new(),
            starts: Vec::new(),
            last_len: 0,
        }
    }

    pub(in crate::chat) fn set_hidden(&mut self, index: Option<usize>, dirty: &mut Dirty) {
        if self.hidden != index {
            if let Some(from) = self.hidden.into_iter().chain(index).min() {
                let previous = match *dirty {
                    Dirty::From(i) => i,
                    Dirty::AppendedLast => self.starts.len().saturating_sub(1),
                };
                *dirty = Dirty::From(from.min(previous));
            }
            self.hidden = index;
        }
    }

    /// Bring rows up to date. A width change re-lays everything; otherwise
    /// only messages from the dirty index on are re-laid, and messages appended
    /// without a dirty mark are picked up too. An append to the last message
    /// resumes from that message's last row instead of its first byte, so a
    /// streamed reply costs the new text, not the whole message, per frame.
    /// Leaves `*dirty` clean.
    pub(crate) fn sync(
        &mut self,
        messages: &[ChatMessage],
        width: usize,
        dirty: &mut Dirty,
        options: &Options,
    ) {
        let width = width.max(1);
        let from = match *dirty {
            _ if width != self.width => 0,
            Dirty::AppendedLast if self.resume_last(messages, width, options) => messages.len(),
            Dirty::AppendedLast => messages.len().saturating_sub(1),
            Dirty::From(index) => index.min(self.starts.len()).min(messages.len()),
        };
        self.width = width;
        let keep_rows = self.starts.get(from).copied().unwrap_or(self.rows.len());
        self.rows.truncate(keep_rows);
        self.starts.truncate(from);
        for (index, message) in messages.iter().enumerate().skip(from) {
            self.starts.push(self.rows.len());
            if self.hidden != Some(index) {
                layout_message(&mut self.rows, message, width, options);
            }
        }
        if let Some(last) = messages.last() {
            self.last_len = last.text.len();
        }
        *dirty = Dirty::From(messages.len());
    }

    /// Re-wrap only the last row of the last message plus its new text.
    /// False when the rows do not cover a prefix of that message, in which
    /// case the caller re-lays it in full.
    fn resume_last(&mut self, messages: &[ChatMessage], width: usize, options: &Options) -> bool {
        let Some(message) = messages.last() else {
            return false;
        };
        if self.starts.len() != messages.len() || message.text.len() < self.last_len {
            return false;
        }
        // Colored messages include decorative rows, not an extendable text tail.
        if options.appearance.theme.background(message.display_role()) != Color::Reset {
            return false;
        }
        let first_row = self.starts[messages.len() - 1];
        // Messages with no rows (tool-only turns) and the separator do not
        // carry text to resume from.
        if self.rows.len() <= first_row + 1 && (first_row > 0 || self.rows.len() <= first_row) {
            return false;
        }
        if !message.text.is_char_boundary(self.last_len) {
            return false;
        }
        // Only a plain tail can be extended in place: a formatted row's spans
        // and targets would need the whole block re-rendered.
        if self
            .rows
            .last()
            .is_none_or(|tail| !tail.spans.is_empty() || tail.source.is_some())
        {
            return false;
        }
        let Some(tail) = self.rows.pop() else {
            return false;
        };
        let mut text = tail.text;
        text.push_str(&message.text[self.last_len..]);
        layout_paragraphs(&mut self.rows, &text, tail.style, width);
        true
    }

    pub(crate) fn rows(&self) -> &[TranscriptRow] {
        &self.rows
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }
}

/// Append one message's rows: a blank separator when rows precede it, then
/// each paragraph wrapped by grapheme cell width. Tool-only assistant turns
/// have nothing to show; their results do.
fn layout_message(
    rows: &mut Vec<TranscriptRow>,
    message: &ChatMessage,
    width: usize,
    options: &Options,
) {
    let background = options.appearance.theme.background(message.display_role());
    let colored = background != Color::Reset;
    let inset = if colored {
        usize::from(options.appearance.padding.horizontal).min(width.saturating_sub(1) / 2)
    } else {
        0
    };
    let content_width = width.saturating_sub(2 * inset).max(1);
    let paragraphs = format::paragraphs(message, options, content_width);
    if paragraphs.is_empty() {
        return;
    }
    if !rows.is_empty() {
        rows.push(TranscriptRow::plain(String::new(), true, Style::default()));
    }
    let style = Style::default().bg(background);
    let pad = |rows: &mut Vec<TranscriptRow>| {
        if colored {
            for _ in 0..options.appearance.padding.vertical {
                let mut row = TranscriptRow::plain(String::new(), true, style);
                row.decoration = true;
                rows.push(row);
            }
        }
    };
    pad(rows);
    let start = rows.len();
    for paragraph in &paragraphs {
        layout_styled(rows, paragraph, style, content_width);
    }
    for row in &mut rows[start..] {
        // At very narrow widths a wide grapheme takes precedence over margins.
        if inset > 0 && row.text.width() + 2 * inset <= width {
            row.text.insert_str(0, &" ".repeat(inset));
            row.inset = inset;
            for span in &mut row.spans {
                span.start += inset;
                span.end += inset;
            }
            for target in &mut row.targets {
                target.start += inset;
                target.end += inset;
            }
        }
    }
    pad(rows);
}

/// Wrap `text` by grapheme cell width, one row per soft wrap or newline.
fn layout_paragraphs(rows: &mut Vec<TranscriptRow>, text: &str, style: Style, width: usize) {
    for paragraph in text.split('\n') {
        layout_styled(rows, &Styled::plain(paragraph), style, width);
    }
}

/// Wrap one formatted paragraph, splitting its spans and targets at soft
/// wraps. Newlines inside `paragraph.text` end a row like a hard break.
pub(crate) fn layout_styled(
    rows: &mut Vec<TranscriptRow>,
    paragraph: &Styled,
    style: Style,
    width: usize,
) {
    let width = width.max(1);
    let style = paragraph.style.map_or(style, |over| style.patch(over));
    // Continuation rows start with `hang` spaces; a row too narrow to hold
    // them and a grapheme goes without.
    let hang = paragraph.hang;
    let mut row_start = 0;
    let mut text = String::new();
    // Bytes of `text` that are wrap padding rather than paragraph text.
    let mut lead = 0;
    let mut cells = 0;
    let flush = |rows: &mut Vec<TranscriptRow>,
                 text: &mut String,
                 row_start: &mut usize,
                 lead: usize,
                 end: usize,
                 break_after: bool| {
        let shift = |start: usize, stop: usize| {
            let start = start.max(*row_start);
            let stop = stop.min(end);
            // `then`, not `then_some`: the subtraction must not run when
            // the range lies before this row.
            (start < stop).then(|| (start - *row_start + lead, stop - *row_start + lead))
        };
        let spans = paragraph
            .spans
            .iter()
            .filter_map(|span| {
                shift(span.start, span.end).map(|(start, end)| RowSpan {
                    start,
                    end,
                    style: span.style,
                })
            })
            .collect();
        let targets = paragraph
            .targets
            .iter()
            .filter_map(|target| {
                shift(target.start, target.end).map(|(start, end)| RowTarget {
                    start,
                    end,
                    target: target.target.clone(),
                })
            })
            .collect();
        rows.push(TranscriptRow {
            text: std::mem::take(text),
            break_after,
            style,
            spans,
            targets,
            source: paragraph.source.clone(),
            hang: lead,
            inset: 0,
            decoration: false,
        });
        *row_start = end;
    };
    for (offset, grapheme) in paragraph.text.grapheme_indices(true) {
        if grapheme == "\n" {
            flush(rows, &mut text, &mut row_start, lead, offset, true);
            row_start = offset + 1;
            lead = 0;
            cells = 0;
            continue;
        }
        let size = grapheme.width();
        // Padding alone never counts as content to wrap.
        if cells + size > width && text.len() > lead {
            flush(rows, &mut text, &mut row_start, lead, offset, false);
            // A grapheme too wide to sit beside the padding gets the row.
            lead = if hang + size <= width { hang } else { 0 };
            text.extend(std::iter::repeat_n(' ', lead));
            cells = lead;
        }
        text.push_str(grapheme);
        cells += size;
    }
    flush(
        rows,
        &mut text,
        &mut row_start,
        lead,
        paragraph.text.len(),
        true,
    );
}

/// All rows of a message list. One-shot; the screen uses `TranscriptLayout`.
#[cfg(test)]
pub(crate) fn rows(messages: &[ChatMessage], width: usize) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    for message in messages {
        layout_message(&mut rows, message, width, &Options::PLAIN);
    }
    rows
}

fn padded_line(row: &TranscriptRow, width: usize) -> Line<'static> {
    let padding = width.saturating_sub(row.text.width());
    if row.spans.is_empty() {
        let mut text = String::with_capacity(row.text.len() + padding);
        text.push_str(&row.text);
        text.extend(std::iter::repeat_n(' ', padding));
        return Line::styled(text, row.style);
    }
    let mut spans = Vec::with_capacity(row.spans.len() * 2 + 2);
    let mut cursor = 0;
    for span in &row.spans {
        let start = span.start.clamp(cursor, row.text.len());
        let end = span.end.clamp(start, row.text.len());
        if cursor < start {
            spans.push(Span::styled(row.text[cursor..start].to_string(), row.style));
        }
        if start < end {
            spans.push(Span::styled(
                row.text[start..end].to_string(),
                row.style.patch(span.style),
            ));
        }
        cursor = end;
    }
    if cursor < row.text.len() {
        spans.push(Span::styled(row.text[cursor..].to_string(), row.style));
    }
    if padding > 0 {
        spans.push(Span::styled(" ".repeat(padding), row.style));
    }
    Line::from(spans)
}

/// Every row as a padded line. For tests and one-shot callers.
#[cfg(test)]
pub(crate) fn wrapped_lines(messages: &[ChatMessage], width: usize) -> Vec<Line<'static>> {
    rows(messages, width)
        .iter()
        .map(|row| padded_line(row, width))
        .collect()
}

/// The visible window as padded lines, and the index of its first row.
pub(crate) fn visible_lines(
    rows: &[TranscriptRow],
    width: usize,
    height: usize,
    scroll_from_bottom: usize,
) -> (Vec<Line<'static>>, usize) {
    let end = rows.len().saturating_sub(scroll_from_bottom);
    let start = end.saturating_sub(height);
    (
        rows[start..end]
            .iter()
            .map(|row| padded_line(row, width))
            .collect(),
        start,
    )
}

pub(crate) fn clamp_scroll(scroll_from_bottom: &mut usize, line_count: usize, height: usize) {
    let max_scroll = line_count.saturating_sub(height);
    if *scroll_from_bottom > max_scroll {
        *scroll_from_bottom = max_scroll;
    }
}

#[cfg(test)]
mod tests {
    use super::super::TranscriptRole;
    use super::*;

    fn message(role: TranscriptRole, text: &str) -> ChatMessage {
        ChatMessage::new(role, text)
    }

    #[test]
    fn streamed_markdown_rows_match_each_prefix() {
        let answer = "Cleaned up the README’s introduction and organization:\n\n- Summarized ahi’s three main functions in a scannable list and moved the glossary below the command reference.\n- Clarified the distinction between workspace modes, policy rules, and OS sandboxing.\n- Removed dated release notes and one-off testing history from the installation and catalog sections.\n\nNo tests were run; this was a documentation-only change.";
        let options = Options {
            markdown: true,
            ..Options::PLAIN
        };
        for width in [40, 80, 100] {
            let mut messages = [message(TranscriptRole::Assistant, "")];
            let mut live = TranscriptLayout::new();
            for ch in answer.chars() {
                messages[0].text.push(ch);
                live.sync(&messages, width, &mut Dirty::AppendedLast, &options);
                let mut fresh = TranscriptLayout::new();
                fresh.sync(&messages, width, &mut Dirty::From(0), &options);
                assert!(
                    live.rows()
                        .iter()
                        .map(|r| &r.text)
                        .eq(fresh.rows().iter().map(|r| &r.text)),
                    "width {width}, prefix {:?}",
                    messages[0].text
                );
            }
        }
    }

    #[test]
    fn incremental_layout_matches_the_one_shot_layout() {
        let mut messages = vec![
            message(TranscriptRole::Operator, "hello world"),
            message(TranscriptRole::Assistant, "a\nlonger reply here"),
        ];
        let mut layout = TranscriptLayout::new();
        let mut dirty = Dirty::From(0);
        layout.sync(&messages, 6, &mut dirty, &Options::PLAIN);
        let texts =
            |rows: &[TranscriptRow]| rows.iter().map(|r| r.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(layout.rows()), texts(&rows(&messages, 6)));
        assert_eq!(dirty, Dirty::From(2));

        // Streaming appends to the last message: only it is re-laid.
        messages[1].text.push_str(" and more");
        dirty = Dirty::From(1);
        layout.sync(&messages, 6, &mut dirty, &Options::PLAIN);
        assert_eq!(texts(layout.rows()), texts(&rows(&messages, 6)));

        // A message appended without a dirty mark is still picked up.
        messages.push(message(TranscriptRole::Notice, "note"));
        layout.sync(&messages, 6, &mut dirty, &Options::PLAIN);
        assert_eq!(texts(layout.rows()), texts(&rows(&messages, 6)));

        // An earlier message edited in place re-lays from there.
        messages[0].text = "edited".into();
        dirty = Dirty::From(0);
        layout.sync(&messages, 6, &mut dirty, &Options::PLAIN);
        assert_eq!(texts(layout.rows()), texts(&rows(&messages, 6)));

        // A width change re-lays everything; clearing truncates.
        layout.sync(&messages, 40, &mut dirty, &Options::PLAIN);
        assert_eq!(texts(layout.rows()), texts(&rows(&messages, 40)));
        messages.clear();
        dirty = Dirty::From(0);
        layout.sync(&messages, 40, &mut dirty, &Options::PLAIN);
        assert!(layout.rows().is_empty());
    }

    #[test]
    fn appending_to_the_last_message_resumes_from_its_last_row() {
        let texts =
            |rows: &[TranscriptRow]| rows.iter().map(|r| r.text.clone()).collect::<Vec<_>>();
        let breaks =
            |rows: &[TranscriptRow]| rows.iter().map(|r| r.break_after).collect::<Vec<_>>();
        let check = |layout: &TranscriptLayout, messages: &[ChatMessage], width| {
            let expected = rows(messages, width);
            assert_eq!(texts(layout.rows()), texts(&expected));
            assert_eq!(breaks(layout.rows()), breaks(&expected));
        };
        let width = 7;
        // Deltas that cross wrap boundaries, carry newlines (including a
        // trailing one), wide graphemes, and a combining mark joining the
        // previous grapheme.
        let deltas = [
            "stream",
            "ing wor",
            "ds\n",
            "next p",
            "aragraph that wraps",
            "\n\n",
            "日本語テキスト",
            "e",
            "\u{301}",
            "",
            "tail",
        ];

        // First message of the transcript: no separator row precedes it.
        let mut messages = vec![message(TranscriptRole::Assistant, "")];
        let mut layout = TranscriptLayout::new();
        let mut dirty = Dirty::From(0);
        layout.sync(&messages, width, &mut dirty, &Options::PLAIN);
        for delta in deltas {
            messages[0].text.push_str(delta);
            dirty = Dirty::AppendedLast;
            layout.sync(&messages, width, &mut dirty, &Options::PLAIN);
            check(&layout, &messages, width);
            assert_eq!(dirty, Dirty::From(1));
        }

        // Later message: a separator precedes it and the resume must keep it.
        messages.push(message(TranscriptRole::Operator, "question"));
        messages.push(message(TranscriptRole::Assistant, ""));
        layout.sync(&messages, width, &mut dirty, &Options::PLAIN);
        for delta in deltas {
            messages[2].text.push_str(delta);
            dirty = Dirty::AppendedLast;
            layout.sync(&messages, width, &mut dirty, &Options::PLAIN);
            check(&layout, &messages, width);
        }

        // An append flag on a message whose rows were never laid out (a
        // tool-only turn with no text) falls back to a full layout of it.
        let mut tool_turn = message(TranscriptRole::Assistant, "");
        tool_turn.tool = Some(super::super::ToolPayload::Calls {
            calls: Vec::new(),
            native: None,
        });
        messages.push(tool_turn);
        layout.sync(&messages, width, &mut dirty, &Options::PLAIN);
        check(&layout, &messages, width);
        messages[3].text.push_str("late text");
        dirty = Dirty::AppendedLast;
        layout.sync(&messages, width, &mut dirty, &Options::PLAIN);
        check(&layout, &messages, width);

        // A width change with the append flag re-lays everything.
        messages[3].text.push_str(" more");
        dirty = Dirty::AppendedLast;
        layout.sync(&messages, 11, &mut dirty, &Options::PLAIN);
        check(&layout, &messages, 11);

        // Text that shrank is not an append: full layout of the last message.
        messages[3].text = "short".into();
        dirty = Dirty::AppendedLast;
        layout.sync(&messages, 11, &mut dirty, &Options::PLAIN);
        check(&layout, &messages, 11);
    }

    #[test]
    fn colored_messages_wrap_inside_padding_and_keep_it_when_updated() {
        let mut messages = vec![message(TranscriptRole::Operator, "abcdefghi")];
        let mut layout = TranscriptLayout::new();
        layout.sync(&messages, 8, &mut Dirty::From(0), &Options::PLAIN);
        let lines = |layout: &TranscriptLayout| {
            visible_lines(layout.rows(), 8, layout.len(), 0)
                .0
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines(&layout),
            ["        ", " abcdef ", " ghi    ", "        "]
        );
        messages[0].text.push_str("jklm");
        layout.sync(&messages, 8, &mut Dirty::AppendedLast, &Options::PLAIN);
        assert_eq!(
            lines(&layout),
            ["        ", " abcdef ", " ghijkl ", " m      ", "        "]
        );
    }

    #[test]
    fn visible_window_pads_only_its_rows() {
        let messages = vec![message(TranscriptRole::Assistant, "1\n2\n3\n4\n5")];
        let rows = rows(&messages, 4);
        let (lines, start) = visible_lines(&rows, 4, 2, 1);
        assert_eq!(start, 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].to_string(), "3   ");
        assert_eq!(lines[1].to_string(), "4   ");
    }
}
