//! Standalone agent-friendly CLI for VCD waveforms, netlists/CDC,
//! register maps, synthesis reports, SystemVerilog units, and read-only IP
//! graph/check/emit inspection backed by `ahi-tools-hdl` and `ahi-tools-ip`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ahi_tools_hdl::{
    clock_domains, netlist_trace, param_matrix, parse_report, regmap_decode, regmap_lookup,
    scan_sv_source, waveform_diff, waveform_find, waveform_sample, waveform_signals, FindCondition,
    Radix, ReportTool, TraceDirection,
};
use clap::{Args, Parser, Subcommand};

const MAX_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 30 * 1024;

#[derive(Parser)]
#[command(
    name = "ahi-hdl",
    version,
    about = "Inspect VCD waveforms, netlists/CDC, register maps, reports, SV units, and IP graphs.",
    long_about = "Offline, read-only HDL and IP inspection CLI.\n\
        Outputs compact JSON on stdout and actionable diagnostics on stderr.\n\
        Run `ahi-hdl <subcommand> --help` for flags and examples.",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// List signals in a VCD waveform file.
    WaveformSignals(WaveformSignalsArgs),
    /// Sample selected signals from a VCD waveform file.
    WaveformSample(WaveformSampleArgs),
    /// Find timestamps where a VCD signal matches a condition.
    WaveformFind(WaveformFindArgs),
    /// Diff selected signals between golden and candidate VCD waveforms.
    WaveformDiff(WaveformDiffArgs),
    /// Trace fanin/fanout of a signal in a Yosys/Verilator JSON netlist.
    NetlistTrace(NetlistTraceArgs),
    /// Summarize clock domains and CDC crossings in a JSON netlist.
    ClockDomains(ModuleArgs),
    /// Summarize parameter values across modules in a JSON netlist.
    ParamMatrix(ModuleArgs),
    /// Search registers in a CMSIS-SVD, YAML, or JSON register map.
    RegmapLookup(RegmapLookupArgs),
    /// Decode a raw register value against a CMSIS-SVD, YAML, or JSON register map.
    RegmapDecode(RegmapDecodeArgs),
    /// Parse a Vivado, Quartus, Yosys, or nextpnr timing/utilization report.
    ParseReport(ParseReportArgs),
    /// Scan SystemVerilog/Verilog top-level modules, packages, interfaces, and imports.
    SvUnits(PathArgs),
    /// Inspect a resolved `ahi.ip.toml` dependency DAG (read-only).
    IpGraph(IpGraphArgs),
    /// Verify `ahi.ip.toml`, SV namespace collisions, and optional lockfile (read-only).
    IpCheck(IpCheckArgs),
    /// Preview an emitted build filelist/TCL for `ahi.ip.toml` (read-only).
    IpEmitPreview(IpEmitPreviewArgs),
}

#[derive(Args)]
pub struct PathArgs {
    pub path: PathBuf,
}

#[derive(Args)]
pub struct ModuleArgs {
    /// Netlist JSON file path.
    pub path: PathBuf,
    /// Optional module name filter.
    #[arg(long)]
    pub module: Option<String>,
}

#[derive(Args)]
pub struct WaveformSignalsArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub scope: Option<String>,
    #[arg(long, default_value_t = 100)]
    pub limit: usize,
}

#[derive(Args)]
pub struct WaveformSampleArgs {
    pub path: PathBuf,
    #[arg(long = "signal", required = true)]
    pub signals: Vec<String>,
    #[arg(long, default_value_t = 0)]
    pub start_time: u64,
    #[arg(long)]
    pub end_time: Option<u64>,
    #[arg(long)]
    pub clock_signal: Option<String>,
    #[arg(long, default_value = "hex")]
    pub radix: String,
    #[arg(long, default_value_t = 64)]
    pub limit: usize,
}

#[derive(Args)]
pub struct WaveformFindArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub signal: String,
    /// Condition JSON (e.g. `{"kind":"rising"}` or `{"kind":"equals","value":"1"}`).
    #[arg(long)]
    pub condition_json: String,
    #[arg(long, default_value_t = 0)]
    pub start_time: u64,
    #[arg(long, default_value_t = 32)]
    pub limit: usize,
}

#[derive(Args)]
pub struct WaveformDiffArgs {
    pub golden: PathBuf,
    pub candidate: PathBuf,
    #[arg(long = "signal")]
    pub signals: Vec<String>,
    #[arg(long)]
    pub clock_signal: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub start_time: u64,
}

#[derive(Args)]
pub struct NetlistTraceArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub module: Option<String>,
    #[arg(long)]
    pub signal: String,
    #[arg(long, default_value = "both")]
    pub direction: String,
    #[arg(long, default_value_t = 4)]
    pub max_depth: usize,
}

#[derive(Args)]
pub struct RegmapLookupArgs {
    pub path: PathBuf,
    #[arg(long, default_value = "")]
    pub query: String,
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
}

#[derive(Args)]
pub struct RegmapDecodeArgs {
    pub path: PathBuf,
    #[arg(long)]
    pub register: String,
    #[arg(long)]
    pub raw_value: String,
}

#[derive(Args)]
pub struct ParseReportArgs {
    pub path: PathBuf,
    /// Tool hint (vivado, quartus, yosys, nextpnr); auto-detected if omitted.
    #[arg(long)]
    pub tool: Option<String>,
}

#[derive(Args)]
pub struct IpGraphArgs {
    pub manifest: PathBuf,
    #[arg(long = "feature")]
    pub features: Vec<String>,
    #[arg(long)]
    pub sim: bool,
    #[arg(long)]
    pub formal: bool,
}

