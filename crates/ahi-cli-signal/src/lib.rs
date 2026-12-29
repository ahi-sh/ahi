//! Standalone agent-friendly CLI for DSP captures, fixed-point checks,
//! and PCAP/bit-frame inspection backed by `ahi-tools-signal`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ahi_tools_signal::{
    check_fixed_point, compare_golden, compute_stats, decode_frame, diff_frames, fft_peaks,
    parse_capture, pcap_summary, BitFieldSpec, CaptureFormat, CrcParams, FixedPointRequest,
    HexParseOptions, LfsrParams,
};
use clap::{Args, Parser, Subcommand};

const MAX_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 30 * 1024;

#[derive(Parser)]
#[command(
    name = "ahi-signal",
    version,
    about = "Inspect DSP captures, FFT peaks, fixed-point checks, and PCAP/bit frames.",
    long_about = "Offline, read-only DSP and comms-frame inspection CLI.\n\
        Outputs compact JSON on stdout and actionable diagnostics on stderr.\n\
        Run `ahi-signal <subcommand> --help` for flags and examples.",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Compute RMS, peak, DC, Crest/PAPR, and saturation stats on a capture file.
    Stats(StatsArgs),
    /// Align a candidate capture to a golden reference and report lag, SQNR, and EVM.
    CompareGolden(CompareGoldenArgs),
    /// Compute Hann-windowed FFT peaks, SFDR, and SINAD on a capture file.
    FftPeaks(FftPeaksArgs),
    /// Check fixed-point bit growth, headroom, and quantization noise from JSON input.
    CheckFixedPoint(CheckFixedPointArgs),
    /// Summarize packets, protocols, and endpoints in a .pcap or .pcapng capture.
    PcapSummary(PcapSummaryArgs),
    /// Decode a hex frame with optional bitfields, CRC, and LFSR parameters.
    DecodeFrame(DecodeFrameArgs),
    /// Bit-level diff of expected vs actual hex frames with byte-swap/bit-slip detection.
    DiffFrames(DiffFramesArgs),
}

#[derive(Args)]
pub struct HexArgs {
    #[arg(long, help = "Hex sample bit width (1..=64)")]
    pub bit_width: Option<u8>,
    #[arg(long, help = "Hex sample fractional bits")]
    pub frac_bits: Option<u8>,
    #[arg(long, help = "Treat hex samples as signed")]
    pub signed: bool,
    #[arg(long, help = "Treat hex samples as interleaved I/Q")]
    pub interleaved_iq: bool,
}

impl HexArgs {
    fn to_options(&self) -> Option<HexParseOptions> {
        if self.bit_width.is_none()
            && self.frac_bits.is_none()
            && !self.signed
            && !self.interleaved_iq
        {
            return None;
        }
        let defaults = HexParseOptions::default();
        Some(HexParseOptions {
            bit_width: self.bit_width.unwrap_or(defaults.bit_width),
            frac_bits: self.frac_bits.unwrap_or(defaults.frac_bits),
            signed: self.signed,
            interleaved_iq: self.interleaved_iq,
        })
    }
}

#[derive(Args)]
pub struct StatsArgs {
    /// Capture file (.npy, .csv, .cf32, .cs16, .f32, .i16, .hex).
    pub path: PathBuf,
    /// Explicit capture format override (npy, csv, cf32, cs16, f32, i16, hex).
    #[arg(long)]
    pub format: Option<String>,
    /// Full-scale threshold for saturation counting.
    #[arg(long)]
    pub full_scale: Option<f64>,
    #[command(flatten)]
    pub hex: HexArgs,
}

#[derive(Args)]
pub struct CompareGoldenArgs {
    /// Golden reference capture file.
    pub golden: PathBuf,
    /// Candidate capture file.
    pub candidate: PathBuf,
    /// Explicit format for golden file.
    #[arg(long)]
    pub format: Option<String>,
    /// Explicit format for candidate file.
    #[arg(long)]
    pub candidate_format: Option<String>,
    /// Maximum integer lag search window (default 64, max 4096).
    #[arg(long, default_value_t = 64)]
    pub max_lag: usize,
    /// Absolute error tolerance for violation counting (default 1e-3).
    #[arg(long, default_value_t = 1e-3)]
    pub tol: f64,
    #[command(flatten)]
    pub hex: HexArgs,
}

