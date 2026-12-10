//! Thin workspace-confined adapter exposing `ahi-tools-signal` as the
//! `inspect_signal` builtin tool (behind Cargo feature `tools-signal`).

use std::io::Read;
use std::path::Path;

use ahi_tools_signal::{
    check_fixed_point, compare_golden, compute_stats, decode_frame, diff_frames, fft_peaks,
    parse_capture, pcap_summary, BitFieldSpec, CaptureFormat, CrcParams, FixedPointRequest,
    HexParseOptions, LfsrParams,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::helpers::Workspace;
use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, INSPECT_SIGNAL, INVALID,
};

const MAX_SIGNAL_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Stats,
    CompareGolden,
    FftPeaks,
    CheckFixedPoint,
    PcapSummary,
    DecodeFrame,
    DiffFrames,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    operation: Operation,
    format: Option<CaptureFormat>,
    candidate_path: Option<String>,
    candidate_format: Option<CaptureFormat>,
    hex_options: Option<HexParseOptions>,
    full_scale: Option<f64>,
    max_lag: Option<usize>,
    tol: Option<f64>,
    sample_rate_hz: Option<f64>,
    nfft: Option<usize>,
    top_k: Option<usize>,
    fixed_point: Option<FixedPointRequest>,
    limit: Option<usize>,
    hex: Option<String>,
    #[serde(default)]
    fields: Vec<BitFieldSpec>,
    crc: Option<CrcParams>,
    lfsr: Option<LfsrParams>,
    expected_hex: Option<String>,
    actual_hex: Option<String>,
}

impl Eq for Query {}