#[derive(Args)]
pub struct IpCheckArgs {
    pub manifest: PathBuf,
    #[arg(long)]
    pub lockfile: Option<PathBuf>,
    #[arg(long = "feature")]
    pub features: Vec<String>,
}

#[derive(Args)]
pub struct IpEmitPreviewArgs {
    pub manifest: PathBuf,
    #[arg(long, short = 't')]
    pub target: String,
    #[arg(long = "feature")]
    pub features: Vec<String>,
    #[arg(long)]
    pub sim: bool,
    #[arg(long)]
    pub formal: bool,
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
        Command::WaveformSignals(args) => {
            let vcd = read_text_bounded(&args.path)?;
            let report = waveform_signals(&vcd, args.scope.as_deref(), args.limit)
                .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::WaveformSample(args) => {
            let vcd = read_text_bounded(&args.path)?;
            let radix: Radix =
                serde_json::from_value(serde_json::Value::String(args.radix.to_ascii_lowercase()))
                    .map_err(|_| {
                        format!(
                            "invalid --radix `{}` (expected hex, bin, dec, udec, sdec)",
                            args.radix
                        )
                    })?;
            let report = waveform_sample(
                &vcd,
                &args.signals,
                args.start_time,
                args.end_time,
                args.clock_signal.as_deref(),
                radix,
                args.limit,
            )
            .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::WaveformFind(args) => {
            let vcd = read_text_bounded(&args.path)?;
            let condition: FindCondition = serde_json::from_str(&args.condition_json)
                .map_err(|e| format!("invalid --condition-json: {e}"))?;
            let report = waveform_find(&vcd, &args.signal, &condition, args.start_time, args.limit)
                .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::WaveformDiff(args) => {
            let golden = read_text_bounded(&args.golden)?;
            let candidate = read_text_bounded(&args.candidate)?;
            let report = waveform_diff(
                &golden,
                &candidate,
                &args.signals,
                args.clock_signal.as_deref(),
                args.start_time,
            )
            .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::NetlistTrace(args) => {
            let json_text = read_text_bounded(&args.path)?;
            let direction: TraceDirection = serde_json::from_value(serde_json::Value::String(
                args.direction.to_ascii_lowercase(),
            ))
            .map_err(|_| {
                format!(
                    "invalid --direction `{}` (expected fanin, fanout, both)",
                    args.direction
                )
            })?;
            let report = netlist_trace(
                &json_text,
                args.module.as_deref(),
                &args.signal,
                direction,
                args.max_depth,
            )
            .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::ClockDomains(args) => {
            let json_text = read_text_bounded(&args.path)?;
            let report =
                clock_domains(&json_text, args.module.as_deref()).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::ParamMatrix(args) => {
            let json_text = read_text_bounded(&args.path)?;
            let report =
                param_matrix(&json_text, args.module.as_deref()).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::RegmapLookup(args) => {
            let text = read_text_bounded(&args.path)?;
            let report =
                regmap_lookup(&text, &args.query, args.limit).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::RegmapDecode(args) => {
            let text = read_text_bounded(&args.path)?;
            let report =
                regmap_decode(&text, &args.register, &args.raw_value).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::ParseReport(args) => {
            let text = read_text_bounded(&args.path)?;
            let tool: Option<ReportTool> = match &args.tool {
                Some(t) => Some(
                    serde_json::from_value(serde_json::Value::String(t.to_ascii_lowercase()))
                        .map_err(|_| {
                            format!(
                                "invalid --tool `{t}` (expected vivado, quartus, yosys, nextpnr)"
                            )
                        })?,
                ),
                None => None,
            };
            let report = parse_report(&text, tool).map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::SvUnits(args) => {
            let text = read_text_bounded(&args.path)?;
            let report = scan_sv_source(&text);
            to_bounded_json(&report)
        }
        Command::IpGraph(args) => {
            let summary = ahi_tools_ip::ip_graph_in_root(
                &args.manifest,
                &args.features,
                args.sim,
                args.formal,
                None,
            )
            .map_err(|e| e.to_string())?;
            to_bounded_json(&summary)
        }
        Command::IpCheck(args) => {
            let report = ahi_tools_ip::ip_check_in_root(
                &args.manifest,
                &args.features,
                args.lockfile.as_deref(),
                None,
            )
            .map_err(|e| e.to_string())?;
            to_bounded_json(&report)
        }
        Command::IpEmitPreview(args) => {
            let target = ahi_ip::EmitTarget::parse(&args.target).ok_or_else(|| {
                format!(
                    "unknown emit target `{}` (expected verilator-f, icarus-f, yosys-ys, vivado-tcl, quartus-tcl, compile-ip-json)",
                    args.target
                )
            })?;
            let emitted = ahi_tools_ip::ip_emit_preview_in_root(
                &args.manifest,
                target,
                &args.features,
                args.sim,
                args.formal,
                None,
            )
            .map_err(|e| e.to_string())?;
            to_bounded_json(&emitted)
        }
    }
}

fn read_text_bounded(path: &Path) -> Result<String, String> {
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
    String::from_utf8(buf).map_err(|_| format!("`{}` must be valid UTF-8 text", path.display()))
}

fn to_bounded_json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("failed to serialize JSON output: {e}"))?;
    if text.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "JSON output ({} bytes) exceeds {} byte limit; narrow --signal or --limit",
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
    fn sv_units_scans_systemverilog_module() {
        let dir = tempfile::tempdir().unwrap();
        let sv = dir.path().join("top.sv");
        fs::write(&sv, "module dsp_top(input logic clk); endmodule\n").unwrap();
        let out = dispatch(&Command::SvUnits(PathArgs { path: sv })).unwrap();
        assert!(out.contains("dsp_top"), "{out}");
    }
}
