//! Standalone pure-Rust PDF viewer CLI (`inspect`, `read`, `search`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod pdf;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use pdf::{run_on_bytes, PdfOperation, MAX_PDF_BYTES, MAX_READ_CHARS};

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
    #[command(subcommand)]
    pub command: Command,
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
    match dispatch(&cli.command) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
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
