//! Thin workspace-confined adapter exposing `ahi-tools-hdl` (and optionally
//! `ahi-tools-ip`) as the `inspect_hardware` builtin tool.

use ahi_tools_hdl::{
    clock_domains, netlist_trace, param_matrix, parse_report, regmap_decode, regmap_lookup,
    scan_sv_source, waveform_diff, waveform_find, waveform_sample, waveform_signals, FindCondition,
    Radix, ReportTool, TraceDirection,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::domain_adapter::{read_bounded_text, serialize_bounded_json};
use super::helpers::Workspace;
use super::{
    normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, INSPECT_HARDWARE,
    INVALID,
};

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
    #[cfg(feature = "tools-ip")]
    IpGraph,
    #[cfg(feature = "tools-ip")]
    IpCheck,
    #[cfg(feature = "tools-ip")]
    IpEmitPreview,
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
    #[cfg(feature = "tools-ip")]
    #[serde(default)]
    features: Vec<String>,
    #[cfg(feature = "tools-ip")]
    #[serde(default)]
    include_sim: bool,
    #[cfg(feature = "tools-ip")]
    #[serde(default)]
    include_formal: bool,
    #[cfg(feature = "tools-ip")]
    emit_target: Option<String>,
    #[cfg(feature = "tools-ip")]
    lockfile_path: Option<String>,
    /// Sibling `ahi.ip.lock` computed during `prepare` when `ip_check` omits
    /// `lockfile_path`, so `ActionPolicy` evaluates it before execution.
    #[cfg(feature = "tools-ip")]
    #[serde(skip)]
    implicit_lockfile_path: Option<String>,
}

impl Query {
    /// Additional workspace-relative paths read by this hardware operation
    /// beyond the primary `path` (e.g. `waveform_diff`'s `candidate_path` or
    /// `ip_check`'s explicit/sibling lockfile).
    pub(super) fn extra_policy_paths(&self) -> Vec<&str> {
        let mut paths = Vec::new();
        if let Some(cand) = self.candidate_path.as_deref() {
            paths.push(cand);
        }
        #[cfg(feature = "tools-ip")]
        if let Some(lock) = self
            .lockfile_path
            .as_deref()
            .or(self.implicit_lockfile_path.as_deref())
        {
            paths.push(lock);
        }
        paths
    }
}

pub(super) fn schema() -> ToolSchema {
    #[allow(unused_mut)]
    let mut ops = vec![
        "waveform_signals",
        "waveform_sample",
        "waveform_find",
        "waveform_diff",
        "netlist_trace",
        "clock_domains",
        "param_matrix",
        "regmap_lookup",
        "regmap_decode",
        "parse_report",
        "sv_units",
    ];
    #[allow(unused_mut)]
    let mut properties = json!({
        "operation": {"type": "string", "enum": ops},
        "path": {"type": "string", "description": "Workspace-relative artifact path (.vcd, netlist .json, .svd/.yaml/.json regmap, timing/utilization report, .sv/.v source, or ahi.ip.toml). For waveform_diff this is the golden VCD."},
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
    });
    #[cfg(feature = "tools-ip")]
    {
        ops.extend(["ip_graph", "ip_check", "ip_emit_preview"]);
        properties["operation"] = json!({"type": "string", "enum": ops});
        properties["features"] = json!({"type": "array", "items": {"type": "string"}, "description": "Optional IP manifest features for ip_graph / ip_check / ip_emit_preview."});
        properties["include_sim"] = json!({"type": "boolean", "description": "Include sim_only sources in ip_graph / ip_emit_preview."});
        properties["include_formal"] = json!({"type": "boolean", "description": "Include formal sources in ip_graph / ip_emit_preview."});
        properties["emit_target"] = json!({"type": "string", "enum": ["verilator-f", "icarus-f", "yosys-ys", "vivado-tcl", "quartus-tcl", "compile-ip-json"], "description": "Build artifact format for ip_emit_preview."});
        properties["lockfile_path"] = json!({"type": "string", "description": "Optional workspace-relative ahi.ip.lock path for ip_check."});
    }
    ToolSchema {
        name: INSPECT_HARDWARE,
        description: "Inspect HDL verification, synthesis, and IP core artifacts without writing ad-hoc scripts. Supports VCD waveform signal listing/sampling/condition search/diffing, Yosys/Verilator netlist tracing/CDC/parameter inspection, CMSIS-SVD/YAML/JSON register lookup & bitfield decoding, Vivado/Quartus/Yosys/nextpnr timing & utilization reports, SystemVerilog unit scanning, and read-only ahi.ip.toml graph/check/emit previews.".into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation", "path"],
            "properties": properties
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
    #[cfg(feature = "tools-ip")]
    if let Some(lock) = &mut query.lockfile_path {
        *lock = normalize_relative_path(lock)
            .filter(|p| !p.is_empty())
            .ok_or("lockfile_path must be a workspace-relative file")?;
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
        #[cfg(feature = "tools-ip")]
        Operation::IpEmitPreview => {
            if query
                .emit_target
                .as_deref()
                .and_then(ahi_ip::EmitTarget::parse)
                .is_none()
            {
                return Err(
                    "ip_emit_preview requires a valid `emit_target` (verilator-f, icarus-f, yosys-ys, vivado-tcl, quartus-tcl, compile-ip-json)",
                );
            }
        }
        #[cfg(feature = "tools-ip")]
        Operation::IpCheck => {
            if query.lockfile_path.is_none() {
                let parent = std::path::Path::new(&path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("");
                let sibling = if parent.is_empty() {
                    ahi_ip::LOCKFILE_NAME.to_owned()
                } else {
                    format!("{parent}/{}", ahi_ip::LOCKFILE_NAME)
                };
                query.implicit_lockfile_path = Some(sibling);
            }
        }
        #[cfg(feature = "tools-ip")]
        Operation::IpGraph => {}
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
    read_bounded_text(workspace, rel_path, "hardware artifact")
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
        #[cfg(feature = "tools-ip")]
        Operation::IpGraph => {
            let manifest = workspace.resolve(path).map_err(str::to_owned)?;
            let summary = ahi_tools_ip::ip_graph_in_root(
                &manifest,
                &query.features,
                query.include_sim,
                query.include_formal,
                Some(workspace.root()),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())?
        }
        #[cfg(feature = "tools-ip")]
        Operation::IpCheck => {
            let manifest = workspace.resolve(path).map_err(str::to_owned)?;
            let lock = match &query.lockfile_path {
                Some(p) => Some(workspace.resolve(p).map_err(str::to_owned)?),
                None => None,
            };
            let report = ahi_tools_ip::ip_check_in_root(
                &manifest,
                &query.features,
                lock.as_deref(),
                Some(workspace.root()),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        }
        #[cfg(feature = "tools-ip")]
        Operation::IpEmitPreview => {
            let manifest = workspace.resolve(path).map_err(str::to_owned)?;
            let target = query
                .emit_target
                .as_deref()
                .and_then(ahi_ip::EmitTarget::parse)
                .ok_or_else(|| "invalid emit_target".to_owned())?;
            let emitted = ahi_tools_ip::ip_emit_preview_in_root(
                &manifest,
                target,
                &query.features,
                query.include_sim,
                query.include_formal,
                Some(workspace.root()),
            )
            .map_err(|e| e.to_string())?;
            serde_json::to_value(emitted).map_err(|e| e.to_string())?
        }
    };

    serialize_bounded_json(&value, INSPECT_HARDWARE, "narrow signals or limit")
}
