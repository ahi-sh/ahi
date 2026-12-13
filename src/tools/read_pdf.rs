//! `read_pdf`: bounded, read-only, pure-Rust PDF viewer for datasheets,
//! manuals, and reports.
//!
//! Supports three operations over local PDF files:
//! - `inspect`: PDF version, metadata, total physical page count, bookmark
//!   outline with resolved 1-based physical page numbers, and a page-1 preview.
//! - `read`: extract text from selected 1-based physical pages (default `1-3`,
//!   max 10 pages per call) with `--- Page N of TOTAL ---` framing and an
//!   explicit character budget.
//! - `search`: literal or regex search across physical pages returning page
//!   numbers and surrounding snippets so the model can jump straight to the
//!   relevant pages.
//!
//! Security & safety invariants:
//! - Zero `unsafe` code, zero external processes, zero network access.
//! - Encrypted PDFs fail closed cleanly without accepting passwords.
//! - Hard caps on file size (64 MiB), decompressed stream size (16 MiB),
//!   object-resolution depth (32), page count (10,000), and outline entries
//!   (500) prevent decompression bombs and cyclic-reference DoS.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;

use flate2::read::ZlibDecoder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{json, Value};

use super::helpers::Workspace;
use super::{Arguments, PreparedCall, ToolCall, ToolSchema, READ_PDF};
use crate::tool_policy::{normalize_host_path, normalize_relative_path};

/// Maximum input PDF file size (64 MiB, matching `read_file`).
const MAX_PDF_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum decompressed bytes from any single PDF stream (16 MiB bomb guard).
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
/// Maximum pages flattened from a PDF `/Pages` tree.
const MAX_PAGES: usize = 10_000;
/// Maximum pages selectable in a single `read` call.
pub(super) const MAX_READ_PAGES: usize = 10;
/// Maximum pages scanned in a single `search` call.
const MAX_SEARCH_PAGES: usize = 2_000;
/// Default character budget for `read`.
const DEFAULT_MAX_CHARS: usize = 20_000;
/// Hard upper character budget for `read` (keeps payload well below 64 KiB).
const MAX_READ_CHARS: usize = 60_000;
/// Maximum indirect-reference resolution depth.
const MAX_RESOLVE_DEPTH: usize = 32;
/// Maximum bookmark outline entries emitted by `inspect`.
const MAX_OUTLINES: usize = 500;
/// Maximum Form XObject recursion depth.
const MAX_FORM_DEPTH: usize = 8;
/// Maximum entries expanded from a single `beginbfrange` entry.
const MAX_BFRANGE_SPAN: u32 = 4096;
/// Maximum search matches returned per call.
const MAX_SEARCH_LIMIT: usize = 100;
/// Default search match limit.
const DEFAULT_SEARCH_LIMIT: usize = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PdfOperation {
    Inspect,
    Read {
        pages: String,
        max_chars: usize,
    },
    Search {
        query: String,
        pages: Option<String>,
        literal: bool,
        ignore_case: bool,
        limit: usize,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArgs {
    path: String,
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    pages: Option<String>,
    #[serde(default)]
    max_chars: Option<u64>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    literal: Option<bool>,
    #[serde(default)]
    ignore_case: Option<bool>,
    #[serde(default)]
    limit: Option<u64>,
}

pub(super) fn schema(host_paths: bool) -> ToolSchema {
    let file_path = if host_paths {
        "Path to the PDF file relative to the working directory, or an absolute host path spelled plainly."
    } else {
        "Path to the PDF file relative to the working directory."
    };
    ToolSchema {
        name: READ_PDF,
        description: "Read, inspect, or search a local PDF (datasheets, manuals, reports) by 1-based physical page numbers. Use operation 'inspect' for metadata, page count, and bookmark outline; 'read' (default) for bounded text extraction (default pages '1-3', max 10 pages); or 'search' to locate pages matching a term or regex. Rejects encrypted PDFs; extracted text is untrusted document data.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": file_path
                },
                "operation": {
                    "type": "string",
                    "enum": ["inspect", "read", "search"],
                    "description": "Operation: 'read' (default) extracts bounded physical pages, 'inspect' returns metadata + bookmark outline + page-1 preview, 'search' finds matching physical pages."
                },
                "pages": {
                    "type": "string",
                    "description": "1-based physical page selection such as '1-3' or '4-6,9' (default '1-3' for read, max 10 pages; optional range filter or 'all' for search)."
                },
                "max_chars": {
                    "type": "integer",
                    "minimum": 1000,
                    "maximum": 60000,
                    "description": "Maximum extracted text characters for 'read' (default 20000, max 60000)."
                },
                "query": {
                    "type": "string",
                    "description": "Search pattern (required for operation='search')."
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat search query as a literal string (default true; false for regex)."
                },
                "ignore_case": {
                    "type": "boolean",
                    "description": "Case-insensitive search (default true)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "Maximum search matches to return (default 25, max 100)."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    }
}

pub(super) fn prepare(call: &ToolCall, host_paths: bool) -> Result<PreparedCall, &'static str> {
    let raw: RawArgs = serde_json::from_value(Value::Object(call.arguments.clone()))
        .map_err(|_| "invalid read_pdf arguments")?;
    let path = if host_paths && Path::new(&raw.path).is_absolute() {
        normalize_host_path(&raw.path)
            .ok_or("an absolute path must be spelled plainly, without `.` or `..`")?
    } else {
        normalize_relative_path(&raw.path)
            .ok_or("path must be relative to the working directory, without `..`")?
    };
    if path.is_empty() {
        return Err("read_pdf requires a PDF file path");
    }
    let op_name = raw.operation.as_deref().unwrap_or("read");
    let operation = match op_name {
        "inspect" => {
            if raw.pages.is_some()
                || raw.max_chars.is_some()
                || raw.query.is_some()
                || raw.literal.is_some()
                || raw.ignore_case.is_some()
                || raw.limit.is_some()
            {
                return Err("read_pdf inspect does not accept read or search parameters");
            }
            PdfOperation::Inspect
        }
        "read" => {
            if raw.query.is_some()
                || raw.literal.is_some()
                || raw.ignore_case.is_some()
                || raw.limit.is_some()
            {
                return Err("read_pdf read does not accept search parameters");
            }
            let pages = raw.pages.unwrap_or_else(|| "1-3".to_owned());
            if pages.trim().is_empty() {
                return Err("pages cannot be empty");
            }
            let max_chars = raw.max_chars.map_or(DEFAULT_MAX_CHARS, |n| {
                (n as usize).clamp(1_000, MAX_READ_CHARS)
            });
            PdfOperation::Read { pages, max_chars }
        }
        "search" => {
            let query = raw
                .query
                .ok_or("read_pdf search requires a non-empty query")?;
            if query.trim().is_empty() {
                return Err("search query cannot be empty");
            }
            if raw.max_chars.is_some() {
                return Err("read_pdf search does not accept max_chars");
            }
            let literal = raw.literal.unwrap_or(true);
            let ignore_case = raw.ignore_case.unwrap_or(true);
            if !literal {
                RegexBuilder::new(&query)
                    .case_insensitive(ignore_case)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|_| "invalid search regex")?;
            }
            let limit = raw.limit.map_or(DEFAULT_SEARCH_LIMIT, |n| {
                (n as usize).clamp(1, MAX_SEARCH_LIMIT)
            });
            PdfOperation::Search {
                query,
                pages: raw.pages,
                literal,
                ignore_case,
                limit,
            }
        }
        _ => return Err("unsupported read_pdf operation; expected inspect, read, or search"),
    };
    Ok(PreparedCall {
        tool: READ_PDF,
        path,
        arguments: Arguments::ReadPdf { operation },
    })
}

pub(super) fn run(
    workspace: &Workspace,
    relative: &str,
    operation: &PdfOperation,
) -> Result<String, String> {
    let opened = workspace.open_read(relative).map_err(str::to_owned)?;
    if opened.size > MAX_PDF_BYTES {
        return Err("PDF file is larger than 64 MiB".into());
    }
    let mut bytes = Vec::with_capacity(opened.size as usize);
    opened
        .file
        .take(MAX_PDF_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read PDF file".to_owned())?;
    if bytes.len() as u64 > MAX_PDF_BYTES {
        return Err("PDF file is larger than 64 MiB".into());
    }

    run_on_bytes(relative, &bytes, operation)
}

/// Core pure entry point operating directly on PDF bytes (used by both `run`
/// and panic-freedom fuzz tests).
pub(crate) fn run_on_bytes(
    display_path: &str,
    bytes: &[u8],
    operation: &PdfOperation,
) -> Result<String, String> {
    let mut doc = PdfDocument::parse(bytes)?;
    match operation {
        PdfOperation::Inspect => run_inspect(display_path, &mut doc),
        PdfOperation::Read { pages, max_chars } => run_read(&mut doc, pages, *max_chars),
        PdfOperation::Search {
            query,
            pages,
            literal,
            ignore_case,
            limit,
        } => run_search(
            display_path,
            &mut doc,
            query,
            pages.as_deref(),
            *literal,
            *ignore_case,
            *limit,
        ),
    }
}

fn run_inspect(display_path: &str, doc: &mut PdfDocument<'_>) -> Result<String, String> {
    let total_pages = doc.page_count();
    let metadata = doc.metadata();
    let outlines = doc.outlines();
    let preview_page_1 = if total_pages > 0 {
        let text = doc.extract_page_text(0);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Some("[page 1 has no extractable text; may be scanned or image-only]".to_owned())
        } else {
            let mut snippet: String = trimmed.chars().take(1_200).collect();
            if trimmed.chars().count() > 1_200 {
                snippet.push_str("\n...[preview truncated]");
            }
            Some(snippet)
        }
    } else {
        None
    };

    let payload = json!({
        "path": display_path,
        "pdf_version": doc.version,
        "pages": total_pages,
        "metadata": metadata,
        "outlines": outlines,
        "preview_page_1": preview_page_1,
    });
    serde_json::to_string_pretty(&payload)
        .map_err(|_| "cannot serialize PDF inspection report".to_owned())
}

fn run_read(
    doc: &mut PdfDocument<'_>,
    page_spec: &str,
    max_chars: usize,
) -> Result<String, String> {
    let total_pages = doc.page_count();
    if total_pages == 0 {
        return Err("PDF contains no pages".into());
    }
    let selected = parse_page_spec(page_spec, total_pages, Some(MAX_READ_PAGES))?;
    let mut out = String::new();
    let mut used_chars = 0usize;
    let mut truncated = false;
    let mut pages_emitted = 0usize;

    for (idx, page_num) in selected.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = writeln!(out, "--- Page {page_num} of {total_pages} ---");
        let text = doc.extract_page_text(page_num - 1);
        let trimmed = text.trim();
        pages_emitted += 1;
        if trimmed.is_empty() {
            out.push_str("[page has no extractable text; may be scanned or image-only]\n");
            continue;
        }
        let remaining = max_chars.saturating_sub(used_chars);
        let page_chars = trimmed.chars().count();
        if page_chars <= remaining {
            out.push_str(trimmed);
            out.push('\n');
            used_chars += page_chars;
        } else {
            let slice: String = trimmed.chars().take(remaining).collect();
            out.push_str(&slice);
            if !slice.ends_with('\n') {
                out.push('\n');
            }
            truncated = true;
            break;
        }
    }

    if truncated {
        let omitted = selected.len().saturating_sub(pages_emitted);
        if omitted > 0 {
            let _ = writeln!(
                out,
                "[truncated at {max_chars} chars; {omitted} selected page(s) not shown — narrow `pages` or increase `max_chars`]"
            );
        } else {
            let _ = writeln!(
                out,
                "[truncated at {max_chars} chars — narrow `pages` or increase `max_chars`]"
            );
        }
    }

    Ok(out)
}