pub(super) fn schema() -> ToolSchema {
    ToolSchema {
        name: INSPECT_SIGNAL,
        description: "Inspect DSP captures, fixed-point filters, and comms frames without writing ad-hoc scripts. Supports .npy/.csv/.cf32/.cs16/.f32/.i16/.hex stats, golden-vs-candidate alignment (lag, SQNR, EVM), Hann-windowed FFT peak/SFDR/SINAD analysis, fixed-point bit-growth/quantization checks, .pcap/.pcapng summaries, bitfield/CRC/LFSR frame decoding, and bit-level frame diffing with byte-swap/bit-slip detection.".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation"],
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["stats", "compare_golden", "fft_peaks", "check_fixed_point", "pcap_summary", "decode_frame", "diff_frames"]
                },
                "path": {"type": "string", "description": "Workspace-relative capture file (.npy, .csv, .cf32, .cs16, .f32, .i16, .hex, .pcap, .pcapng). For compare_golden this is the golden reference file."},
                "format": {"type": "string", "enum": ["npy", "csv", "cf32", "cs16", "f32", "i16", "hex"]},
                "candidate_path": {"type": "string", "description": "Workspace-relative candidate capture file for compare_golden."},
                "candidate_format": {"type": "string", "enum": ["npy", "csv", "cf32", "cs16", "f32", "i16", "hex"]},
                "hex_options": {
                    "type": "object",
                    "properties": {
                        "bit_width": {"type": "integer", "minimum": 1, "maximum": 64},
                        "frac_bits": {"type": "integer", "minimum": 0, "maximum": 63},
                        "signed": {"type": "boolean"},
                        "interleaved_iq": {"type": "boolean"}
                    },
                    "additionalProperties": false
                },
                "full_scale": {"type": "number", "description": "Optional full-scale threshold for saturation counting in stats."},
                "max_lag": {"type": "integer", "minimum": 0, "maximum": 4096, "description": "Maximum integer lag search window for compare_golden (default 64)."},
                "tol": {"type": "number", "minimum": 0, "description": "Absolute error tolerance for compare_golden violation reporting (default 1e-3)."},
                "sample_rate_hz": {"type": "number", "description": "Sample rate in Hz for fft_peaks."},
                "nfft": {"type": "integer", "minimum": 16, "maximum": 65536, "description": "Power-of-two FFT size for fft_peaks."},
                "top_k": {"type": "integer", "minimum": 1, "maximum": 32, "description": "Number of spectral peaks to return (default 8)."},
                "fixed_point": {
                    "type": "object",
                    "description": "Fixed-point FIR/datapath specification for check_fixed_point.",
                    "properties": {
                        "input_int_bits": {"type": "integer", "minimum": 0, "maximum": 48},
                        "input_frac_bits": {"type": "integer", "minimum": 0, "maximum": 48},
                        "signed": {"type": "boolean"},
                        "coeff_int_bits": {"type": "integer", "minimum": 0, "maximum": 48},
                        "coeff_frac_bits": {"type": "integer", "minimum": 0, "maximum": 48},
                        "coeffs": {"type": "array", "items": {"type": "number"}, "minItems": 1},
                        "out_int_bits": {"type": "integer", "minimum": 0, "maximum": 48},
                        "out_frac_bits": {"type": "integer", "minimum": 0, "maximum": 48},
                        "eval_bins": {"type": "integer", "minimum": 16, "maximum": 2048}
                    },
                    "required": ["input_int_bits", "input_frac_bits", "signed", "coeff_int_bits", "coeff_frac_bits", "coeffs", "out_int_bits", "out_frac_bits"],
                    "additionalProperties": false
                },
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum packets to preview in pcap_summary (default 20)."},
                "hex": {"type": "string", "description": "Hex frame string for decode_frame."},
                "fields": {"type": "array", "description": "Bitfield specs for decode_frame.", "items": {"type": "object"}},
                "crc": {"type": "object", "description": "Parameterized CRC-8/16/32 check for decode_frame."},
                "lfsr": {"type": "object", "description": "Parameterized LFSR/PRBS check for decode_frame."},
                "expected_hex": {"type": "string", "description": "Expected hex frame for diff_frames."},
                "actual_hex": {"type": "string", "description": "Actual hex frame for diff_frames."}
            }
        }),
    }
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let mut raw = call.arguments.clone();
    let path = match raw.remove("path") {
        None => String::new(),
        Some(Value::String(p)) => normalize_relative_path(&p).ok_or(INVALID)?,
        _ => return Err(INVALID),
    };
    let mut query: Query = serde_json::from_value(Value::Object(raw)).map_err(|_| INVALID)?;
    if let Some(cand) = &mut query.candidate_path {
        *cand = normalize_relative_path(cand)
            .filter(|p| !p.is_empty())
            .ok_or("candidate_path must be a relative workspace file")?;
    }
    match query.operation {
        Operation::Stats | Operation::PcapSummary => {
            if path.is_empty() {
                return Err("operation requires a workspace-relative path");
            }
        }
        Operation::CompareGolden => {
            if path.is_empty() || query.candidate_path.is_none() {
                return Err("compare_golden requires path (golden) and candidate_path");
            }
        }
        Operation::FftPeaks => {
            if path.is_empty() || query.sample_rate_hz.is_none() {
                return Err("fft_peaks requires path and sample_rate_hz");
            }
        }
        Operation::CheckFixedPoint => {
            if query.fixed_point.is_none() {
                return Err("check_fixed_point requires fixed_point specification");
            }
        }
        Operation::DecodeFrame => {
            if query.hex.is_none() {
                return Err("decode_frame requires hex input");
            }
        }
        Operation::DiffFrames => {
            if query.expected_hex.is_none() || query.actual_hex.is_none() {
                return Err("diff_frames requires expected_hex and actual_hex");
            }
        }
    }
    Ok(PreparedCall {
        tool: INSPECT_SIGNAL,
        path,
        arguments: Arguments::Signal(Box::new(query)),
    })
}

