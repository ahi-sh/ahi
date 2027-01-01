//! `edit_file`: replace one exact occurrence of `old` with `new`, or every
//! occurrence with `replace_all`. No fuzzy matching, no whitespace
//! normalization: distinguish a missing match from an ambiguous one instead
//! of guessing which occurrence the operator intended.

use std::path::Path;

use super::write_file::{line_count, read_text, WriteReport, WriteTexts};
use super::ToolFailure;

/// Replace `old` with `new` in `text` in a single pass. Returns `(replaced, count)`
/// or `Err(count)` when `old` is absent (`0`) or ambiguous (`> 1` with `!replace_all`).
pub(super) fn replace_single_pass(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), usize> {
    let mut matches = text.match_indices(old);
    let Some((first, _)) = matches.next() else {
        return Err(0);
    };
    if !replace_all {
        if matches.next().is_some() {
            return Err(2 + matches.count());
        }
        let mut out = String::with_capacity(text.len() - old.len() + new.len());
        out.push_str(&text[..first]);
        out.push_str(new);
        out.push_str(&text[first + old.len()..]);
        return Ok((out, 1));
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    out.push_str(new);
    let mut last = first + old.len();
    let mut count = 1usize;
    for (pos, _) in matches {
        out.push_str(&text[last..pos]);
        out.push_str(new);
        last = pos + old.len();
        count += 1;
    }
    out.push_str(&text[last..]);
    Ok((out, count))
}

pub(super) fn run(
    path: &Path,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, WriteReport, WriteTexts), ToolFailure> {
    if old.is_empty() {
        return Err("old must not be empty".into());
    }
    let text = read_text(path)?;
    let (replaced, count) = match replace_single_pass(&text, old, new, replace_all) {
        Ok(ok) => ok,
        Err(0) => return Err("old text not found in the file (0 occurrences)".into()),
        Err(count) => {
            return Err(ToolFailure {
                message: format!(
                    "old text occurs more than once ({count} occurrences); include more context or set replace_all"
                ),
                ran: None,
            })
        }
    };
    let removed = line_count(old) * count;
    let added = line_count(new) * count;
    let report = WriteReport::replace(path, text.as_bytes(), replaced.as_bytes(), added, removed)?;
    let content = format!(
        "edited {}: {count} replacement{}, +{added} -{removed} lines",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
        if count == 1 { "" } else { "s" }
    );
    let texts = WriteTexts {
        before: Some(text),
        after: replaced,
    };
    Ok((content, report, texts))
}