fn run_search(
    display_path: &str,
    doc: &mut PdfDocument<'_>,
    query: &str,
    page_spec: Option<&str>,
    literal: bool,
    ignore_case: bool,
    limit: usize,
) -> Result<String, String> {
    let total_pages = doc.page_count();
    if total_pages == 0 {
        return Err("PDF contains no pages".into());
    }
    let pages: Vec<usize> = match page_spec {
        None | Some("all") | Some("ALL") => (1..=total_pages.min(MAX_SEARCH_PAGES)).collect(),
        Some(spec) => {
            let mut p = parse_page_spec(spec, total_pages, None)?;
            p.truncate(MAX_SEARCH_PAGES);
            p
        }
    };

    let pattern = if literal {
        regex::escape(query)
    } else {
        query.to_owned()
    };
    let re = RegexBuilder::new(&pattern)
        .case_insensitive(ignore_case)
        .size_limit(1 << 20)
        .build()
        .map_err(|err| format!("invalid search regex: {err}"))?;

    let mut matches = Vec::new();
    let mut truncated = false;
    let mut pages_scanned = 0usize;

    'outer: for page_num in pages {
        pages_scanned += 1;
        let text = doc.extract_page_text(page_num - 1);
        for (line_idx, line) in text.lines().enumerate() {
            if re.is_match(line) {
                if matches.len() >= limit {
                    truncated = true;
                    break 'outer;
                }
                let mut snippet: String = line.trim().chars().take(240).collect();
                if line.trim().chars().count() > 240 {
                    snippet.push('…');
                }
                matches.push(json!({
                    "page": page_num,
                    "line": line_idx + 1,
                    "snippet": snippet,
                }));
            }
        }
    }

    let payload = json!({
        "path": display_path,
        "query": query,
        "total_pages": total_pages,
        "pages_scanned": pages_scanned,
        "match_count": matches.len(),
        "truncated": truncated,
        "matches": matches,
    });
    serde_json::to_string_pretty(&payload)
        .map_err(|_| "cannot serialize PDF search report".to_owned())
}

/// Parse a 1-based physical page specification like `"1-3"` or `"4-6,9"`.
/// Ranges are inclusive, duplicates are removed, and results are sorted in
/// ascending document order.
fn parse_page_spec(
    spec: &str,
    total_pages: usize,
    max_selected: Option<usize>,
) -> Result<Vec<usize>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("page specification cannot be empty".into());
    }
    if trimmed.eq_ignore_ascii_case("all") {
        if let Some(cap) = max_selected {
            if total_pages > cap {
                return Err(format!(
                    "page selection `all` exceeds the {cap}-page read limit (document has {total_pages} pages); specify a narrower physical page range like `1-{cap}`"
                ));
            }
        }
        return Ok((1..=total_pages).collect());
    }

    let mut pages = BTreeSet::new();
    for raw_part in trimmed.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            return Err(format!(
                "invalid empty entry in page specification `{spec}`"
            ));
        }
        if let Some((lo_s, hi_s)) = part.split_once('-') {
            let lo: usize = lo_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid page number `{}` in `{spec}`", lo_s.trim()))?;
            let hi: usize = hi_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid page number `{}` in `{spec}`", hi_s.trim()))?;
            if lo == 0 || hi == 0 || lo > hi {
                return Err(format!(
                    "invalid page range `{part}`; pages are 1-based and start must be <= end"
                ));
            }
            if lo > total_pages {
                return Err(format!(
                    "page {lo} is out of range (document has {total_pages} pages)"
                ));
            }
            let clamped_hi = hi.min(total_pages);
            for p in lo..=clamped_hi {
                pages.insert(p);
                if let Some(cap) = max_selected {
                    if pages.len() > cap {
                        return Err(format!(
                            "selected more than {cap} pages; narrow the page range"
                        ));
                    }
                }
            }
        } else {
            let p: usize = part
                .parse()
                .map_err(|_| format!("invalid page number `{part}` in `{spec}`"))?;
            if p == 0 || p > total_pages {
                return Err(format!(
                    "page {p} is out of range (document has {total_pages} pages)"
                ));
            }
            pages.insert(p);
            if let Some(cap) = max_selected {
                if pages.len() > cap {
                    return Err(format!(
                        "selected more than {cap} pages; narrow the page range"
                    ));
                }
            }
        }
    }

    if pages.is_empty() {
        return Err("no valid pages selected".into());
    }
    Ok(pages.into_iter().collect())
}

// ============================================================================
// Pure-Rust PDF Document Parser & Text Extractor
// ============================================================================

#[derive(Debug, Clone)]
enum PdfObj {
    Null,
    Bool,
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<PdfObj>),
    Dict(BTreeMap<String, PdfObj>),
    Stream {
        dict: BTreeMap<String, PdfObj>,
        data_start: usize,
        data_end: usize,
    },
    Ref(u32, u16),
}

