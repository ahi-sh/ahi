//! Standalone pure-Rust PDF viewer CLI (`inspect`, `read`, `search`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod pdf;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, CommandFactory, Parser, Subcommand};
use pdf::{run_on_bytes, PdfOperation, MAX_PDF_BYTES, MAX_READ_CHARS};

/// Declarative `ahi-tool` Interface v1 (`version: 2`) pack manifest emitted by
/// `ahi-pdf --ahi-manifest`. Kept identical to `examples/clis/ahi-pdf.yaml`.
pub const AHI_MANIFEST: &str = r#"version: 2
name: ahi-pdf
program: ahi-pdf
summary: Inspect, read, and search local PDF datasheets, manuals, and reports by 1-based physical pages
introspect: true
output_protocol: envelope_v1
read_only:
  - inspect
  - read
  - search
ask: []
deny: []
working_dirs:
  - .
tools:
  - name: pdf_inspect
    label: Inspect PDF
    description: Show metadata, 1-based physical page count, bookmark outline, and page-1 preview of a local PDF file.
    prompt_snippet: Call pdf_inspect before pdf_read or pdf_search to learn physical page count and outline.
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path]
      properties:
        path:
          type: string
          format: workspace_path
          description: Workspace-relative path to the local PDF file.
    argv: [inspect, "{path}"]
  - name: pdf_read
    label: Read PDF pages
    description: Extract bounded text from selected 1-based physical pages of a local PDF (default pages 1-3, max 10 pages per call).
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path]
      properties:
        path:
          type: string
          format: workspace_path
          description: Workspace-relative path to the local PDF file.
        pages:
          type: string
          description: 1-based page specification (e.g. "1-3", "1,5,8-10"; max 10 pages).
        max_chars:
          type: integer
          minimum: 1
          maximum: 60000
          description: Maximum extracted characters (default 20000, max 60000).
    argv:
      - read
      - "{path}"
      - { flag: "--pages", from: pages }
      - { flag: "--max-chars", from: max_chars }
  - name: pdf_search
    label: Search PDF
    description: Search 1-based physical pages of a local PDF by regex or literal query and return matching snippets.
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path, query]
      properties:
        path:
          type: string
          format: workspace_path
          description: Workspace-relative path to the local PDF file.
        query:
          type: string
          description: Search pattern (Rust regex by default, or literal when literal is true).
        pages:
          type: string
          description: Optional 1-based page range to restrict the search.
        literal:
          type: boolean
          description: Treat query as literal text rather than a regex.
        ignore_case:
          type: boolean
          description: Perform case-insensitive matching.
        limit:
          type: integer
          minimum: 1
          maximum: 100
          description: Maximum matching snippets to return (default 25, max 100).
    argv:
      - search
      - "{path}"
      - { flag: "--query", from: query }
      - { flag: "--pages", from: pages }
      - { flag: "--literal", from: literal }
      - { flag: "--ignore-case", from: ignore_case }
      - { flag: "--limit", from: limit }
"#;

#[derive(Parser)]
#[command(
    name = "ahi-pdf",
    version,
    about = "Read, inspect, and search local PDF files (datasheets, manuals, reports).",
    long_about = "Offline, pure-Rust read-only PDF viewer.\n\
        Uses 1-based physical page numbers, rejects encrypted PDFs fail-closed,\n\
        and caps file size (64 MiB), stream expansion (16 MiB), and output length.",
    arg_required_else_help = true
)]
pub struct Cli {
    /// Print the declarative ahi-tool Interface v1 pack manifest YAML and exit 0.
    #[arg(long = "ahi-manifest")]
    pub ahi_manifest: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Show PDF metadata, physical page count, bookmark outline, and page-1 preview.
    Inspect(InspectArgs),
    /// Extract bounded text from selected 1-based physical pages (default 1-3, max 10 pages).
    Read(ReadArgs),
    /// Search physical pages by literal or regex query and return matching snippets.
    Search(SearchArgs),
}

#[derive(Args)]
pub struct InspectArgs {
    /// Path to the local PDF file.
    pub path: PathBuf,
}

#[derive(Args)]
pub struct ReadArgs {
    /// Path to the local PDF file.
    pub path: PathBuf,
    /// 1-based page specification (e.g. `1-3`, `1,5,8-10`; max 10 pages).
    #[arg(long, default_value = "1-3")]
    pub pages: String,
    /// Maximum extracted characters (default 20000, max 60000).
    #[arg(long, default_value_t = 20_000)]
    pub max_chars: usize,
}

#[derive(Args)]
pub struct SearchArgs {
    /// Path to the local PDF file.
    pub path: PathBuf,
    /// Search pattern (regex by default, or literal with --literal).
    #[arg(long)]
    pub query: String,
    /// Optional 1-based page range to restrict search.
    #[arg(long)]
    pub pages: Option<String>,
    /// Treat --query as literal text rather than a regex.
    #[arg(long)]
    pub literal: bool,
    /// Case-insensitive matching.
    #[arg(long)]
    pub ignore_case: bool,
    /// Maximum matching snippets to return (1..=100, default 25).
    #[arg(long, default_value_t = 25)]
    pub limit: usize,
}