#[derive(Args)]
pub struct FftPeaksArgs {
    /// Capture file.
    pub path: PathBuf,
    /// Explicit capture format override.
    #[arg(long)]
    pub format: Option<String>,
    /// Sample rate in Hz for frequency labeling.
    #[arg(long)]
    pub sample_rate_hz: f64,
    /// Power-of-two FFT size (16..=65536).
    #[arg(long)]
    pub nfft: Option<usize>,
    /// Number of spectral peaks to return (1..=32, default 8).
    #[arg(long, default_value_t = 8)]
    pub top_k: usize,
    #[command(flatten)]
    pub hex: HexArgs,
}

#[derive(Args)]
pub struct CheckFixedPointArgs {
    /// JSON object (or `@file.json` path) matching `FixedPointRequest`.
    #[arg(long, value_name = "JSON_OR_AT_FILE")]
    pub request: String,
}

#[derive(Args)]
pub struct PcapSummaryArgs {
    /// Path to .pcap or .pcapng file.
    pub path: PathBuf,
    /// Maximum flow/packet summary entries (default 20).
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
}

#[derive(Args)]
pub struct DecodeFrameArgs {
    /// Frame payload as hex string.
    #[arg(long)]
    pub hex: String,
    /// Optional JSON array of BitFieldSpec objects.
    #[arg(long)]
    pub fields_json: Option<String>,
    /// Optional JSON object of CrcParams.
    #[arg(long)]
    pub crc_json: Option<String>,
    /// Optional JSON object of LfsrParams.
    #[arg(long)]
    pub lfsr_json: Option<String>,
}

#[derive(Args)]
pub struct DiffFramesArgs {
    /// Expected frame as hex string.
    #[arg(long)]
    pub expected_hex: String,
    /// Actual frame as hex string.
    #[arg(long)]
    pub actual_hex: String,
}

