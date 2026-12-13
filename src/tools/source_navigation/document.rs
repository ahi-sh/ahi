//! Fence-aware Markdown, TOML, and YAML structural outline parsers powering
//! `inspect_source(outline | read_symbol)` and `inspect_repo` document indexing.

use super::{evidence_path, read_source, OutlineDeclaration, OutlineReport, Query, Workspace};

/// Compute a GitHub-style lowercase slug from a Markdown heading title.
pub(crate) fn heading_slug(title: &str) -> String {
    let mut slug = String::with_capacity(title.len());
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// Match a `read_symbol` target against a document declaration (exact name,
/// `parent::name`, case-insensitive heading, stripped leading `#`, or GitHub slug).
pub(super) fn document_symbol_matches(decl: &OutlineDeclaration, target: &str) -> bool {
    let clean_target = target.trim().trim_start_matches('#').trim();
    if clean_target.is_empty() {
        return false;
    }
    if decl.name == target
        || decl.name.eq_ignore_ascii_case(clean_target)
        || decl.parent.as_deref().is_some_and(|p| {
            format!("{p}::{}", decl.name).eq_ignore_ascii_case(clean_target)
                || format!("{p}.{}", decl.name).eq_ignore_ascii_case(clean_target)
        })
    {
        return true;
    }
    if decl.kind.starts_with('h') && decl.kind.len() == 2 {
        let target_slug = heading_slug(clean_target);
        if !target_slug.is_empty() && heading_slug(&decl.name) == target_slug {
            return true;
        }
    }
    false
}

/// Parse a Markdown document into a typed [`OutlineReport`] of frontmatter and
/// heading sections (`h1`..`h6`) with exact 1-based inclusive line ranges.
pub(crate) fn outline_markdown_str(path: &str, text: &str) -> OutlineReport {
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let mut decls: Vec<OutlineDeclaration> = Vec::new();
    // Stack of (heading_level, decl_index, heading_name) for open sections.
    let mut open_sections: Vec<(usize, usize, String)> = Vec::new();

    let mut idx = 0usize;

    // Optional YAML frontmatter starting on line 1 (`---`).
    if lines.first().is_some_and(|l| l.trim() == "---") {
        let mut end_fm = None;
        for (j, line) in lines.iter().enumerate().skip(1) {
            let trimmed = line.trim();
            if trimmed == "---" || trimmed == "..." {
                end_fm = Some(j + 1);
                break;
            }
        }
        if let Some(end_line) = end_fm {
            decls.push(OutlineDeclaration {
                kind: "frontmatter".to_owned(),
                name: "frontmatter".to_owned(),
                parent: None,
                module: None,
                path: path.to_owned(),
                start_line: 1,
                end_line,
            });
            idx = end_line;
        }
    }

    let mut active_fence: Option<(u8, usize)> = None;

    while idx < total_lines {
        let line = lines[idx];
        let line_no = idx + 1;
        let trimmed_start = line.trim_start();

        // Track fenced code blocks (``` or ~~~).
        if let Some((fence_ch, fence_len)) = active_fence {
            let count = trimmed_start.bytes().take_while(|&b| b == fence_ch).count();
            if count >= fence_len && trimmed_start[count..].trim().is_empty() {
                active_fence = None;
            }
            idx += 1;
            continue;
        }
        if let Some(first) = trimmed_start.bytes().next() {
            if matches!(first, b'`' | b'~') {
                let count = trimmed_start.bytes().take_while(|&b| b == first).count();
                if count >= 3 {
                    active_fence = Some((first, count));
                    idx += 1;
                    continue;
                }
            }
        }

        // ATX heading (`#`..`######` followed by whitespace or EOL).
        let mut heading: Option<(usize, String, usize)> = None;
        if let Some((level, title)) = parse_atx_heading(trimmed_start) {
            heading = Some((level, title, 1));
        } else if idx + 1 < total_lines && !trimmed_start.is_empty() {
            // Setext heading (`Title\n===` or `Subtitle\n---`).
            let next_trim = lines[idx + 1].trim();
            if next_trim.len() >= 3 && next_trim.bytes().all(|b| b == b'=') {
                heading = Some((1, trimmed_start.trim().to_owned(), 2));
            } else if next_trim.len() >= 3
                && next_trim.bytes().all(|b| b == b'-')
                && !trimmed_start.starts_with(['-', '*', '>', '|'])
            {
                heading = Some((2, trimmed_start.trim().to_owned(), 2));
            }
        }

        if let Some((level, title, consumed_lines)) = heading {
            // Close any open sections of equal or deeper level at the line before this heading.
            while let Some(&(open_level, decl_idx, _)) = open_sections.last() {
                if open_level >= level {
                    let prev_end = line_no.saturating_sub(1).max(decls[decl_idx].start_line);
                    decls[decl_idx].end_line = prev_end;
                    open_sections.pop();
                } else {
                    break;
                }
            }
            let parent = if open_sections.is_empty() {
                None
            } else {
                Some(
                    open_sections
                        .iter()
                        .map(|(_, _, n)| n.as_str())
                        .collect::<Vec<_>>()
                        .join("::"),
                )
            };
            let decl_idx = decls.len();
            decls.push(OutlineDeclaration {
                kind: format!("h{level}"),
                name: title.clone(),
                parent,
                module: None,
                path: path.to_owned(),
                start_line: line_no,
                end_line: total_lines.max(line_no),
            });
            open_sections.push((level, decl_idx, title));
            idx += consumed_lines;
            continue;
        }

        idx += 1;
    }

    // Close remaining open sections at EOF.
    for (_, decl_idx, _) in open_sections {
        decls[decl_idx].end_line = total_lines.max(decls[decl_idx].start_line);
    }

    OutlineReport {
        path: path.to_owned(),
        declarations: decls,
        offset: None,
        next_offset: None,
        available_symbols: Vec::new(),
    }
}

fn parse_atx_heading(trimmed: &str) -> Option<(usize, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let mut title = rest.trim();
    // Strip optional closing `###` sequence when preceded by whitespace.
    let without_trailing = title.trim_end_matches('#');
    if without_trailing.len() < title.len()
        && (without_trailing.is_empty() || without_trailing.ends_with([' ', '\t']))
    {
        title = without_trailing.trim();
    }
    if title.is_empty() {
        return None;
    }
    Some((hashes, title.to_owned()))
}

/// Parse a TOML document into a typed [`OutlineReport`] of `[table]` and
/// `[[array_table]]` sections with exact 1-based line ranges.
pub(crate) fn outline_toml_str(path: &str, text: &str) -> OutlineReport {
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let mut decls: Vec<OutlineDeclaration> = Vec::new();
    let mut in_multiline: Option<&str> = None;

    for (idx, &raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if let Some(delim) = in_multiline {
            if trimmed.contains(delim) {
                in_multiline = None;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Track multiline strings (`"""` or `'''`) that open without closing on the same line.
        for delim in ["\"\"\"", "'''"] {
            if trimmed.matches(delim).count() % 2 == 1 {
                in_multiline = Some(delim);
            }
        }
        if trimmed.starts_with('[') {
            let (kind, inner) = if let Some(rest) = trimmed.strip_prefix("[[") {
                if let Some((name, _)) = rest.split_once("]]") {
                    ("array_table", name.trim())
                } else {
                    continue;
                }
            } else if let Some(rest) = trimmed.strip_prefix('[') {
                if let Some((name, _)) = rest.split_once(']') {
                    ("table", name.trim())
                } else {
                    continue;
                }
            } else {
                continue;
            };
            if inner.is_empty() {
                continue;
            }
            if let Some(prev) = decls.last_mut() {
                prev.end_line = line_no.saturating_sub(1).max(prev.start_line);
            }
            let (parent, name) = match inner.rsplit_once('.') {
                Some((p, n)) => (Some(p.trim().to_owned()), n.trim().to_owned()),
                None => (None, inner.to_owned()),
            };
            decls.push(OutlineDeclaration {
                kind: kind.to_owned(),
                name,
                parent,
                module: None,
                path: path.to_owned(),
                start_line: line_no,
                end_line: total_lines.max(line_no),
            });
        }
    }

    OutlineReport {
        path: path.to_owned(),
        declarations: decls,
        offset: None,
        next_offset: None,
        available_symbols: Vec::new(),
    }
}

/// Parse a YAML document into a typed [`OutlineReport`] of top-level and
/// second-level mapping sections with exact 1-based line ranges.
pub(crate) fn outline_yaml_str(path: &str, text: &str) -> OutlineReport {
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let mut decls: Vec<OutlineDeclaration> = Vec::new();
    // Stack of (indent, decl_idx, key_name)
    let mut open: Vec<(usize, usize, String)> = Vec::new();
    let mut block_scalar_indent: Option<usize> = None;

    for (idx, &raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---" || trimmed == "..." {
            continue;
        }
        let indent = raw.bytes().take_while(|&b| b == b' ').count();
        if let Some(min_indent) = block_scalar_indent {
            if indent > min_indent {
                continue;
            }
            block_scalar_indent = None;
        }
        if trimmed.starts_with('-') {
            continue;
        }
        let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = raw_key.trim().trim_matches(['"', '\'']);
        let val = raw_val.trim();
        if key.is_empty() || (!val.is_empty() && !raw_val.starts_with([' ', '\t'])) {
            // Avoid matching URLs like `https://...`
            continue;
        }
        if val.starts_with('|') || val.starts_with('>') {
            block_scalar_indent = Some(indent);
        }
        // Only record top-level (indent 0) and immediate child keys (depth <= 2) to keep outlines compact.
        while let Some(&(prev_indent, decl_idx, _)) = open.last() {
            if prev_indent >= indent {
                decls[decl_idx].end_line =
                    line_no.saturating_sub(1).max(decls[decl_idx].start_line);
                open.pop();
            } else {
                break;
            }
        }
        if open.len() >= 2 {
            continue;
        }
        let parent = open.last().map(|(_, _, n)| n.clone());
        let kind = if open.is_empty() { "section" } else { "key" };
        let decl_idx = decls.len();
        decls.push(OutlineDeclaration {
            kind: kind.to_owned(),
            name: key.to_owned(),
            parent,
            module: None,
            path: path.to_owned(),
            start_line: line_no,
            end_line: total_lines.max(line_no),
        });
        open.push((indent, decl_idx, key.to_owned()));
    }

    for (_, decl_idx, _) in open {
        decls[decl_idx].end_line = total_lines.max(decls[decl_idx].start_line);
    }

    OutlineReport {
        path: path.to_owned(),
        declarations: decls,
        offset: None,
        next_offset: None,
        available_symbols: Vec::new(),
    }
}

pub(super) fn outline_markdown(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<OutlineReport, &'static str> {
    let file = query
        .source
        .as_deref()
        .ok_or("Markdown outline requires a source file")?;
    let text = read_source(workspace, scope, file)?;
    let path = evidence_path(scope, file);
    Ok(outline_markdown_str(&path, &text))
}

pub(super) fn outline_toml(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<OutlineReport, &'static str> {
    let file = query
        .source
        .as_deref()
        .ok_or("TOML outline requires a source file")?;
    let text = read_source(workspace, scope, file)?;
    let path = evidence_path(scope, file);
    Ok(outline_toml_str(&path, &text))
}

pub(super) fn outline_yaml(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
) -> Result<OutlineReport, &'static str> {
    let file = query
        .source
        .as_deref()
        .ok_or("YAML outline requires a source file")?;
    let text = read_source(workspace, scope, file)?;
    let path = evidence_path(scope, file);
    Ok(outline_yaml_str(&path, &text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_outline_ignores_fenced_code_and_computes_nested_section_ranges() {
        let md = "\
---
title: Spec
---
# Architecture

Intro text.

```bash
# Not a heading inside a code fence!
## Also not a heading
```

## 1. Policy Engine

Details here.

### Threat Model

Nested details.

## 2. Runtime

Final line.
";
        let report = outline_markdown_str("docs/SPEC.md", md);
        assert_eq!(report.path, "docs/SPEC.md");
        let rows: Vec<(&str, &str, Option<&str>, usize, usize)> = report
            .declarations
            .iter()
            .map(|d| {
                (
                    d.kind.as_str(),
                    d.name.as_str(),
                    d.parent.as_deref(),
                    d.start_line,
                    d.end_line,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("frontmatter", "frontmatter", None, 1, 3),
                ("h1", "Architecture", None, 4, 23),
                ("h2", "1. Policy Engine", Some("Architecture"), 13, 20),
                (
                    "h3",
                    "Threat Model",
                    Some("Architecture::1. Policy Engine"),
                    17,
                    20
                ),
                ("h2", "2. Runtime", Some("Architecture"), 21, 23),
            ]
        );

        // Slug and case-insensitive matching.
        assert!(document_symbol_matches(
            &report.declarations[2],
            "1-policy-engine"
        ));
        assert!(document_symbol_matches(
            &report.declarations[3],
            "### threat model"
        ));
    }

    #[test]
    fn toml_and_yaml_outlines_extract_sections() {
        let toml = "[package]\nname = \"ahi\"\n\n[dependencies]\nserde = \"=1.0.230\"\n\n[[bin]]\nname = \"ahi\"\n";
        let rep = outline_toml_str("Cargo.toml", toml);
        assert_eq!(rep.declarations.len(), 3);
        assert_eq!(rep.declarations[0].name, "package");
        assert_eq!(rep.declarations[0].start_line, 1);
        assert_eq!(rep.declarations[0].end_line, 3);
        assert_eq!(rep.declarations[2].kind, "array_table");
        assert_eq!(rep.declarations[2].name, "bin");

        let yaml = "version: 2\nmodes:\n  read:\n    allow: []\n  build:\n    allow: []\n";
        let yrep = outline_yaml_str("ahi.modes.yaml", yaml);
        assert!(yrep
            .declarations
            .iter()
            .any(|d| d.name == "modes" && d.start_line == 2));
        assert!(yrep
            .declarations
            .iter()
            .any(|d| d.name == "read" && d.parent.as_deref() == Some("modes")));
    }

    #[test]
    fn document_outlines_are_panic_free_on_adversarial_inputs() {
        let cases = [
            "",
            "\n\n\n",
            "---\nunterminated frontmatter\n# Heading\n",
            "``````\n# Inside long fence\n~~~\nstill inside\n",
            "####### Seven hashes\n#\n##   \n===\n---\n",
            "Setext Title\n===\nSub\n---\n",
            "[[[malformed.toml]]]\n[unclosed\n\"quoted\" = 1\n",
            "key: |\n  nested: value\n  # comment\n\t\tbad_tabs: 1\n: empty_key\n",
            "🚀 Heading 🎉\n===\n## Café — naïve\n",
        ];
        for (idx, sample) in cases.iter().enumerate() {
            let md = outline_markdown_str(&format!("case_{idx}.md"), sample);
            for d in &md.declarations {
                assert!(d.start_line >= 1);
                assert!(d.end_line >= d.start_line);
                let _ = document_symbol_matches(d, &d.name);
            }
            let toml = outline_toml_str(&format!("case_{idx}.toml"), sample);
            for d in &toml.declarations {
                assert!(d.start_line >= 1);
                assert!(d.end_line >= d.start_line);
            }
            let yaml = outline_yaml_str(&format!("case_{idx}.yaml"), sample);
            for d in &yaml.declarations {
                assert!(d.start_line >= 1);
                assert!(d.end_line >= d.start_line);
            }
        }
    }
}