pub fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    if cli.ahi_manifest {
        print!("{AHI_MANIFEST}");
        return ExitCode::SUCCESS;
    }
    let Some(command) = &cli.command else {
        let _ = Cli::command().print_help();
        return ExitCode::from(2);
    };
    let use_envelope =
        std::env::var_os("AHI_TOOL_PROTOCOL").as_deref() == Some(std::ffi::OsStr::new("1"));
    match dispatch(command) {
        Ok(text) => {
            if use_envelope {
                println!("{}", format_envelope_v1(command, &text));
            } else {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

/// Format a successful result as an `ahi-tool` Interface v1 `envelope_v1` JSON object.
pub fn format_envelope_v1(command: &Command, content: &str) -> String {
    let lines = content.lines().count();
    let chars = content.chars().count();
    let (operation, path, extra) = match command {
        Command::Inspect(args) => (
            "inspect",
            args.path.display().to_string(),
            serde_json::json!({}),
        ),
        Command::Read(args) => (
            "read",
            args.path.display().to_string(),
            serde_json::json!({
                "pages": args.pages,
                "max_chars": args.max_chars,
            }),
        ),
        Command::Search(args) => (
            "search",
            args.path.display().to_string(),
            serde_json::json!({
                "query": args.query,
                "pages": args.pages,
                "literal": args.literal,
                "ignore_case": args.ignore_case,
                "limit": args.limit,
            }),
        ),
    };
    let summary = format!("pdf {operation} {path} ({lines} lines, {chars} chars)");
    let mut details = serde_json::json!({
        "operation": operation,
        "path": path,
        "lines": lines,
        "chars": chars,
    });
    if let (Some(dst), Some(src)) = (details.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    serde_json::json!({
        "version": 1,
        "content": content,
        "summary": summary,
        "details": details,
    })
    .to_string()
}

pub fn dispatch(command: &Command) -> Result<String, String> {
    match command {
        Command::Inspect(args) => {
            let bytes = read_pdf_bytes(&args.path)?;
            run_on_bytes(
                &args.path.display().to_string(),
                &bytes,
                &PdfOperation::Inspect,
            )
        }
        Command::Read(args) => {
            if !(1..=MAX_READ_CHARS).contains(&args.max_chars) {
                return Err(format!(
                    "--max-chars must be between 1 and {MAX_READ_CHARS}"
                ));
            }
            let bytes = read_pdf_bytes(&args.path)?;
            run_on_bytes(
                &args.path.display().to_string(),
                &bytes,
                &PdfOperation::Read {
                    pages: args.pages.clone(),
                    max_chars: args.max_chars,
                },
            )
        }
        Command::Search(args) => {
            if args.query.is_empty() {
                return Err("--query must not be empty".into());
            }
            if !(1..=100).contains(&args.limit) {
                return Err("--limit must be between 1 and 100".into());
            }
            let bytes = read_pdf_bytes(&args.path)?;
            run_on_bytes(
                &args.path.display().to_string(),
                &bytes,
                &PdfOperation::Search {
                    query: args.query.clone(),
                    pages: args.pages.clone(),
                    literal: args.literal,
                    ignore_case: args.ignore_case,
                    limit: args.limit,
                },
            )
        }
    }
}

fn read_pdf_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    if meta.len() > MAX_PDF_BYTES {
        return Err("PDF file is larger than 64 MiB".into());
    }
    let file =
        fs::File::open(path).map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_PDF_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_PDF_BYTES {
        return Err("PDF file is larger than 64 MiB".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ahi_manifest_flag_parses_without_subcommand_and_emits_v2_manifest() {
        let cli = Cli::try_parse_from(["ahi-pdf", "--ahi-manifest"]).unwrap();
        assert!(cli.ahi_manifest);
        assert!(cli.command.is_none());
        assert!(AHI_MANIFEST.contains("version: 2"));
        assert!(AHI_MANIFEST.contains("output_protocol: envelope_v1"));
        assert!(AHI_MANIFEST.contains("name: pdf_inspect"));
        assert!(AHI_MANIFEST.contains("name: pdf_read"));
        assert!(AHI_MANIFEST.contains("name: pdf_search"));
    }

    #[test]
    fn envelope_v1_formats_valid_json_with_summary_and_details() {
        let cmd = Command::Read(ReadArgs {
            path: PathBuf::from("docs/spec.pdf"),
            pages: "1-2".into(),
            max_chars: 1000,
        });
        let raw = format_envelope_v1(&cmd, "Page 1 text\nPage 2 text");
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["version"], 1);
        assert_eq!(val["content"], "Page 1 text\nPage 2 text");
        assert!(val["summary"]
            .as_str()
            .unwrap()
            .contains("pdf read docs/spec.pdf"));
        assert_eq!(val["details"]["operation"], "read");
        assert_eq!(val["details"]["pages"], "1-2");
        assert_eq!(val["details"]["lines"], 2);
    }
}