fn read_bounded(workspace: &Workspace, rel_path: &str) -> Result<Vec<u8>, String> {
    let open = workspace.open_read(rel_path).map_err(str::to_owned)?;
    if open.size > MAX_SIGNAL_FILE_BYTES {
        return Err("signal file exceeds the 32 MiB size limit".to_owned());
    }
    let mut bytes = Vec::with_capacity(open.size as usize);
    open.file
        .take(MAX_SIGNAL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read signal file".to_owned())?;
    if bytes.len() as u64 > MAX_SIGNAL_FILE_BYTES {
        return Err("signal file exceeds the 32 MiB size limit".to_owned());
    }
    Ok(bytes)
}

fn resolve_format(
    rel_path: &str,
    explicit: Option<CaptureFormat>,
) -> Result<CaptureFormat, String> {
    if let Some(fmt) = explicit {
        return Ok(fmt);
    }
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    CaptureFormat::from_extension(ext).ok_or_else(|| {
        format!(
            "cannot infer capture format from extension `.{ext}`; pass `format` explicitly (npy, csv, cf32, cs16, f32, i16, hex)"
        )
    })
}

pub(super) fn run(workspace: &Workspace, path: &str, query: &Query) -> Result<String, String> {
    let value: Value = match query.operation {
        Operation::Stats => {
            let bytes = read_bounded(workspace, path)?;
            let fmt = resolve_format(path, query.format)?;
            let series =
                parse_capture(&bytes, fmt, query.hex_options).map_err(|e| e.to_string())?;
            let report = compute_stats(&series, query.full_scale).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::CompareGolden => {
            let cand_path = query
                .candidate_path
                .as_deref()
                .ok_or_else(|| "missing candidate_path".to_owned())?;
            let g_bytes = read_bounded(workspace, path)?;
            let c_bytes = read_bounded(workspace, cand_path)?;
            let g_fmt = resolve_format(path, query.format)?;
            let c_fmt = resolve_format(cand_path, query.candidate_format.or(query.format))?;
            let golden =
                parse_capture(&g_bytes, g_fmt, query.hex_options).map_err(|e| e.to_string())?;
            let candidate =
                parse_capture(&c_bytes, c_fmt, query.hex_options).map_err(|e| e.to_string())?;
            let report = compare_golden(
                &golden.samples,
                &candidate.samples,
                query.max_lag.unwrap_or(64),
                query.tol.unwrap_or(1e-3),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::FftPeaks => {
            let fs = query
                .sample_rate_hz
                .ok_or_else(|| "missing sample_rate_hz".to_owned())?;
            let bytes = read_bounded(workspace, path)?;
            let fmt = resolve_format(path, query.format)?;
            let series =
                parse_capture(&bytes, fmt, query.hex_options).map_err(|e| e.to_string())?;
            let report = fft_peaks(&series, fs, query.nfft, query.top_k.unwrap_or(8))
                .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::CheckFixedPoint => {
            let req = query
                .fixed_point
                .as_ref()
                .ok_or_else(|| "missing fixed_point".to_owned())?;
            let report = check_fixed_point(req).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::PcapSummary => {
            let bytes = read_bounded(workspace, path)?;
            let summary =
                pcap_summary(&bytes, query.limit.unwrap_or(20)).map_err(|e| e.to_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())?
        }
        Operation::DecodeFrame => {
            let hex = query
                .hex
                .as_deref()
                .ok_or_else(|| "missing hex".to_owned())?;
            let report = decode_frame(hex, &query.fields, query.crc.as_ref(), query.lfsr.as_ref())
                .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::DiffFrames => {
            let expected = query
                .expected_hex
                .as_deref()
                .ok_or_else(|| "missing expected_hex".to_owned())?;
            let actual = query
                .actual_hex
                .as_deref()
                .ok_or_else(|| "missing actual_hex".to_owned())?;
            let report = diff_frames(expected, actual).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
    };

    let text = value.to_string();
    if text.len() > super::search_files::MAX_OUTPUT_BYTES {
        return Err("inspect_signal output exceeds 64 KiB; reduce limit or tap count".to_owned());
    }
    Ok(text)
}