pub fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(&cli.command) {
        Ok(json_out) => {
            println!("{json_out}");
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
        Command::Stats(args) => {
            let bytes = read_bounded(&args.path)?;
            let format = resolve_format(&args.path, args.format.as_deref())?;
            let capture =
                parse_capture(&bytes, format, args.hex.to_options()).map_err(|e| e.to_string())?;
            let report = compute_stats(&capture, args.full_scale).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::CompareGolden(args) => {
            if args.max_lag > 4096 {
                return Err("max-lag must be <= 4096".into());
            }
            let golden_bytes = read_bounded(&args.golden)?;
            let cand_bytes = read_bounded(&args.candidate)?;
            let hex = args.hex.to_options();
            let g_fmt = resolve_format(&args.golden, args.format.as_deref())?;
            let c_fmt = resolve_format(
                &args.candidate,
                args.candidate_format.as_deref().or(args.format.as_deref()),
            )?;
            let golden = parse_capture(&golden_bytes, g_fmt, hex).map_err(|e| e.to_string())?;
            let candidate = parse_capture(&cand_bytes, c_fmt, hex).map_err(|e| e.to_string())?;
            let report =
                compare_golden(&golden.samples, &candidate.samples, args.max_lag, args.tol)
                    .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::FftPeaks(args) => {
            if !(1..=32).contains(&args.top_k) {
                return Err("top-k must be between 1 and 32".into());
            }
            let bytes = read_bounded(&args.path)?;
            let format = resolve_format(&args.path, args.format.as_deref())?;
            let capture =
                parse_capture(&bytes, format, args.hex.to_options()).map_err(|e| e.to_string())?;
            let report = fft_peaks(&capture, args.sample_rate_hz, args.nfft, args.top_k)
                .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::CheckFixedPoint(args) => {
            let raw = if let Some(path) = args.request.strip_prefix('@') {
                let bytes = read_bounded(Path::new(path))?;
                String::from_utf8(bytes)
                    .map_err(|_| format!("`{path}` must be valid UTF-8 JSON"))?
            } else {
                args.request.clone()
            };
            let req: FixedPointRequest = serde_json::from_str(&raw)
                .map_err(|e| format!("invalid FixedPointRequest JSON: {e}"))?;
            let report = check_fixed_point(&req).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::PcapSummary(args) => {
            let bytes = read_bounded(&args.path)?;
            let summary = pcap_summary(&bytes, args.limit).map_err(|e| e.to_string())?;
            to_bounded_json(&summary)
        }
        Command::DecodeFrame(args) => {
            let fields: Vec<BitFieldSpec> = match &args.fields_json {
                Some(raw) => {
                    serde_json::from_str(raw).map_err(|e| format!("invalid --fields-json: {e}"))?
                }
                None => Vec::new(),
            };
            let crc: Option<CrcParams> = match &args.crc_json {
                Some(raw) => Some(
                    serde_json::from_str(raw).map_err(|e| format!("invalid --crc-json: {e}"))?,
                ),
                None => None,
            };
            let lfsr: Option<LfsrParams> = match &args.lfsr_json {
                Some(raw) => Some(
                    serde_json::from_str(raw).map_err(|e| format!("invalid --lfsr-json: {e}"))?,
                ),
                None => None,
            };
            let report = decode_frame(&args.hex, &fields, crc.as_ref(), lfsr.as_ref())
                .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::DiffFrames(args) => {
            let report =
                diff_frames(&args.expected_hex, &args.actual_hex).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
    }
}

fn resolve_format(path: &Path, explicit: Option<&str>) -> Result<CaptureFormat, String> {
    if let Some(name) = explicit {
        return serde_json::from_value(serde_json::Value::String(name.to_ascii_lowercase()))
            .map_err(|_| {
                format!(
                    "unsupported capture format `{name}` (expected npy, csv, cf32, cs16, f32, i16, hex)"
                )
            });
    }
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    CaptureFormat::from_extension(ext).ok_or_else(|| {
        format!(
            "cannot infer capture format from `{}`; pass --format <npy|csv|cf32|cs16|f32|i16|hex>",
            path.display()
        )
    })
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    if meta.len() > MAX_ARTIFACT_BYTES {
        return Err(format!(
            "`{}` exceeds {} MiB limit",
            path.display(),
            MAX_ARTIFACT_BYTES / (1024 * 1024)
        ));
    }
    let file =
        fs::File::open(path).map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if buf.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err(format!(
            "`{}` exceeds {} MiB limit",
            path.display(),
            MAX_ARTIFACT_BYTES / (1024 * 1024)
        ));
    }
    Ok(buf)
}

fn to_bounded_json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("failed to serialize JSON output: {e}"))?;
    if text.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "JSON output ({} bytes) exceeds {} byte limit; narrow --limit or --top-k",
            text.len(),
            MAX_OUTPUT_BYTES
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_and_diff_frames_produce_compact_json() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("tone.csv");
        fs::write(&csv, "0.0\n0.5\n1.0\n0.5\n0.0\n-0.5\n-1.0\n-0.5\n").unwrap();

        let stats_out = dispatch(&Command::Stats(StatsArgs {
            path: csv.clone(),
            format: None,
            full_scale: Some(1.0),
            hex: HexArgs {
                bit_width: None,
                frac_bits: None,
                signed: false,
                interleaved_iq: false,
            },
        }))
        .unwrap();
        assert!(stats_out.contains("\"count\": 8"), "{stats_out}");

        let diff_out = dispatch(&Command::DiffFrames(DiffFramesArgs {
            expected_hex: "deadbeef".into(),
            actual_hex: "deafbeef".into(),
        }))
        .unwrap();
        assert!(diff_out.contains("\"hamming_distance\""), "{diff_out}");
    }
}
