//! Thin workspace-confined adapter exposing `ahi-tools-hdl` (and optionally
//! `ahi-tools-ip`) as the `inspect_hardware` builtin tool.

use std::io::Read;

use ahi_tools_hdl::{
    clock_domains, netlist_trace, param_matrix, parse_report, regmap_decode, regmap_lookup,
    scan_sv_source, waveform_diff, waveform_find, waveform_sample, waveform_signals, FindCondition,
    Radix, ReportTool, TraceDirection,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::helpers::Workspace;
use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, INSPECT_HARDWARE,
    INVALID,
};

const MAX_HDL_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    WaveformSignals,
    WaveformSample,
    WaveformFind,
    WaveformDiff,
    NetlistTrace,
    ClockDomains,
    ParamMatrix,
    RegmapLookup,
    RegmapDecode,
    ParseReport,
    SvUnits,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    operation: Operation,
    candidate_path: Option<String>,
    scope_filter: Option<String>,
    #[serde(default)]
    signals: Vec<String>,
    signal: Option<String>,
    clock_signal: Option<String>,
    start_time: Option<u64>,
    end_time: Option<u64>,
    radix: Option<Radix>,
    condition: Option<FindCondition>,
    module: Option<String>,
    direction: Option<TraceDirection>,
    max_depth: Option<usize>,
    query: Option<String>,
    register: Option<String>,
    raw_value: Option<String>,
    tool: Option<ReportTool>,
    limit: Option<usize>,
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema {
        name: INSPECT_HARDWARE,
        description: "Inspect HDL verification and synthesis artifacts without writing ad-hoc scripts. Supports VCD waveform signal listing/sampling/condition search/diffing, Yosys/Verilator netlist tracing/CDC/parameter inspection, CMSIS-SVD/YAML/JSON register lookup & bitfield decoding, Vivado/Quartus/Yosys/nextpnr timing & utilization reports, and SystemVerilog unit/dependency scanning.".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation", "path"],
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": [
                        "waveform_signals", "waveform_sample", "waveform_find", "waveform_diff",
                        "netlist_trace", "clock_domains", "param_matrix",
                        "regmap_lookup", "regmap_decode", "parse_report", "sv_units"
                    ]
                },
                "path": {"type": "string", "description": "Workspace-relative artifact path (.vcd, netlist .json, .svd/.yaml/.json regmap, timing/utilization report, or .sv/.v source). For waveform_diff this is the golden VCD."},
                "candidate_path": {"type": "string", "description": "Workspace-relative candidate VCD path for waveform_diff."},
                "scope_filter": {"type": "string", "description": "Optional hierarchical substring filter for waveform_signals."},
                "signals": {"type": "array", "items": {"type": "string"}, "description": "Signal names for waveform_sample / waveform_diff."},
                "signal": {"type": "string", "description": "Target signal name for waveform_find / netlist_trace."},
                "clock_signal": {"type": "string", "description": "Optional clock signal name for rising-edge cycle sampling in waveform_sample / waveform_diff."},
                "start_time": {"type": "integer", "minimum": 0},
                "end_time": {"type": "integer", "minimum": 0},
                "radix": {"description": "Formatting radix: \"hex\", \"bin\", \"unsigned\", \"signed\", or {\"fixed\":{\"frac_bits\":N}}."},
                "condition": {"type": "object", "description": "Search condition for waveform_find: {\"kind\":\"x_or_z\"|\"posedge\"|\"negedge\"|\"change\"} or {\"kind\":\"equals\",\"value\":\"0xff\"}."},
                "module": {"type": "string", "description": "Optional module name/filter for netlist_trace, clock_domains, or param_matrix."},
                "direction": {"type": "string", "enum": ["drivers", "loads", "both"]},
                "max_depth": {"type": "integer", "minimum": 1, "maximum": 16},
                "query": {"type": "string", "description": "Register name substring or hex address/offset for regmap_lookup."},
                "register": {"type": "string", "description": "Register name (e.g. PERIPH.REG) or address for regmap_decode."},
                "raw_value": {"type": "string", "description": "Raw hex/decimal register value for regmap_decode."},
                "tool": {"type": "string", "enum": ["vivado", "quartus", "yosys", "nextpnr", "unknown"]},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500}
            }
        }),
    }
}

pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    let mut raw = call.arguments.clone();
    let path = match raw.remove("path") {
        Some(Value::String(p)) => normalize_relative_path(&p)
            .filter(|p| !p.is_empty())
            .ok_or("path must be a workspace-relative file")?,
        _ => return Err("inspect_hardware requires a workspace-relative path"),
    };
    let mut query: Query = serde_json::from_value(Value::Object(raw)).map_err(|_| INVALID)?;
    if let Some(cand) = &mut query.candidate_path {
        *cand = normalize_relative_path(cand)
            .filter(|p| !p.is_empty())
            .ok_or("candidate_path must be a workspace-relative file")?;
    }
    match query.operation {
        Operation::WaveformSample => {
            if query.signals.is_empty() {
                return Err("waveform_sample requires at least one signal in `signals`");
            }
        }
        Operation::WaveformFind => {
            if query.signal.is_none() || query.condition.is_none() {
                return Err("waveform_find requires `signal` and `condition`");
            }
        }
        Operation::WaveformDiff => {
            if query.candidate_path.is_none() || query.signals.is_empty() {
                return Err("waveform_diff requires `candidate_path` and `signals`");
            }
        }
        Operation::NetlistTrace => {
            if query.signal.is_none() {
                return Err("netlist_trace requires `signal`");
            }
        }
        Operation::RegmapDecode => {
            if query.register.is_none() || query.raw_value.is_none() {
                return Err("regmap_decode requires `register` and `raw_value`");
            }
        }
        Operation::WaveformSignals
        | Operation::ClockDomains
        | Operation::ParamMatrix
        | Operation::RegmapLookup
        | Operation::ParseReport
        | Operation::SvUnits => {}
    }

    Ok(PreparedCall {
        tool: INSPECT_HARDWARE,
        path,
        arguments: Arguments::Hardware(Box::new(query)),
    })
}

fn read_text_bounded(workspace: &Workspace, rel_path: &str) -> Result<String, String> {
    let open = workspace.open_read(rel_path).map_err(str::to_owned)?;
    if open.size > MAX_HDL_FILE_BYTES {
        return Err("hardware artifact exceeds the 32 MiB size limit".to_owned());
    }
    let mut text = String::with_capacity(open.size.min(1024 * 1024) as usize);
    open.file
        .take(MAX_HDL_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| "cannot read UTF-8 hardware artifact".to_owned())?;
    if text.len() as u64 > MAX_HDL_FILE_BYTES {
        return Err("hardware artifact exceeds the 32 MiB size limit".to_owned());
    }
    Ok(text)
}

pub(super) fn run(workspace: &Workspace, path: &str, query: &Query) -> Result<String, String> {
    let value: Value = match query.operation {
        Operation::WaveformSignals => {
            let vcd = read_text_bounded(workspace, path)?;
            let report = waveform_signals(
                &vcd,
                query.scope_filter.as_deref(),
                query.limit.unwrap_or(100),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::WaveformSample => {
            let vcd = read_text_bounded(workspace, path)?;
            let report = waveform_sample(
                &vcd,
                &query.signals,
                query.start_time.unwrap_or(0),
                query.end_time,
                query.clock_signal.as_deref(),
                query.radix.unwrap_or_default(),
                query.limit.unwrap_or(64),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::WaveformFind => {
            let vcd = read_text_bounded(workspace, path)?;
            let sig = query
                .signal
                .as_deref()
                .ok_or_else(|| "missing signal".to_owned())?;
            let cond = query
                .condition
                .as_ref()
                .ok_or_else(|| "missing condition".to_owned())?;
            let report = waveform_find(
                &vcd,
                sig,
                cond,
                query.start_time.unwrap_or(0),
                query.limit.unwrap_or(32),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::WaveformDiff => {
            let golden = read_text_bounded(workspace, path)?;
            let cand_path = query
                .candidate_path
                .as_deref()
                .ok_or_else(|| "missing candidate_path".to_owned())?;
            let candidate = read_text_bounded(workspace, cand_path)?;
            let report = waveform_diff(
                &golden,
                &candidate,
                &query.signals,
                query.clock_signal.as_deref(),
                query.start_time.unwrap_or(0),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::NetlistTrace => {
            let json_text = read_text_bounded(workspace, path)?;
            let sig = query
                .signal
                .as_deref()
                .ok_or_else(|| "missing signal".to_owned())?;
            let report = netlist_trace(
                &json_text,
                query.module.as_deref(),
                sig,
                query.direction.unwrap_or_default(),
                query.max_depth.unwrap_or(4),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::ClockDomains => {
            let json_text = read_text_bounded(workspace, path)?;
            let report =
                clock_domains(&json_text, query.module.as_deref()).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::ParamMatrix => {
            let json_text = read_text_bounded(workspace, path)?;
            let report =
                param_matrix(&json_text, query.module.as_deref()).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::RegmapLookup => {
            let text = read_text_bounded(workspace, path)?;
            let report = regmap_lookup(
                &text,
                query.query.as_deref().unwrap_or(""),
                query.limit.unwrap_or(20),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::RegmapDecode => {
            let text = read_text_bounded(workspace, path)?;
            let reg = query
                .register
                .as_deref()
                .ok_or_else(|| "missing register".to_owned())?;
            let raw = query
                .raw_value
                .as_deref()
                .ok_or_else(|| "missing raw_value".to_owned())?;
            let report = regmap_decode(&text, reg, raw).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::ParseReport => {
            let text = read_text_bounded(workspace, path)?;
            let report = parse_report(&text, query.tool).map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        Operation::SvUnits => {
            let text = read_text_bounded(workspace, path)?;
            let report = scan_sv_source(&text);
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
    };

    let text = value.to_string();
    if text.len() > super::search_files::MAX_OUTPUT_BYTES {
        return Err("inspect_hardware output exceeds 64 KiB; narrow signals or limit".to_owned());
    }
    Ok(text)
}