impl PdfObj {
    fn as_dict(&self) -> Option<&BTreeMap<String, PdfObj>> {
        match self {
            Self::Dict(d) | Self::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Real(r) => Some(*r),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&str> {
        match self {
            Self::Name(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[PdfObj]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn as_ref(&self) -> Option<(u32, u16)> {
        match self {
            Self::Ref(num, gen_num) => Some((*num, *gen_num)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum XRefEntry {
    Offset(usize),
    Compressed { objstm: u32 },
}

#[derive(Debug, Clone)]
struct PageEntry {
    obj_id: (u32, u16),
    inherited_resources: Option<PdfObj>,
}

struct PdfDocument<'a> {
    data: &'a [u8],
    version: String,
    xref: HashMap<u32, XRefEntry>,
    trailer: BTreeMap<String, PdfObj>,
    pages: Vec<PageEntry>,
    page_id_to_number: HashMap<u32, usize>,
    objstm_cache: HashMap<u32, HashMap<u32, PdfObj>>,
    font_cache: HashMap<(u32, u16), FontDecoder>,
}

impl<'a> PdfDocument<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, String> {
        let header_window = &data[..data.len().min(1024)];
        let Some(magic_pos) = find_subslice(header_window, b"%PDF-") else {
            return Err("not a valid PDF file (missing %PDF- header)".into());
        };
        let version_slice = &data[magic_pos + 5..data.len().min(magic_pos + 12)];
        let version: String = version_slice
            .iter()
            .take_while(|&&b| b.is_ascii_digit() || b == b'.')
            .map(|&b| b as char)
            .collect();
        let version = if version.is_empty() {
            "1.4".to_owned()
        } else {
            version
        };

        let mut doc = Self {
            data,
            version,
            xref: HashMap::new(),
            trailer: BTreeMap::new(),
            pages: Vec::new(),
            page_id_to_number: HashMap::new(),
            objstm_cache: HashMap::new(),
            font_cache: HashMap::new(),
        };

        doc.load_xref()?;

        // Fail closed on encrypted PDFs (matching read-pdf skill invariant).
        if let Some(enc) = doc.trailer.get("Encrypt") {
            if !matches!(enc, PdfObj::Null) {
                return Err(
                    "encrypted PDFs are not supported; decrypt the file with an authorized tool first"
                        .into(),
                );
            }
        }

        doc.collect_pages()?;
        Ok(doc)
    }

    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn load_xref(&mut self) -> Result<(), String> {
        let tail_start = self.data.len().saturating_sub(4096);
        let tail = &self.data[tail_start..];
        let mut parsed_any = false;
        if let Some(rel) = rfind_subslice(tail, b"startxref") {
            let mut pos = tail_start + rel + b"startxref".len();
            skip_ws_and_comments(self.data, &mut pos);
            if let Some(offset) = parse_usize(self.data, &mut pos) {
                let mut visited = HashSet::new();
                if self.load_xref_at(offset, &mut visited).is_ok() && !self.xref.is_empty() {
                    parsed_any = true;
                }
            }
        }
        if !parsed_any {
            self.fallback_scan_objects();
        }
        if !self.trailer.contains_key("Root") {
            // Attempt to locate a Catalog object directly if trailer lacked /Root.
            let ids: Vec<u32> = self.xref.keys().copied().collect();
            for id in ids {
                if let Some(obj) = self.load_object(id, 0) {
                    if obj
                        .as_dict()
                        .and_then(|d| d.get("Type"))
                        .and_then(PdfObj::as_name)
                        == Some("Catalog")
                    {
                        self.trailer.insert("Root".to_owned(), PdfObj::Ref(id, 0));
                        break;
                    }
                }
            }
        }
        if !self.trailer.contains_key("Root") {
            return Err("malformed PDF: cannot locate document catalog (/Root)".into());
        }
        Ok(())
    }

    fn load_xref_at(&mut self, offset: usize, visited: &mut HashSet<usize>) -> Result<(), String> {
        if offset >= self.data.len() || !visited.insert(offset) || visited.len() > 64 {
            return Ok(());
        }
        let mut pos = offset;
        skip_ws_and_comments(self.data, &mut pos);
        if self.data[pos..].starts_with(b"xref") {
            pos += 4;
            skip_ws_and_comments(self.data, &mut pos);
            while pos < self.data.len() && !self.data[pos..].starts_with(b"trailer") {
                let Some(first_id) = parse_usize(self.data, &mut pos) else {
                    break;
                };
                skip_ws_and_comments(self.data, &mut pos);
                let Some(count) = parse_usize(self.data, &mut pos) else {
                    break;
                };
                skip_ws_and_comments(self.data, &mut pos);
                if count > 1_000_000 {
                    break;
                }
                for i in 0..count {
                    let Some(entry_offset) = parse_usize(self.data, &mut pos) else {
                        break;
                    };
                    skip_ws_and_comments(self.data, &mut pos);
                    let _gen = parse_usize(self.data, &mut pos);
                    skip_ws_and_comments(self.data, &mut pos);
                    let flag = self.data.get(pos).copied().unwrap_or(b'f');
                    if pos < self.data.len() {
                        pos += 1;
                    }
                    skip_ws_and_comments(self.data, &mut pos);
                    if flag == b'n' {
                        let id = (first_id + i) as u32;
                        self.xref
                            .entry(id)
                            .or_insert(XRefEntry::Offset(entry_offset));
                    }
                }
            }
            if self.data[pos..].starts_with(b"trailer") {
                pos += b"trailer".len();
                skip_ws_and_comments(self.data, &mut pos);
                if let Some(PdfObj::Dict(dict)) = parse_object(self.data, &mut pos, 0) {
                    let prev = dict.get("Prev").and_then(PdfObj::as_int);
                    let xref_stm = dict.get("XRefStm").and_then(PdfObj::as_int);
                    for (k, v) in dict {
                        self.trailer.entry(k).or_insert(v);
                    }
                    if let Some(stm_off) = xref_stm.and_then(|v| usize::try_from(v).ok()) {
                        let _ = self.load_xref_at(stm_off, visited);
                    }
                    if let Some(prev_off) = prev.and_then(|v| usize::try_from(v).ok()) {
                        let _ = self.load_xref_at(prev_off, visited);
                    }
                }
            }
            Ok(())
        } else {
            // PDF 1.5+ Cross-Reference Stream object (`N G obj << /Type /XRef ... >> stream ... endstream`).
            let obj = parse_indirect_object_at(self.data, pos)
                .ok_or_else(|| "cannot parse cross-reference stream".to_owned())?;
            let PdfObj::Stream {
                dict,
                data_start,
                data_end,
            } = obj
            else {
                return Err("expected cross-reference stream object".into());
            };
            if dict.get("Type").and_then(PdfObj::as_name) != Some("XRef") {
                return Err("object at startxref is not an XRef stream".into());
            }
            let prev = dict.get("Prev").and_then(PdfObj::as_int);
            let decoded = self.decode_stream_raw(&dict, &self.data[data_start..data_end])?;
            let w_arr = dict
                .get("W")
                .and_then(PdfObj::as_array)
                .ok_or_else(|| "XRef stream missing /W array".to_owned())?;
            if w_arr.len() != 3 {
                return Err("XRef stream /W must have 3 entries".into());
            }
            let w0 = w_arr[0].as_int().unwrap_or(0).clamp(0, 8) as usize;
            let w1 = w_arr[1].as_int().unwrap_or(0).clamp(0, 8) as usize;
            let w2 = w_arr[2].as_int().unwrap_or(0).clamp(0, 8) as usize;
            let entry_len = w0 + w1 + w2;
            if entry_len == 0 {
                return Err("XRef stream /W widths sum to zero".into());
            }

            let size = dict
                .get("Size")
                .and_then(PdfObj::as_int)
                .unwrap_or(0)
                .max(0) as usize;
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            if let Some(index_arr) = dict.get("Index").and_then(PdfObj::as_array) {
                for pair in index_arr.as_chunks::<2>().0 {
                    if let (Some(start), Some(count)) = (pair[0].as_int(), pair[1].as_int()) {
                        if start >= 0 && count > 0 {
                            ranges.push((start as usize, count as usize));
                        }
                    }
                }
            } else {
                ranges.push((0, size));
            }

            let mut cursor = 0usize;
            for (start, count) in ranges {
                for i in 0..count {
                    if cursor + entry_len > decoded.len() {
                        break;
                    }
                    let f0 = if w0 == 0 {
                        1u64
                    } else {
                        read_be_uint(&decoded[cursor..cursor + w0])
                    };
                    let f1 = read_be_uint(&decoded[cursor + w0..cursor + w0 + w1]);
                    let _f2 = read_be_uint(&decoded[cursor + w0 + w1..cursor + entry_len]);
                    cursor += entry_len;
                    let id = (start + i) as u32;
                    match f0 {
                        1 => {
                            if let Ok(off) = usize::try_from(f1) {
                                self.xref.entry(id).or_insert(XRefEntry::Offset(off));
                            }
                        }
                        2 => {
                            self.xref
                                .entry(id)
                                .or_insert(XRefEntry::Compressed { objstm: f1 as u32 });
                        }
                        _ => {}
                    }
                }
            }

            for (k, v) in dict {
                self.trailer.entry(k).or_insert(v);
            }
            if let Some(prev_off) = prev.and_then(|v| usize::try_from(v).ok()) {
                let _ = self.load_xref_at(prev_off, visited);
            }
            Ok(())
        }
    }

    fn fallback_scan_objects(&mut self) {
        let mut i = 0usize;
        let len = self.data.len();
        while i < len {
            if self.data[i].is_ascii_digit() {
                let start = i;
                let mut p = i;
                if let Some(num) = parse_usize(self.data, &mut p) {
                    skip_spaces_only(self.data, &mut p);
                    if parse_usize(self.data, &mut p).is_some() {
                        skip_spaces_only(self.data, &mut p);
                        if self.data[p..].starts_with(b"obj")
                            && self
                                .data
                                .get(p + 3)
                                .is_none_or(|&b| is_pdf_ws(b) || is_pdf_delim(b))
                        {
                            self.xref.insert(num as u32, XRefEntry::Offset(start));
                            i = p + 3;
                            continue;
                        }
                    }
                }
            } else if self.data[i..].starts_with(b"trailer") {
                let mut p = i + b"trailer".len();
                skip_ws_and_comments(self.data, &mut p);
                if let Some(PdfObj::Dict(dict)) = parse_object(self.data, &mut p, 0) {
                    for (k, v) in dict {
                        self.trailer.entry(k).or_insert(v);
                    }
                    i = p;
                    continue;
                }
            }
            // Jump to next newline to keep fallback scan fast.
            if let Some(nl) = self.data[i..]
                .iter()
                .position(|&b| b == b'\n' || b == b'\r')
            {
                i += nl + 1;
            } else {
                break;
            }
        }
    }

    fn load_object(&mut self, obj_num: u32, depth: usize) -> Option<PdfObj> {
        if depth > MAX_RESOLVE_DEPTH {
            return None;
        }
        let entry = *self.xref.get(&obj_num)?;
        match entry {
            XRefEntry::Offset(off) => parse_indirect_object_at(self.data, off),
            XRefEntry::Compressed { objstm } => {
                if !self.objstm_cache.contains_key(&objstm) {
                    let parsed = self.load_objstm(objstm, depth + 1).unwrap_or_default();
                    self.objstm_cache.insert(objstm, parsed);
                }
                self.objstm_cache
                    .get(&objstm)
                    .and_then(|m| m.get(&obj_num))
                    .cloned()
            }
        }
    }

    fn load_objstm(&mut self, objstm_num: u32, depth: usize) -> Option<HashMap<u32, PdfObj>> {
        if depth > MAX_RESOLVE_DEPTH {
            return None;
        }
        let obj = self.load_object(objstm_num, depth + 1)?;
        let PdfObj::Stream {
            dict,
            data_start,
            data_end,
        } = obj
        else {
            return None;
        };
        let n = dict.get("N").and_then(PdfObj::as_int)?.clamp(0, 100_000) as usize;
        let first = dict.get("First").and_then(PdfObj::as_int)?.max(0) as usize;
        let decoded = self
            .decode_stream_raw(&dict, &self.data[data_start..data_end])
            .ok()?;
        if first > decoded.len() {
            return None;
        }

        let mut header_pos = 0usize;
        let mut pairs = Vec::with_capacity(n);
        for _ in 0..n {
            skip_ws_and_comments(&decoded[..first], &mut header_pos);
            let Some(id) = parse_usize(&decoded[..first], &mut header_pos) else {
                break;
            };
            skip_ws_and_comments(&decoded[..first], &mut header_pos);
            let Some(rel_off) = parse_usize(&decoded[..first], &mut header_pos) else {
                break;
            };
            pairs.push((id as u32, first + rel_off));
        }

        let mut out = HashMap::with_capacity(pairs.len());
        for (id, off) in pairs {
            if off < decoded.len() {
                let mut pos = off;
                if let Some(item) = parse_object(&decoded, &mut pos, 0) {
                    out.insert(id, item);
                }
            }
        }
        Some(out)
    }

    fn resolve(&mut self, obj: &PdfObj, depth: usize) -> Option<PdfObj> {
        if depth > MAX_RESOLVE_DEPTH {
            return None;
        }
        match obj {
            PdfObj::Ref(num, _) => {
                let loaded = self.load_object(*num, depth + 1)?;
                self.resolve(&loaded, depth + 1)
            }
            other => Some(other.clone()),
        }
    }

    fn decode_stream_raw(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        raw: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut filters: Vec<String> = Vec::new();
        if let Some(f_obj) = dict.get("Filter").cloned() {
            if let Some(resolved) = self.resolve(&f_obj, 0) {
                match resolved {
                    PdfObj::Name(n) => filters.push(n),
                    PdfObj::Array(arr) => {
                        for item in arr {
                            if let Some(PdfObj::Name(n)) = self.resolve(&item, 0) {
                                filters.push(n);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut parms: Vec<Option<BTreeMap<String, PdfObj>>> = Vec::new();
        if let Some(p_obj) = dict.get("DecodeParms").cloned() {
            if let Some(resolved) = self.resolve(&p_obj, 0) {
                match resolved {
                    PdfObj::Dict(d) => parms.push(Some(d)),
                    PdfObj::Array(arr) => {
                        for item in arr {
                            match self.resolve(&item, 0) {
                                Some(PdfObj::Dict(d)) => parms.push(Some(d)),
                                _ => parms.push(None),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut buf = raw.to_vec();
        for (idx, filter) in filters.iter().enumerate() {
            let parm = parms.get(idx).and_then(|p| p.as_ref());
            buf = match filter.as_str() {
                "FlateDecode" | "Fl" => {
                    let inflated = flate_decode_bounded(&buf)?;
                    apply_predictor(inflated, parm)?
                }
                "ASCIIHexDecode" | "AHx" => ascii_hex_decode(&buf),
                "ASCII85Decode" | "A85" => ascii85_decode(&buf),
                "RunLengthDecode" | "RL" => run_length_decode(&buf)?,
                _ => return Err(format!("unsupported PDF stream filter `{filter}`")),
            };
        }
        Ok(buf)
    }

    fn collect_pages(&mut self) -> Result<(), String> {
        let Some(root_ref) = self.trailer.get("Root").cloned() else {
            return Err("missing PDF /Root catalog".into());
        };
        let Some(catalog) = self.resolve(&root_ref, 0) else {
            return Err("cannot resolve PDF /Root catalog".into());
        };
        let Some(pages_ref) = catalog.as_dict().and_then(|d| d.get("Pages")).cloned() else {
            return Err("PDF catalog missing /Pages tree".into());
        };
        let mut visited = HashSet::new();
        self.walk_pages(&pages_ref, None, &mut visited, 0);
        for (idx, entry) in self.pages.iter().enumerate() {
            self.page_id_to_number.insert(entry.obj_id.0, idx + 1);
        }
        Ok(())
    }

    fn walk_pages(
        &mut self,
        node_ref: &PdfObj,
        inherited_resources: Option<PdfObj>,
        visited: &mut HashSet<u32>,
        depth: usize,
    ) {
        if depth > MAX_RESOLVE_DEPTH || self.pages.len() >= MAX_PAGES {
            return;
        }
        let obj_id = node_ref.as_ref().unwrap_or((0, 0));
        if obj_id.0 != 0 && !visited.insert(obj_id.0) {
            return;
        }
        let Some(node) = self.resolve(node_ref, 0) else {
            return;
        };
        let Some(dict) = node.as_dict() else {
            return;
        };
        let resources = dict.get("Resources").cloned().or(inherited_resources);
        let node_type = dict.get("Type").and_then(PdfObj::as_name);
        if node_type == Some("Pages") || dict.contains_key("Kids") {
            if let Some(kids_obj) = dict.get("Kids").cloned() {
                if let Some(PdfObj::Array(kids)) = self.resolve(&kids_obj, 0) {
                    for kid in kids {
                        self.walk_pages(&kid, resources.clone(), visited, depth + 1);
                        if self.pages.len() >= MAX_PAGES {
                            break;
                        }
                    }
                }
            }
        } else if node_type == Some("Page") || dict.contains_key("Contents") {
            self.pages.push(PageEntry {
                obj_id,
                inherited_resources: resources,
            });
        }
    }

    fn metadata(&mut self) -> Value {
        let mut map = serde_json::Map::new();
        if let Some(info_ref) = self.trailer.get("Info").cloned() {
            if let Some(info) = self.resolve(&info_ref, 0) {
                if let Some(dict) = info.as_dict() {
                    for (pdf_key, out_key) in [
                        ("Title", "title"),
                        ("Author", "author"),
                        ("Subject", "subject"),
                        ("Keywords", "keywords"),
                        ("Creator", "creator"),
                        ("Producer", "producer"),
                    ] {
                        if let Some(val) = dict.get(pdf_key).cloned() {
                            if let Some(PdfObj::Str(bytes)) = self.resolve(&val, 0) {
                                let decoded = decode_pdf_text_string(&bytes);
                                let trimmed = decoded.trim();
                                if !trimmed.is_empty() {
                                    map.insert(
                                        out_key.to_owned(),
                                        Value::String(trimmed.to_owned()),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        Value::Object(map)
    }

    fn outlines(&mut self) -> Vec<Value> {
        let Some(root_ref) = self.trailer.get("Root").cloned() else {
            return Vec::new();
        };
        let Some(catalog) = self.resolve(&root_ref, 0) else {
            return Vec::new();
        };
        let Some(outlines_ref) = catalog.as_dict().and_then(|d| d.get("Outlines")).cloned() else {
            return Vec::new();
        };
        let Some(outlines_root) = self.resolve(&outlines_ref, 0) else {
            return Vec::new();
        };
        let Some(first) = outlines_root
            .as_dict()
            .and_then(|d| d.get("First"))
            .cloned()
        else {
            return Vec::new();
        };
        let named_dests = self.collect_named_dests(&catalog);
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        self.walk_outline(&first, 0, &named_dests, &mut visited, &mut out);
        out
    }

    fn collect_named_dests(&mut self, catalog: &PdfObj) -> HashMap<String, usize> {
        let mut dests = HashMap::new();
        let Some(cat_dict) = catalog.as_dict() else {
            return dests;
        };
        // Legacy `/Dests` dictionary on catalog.
        if let Some(dests_obj) = cat_dict.get("Dests").cloned() {
            if let Some(PdfObj::Dict(d)) = self.resolve(&dests_obj, 0) {
                for (name, target) in d {
                    if let Some(page) = self.resolve_dest_to_page(&target, &HashMap::new()) {
                        dests.insert(name, page);
                    }
                }
            }
        }
        // PDF 1.2+ `/Names -> /Dests` name tree.
        if let Some(names_obj) = cat_dict.get("Names").cloned() {
            if let Some(PdfObj::Dict(names_dict)) = self.resolve(&names_obj, 0) {
                if let Some(dests_tree) = names_dict.get("Dests").cloned() {
                    let mut visited = HashSet::new();
                    self.walk_name_tree(&dests_tree, &mut visited, &mut dests, 0);
                }
            }
        }
        dests
    }

    fn walk_name_tree(
        &mut self,
        node_ref: &PdfObj,
        visited: &mut HashSet<u32>,
        out: &mut HashMap<String, usize>,
        depth: usize,
    ) {
        if depth > MAX_RESOLVE_DEPTH || out.len() >= 2_000 {
            return;
        }
        if let Some((id, _)) = node_ref.as_ref() {
            if !visited.insert(id) {
                return;
            }
        }
        let Some(node) = self.resolve(node_ref, 0) else {
            return;
        };
        let Some(dict) = node.as_dict() else {
            return;
        };
        if let Some(names_obj) = dict.get("Names").cloned() {
            if let Some(PdfObj::Array(items)) = self.resolve(&names_obj, 0) {
                for pair in items.as_chunks::<2>().0 {
                    if let PdfObj::Str(k) = &pair[0] {
                        let key = decode_pdf_text_string(k);
                        if let Some(page) = self.resolve_dest_to_page(&pair[1], &HashMap::new()) {
                            out.insert(key, page);
                        }
                    }
                }
            }
        }
        if let Some(kids_obj) = dict.get("Kids").cloned() {
            if let Some(PdfObj::Array(kids)) = self.resolve(&kids_obj, 0) {
                for kid in kids {
                    self.walk_name_tree(&kid, visited, out, depth + 1);
                }
            }
        }
    }

    fn walk_outline(
        &mut self,
        start: &PdfObj,
        depth: usize,
        named_dests: &HashMap<String, usize>,
        visited: &mut HashSet<u32>,
        out: &mut Vec<Value>,
    ) {
        if depth > 16 || out.len() >= MAX_OUTLINES {
            return;
        }
        let mut cursor = Some(start.clone());
        while let Some(item_ref) = cursor {
            if out.len() >= MAX_OUTLINES {
                break;
            }
            if let Some((id, _)) = item_ref.as_ref() {
                if !visited.insert(id) {
                    break;
                }
            }
            let Some(item) = self.resolve(&item_ref, 0) else {
                break;
            };
            let Some(dict) = item.as_dict() else {
                break;
            };
            let title = dict
                .get("Title")
                .cloned()
                .and_then(|t| self.resolve(&t, 0))
                .and_then(|o| match o {
                    PdfObj::Str(b) => Some(decode_pdf_text_string(&b)),
                    _ => None,
                })
                .unwrap_or_default();
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                let page = self.outline_item_page(dict, named_dests);
                let mut entry = serde_json::Map::new();
                entry.insert("title".to_owned(), Value::String(trimmed.to_owned()));
                entry.insert("depth".to_owned(), Value::from(depth));
                if let Some(p) = page {
                    entry.insert("page".to_owned(), Value::from(p));
                }
                out.push(Value::Object(entry));
            }
            if let Some(first_child) = dict.get("First").cloned() {
                self.walk_outline(&first_child, depth + 1, named_dests, visited, out);
            }
            cursor = dict.get("Next").cloned();
        }
    }

    fn outline_item_page(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        named_dests: &HashMap<String, usize>,
    ) -> Option<usize> {
        if let Some(dest) = dict.get("Dest").cloned() {
            if let Some(p) = self.resolve_dest_to_page(&dest, named_dests) {
                return Some(p);
            }
        }
        if let Some(action_obj) = dict.get("A").cloned() {
            if let Some(action) = self.resolve(&action_obj, 0) {
                if let Some(ad) = action.as_dict() {
                    if ad.get("S").and_then(PdfObj::as_name) == Some("GoTo") {
                        if let Some(d) = ad.get("D").cloned() {
                            return self.resolve_dest_to_page(&d, named_dests);
                        }
                    }
                }
            }
        }
        None
    }

    fn resolve_dest_to_page(
        &mut self,
        dest: &PdfObj,
        named_dests: &HashMap<String, usize>,
    ) -> Option<usize> {
        let resolved = self.resolve(dest, 0)?;
        match resolved {
            PdfObj::Array(arr) => {
                let first = arr.first()?;
                if let Some((page_id, _)) = first.as_ref() {
                    return self.page_id_to_number.get(&page_id).copied();
                }
                if let Some(idx) = first.as_int() {
                    if idx >= 0 && (idx as usize) < self.pages.len() {
                        return Some(idx as usize + 1);
                    }
                }
                None
            }
            PdfObj::Dict(d) => {
                let inner = d.get("D")?.clone();
                self.resolve_dest_to_page(&inner, named_dests)
            }
            PdfObj::Str(bytes) => {
                let key = decode_pdf_text_string(&bytes);
                named_dests.get(&key).copied()
            }
            PdfObj::Name(name) => named_dests.get(&name).copied(),
            _ => None,
        }
    }

    fn extract_page_text(&mut self, page_index: usize) -> String {
        let Some(entry) = self.pages.get(page_index).cloned() else {
            return String::new();
        };
        let Some(page_obj) = self.load_object(entry.obj_id.0, 0) else {
            return String::new();
        };
        let Some(page_dict) = page_obj.as_dict().cloned() else {
            return String::new();
        };

        let resources_obj = page_dict
            .get("Resources")
            .cloned()
            .or(entry.inherited_resources);
        let resources = resources_obj
            .and_then(|r| self.resolve(&r, 0))
            .and_then(|r| r.as_dict().cloned())
            .unwrap_or_default();

        let content_bytes = self.collect_content_stream(&page_dict);
        if content_bytes.is_empty() {
            return String::new();
        }

        let mut extractor = TextExtractor::new();
        let mut form_stack = HashSet::new();
        self.execute_content_stream(
            &content_bytes,
            &resources,
            &mut extractor,
            &mut form_stack,
            0,
        );
        extractor.finish()
    }

    fn collect_content_stream(&mut self, dict: &BTreeMap<String, PdfObj>) -> Vec<u8> {
        let Some(contents) = dict.get("Contents").cloned() else {
            return Vec::new();
        };
        let mut combined = Vec::new();
        match self.resolve(&contents, 0) {
            Some(PdfObj::Stream {
                dict: sdict,
                data_start,
                data_end,
            }) => {
                if let Ok(decoded) =
                    self.decode_stream_raw(&sdict, &self.data[data_start..data_end])
                {
                    combined.extend_from_slice(&decoded);
                }
            }
            Some(PdfObj::Array(arr)) => {
                for item in arr {
                    if combined.len() >= MAX_STREAM_BYTES {
                        break;
                    }
                    if let Some(PdfObj::Stream {
                        dict: sdict,
                        data_start,
                        data_end,
                    }) = self.resolve(&item, 0)
                    {
                        if let Ok(decoded) =
                            self.decode_stream_raw(&sdict, &self.data[data_start..data_end])
                        {
                            let avail = MAX_STREAM_BYTES.saturating_sub(combined.len());
                            combined.extend_from_slice(&decoded[..decoded.len().min(avail)]);
                            combined.push(b'\n');
                        }
                    }
                }
            }
            _ => {}
        }
        combined
    }

    fn load_fonts(&mut self, resources: &BTreeMap<String, PdfObj>) -> HashMap<String, FontDecoder> {
        let mut fonts = HashMap::new();
        let Some(font_obj) = resources.get("Font").cloned() else {
            return fonts;
        };
        let Some(PdfObj::Dict(font_dict)) = self.resolve(&font_obj, 0) else {
            return fonts;
        };
        for (name, fref) in font_dict {
            if let PdfObj::Ref(id, gen) = fref {
                if let Some(cached) = self.font_cache.get(&(id, gen)) {
                    fonts.insert(name, cached.clone());
                    continue;
                }
            }
            if let Some(resolved) = self.resolve(&fref, 0) {
                if let Some(fd) = resolved.as_dict().cloned() {
                    let decoder = self.build_font_decoder(&fd);
                    if let PdfObj::Ref(id, gen) = fref {
                        self.font_cache.insert((id, gen), decoder.clone());
                    }
                    fonts.insert(name, decoder);
                }
            }
        }
        fonts
    }

    fn build_font_decoder(&mut self, font_dict: &BTreeMap<String, PdfObj>) -> FontDecoder {
        let mut decoder = FontDecoder::default();
        let subtype = font_dict.get("Subtype").and_then(PdfObj::as_name);
        if subtype == Some("Type0") {
            decoder.is_two_byte = true;
        }
        if let Some(enc_obj) = font_dict.get("Encoding").cloned() {
            if let Some(enc) = self.resolve(&enc_obj, 0) {
                match enc {
                    PdfObj::Name(n) => {
                        if n == "Identity-H" || n == "Identity-V" {
                            decoder.is_two_byte = true;
                        } else {
                            decoder.base_encoding = BaseEncoding::from_name(&n);
                        }
                    }
                    PdfObj::Dict(ed) => {
                        if let Some(base) = ed.get("BaseEncoding").and_then(PdfObj::as_name) {
                            decoder.base_encoding = BaseEncoding::from_name(base);
                        }
                        if let Some(diffs_obj) = ed.get("Differences").cloned() {
                            if let Some(PdfObj::Array(diffs)) = self.resolve(&diffs_obj, 0) {
                                let mut code: i64 = 0;
                                for item in diffs {
                                    match item {
                                        PdfObj::Int(n) => code = n,
                                        PdfObj::Name(glyph) => {
                                            if (0..=255).contains(&code) {
                                                if let Some(mapped) = glyph_name_to_str(&glyph) {
                                                    decoder
                                                        .differences
                                                        .insert(code as u8, mapped.to_owned());
                                                }
                                            }
                                            code += 1;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(tu_obj) = font_dict.get("ToUnicode").cloned() {
            if let Some(PdfObj::Stream {
                dict: sdict,
                data_start,
                data_end,
            }) = self.resolve(&tu_obj, 0)
            {
                if let Ok(cmap_bytes) =
                    self.decode_stream_raw(&sdict, &self.data[data_start..data_end])
                {
                    decoder.parse_to_unicode(&cmap_bytes);
                }
            }
        }

        decoder
    }

    fn execute_content_stream(
        &mut self,
        stream: &[u8],
        resources: &BTreeMap<String, PdfObj>,
        extractor: &mut TextExtractor,
        form_stack: &mut HashSet<u32>,
        depth: usize,
    ) {
        if depth > MAX_FORM_DEPTH {
            return;
        }
        let fonts = self.load_fonts(resources);
        let mut pos = 0usize;
        let mut operands: Vec<PdfObj> = Vec::new();
        let len = stream.len();

        while pos < len {
            skip_ws_and_comments(stream, &mut pos);
            if pos >= len {
                break;
            }
            let b = stream[pos];
            // Check if next token is an operator (bare keyword not starting with
            // digit, +, -, ., /, (, <, [, or true/false/null).
            if b.is_ascii_alphabetic() || b == b'\'' || b == b'"' || b == b'*' {
                let start = pos;
                while pos < len && !is_pdf_ws(stream[pos]) && !is_pdf_delim(stream[pos]) {
                    pos += 1;
                }
                let op = &stream[start..pos];
                match op {
                    b"true" | b"false" => operands.push(PdfObj::Bool),
                    b"null" => operands.push(PdfObj::Null),
                    b"BI" => {
                        // Skip inline image until `EI` delimited by whitespace.
                        skip_inline_image(stream, &mut pos);
                        operands.clear();
                    }
                    b"Do" => {
                        if let Some(PdfObj::Name(xname)) = operands.last() {
                            self.invoke_form_xobject(
                                xname,
                                resources,
                                extractor,
                                form_stack,
                                depth + 1,
                            );
                        }
                        operands.clear();
                    }
                    _ => {
                        extractor.apply_operator(op, &operands, &fonts);
                        operands.clear();
                    }
                }
            } else if let Some(obj) = parse_object(stream, &mut pos, 0) {
                if operands.len() < 256 {
                    operands.push(obj);
                }
            } else {
                pos += 1;
            }
        }
    }

    fn invoke_form_xobject(
        &mut self,
        name: &str,
        resources: &BTreeMap<String, PdfObj>,
        extractor: &mut TextExtractor,
        form_stack: &mut HashSet<u32>,
        depth: usize,
    ) {
        if depth > MAX_FORM_DEPTH {
            return;
        }
        let Some(xo_obj) = resources.get("XObject").cloned() else {
            return;
        };
        let Some(PdfObj::Dict(xo_dict)) = self.resolve(&xo_obj, 0) else {
            return;
        };
        let Some(target_ref) = xo_dict.get(name).cloned() else {
            return;
        };
        let obj_id = target_ref.as_ref().map(|(id, _)| id);
        if let Some(id) = obj_id {
            if !form_stack.insert(id) {
                return;
            }
        }
        if let Some(PdfObj::Stream {
            dict,
            data_start,
            data_end,
        }) = self.resolve(&target_ref, 0)
        {
            if dict.get("Subtype").and_then(PdfObj::as_name) == Some("Form") {
                let form_res = dict
                    .get("Resources")
                    .cloned()
                    .and_then(|r| self.resolve(&r, 0))
                    .and_then(|r| r.as_dict().cloned())
                    .unwrap_or_else(|| resources.clone());
                if let Ok(decoded) = self.decode_stream_raw(&dict, &self.data[data_start..data_end])
                {
                    self.execute_content_stream(&decoded, &form_res, extractor, form_stack, depth);
                }
            }
        }
        if let Some(id) = obj_id {
            form_stack.remove(&id);
        }
    }
}

// ============================================================================
// Text Extraction Engine
// ============================================================================

#[derive(Clone, Copy)]
struct Matrix([f64; 6]);

impl Matrix {
    const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    fn multiply(self, other: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = other.0;
        Self([
            a1 * a2 + b1 * c2,
            a1 * b2 + b1 * d2,
            c1 * a2 + d1 * c2,
            c1 * b2 + d1 * d2,
            e1 * a2 + f1 * c2 + e2,
            e1 * b2 + f1 * d2 + f2,
        ])
    }

    fn translate(tx: f64, ty: f64) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, tx, ty])
    }
}

#[derive(Clone, Copy)]
struct GraphicsState {
    ctm: Matrix,
}

struct TextExtractor {
    ctm: Matrix,
    gstack: Vec<GraphicsState>,
    tm: Matrix,
    tlm: Matrix,
    font_name: String,
    font_size: f64,
    leading: f64,
    last_y: Option<f64>,
    last_x: Option<f64>,
    out: String,
}

impl TextExtractor {
    fn new() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            gstack: Vec::new(),
            tm: Matrix::IDENTITY,
            tlm: Matrix::IDENTITY,
            font_name: String::new(),
            font_size: 12.0,
            leading: 0.0,
            last_y: None,
            last_x: None,
            out: String::new(),
        }
    }

    fn apply_operator(
        &mut self,
        op: &[u8],
        operands: &[PdfObj],
        fonts: &HashMap<String, FontDecoder>,
    ) {
        match op {
            b"q" => {
                if self.gstack.len() < 64 {
                    self.gstack.push(GraphicsState { ctm: self.ctm });
                }
            }
            b"Q" => {
                if let Some(prev) = self.gstack.pop() {
                    self.ctm = prev.ctm;
                }
            }
            b"cm" if operands.len() >= 6 => {
                let n = operands.len();
                let m = Matrix([
                    operands[n - 6].as_f64().unwrap_or(1.0),
                    operands[n - 5].as_f64().unwrap_or(0.0),
                    operands[n - 4].as_f64().unwrap_or(0.0),
                    operands[n - 3].as_f64().unwrap_or(1.0),
                    operands[n - 2].as_f64().unwrap_or(0.0),
                    operands[n - 1].as_f64().unwrap_or(0.0),
                ]);
                self.ctm = m.multiply(self.ctm);
            }
            b"BT" => {
                self.tm = Matrix::IDENTITY;
                self.tlm = Matrix::IDENTITY;
            }
            b"ET" => {}
            b"Tf" if operands.len() >= 2 => {
                let n = operands.len();
                if let Some(name) = operands[n - 2].as_name() {
                    self.font_name = name.to_owned();
                }
                if let Some(sz) = operands[n - 1].as_f64() {
                    let abs = sz.abs();
                    if abs > 0.01 {
                        self.font_size = abs;
                    }
                }
            }
            b"TL" if !operands.is_empty() => {
                if let Some(tl) = operands[operands.len() - 1].as_f64() {
                    self.leading = tl;
                }
            }
            b"Td" if operands.len() >= 2 => {
                let n = operands.len();
                let tx = operands[n - 2].as_f64().unwrap_or(0.0);
                let ty = operands[n - 1].as_f64().unwrap_or(0.0);
                self.tlm = Matrix::translate(tx, ty).multiply(self.tlm);
                self.tm = self.tlm;
            }
            b"TD" if operands.len() >= 2 => {
                let n = operands.len();
                let tx = operands[n - 2].as_f64().unwrap_or(0.0);
                let ty = operands[n - 1].as_f64().unwrap_or(0.0);
                self.leading = -ty;
                self.tlm = Matrix::translate(tx, ty).multiply(self.tlm);
                self.tm = self.tlm;
            }
            b"Tm" if operands.len() >= 6 => {
                let n = operands.len();
                let m = Matrix([
                    operands[n - 6].as_f64().unwrap_or(1.0),
                    operands[n - 5].as_f64().unwrap_or(0.0),
                    operands[n - 4].as_f64().unwrap_or(0.0),
                    operands[n - 3].as_f64().unwrap_or(1.0),
                    operands[n - 2].as_f64().unwrap_or(0.0),
                    operands[n - 1].as_f64().unwrap_or(0.0),
                ]);
                self.tm = m;
                self.tlm = m;
            }
            b"T*" => {
                self.tlm = Matrix::translate(0.0, -self.leading).multiply(self.tlm);
                self.tm = self.tlm;
            }
            b"Tj" => {
                if let Some(PdfObj::Str(bytes)) = operands.last() {
                    self.emit_bytes(bytes, fonts);
                }
            }
            b"'" => {
                self.tlm = Matrix::translate(0.0, -self.leading).multiply(self.tlm);
                self.tm = self.tlm;
                if let Some(PdfObj::Str(bytes)) = operands.last() {
                    self.emit_bytes(bytes, fonts);
                }
            }
            b"\"" if operands.len() >= 3 => {
                self.tlm = Matrix::translate(0.0, -self.leading).multiply(self.tlm);
                self.tm = self.tlm;
                if let Some(PdfObj::Str(bytes)) = operands.last() {
                    self.emit_bytes(bytes, fonts);
                }
            }
            b"TJ" => {
                if let Some(PdfObj::Array(arr)) = operands.last() {
                    let mut positioned = false;
                    for elem in arr {
                        match elem {
                            PdfObj::Str(bytes) => {
                                if !positioned {
                                    self.position_before_text();
                                    positioned = true;
                                }
                                let decoded = self.decode_with_current_font(bytes, fonts);
                                self.push_decoded(&decoded);
                            }
                            PdfObj::Int(n)
                                if (*n as f64) < -180.0
                                    && !self.out.is_empty()
                                    && !self.out.ends_with([' ', '\n', '\t']) =>
                            {
                                self.out.push(' ');
                            }
                            PdfObj::Real(r)
                                if *r < -180.0
                                    && !self.out.is_empty()
                                    && !self.out.ends_with([' ', '\n', '\t']) =>
                            {
                                self.out.push(' ');
                            }
                            _ => {}
                        }
                    }
                    if positioned {
                        self.record_current_position();
                    }
                }
            }
            _ => {}
        }
    }

    fn effective_scale(&self) -> f64 {
        let trm = self.tm.multiply(self.ctm);
        let sy = (trm.0[2].hypot(trm.0[3])).max(0.01);
        (self.font_size * sy).clamp(4.0, 200.0)
    }

    fn current_xy(&self) -> (f64, f64) {
        let trm = self.tm.multiply(self.ctm);
        (trm.0[4], trm.0[5])
    }

    fn position_before_text(&mut self) {
        let (x, y) = self.current_xy();
        let scale = self.effective_scale();
        if let Some(prev_y) = self.last_y {
            let dy = (y - prev_y).abs();
            if dy > scale * 0.35 {
                if !self.out.is_empty() && !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
            } else if let Some(prev_x) = self.last_x {
                let dx = x - prev_x;
                if dx > scale * 0.2
                    && !self.out.is_empty()
                    && !self.out.ends_with([' ', '\n', '\t'])
                {
                    self.out.push(' ');
                }
            }
        }
    }

    fn record_current_position(&mut self) {
        let (x, y) = self.current_xy();
        self.last_x = Some(x);
        self.last_y = Some(y);
    }

    fn emit_bytes(&mut self, bytes: &[u8], fonts: &HashMap<String, FontDecoder>) {
        if bytes.is_empty() {
            return;
        }
        self.position_before_text();
        let decoded = self.decode_with_current_font(bytes, fonts);
        self.push_decoded(&decoded);
        self.record_current_position();
    }

    fn decode_with_current_font(
        &self,
        bytes: &[u8],
        fonts: &HashMap<String, FontDecoder>,
    ) -> String {
        if let Some(font) = fonts.get(&self.font_name) {
            font.decode(bytes)
        } else {
            decode_winansi_bytes(bytes)
        }
    }

    fn push_decoded(&mut self, text: &str) {
        for ch in text.chars() {
            if ch == '\0' {
                continue;
            }
            if ch == '\r' {
                continue;
            }
            if ch.is_control() && ch != '\n' && ch != '\t' {
                self.out.push(' ');
            } else {
                self.out.push(ch);
            }
        }
    }

    fn finish(self) -> String {
        let mut lines = Vec::new();
        let mut blank_run = 0usize;
        for raw_line in self.out.lines() {
            let trimmed = raw_line.trim_end();
            if trimmed.is_empty() {
                blank_run += 1;
                if blank_run <= 1 && !lines.is_empty() {
                    lines.push(String::new());
                }
            } else {
                blank_run = 0;
                lines.push(trimmed.to_owned());
            }
        }
        lines.join("\n")
    }
}

// ============================================================================
// Font Decoding (/ToUnicode CMap, Standard Encodings, Differences)
// ============================================================================

#[derive(Default, Clone, Copy)]
enum BaseEncoding {
    #[default]
    WinAnsi,
    MacRoman,
    PdfDoc,
}

impl BaseEncoding {
    fn from_name(name: &str) -> Self {
        match name {
            "MacRomanEncoding" => Self::MacRoman,
            "PDFDocEncoding" => Self::PdfDoc,
            _ => Self::WinAnsi,
        }
    }
}

#[derive(Clone, Default)]
struct FontDecoder {
    base_encoding: BaseEncoding,
    differences: HashMap<u8, String>,
    to_unicode_1: HashMap<u8, String>,
    to_unicode_2: HashMap<u16, String>,
    is_two_byte: bool,
}

impl FontDecoder {
    fn decode(&self, bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len());
        let use_two_byte = self.is_two_byte || !self.to_unicode_2.is_empty();
        if use_two_byte && bytes.len() >= 2 {
            let mut i = 0;
            while i + 1 < bytes.len() {
                let code = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                if let Some(s) = self.to_unicode_2.get(&code) {
                    out.push_str(s);
                    i += 2;
                    continue;
                }
                if !self.to_unicode_1.is_empty() {
                    if let Some(s) = self.to_unicode_1.get(&bytes[i]) {
                        out.push_str(s);
                        i += 1;
                        continue;
                    }
                }
                if self.is_two_byte {
                    if let Some(ch) = char::from_u32(u32::from(code)) {
                        if !ch.is_control() || ch == '\n' || ch == '\t' {
                            out.push(ch);
                        }
                    }
                    i += 2;
                } else {
                    self.decode_single_byte(bytes[i], &mut out);
                    i += 1;
                }
            }
            if i < bytes.len() {
                self.decode_single_byte(bytes[i], &mut out);
            }
            return out;
        }

        for &b in bytes {
            self.decode_single_byte(b, &mut out);
        }
        out
    }

    fn decode_single_byte(&self, b: u8, out: &mut String) {
        if let Some(s) = self.to_unicode_1.get(&b) {
            out.push_str(s);
        } else if let Some(s) = self.differences.get(&b) {
            out.push_str(s);
        } else {
            let ch = match self.base_encoding {
                BaseEncoding::WinAnsi => winansi_byte_to_char(b),
                BaseEncoding::MacRoman => macroman_byte_to_char(b),
                BaseEncoding::PdfDoc => pdfdoc_byte_to_char(b),
            };
            out.push(ch);
        }
    }

    fn parse_to_unicode(&mut self, cmap: &[u8]) {
        let mut pos = 0usize;
        let len = cmap.len();
        while pos < len {
            skip_ws_and_comments(cmap, &mut pos);
            if pos >= len {
                break;
            }
            if cmap[pos..].starts_with(b"beginbfchar") {
                pos += b"beginbfchar".len();
                while pos < len {
                    skip_ws_and_comments(cmap, &mut pos);
                    if cmap[pos..].starts_with(b"endbfchar") {
                        pos += b"endbfchar".len();
                        break;
                    }
                    let Some(PdfObj::Str(src)) = parse_object(cmap, &mut pos, 0) else {
                        pos += 1;
                        continue;
                    };
                    skip_ws_and_comments(cmap, &mut pos);
                    let Some(PdfObj::Str(dst)) = parse_object(cmap, &mut pos, 0) else {
                        continue;
                    };
                    let decoded = decode_utf16be(&dst);
                    self.insert_cmap_entry(&src, decoded);
                }
            } else if cmap[pos..].starts_with(b"beginbfrange") {
                pos += b"beginbfrange".len();
                while pos < len {
                    skip_ws_and_comments(cmap, &mut pos);
                    if cmap[pos..].starts_with(b"endbfrange") {
                        pos += b"endbfrange".len();
                        break;
                    }
                    let Some(PdfObj::Str(lo)) = parse_object(cmap, &mut pos, 0) else {
                        pos += 1;
                        continue;
                    };
                    skip_ws_and_comments(cmap, &mut pos);
                    let Some(PdfObj::Str(hi)) = parse_object(cmap, &mut pos, 0) else {
                        continue;
                    };
                    skip_ws_and_comments(cmap, &mut pos);
                    let Some(target) = parse_object(cmap, &mut pos, 0) else {
                        continue;
                    };
                    let lo_val = read_be_uint(&lo) as u32;
                    let hi_val = read_be_uint(&hi) as u32;
                    if hi_val < lo_val || hi_val - lo_val > MAX_BFRANGE_SPAN {
                        continue;
                    }
                    match target {
                        PdfObj::Str(dst_start) => {
                            let mut cur = dst_start;
                            for code in lo_val..=hi_val {
                                let key = encode_code_bytes(code, lo.len());
                                self.insert_cmap_entry(&key, decode_utf16be(&cur));
                                increment_be_bytes(&mut cur);
                            }
                        }
                        PdfObj::Array(arr) => {
                            for (offset, item) in arr.into_iter().enumerate() {
                                let code = lo_val + offset as u32;
                                if code > hi_val {
                                    break;
                                }
                                if let PdfObj::Str(dst) = item {
                                    let key = encode_code_bytes(code, lo.len());
                                    self.insert_cmap_entry(&key, decode_utf16be(&dst));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else {
                pos += 1;
            }
        }
    }

    fn insert_cmap_entry(&mut self, src: &[u8], decoded: String) {
        if decoded.is_empty() {
            return;
        }
        match src.len() {
            1 => {
                self.to_unicode_1.insert(src[0], decoded);
            }
            2 => {
                let code = u16::from_be_bytes([src[0], src[1]]);
                self.to_unicode_2.insert(code, decoded);
            }
            _ => {}
        }
    }
}

fn encode_code_bytes(code: u32, width: usize) -> Vec<u8> {
    match width {
        1 => vec![code as u8],
        2 => (code as u16).to_be_bytes().to_vec(),
        _ => code.to_be_bytes().to_vec(),
    }
}

fn increment_be_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut().rev() {
        let (next, carry) = b.overflowing_add(1);
        *b = next;
        if !carry {
            break;
        }
    }
}

fn decode_utf16be(bytes: &[u8]) -> String {
    if bytes.len() == 1 {
        return char::from(bytes[0]).to_string();
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_be_bytes(c))
        .collect();
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16be(&bytes[2..]);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    bytes.iter().map(|&b| pdfdoc_byte_to_char(b)).collect()
}

fn decode_winansi_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| winansi_byte_to_char(b)).collect()
}

fn winansi_byte_to_char(b: u8) -> char {
    match b {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        _ => char::from(b),
    }
}

fn pdfdoc_byte_to_char(b: u8) -> char {
    match b {
        0x80 => '•',
        0x81 => '†',
        0x82 => '‡',
        0x83 => '…',
        0x84 => '—',
        0x85 => '–',
        0x86 => 'ƒ',
        0x8B => '‹',
        0x8C => '›',
        0x8D => '−',
        0x8F => '„',
        0x90 => '“',
        0x91 => '”',
        0x92 => '‘',
        0x93 => '’',
        0x94 => '‚',
        0x95 => '™',
        0x9C => 'Œ',
        0x9D => 'Š',
        0x9E => 'Ÿ',
        0x9F => 'Ž',
        0xA0 => '€',
        _ => char::from(b),
    }
}

fn macroman_byte_to_char(b: u8) -> char {
    match b {
        0xA5 => '•',
        0xD0 => '–',
        0xD1 => '—',
        0xD2 => '“',
        0xD3 => '”',
        0xD4 => '‘',
        0xD5 => '’',
        0xC9 => '…',
        0xB5 => 'µ',
        0xBD => 'Ω',
        0xB1 => '±',
        0xA1 => '°',
        _ => char::from(b),
    }
}

fn glyph_name_to_str(name: &str) -> Option<&'static str> {
    Some(match name {
        "space" | "nbspace" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" => "-",
        "minus" => "−",
        "period" => ".",
        "slash" => "/",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "underscore" => "_",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",
        "endash" => "–",
        "emdash" => "—",
        "quoteleft" => "‘",
        "quoteright" => "’",
        "quotedblleft" => "“",
        "quotedblright" => "”",
        "bullet" => "•",
        "ellipsis" => "…",
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "mu" | "micro" => "µ",
        "Omega" | "Ohm" => "Ω",
        "plusminus" => "±",
        "degree" => "°",
        "multiply" => "×",
        "divide" => "÷",
        "lessequal" => "≤",
        "greaterequal" => "≥",
        "notequal" => "≠",
        "approxequal" => "≈",
        "infinity" => "∞",
        "Delta" => "Δ",
        "pi" => "π",
        "copyright" => "©",
        "registered" => "®",
        "trademark" => "™",
        "Euro" => "€",
        _ => return None,
    })
}

// ============================================================================
// Stream Filter Decoders
// ============================================================================

fn flate_decode_bounded(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoder = ZlibDecoder::new(data).take((MAX_STREAM_BYTES + 1) as u64);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|_| "corrupt FlateDecode PDF stream".to_owned())?;
    if out.len() > MAX_STREAM_BYTES {
        return Err("decompressed PDF stream exceeds 16 MiB safety limit".into());
    }
    Ok(out)
}

fn apply_predictor(
    data: Vec<u8>,
    parms: Option<&BTreeMap<String, PdfObj>>,
) -> Result<Vec<u8>, String> {
    let Some(dict) = parms else {
        return Ok(data);
    };
    let predictor = dict.get("Predictor").and_then(PdfObj::as_int).unwrap_or(1);
    if predictor <= 1 {
        return Ok(data);
    }
    let columns = dict
        .get("Columns")
        .and_then(PdfObj::as_int)
        .unwrap_or(1)
        .clamp(1, 1_000_000) as usize;
    let colors = dict
        .get("Colors")
        .and_then(PdfObj::as_int)
        .unwrap_or(1)
        .clamp(1, 32) as usize;
    let bpc = dict
        .get("BitsPerComponent")
        .and_then(PdfObj::as_int)
        .unwrap_or(8)
        .clamp(1, 16) as usize;

    let row_bytes = (columns * colors * bpc).div_ceil(8);
    let bpp = (colors * bpc).div_ceil(8).max(1);
    if row_bytes == 0 || row_bytes > MAX_STREAM_BYTES {
        return Err("invalid PDF predictor row width".into());
    }

    if predictor == 2 {
        // TIFF Predictor 2 (horizontal differencing, 8-bit)
        let mut out = data;
        for row in out.chunks_mut(row_bytes) {
            for i in bpp..row.len() {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        return Ok(out);
    }

    if (10..=15).contains(&predictor) {
        let stride = row_bytes + 1;
        let mut out = Vec::with_capacity(data.len());
        let mut prev = vec![0u8; row_bytes];
        for chunk in data.chunks(stride) {
            if chunk.len() < 2 {
                break;
            }
            let filter_type = chunk[0];
            let src = &chunk[1..];
            let mut cur = vec![0u8; src.len()];
            for i in 0..src.len() {
                let left = if i >= bpp { cur[i - bpp] } else { 0 };
                let up = prev.get(i).copied().unwrap_or(0);
                let up_left = if i >= bpp {
                    prev.get(i - bpp).copied().unwrap_or(0)
                } else {
                    0
                };
                cur[i] = match filter_type {
                    0 => src[i],
                    1 => src[i].wrapping_add(left),
                    2 => src[i].wrapping_add(up),
                    3 => src[i].wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                    4 => src[i].wrapping_add(paeth_predictor(left, up, up_left)),
                    _ => src[i],
                };
            }
            if out.len() + cur.len() > MAX_STREAM_BYTES {
                return Err("predicted PDF stream exceeds 16 MiB safety limit".into());
            }
            out.extend_from_slice(&cur);
            prev.clear();
            prev.extend_from_slice(&cur);
        }
        return Ok(out);
    }

    Ok(data)
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let ai = i32::from(a);
    let bi = i32::from(b);
    let ci = i32::from(c);
    let p = ai + bi - ci;
    let pa = (p - ai).abs();
    let pb = (p - bi).abs();
    let pc = (p - ci).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn ascii_hex_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut hi: Option<u8> = None;
    for &b in data {
        if b == b'>' {
            break;
        }
        if let Some(nib) = hex_val(b) {
            if let Some(h) = hi.take() {
                out.push((h << 4) | nib);
            } else {
                hi = Some(nib);
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

fn ascii85_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b == b'~' && data.get(i) == Some(&b'>') {
            break;
        }
        if is_pdf_ws(b) {
            continue;
        }
        if b == b'z' && count == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if (b'!'..=b'u').contains(&b) {
            group[count] = u32::from(b - b'!');
            count += 1;
            if count == 5 {
                let mut val: u64 = 0;
                for &g in &group {
                    val = val * 85 + u64::from(g);
                }
                if let Ok(v32) = u32::try_from(val) {
                    out.extend_from_slice(&v32.to_be_bytes());
                }
                count = 0;
            }
        }
    }
    if count >= 2 {
        for slot in &mut group[count..5] {
            *slot = 84;
        }
        let mut val: u64 = 0;
        for &g in &group {
            val = val * 85 + u64::from(g);
        }
        if let Ok(v32) = u32::try_from(val) {
            out.extend_from_slice(&v32.to_be_bytes()[..count - 1]);
        }
    }
    out
}

fn run_length_decode(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let len_byte = data[i];
        i += 1;
        if len_byte == 128 {
            break;
        } else if len_byte < 128 {
            let count = usize::from(len_byte) + 1;
            let end = (i + count).min(data.len());
            if out.len() + (end - i) > MAX_STREAM_BYTES {
                return Err("RunLengthDecode stream exceeds 16 MiB safety limit".into());
            }
            out.extend_from_slice(&data[i..end]);
            i = end;
        } else {
            let count = 257 - usize::from(len_byte);
            let Some(&val) = data.get(i) else {
                break;
            };
            i += 1;
            if out.len() + count > MAX_STREAM_BYTES {
                return Err("RunLengthDecode stream exceeds 16 MiB safety limit".into());
            }
            out.resize(out.len() + count, val);
        }
    }
    Ok(out)
}

// ============================================================================
// Low-Level PDF Object Lexer & Parser
// ============================================================================

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn skip_spaces_only(data: &[u8], pos: &mut usize) {
    while *pos < data.len() && (data[*pos] == b' ' || data[*pos] == b'\t') {
        *pos += 1;
    }
}

fn skip_ws_and_comments(data: &[u8], pos: &mut usize) {
    let len = data.len();
    while *pos < len {
        let b = data[*pos];
        if is_pdf_ws(b) {
            *pos += 1;
        } else if b == b'%' {
            *pos += 1;
            while *pos < len && data[*pos] != b'\n' && data[*pos] != b'\r' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn parse_usize(data: &[u8], pos: &mut usize) -> Option<usize> {
    let start = *pos;
    let mut val: usize = 0;
    while *pos < data.len() && data[*pos].is_ascii_digit() {
        val = val
            .checked_mul(10)?
            .checked_add(usize::from(data[*pos] - b'0'))?;
        *pos += 1;
    }
    if *pos == start {
        None
    } else {
        Some(val)
    }
}

fn parse_indirect_object_at(data: &[u8], offset: usize) -> Option<PdfObj> {
    let mut pos = offset;
    skip_ws_and_comments(data, &mut pos);
    let _obj_num = parse_usize(data, &mut pos)?;
    skip_ws_and_comments(data, &mut pos);
    let _gen_num = parse_usize(data, &mut pos)?;
    skip_ws_and_comments(data, &mut pos);
    if !data[pos..].starts_with(b"obj") {
        return None;
    }
    pos += 3;
    let obj = parse_object(data, &mut pos, 0)?;
    if let PdfObj::Dict(dict) = obj {
        let saved = pos;
        skip_ws_and_comments(data, &mut pos);
        if data[pos..].starts_with(b"stream") {
            pos += 6;
            if data.get(pos) == Some(&b'\r') && data.get(pos + 1) == Some(&b'\n') {
                pos += 2;
            } else if data.get(pos) == Some(&b'\n') || data.get(pos) == Some(&b'\r') {
                pos += 1;
            }
            let data_start = pos;
            let mut data_end = None;
            if let Some(len) = dict
                .get("Length")
                .and_then(PdfObj::as_int)
                .and_then(|n| usize::try_from(n).ok())
            {
                if let Some(candidate_end) = data_start.checked_add(len) {
                    if candidate_end <= data.len() {
                        let mut check = candidate_end;
                        skip_ws_and_comments(data, &mut check);
                        if data[check..].starts_with(b"endstream") {
                            data_end = Some(candidate_end);
                        }
                    }
                }
            }
            let data_end = match data_end {
                Some(end) => end,
                None => {
                    let rel = find_subslice(&data[data_start..], b"endstream")?;
                    let mut end = data_start + rel;
                    if end > data_start && data[end - 1] == b'\n' {
                        end -= 1;
                        if end > data_start && data[end - 1] == b'\r' {
                            end -= 1;
                        }
                    }
                    end
                }
            };
            return Some(PdfObj::Stream {
                dict,
                data_start,
                data_end,
            });
        }
        let _ = saved;
        return Some(PdfObj::Dict(dict));
    }
    Some(obj)
}

fn parse_object(data: &[u8], pos: &mut usize, depth: usize) -> Option<PdfObj> {
    if depth > MAX_RESOLVE_DEPTH {
        return None;
    }
    skip_ws_and_comments(data, pos);
    let &b = data.get(*pos)?;
    match b {
        b'/' => Some(PdfObj::Name(parse_name(data, pos))),
        b'(' => Some(PdfObj::Str(parse_literal_string(data, pos))),
        b'<' => {
            if data.get(*pos + 1) == Some(&b'<') {
                parse_dict(data, pos, depth + 1)
            } else {
                Some(PdfObj::Str(parse_hex_string(data, pos)))
            }
        }
        b'[' => parse_array(data, pos, depth + 1),
        b'+' | b'-' | b'.' | b'0'..=b'9' => {
            let saved = *pos;
            let first = parse_number(data, pos)?;
            if let PdfObj::Int(obj_num) = first {
                if obj_num >= 0 {
                    let after_first = *pos;
                    skip_ws_and_comments(data, pos);
                    if let Some(PdfObj::Int(gen_num)) = parse_int_only(data, pos) {
                        if (0..=65535).contains(&gen_num) {
                            skip_ws_and_comments(data, pos);
                            if data.get(*pos) == Some(&b'R')
                                && data
                                    .get(*pos + 1)
                                    .is_none_or(|&n| is_pdf_ws(n) || is_pdf_delim(n))
                            {
                                *pos += 1;
                                return Some(PdfObj::Ref(obj_num as u32, gen_num as u16));
                            }
                        }
                    }
                    *pos = after_first;
                }
            }
            let _ = saved;
            Some(first)
        }
        b't' if data[*pos..].starts_with(b"true") => {
            *pos += 4;
            Some(PdfObj::Bool)
        }
        b'f' if data[*pos..].starts_with(b"false") => {
            *pos += 5;
            Some(PdfObj::Bool)
        }
        b'n' if data[*pos..].starts_with(b"null") => {
            *pos += 4;
            Some(PdfObj::Null)
        }
        _ => None,
    }
}

fn parse_name(data: &[u8], pos: &mut usize) -> String {
    *pos += 1; // skip '/'
    let mut bytes = Vec::new();
    while *pos < data.len() {
        let b = data[*pos];
        if is_pdf_ws(b) || is_pdf_delim(b) {
            break;
        }
        if b == b'#' && *pos + 2 < data.len() {
            if let (Some(h), Some(l)) = (hex_val(data[*pos + 1]), hex_val(data[*pos + 2])) {
                bytes.push((h << 4) | l);
                *pos += 3;
                continue;
            }
        }
        bytes.push(b);
        *pos += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parse_literal_string(data: &[u8], pos: &mut usize) -> Vec<u8> {
    *pos += 1; // skip '('
    let mut out = Vec::new();
    let mut parens = 1usize;
    while *pos < data.len() && parens > 0 {
        let b = data[*pos];
        *pos += 1;
        match b {
            b'(' => {
                parens += 1;
                out.push(b'(');
            }
            b')' => {
                parens -= 1;
                if parens > 0 {
                    out.push(b')');
                }
            }
            b'\\' => {
                let Some(&esc) = data.get(*pos) else {
                    break;
                };
                *pos += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0C),
                    b'(' => out.push(b'('),
                    b')' => out.push(b')'),
                    b'\\' => out.push(b'\\'),
                    b'\r' => {
                        if data.get(*pos) == Some(&b'\n') {
                            *pos += 1;
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val = u32::from(esc - b'0');
                        for _ in 0..2 {
                            if let Some(&d) = data.get(*pos) {
                                if (b'0'..=b'7').contains(&d) {
                                    val = val * 8 + u32::from(d - b'0');
                                    *pos += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn parse_hex_string(data: &[u8], pos: &mut usize) -> Vec<u8> {
    *pos += 1; // skip '<'
    let mut out = Vec::new();
    let mut hi: Option<u8> = None;
    while *pos < data.len() {
        let b = data[*pos];
        *pos += 1;
        if b == b'>' {
            break;
        }
        if let Some(nib) = hex_val(b) {
            if let Some(h) = hi.take() {
                out.push((h << 4) | nib);
            } else {
                hi = Some(nib);
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

fn parse_array(data: &[u8], pos: &mut usize, depth: usize) -> Option<PdfObj> {
    *pos += 1; // skip '['
    let mut items = Vec::new();
    while *pos < data.len() {
        skip_ws_and_comments(data, pos);
        if data.get(*pos) == Some(&b']') {
            *pos += 1;
            return Some(PdfObj::Array(items));
        }
        let before = *pos;
        if let Some(item) = parse_object(data, pos, depth) {
            items.push(item);
        } else if *pos == before {
            break;
        }
    }
    Some(PdfObj::Array(items))
}

fn parse_dict(data: &[u8], pos: &mut usize, depth: usize) -> Option<PdfObj> {
    *pos += 2; // skip '<<'
    let mut map = BTreeMap::new();
    while *pos < data.len() {
        skip_ws_and_comments(data, pos);
        if data[*pos..].starts_with(b">>") {
            *pos += 2;
            return Some(PdfObj::Dict(map));
        }
        if data.get(*pos) != Some(&b'/') {
            break;
        }
        let key = parse_name(data, pos);
        skip_ws_and_comments(data, pos);
        let Some(val) = parse_object(data, pos, depth) else {
            break;
        };
        map.insert(key, val);
    }
    Some(PdfObj::Dict(map))
}

fn parse_int_only(data: &[u8], pos: &mut usize) -> Option<PdfObj> {
    let start = *pos;
    if data.get(*pos) == Some(&b'+') || data.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    let digits_start = *pos;
    while *pos < data.len() && data[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == digits_start || data.get(*pos) == Some(&b'.') {
        *pos = start;
        return None;
    }
    let s = std::str::from_utf8(&data[start..*pos]).ok()?;
    s.parse::<i64>().ok().map(PdfObj::Int)
}

fn parse_number(data: &[u8], pos: &mut usize) -> Option<PdfObj> {
    let start = *pos;
    if data.get(*pos) == Some(&b'+') || data.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    let mut has_dot = false;
    let mut has_digit = false;
    while *pos < data.len() {
        let b = data[*pos];
        if b.is_ascii_digit() {
            has_digit = true;
            *pos += 1;
        } else if b == b'.' && !has_dot {
            has_dot = true;
            *pos += 1;
        } else {
            break;
        }
    }
    if !has_digit {
        *pos = start;
        return None;
    }
    let s = std::str::from_utf8(&data[start..*pos]).ok()?;
    if has_dot {
        s.parse::<f64>().ok().map(PdfObj::Real)
    } else {
        s.parse::<i64>()
            .ok()
            .map(PdfObj::Int)
            .or_else(|| s.parse::<f64>().ok().map(PdfObj::Real))
    }
}

fn skip_inline_image(data: &[u8], pos: &mut usize) {
    while *pos + 2 <= data.len() {
        if data[*pos..].starts_with(b"EI")
            && (*pos == 0 || is_pdf_ws(data[*pos - 1]))
            && data.get(*pos + 2).is_none_or(|&b| is_pdf_ws(b))
        {
            *pos += 2;
            return;
        }
        *pos += 1;
    }
    *pos = data.len();
}

fn read_be_uint(bytes: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in bytes {
        v = (v << 8) | u64::from(b);
    }
    v
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write as _;

    /// Build a minimal valid multi-page PDF with optional FlateDecode streams,
    /// `/Info` metadata, `/Outlines` bookmarks, and `/ToUnicode` CMap.
    fn build_test_pdf(
        pages_streams: &[(&[u8], bool)],
        title: Option<&str>,
        bookmarks: &[(&str, usize)],
        encrypted: bool,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");

        // Object numbering:
        // 1 = Catalog
        // 2 = Pages
        // 3 = Font (Helvetica with ToUnicode ref 4)
        // 4 = ToUnicode CMap
        // 5 = Info (optional)
        // 6 = Outlines root (optional)
        // Next: pairs of (Page, Content) for each page
        // Next: Outline items
        let page_base = 7u32;
        let outline_base = page_base + (pages_streams.len() as u32) * 2;

        let mut offsets: BTreeMap<u32, usize> = BTreeMap::new();

        let write_obj =
            |buf: &mut Vec<u8>, offsets: &mut BTreeMap<u32, usize>, id: u32, body: &[u8]| {
                offsets.insert(id, buf.len());
                let _ = writeln!(buf, "{id} 0 obj");
                buf.extend_from_slice(body);
                buf.extend_from_slice(b"\nendobj\n");
            };

        // 1: Catalog
        let outlines_field = if bookmarks.is_empty() {
            String::new()
        } else {
            " /Outlines 6 0 R".to_owned()
        };
        write_obj(
            &mut buf,
            &mut offsets,
            1,
            format!("<< /Type /Catalog /Pages 2 0 R{outlines_field} >>").as_bytes(),
        );

        // 2: Pages
        let kids: Vec<String> = (0..pages_streams.len())
            .map(|i| format!("{} 0 R", page_base + (i as u32) * 2))
            .collect();
        write_obj(
            &mut buf,
            &mut offsets,
            2,
            format!(
                "<< /Type /Pages /Count {} /Kids [{}] /Resources << /Font << /F1 3 0 R >> >> >>",
                pages_streams.len(),
                kids.join(" ")
            )
            .as_bytes(),
        );

        // 3: Font
        write_obj(
            &mut buf,
            &mut offsets,
            3,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 4 0 R >>",
        );

        // 4: ToUnicode CMap (maps 0x01 -> 'Ω' and 0x02..0x03 -> 'µ', '±')
        let cmap = b"/CIDInit /ProcSet findresource begin\n\
12 dict begin\n\
begincmap\n\
1 beginbfchar\n\
<01> <03A9>\n\
endbfchar\n\
1 beginbfrange\n\
<02> <03> [<00B5> <00B1>]\n\
endbfrange\n\
endcmap\n";
        let mut cmap_obj = Vec::new();
        let _ = write!(cmap_obj, "<< /Length {} >>\nstream\n", cmap.len());
        cmap_obj.extend_from_slice(cmap);
        cmap_obj.extend_from_slice(b"\nendstream");
        write_obj(&mut buf, &mut offsets, 4, &cmap_obj);

        // 5: Info
        if let Some(t) = title {
            write_obj(
                &mut buf,
                &mut offsets,
                5,
                format!("<< /Title ({t}) /Author (Hardware Team) >>").as_bytes(),
            );
        }

        // 6: Outlines root + items
        if !bookmarks.is_empty() {
            let first = outline_base;
            let last = outline_base + bookmarks.len() as u32 - 1;
            write_obj(
                &mut buf,
                &mut offsets,
                6,
                format!("<< /Type /Outlines /First {first} 0 R /Last {last} 0 R >>").as_bytes(),
            );
        }

        // Pages & Content streams
        for (i, (raw_stream, compress)) in pages_streams.iter().enumerate() {
            let page_id = page_base + (i as u32) * 2;
            let content_id = page_id + 1;
            write_obj(
                &mut buf,
                &mut offsets,
                page_id,
                format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_id} 0 R >>")
                    .as_bytes(),
            );

            let (encoded, filter) = if *compress {
                let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
                enc.write_all(raw_stream).unwrap();
                (enc.finish().unwrap(), " /Filter /FlateDecode")
            } else {
                (raw_stream.to_vec(), "")
            };
            let mut stream_obj = Vec::new();
            let _ = write!(
                stream_obj,
                "<< /Length {}{filter} >>\nstream\n",
                encoded.len()
            );
            stream_obj.extend_from_slice(&encoded);
            stream_obj.extend_from_slice(b"\nendstream");
            write_obj(&mut buf, &mut offsets, content_id, &stream_obj);
        }

        // Outline items
        for (idx, (label, target_page_idx)) in bookmarks.iter().enumerate() {
            let id = outline_base + idx as u32;
            let page_id = page_base + (*target_page_idx as u32) * 2;
            let next = if idx + 1 < bookmarks.len() {
                format!(" /Next {} 0 R", id + 1)
            } else {
                String::new()
            };
            write_obj(
                &mut buf,
                &mut offsets,
                id,
                format!("<< /Title ({label}) /Parent 6 0 R{next} /Dest [{page_id} 0 R /Fit] >>")
                    .as_bytes(),
            );
        }

        let max_id = offsets.keys().copied().max().unwrap_or(0);
        let xref_offset = buf.len();
        let _ = writeln!(buf, "xref\n0 {}", max_id + 1);
        buf.extend_from_slice(b"0000000000 65535 f \n");
        for id in 1..=max_id {
            if let Some(off) = offsets.get(&id) {
                let _ = writeln!(buf, "{off:010} 00000 n ");
            } else {
                buf.extend_from_slice(b"0000000000 65535 f \n");
            }
        }
        let info_ref = if title.is_some() { " /Info 5 0 R" } else { "" };
        let encrypt_ref = if encrypted {
            " /Encrypt << /V 1 /R 2 >>"
        } else {
            ""
        };
        let _ = write!(
            buf,
            "trailer\n<< /Size {} /Root 1 0 R{info_ref}{encrypt_ref} >>\nstartxref\n{xref_offset}\n%%EOF\n",
            max_id + 1
        );
        buf
    }

    #[test]
    fn inspect_read_and_search_extract_flate_tounicode_bookmarks_and_blank_pages() {
        let p1 = b"BT /F1 12 Tf 72 720 Td (Datasheet Overview) Tj 0 -18 Td (Impedance: 50 <01> tolerance <03>5%) Tj ET";
        let p1_hex = b"BT /F1 12 Tf 72 720 Td (Datasheet Overview) Tj 0 -18 Td [(Impedance: 50 ) <01> ( tolerance ) <03> (5%)] TJ ET";
        let _ = p1;
        let p2 = b"BT /F1 10 Tf 72 720 Td (SPI_CR1 Register) Tj 0 -14 Td (Offset 0x04 controls baud rate) Tj ET";
        let p3 = b"q 100 0 0 100 0 0 cm Q"; // Scanned / graphic-only page with no text

        let pdf = build_test_pdf(
            &[(p1_hex, true), (p2, true), (p3, false)],
            Some("ADC-9000 Datasheet"),
            &[("Overview", 0), ("SPI_CR1 Register", 1)],
            false,
        );

        // 1. inspect
        let inspected: Value = serde_json::from_str(
            &run_on_bytes("docs/adc9000.pdf", &pdf, &PdfOperation::Inspect).unwrap(),
        )
        .unwrap();
        assert_eq!(inspected["pdf_version"], "1.7");
        assert_eq!(inspected["pages"], 3);
        assert_eq!(inspected["metadata"]["title"], "ADC-9000 Datasheet");
        assert_eq!(inspected["outlines"][0]["title"], "Overview");
        assert_eq!(inspected["outlines"][0]["page"], 1);
        assert_eq!(inspected["outlines"][1]["title"], "SPI_CR1 Register");
        assert_eq!(inspected["outlines"][1]["page"], 2);
        assert!(inspected["preview_page_1"]
            .as_str()
            .unwrap()
            .contains("50 Ω tolerance ±5%"));

        // 2. read pages 1-3
        let read_out = run_on_bytes(
            "docs/adc9000.pdf",
            &pdf,
            &PdfOperation::Read {
                pages: "1-3".into(),
                max_chars: 20_000,
            },
        )
        .unwrap();
        assert!(read_out.contains("--- Page 1 of 3 ---"));
        assert!(read_out.contains("50 Ω tolerance ±5%"), "got:\n{read_out}");
        assert!(read_out.contains("--- Page 2 of 3 ---"));
        assert!(read_out.contains("SPI_CR1 Register"));
        assert!(read_out.contains("--- Page 3 of 3 ---"));
        assert!(read_out.contains("no extractable text; may be scanned or image-only"));

        // 3. search across all pages
        let searched: Value = serde_json::from_str(
            &run_on_bytes(
                "docs/adc9000.pdf",
                &pdf,
                &PdfOperation::Search {
                    query: "0x04".into(),
                    pages: None,
                    literal: true,
                    ignore_case: true,
                    limit: 10,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(searched["match_count"], 1);
        assert_eq!(searched["matches"][0]["page"], 2);
        assert!(searched["matches"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("Offset 0x04 controls baud rate"));
    }

    #[test]
    fn encrypted_pdfs_fail_closed_and_page_ranges_validate_strictly() {
        let p1 = b"BT /F1 12 Tf 72 720 Td (Secret) Tj ET";
        let encrypted_pdf = build_test_pdf(&[(p1, false)], None, &[], true);
        let err = run_on_bytes("secret.pdf", &encrypted_pdf, &PdfOperation::Inspect).unwrap_err();
        assert!(
            err.contains("encrypted PDFs are not supported"),
            "got: {err}"
        );

        // Page range validation
        assert_eq!(
            parse_page_spec("2,1-2,3", 5, Some(10)).unwrap(),
            vec![1, 2, 3]
        );
        assert!(parse_page_spec("0-2", 5, Some(10)).is_err());
        assert!(parse_page_spec("4-2", 5, Some(10)).is_err());
        assert!(parse_page_spec("9", 5, Some(10)).is_err());
        assert!(parse_page_spec("1-11", 20, Some(10)).is_err());
        assert!(parse_page_spec("all", 20, Some(10)).is_err());
        assert_eq!(parse_page_spec("all", 3, Some(10)).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn malformed_and_adversarial_pdfs_never_panic() {
        let cases: &[&[u8]] = &[
            b"",
            b"not a pdf at all",
            b"%PDF-1.7\nstartxref\n99999999\n%%EOF",
            b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 1 0 R >> endobj\ntrailer << /Root 1 0 R >>\nstartxref\n9\n%%EOF",
            b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [2 0 R] >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF",
            b"%PDF-1.7\n1 0 obj << /Filter /FlateDecode /Length 4 >>\nstream\n\xFF\xFF\xFF\xFF\nendstream\nendobj\n",
        ];
        for (i, raw) in cases.iter().enumerate() {
            let _ = run_on_bytes(&format!("bad_{i}.pdf"), raw, &PdfOperation::Inspect);
            let _ = run_on_bytes(
                &format!("bad_{i}.pdf"),
                raw,
                &PdfOperation::Read {
                    pages: "1".into(),
                    max_chars: 1000,
                },
            );
        }
    }

    #[test]
    fn pdf15_xref_stream_objstm_png_predictor_and_form_xobject_extract_cleanly() {
        // Build a PDF 1.5+ file where Catalog (1) and Pages (2) live inside a
        // FlateDecode compressed /ObjStm (5), referenced by a /Type /XRef stream (6)
        // encoded with PNG Up Predictor (12), and the page invokes a /Form XObject (4).
        let mut buf = Vec::new();
        buf.extend_from_slice(b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n");

        // Obj 3: Page (uncompressed, invokes Form XObject /Fm1)
        let off3 = buf.len();
        buf.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 4 0 R >> >> /Contents 7 0 R >>\nendobj\n",
        );

        // Obj 4: Form XObject with Differences encoding
        let form_stream = b"BT /F1 10 Tf 10 100 Td (Temp: 25\x80C) Tj ET";
        let off4 = buf.len();
        let _ = write!(
            buf,
            "4 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding << /BaseEncoding /WinAnsiEncoding /Differences [128 /degree] >> >> >> >> /Length {} >>\nstream\n",
            form_stream.len()
        );
        buf.extend_from_slice(form_stream);
        buf.extend_from_slice(b"\nendstream\nendobj\n");

        // Obj 7: Page content stream calling /Fm1 Do
        let page_stream = b"BT /F1 12 Tf 10 200 Td (Header) Tj ET\n/Fm1 Do\n";
        let off7 = buf.len();
        let _ = write!(
            buf,
            "7 0 obj\n<< /Length {} >>\nstream\n",
            page_stream.len()
        );
        buf.extend_from_slice(page_stream);
        buf.extend_from_slice(b"\nendstream\nendobj\n");

        // Obj 5: ObjStm holding obj 1 (Catalog) and obj 2 (Pages)
        let obj1_body = b"<< /Type /Catalog /Pages 2 0 R >>";
        let obj2_body = b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>";
        let header = format!("1 0 2 {} ", obj1_body.len() + 1);
        let first = header.len();
        let mut objstm_plain = Vec::new();
        objstm_plain.extend_from_slice(header.as_bytes());
        objstm_plain.extend_from_slice(obj1_body);
        objstm_plain.push(b' ');
        objstm_plain.extend_from_slice(obj2_body);
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&objstm_plain).unwrap();
        let objstm_comp = enc.finish().unwrap();
        let off5 = buf.len();
        let _ = write!(
            buf,
            "5 0 obj\n<< /Type /ObjStm /N 2 /First {first} /Filter /FlateDecode /Length {} >>\nstream\n",
            objstm_comp.len()
        );
        buf.extend_from_slice(&objstm_comp);
        buf.extend_from_slice(b"\nendstream\nendobj\n");

        // Obj 6: XRef stream with /W [1 2 1] and PNG Up predictor (Predictor=12, Columns=4)
        let off6 = buf.len();
        let rows: [[u8; 4]; 8] = [
            [0, 0, 0, 255],                                 // 0: free
            [2, 0, 5, 0],                                   // 1: compressed in objstm 5 idx 0
            [2, 0, 5, 1],                                   // 2: compressed in objstm 5 idx 1
            [1, (off3 >> 8) as u8, (off3 & 0xFF) as u8, 0], // 3: Page
            [1, (off4 >> 8) as u8, (off4 & 0xFF) as u8, 0], // 4: Form XObject
            [1, (off5 >> 8) as u8, (off5 & 0xFF) as u8, 0], // 5: ObjStm
            [1, (off6 >> 8) as u8, (off6 & 0xFF) as u8, 0], // 6: XRef stream
            [1, (off7 >> 8) as u8, (off7 & 0xFF) as u8, 0], // 7: Page content
        ];
        // Apply PNG Up encoding (filter byte 2, row - prev_row)
        let mut png_encoded = Vec::new();
        let mut prev = [0u8; 4];
        for row in &rows {
            png_encoded.push(2u8); // Up filter
            for i in 0..4 {
                png_encoded.push(row[i].wrapping_sub(prev[i]));
            }
            prev = *row;
        }
        let mut xenc = ZlibEncoder::new(Vec::new(), Compression::default());
        xenc.write_all(&png_encoded).unwrap();
        let xref_comp = xenc.finish().unwrap();
        let _ = write!(
            buf,
            "6 0 obj\n<< /Type /XRef /Size 8 /Root 1 0 R /W [1 2 1] /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 4 >> /Length {} >>\nstream\n",
            xref_comp.len()
        );
        buf.extend_from_slice(&xref_comp);
        buf.extend_from_slice(b"\nendstream\nendobj\n");
        let _ = write!(buf, "startxref\n{off6}\n%%EOF\n");

        let out = run_on_bytes(
            "modern.pdf",
            &buf,
            &PdfOperation::Read {
                pages: "1".into(),
                max_chars: 10_000,
            },
        )
        .unwrap();
        assert!(out.contains("Header"), "got:\n{out}");
        assert!(
            out.contains("Temp: 25°C"),
            "expected Form XObject + /Differences degree sign, got:\n{out}"
        );
    }
}
