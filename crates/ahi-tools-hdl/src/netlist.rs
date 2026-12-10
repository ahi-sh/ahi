//! Netlist & CDC analysis over Yosys JSON netlists (`write_json`) and
//! Verilator `--json-only` `.tree.json` files.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::HdlError;

/// Direction for [`netlist_trace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceDirection {
    Drivers,
    Loads,
    #[default]
    Both,
}

/// One traversed edge in a netlist cone trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEdge {
    pub depth: usize,
    pub direction: String,
    pub cell_name: String,
    pub cell_type: String,
    pub from_port: String,
    pub to_port: String,
    pub connected_signal: String,
}

/// Output of [`netlist_trace`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetlistTraceReport {
    pub format: String,
    pub module: String,
    pub signal: String,
    pub edges: Vec<TraceEdge>,
}

/// Potential clock-domain crossing flagged by [`clock_domains`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdcCrossing {
    pub net: String,
    pub source_clock: String,
    pub dest_clock: String,
    pub dest_cell: String,
    pub looks_like_synchronizer: bool,
}

/// Output of [`clock_domains`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockDomainsReport {
    pub format: String,
    pub module: String,
    pub clocks: BTreeMap<String, usize>,
    pub resets: Vec<String>,
    pub potential_cdc_crossings: Vec<CdcCrossing>,
}

/// Parameter and port summary for one module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleParamInfo {
    pub name: String,
    pub parameters: BTreeMap<String, String>,
    pub ports: BTreeMap<String, String>,
    pub cell_count: usize,
}

/// Output of [`param_matrix`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamMatrixReport {
    pub format: String,
    pub modules: Vec<ModuleParamInfo>,
}

fn select_yosys_module<'a>(
    root: &'a Value,
    module_name: Option<&str>,
) -> Result<(&'a str, &'a Value), HdlError> {
    let modules = root
        .get("modules")
        .and_then(Value::as_object)
        .ok_or_else(|| HdlError::new("expected Yosys JSON with top-level `modules` object"))?;
    if modules.is_empty() {
        return Err(HdlError::new("Yosys JSON contains no modules"));
    }
    if let Some(wanted) = module_name {
        let (k, v) = modules
            .get_key_value(wanted)
            .ok_or_else(|| HdlError::new(format!("module `{wanted}` not found in netlist")))?;
        return Ok((k.as_str(), v));
    }
    // Prefer module marked `attributes.top == "00000000000000000000000000000001"` or `"1"`.
    for (k, v) in modules {
        if let Some(top) = v
            .get("attributes")
            .and_then(|a| a.get("top"))
            .and_then(Value::as_str)
        {
            if top.ends_with('1') {
                return Ok((k.as_str(), v));
            }
        }
    }
    let (k, v) = modules
        .iter()
        .next()
        .ok_or_else(|| HdlError::new("Yosys JSON contains no modules"))?;
    Ok((k.as_str(), v))
}

fn bit_ids(val: &Value) -> Vec<i64> {
    val.as_array()
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn build_bit_to_net_map(module: &Value) -> (HashMap<i64, String>, HashMap<String, Vec<i64>>) {
    let mut bit_to_name: HashMap<i64, String> = HashMap::new();
    let mut name_to_bits: HashMap<String, Vec<i64>> = HashMap::new();

    if let Some(ports) = module.get("ports").and_then(Value::as_object) {
        for (name, p) in ports {
            let bits = p.get("bits").map(bit_ids).unwrap_or_default();
            for &b in &bits {
                bit_to_name.entry(b).or_insert_with(|| name.clone());
            }
            name_to_bits.insert(name.clone(), bits);
        }
    }
    if let Some(netnames) = module.get("netnames").and_then(Value::as_object) {
        for (name, n) in netnames {
            let bits = n.get("bits").map(bit_ids).unwrap_or_default();
            for &b in &bits {
                bit_to_name.entry(b).or_insert_with(|| name.clone());
            }
            name_to_bits.entry(name.clone()).or_insert(bits);
        }
    }
    (bit_to_name, name_to_bits)
}

fn is_flop_cell_type(cell_type: &str) -> bool {
    let upper = cell_type.to_ascii_uppercase();
    upper.contains("DFF")
        || upper.starts_with("FDRE")
        || upper.starts_with("FDSE")
        || upper.starts_with("FDCE")
        || upper.starts_with("FDPE")
        || upper.contains("SB_DFF")
}

fn is_sync_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("sync")
        || lower.contains("cdc")
        || lower.contains("meta")
        || lower.contains("2ff")
}

/// Trace drivers and/or loads of `signal` in a Yosys JSON or Verilator `.tree.json` netlist.
pub fn netlist_trace(
    json_text: &str,
    module_name: Option<&str>,
    signal: &str,
    direction: TraceDirection,
    max_depth: usize,
) -> Result<NetlistTraceReport, HdlError> {
    let root: Value = serde_json::from_str(json_text)
        .map_err(|e| HdlError::new(format!("invalid netlist JSON: {e}")))?;
    let max_depth = max_depth.clamp(1, 16);

    if root.get("modules").is_some() {
        return trace_yosys(&root, module_name, signal, direction, max_depth);
    }
    if root.get("type").and_then(Value::as_str) == Some("NETLIST") || root.get("modulesp").is_some()
    {
        return trace_verilator(&root, module_name, signal, direction, max_depth);
    }
    Err(HdlError::new(
        "unrecognized netlist JSON format (expected Yosys JSON or Verilator .tree.json)",
    ))
}

fn trace_yosys(
    root: &Value,
    module_name: Option<&str>,
    signal: &str,
    direction: TraceDirection,
    max_depth: usize,
) -> Result<NetlistTraceReport, HdlError> {
    let (mod_name, module) = select_yosys_module(root, module_name)?;
    let (bit_to_name, name_to_bits) = build_bit_to_net_map(module);
    let seed_bits = name_to_bits.get(signal).ok_or_else(|| {
        HdlError::new(format!(
            "signal `{signal}` not found in module `{mod_name}`"
        ))
    })?;

    let cells = module
        .get("cells")
        .and_then(Value::as_object)
        .ok_or_else(|| HdlError::new("Yosys module missing `cells`"))?;

    // Map each bit -> driving cells and loading cells.
    struct CellPin {
        cell_name: String,
        cell_type: String,
        port: String,
        other_ports: Vec<(String, Vec<i64>)>,
    }
    let mut bit_drivers: HashMap<i64, Vec<CellPin>> = HashMap::new();
    let mut bit_loads: HashMap<i64, Vec<CellPin>> = HashMap::new();

    for (cname, cval) in cells {
        let ctype = cval
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let dirs = cval.get("port_directions").and_then(Value::as_object);
        let Some(conns) = cval.get("connections").and_then(Value::as_object) else {
            continue;
        };
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for (pname, pbits) in conns {
            let dir = dirs
                .and_then(|d| d.get(pname))
                .and_then(Value::as_str)
                .unwrap_or(if matches!(pname.as_str(), "Y" | "Q" | "O" | "OUT") {
                    "output"
                } else {
                    "input"
                });
            let bits = bit_ids(pbits);
            if dir == "output" {
                outputs.push((pname.clone(), bits));
            } else {
                inputs.push((pname.clone(), bits));
            }
        }
        for (out_port, out_bits) in &outputs {
            for &b in out_bits {
                bit_drivers.entry(b).or_default().push(CellPin {
                    cell_name: cname.clone(),
                    cell_type: ctype.clone(),
                    port: out_port.clone(),
                    other_ports: inputs.clone(),
                });
            }
        }
        for (in_port, in_bits) in &inputs {
            for &b in in_bits {
                bit_loads.entry(b).or_default().push(CellPin {
                    cell_name: cname.clone(),
                    cell_type: ctype.clone(),
                    port: in_port.clone(),
                    other_ports: outputs.clone(),
                });
            }
        }
    }

    let mut edges = Vec::new();
    let mut run_bfs = |dir_label: &str, lookup: &HashMap<i64, Vec<CellPin>>| {
        let mut queue: VecDeque<(i64, usize)> = seed_bits.iter().map(|&b| (b, 1)).collect();
        let mut visited_bits: BTreeSet<i64> = seed_bits.iter().copied().collect();
        let mut seen_edges: BTreeSet<(String, String, String, String)> = BTreeSet::new();

        while let Some((bit, depth)) = queue.pop_front() {
            if depth > max_depth || edges.len() >= 200 {
                break;
            }
            if let Some(pins) = lookup.get(&bit) {
                for pin in pins {
                    for (other_port, other_bits) in &pin.other_ports {
                        for &ob in other_bits {
                            let target_name = bit_to_name
                                .get(&ob)
                                .cloned()
                                .unwrap_or_else(|| format!("net_{ob}"));
                            let key = (
                                pin.cell_name.clone(),
                                pin.port.clone(),
                                other_port.clone(),
                                target_name.clone(),
                            );
                            if seen_edges.insert(key) && edges.len() < 200 {
                                edges.push(TraceEdge {
                                    depth,
                                    direction: dir_label.to_owned(),
                                    cell_name: pin.cell_name.clone(),
                                    cell_type: pin.cell_type.clone(),
                                    from_port: pin.port.clone(),
                                    to_port: other_port.clone(),
                                    connected_signal: target_name,
                                });
                            }
                            if depth < max_depth && visited_bits.insert(ob) {
                                queue.push_back((ob, depth + 1));
                            }
                        }
                    }
                }
            }
        }
    };

    if matches!(direction, TraceDirection::Drivers | TraceDirection::Both) {
        run_bfs("driver", &bit_drivers);
    }
    if matches!(direction, TraceDirection::Loads | TraceDirection::Both) {
        run_bfs("load", &bit_loads);
    }

    Ok(NetlistTraceReport {
        format: "yosys_json".to_owned(),
        module: mod_name.to_owned(),
        signal: signal.to_owned(),
        edges,
    })
}

fn trace_verilator(
    root: &Value,
    module_name: Option<&str>,
    signal: &str,
    direction: TraceDirection,
    max_depth: usize,
) -> Result<NetlistTraceReport, HdlError> {
    let modules = root
        .get("modulesp")
        .and_then(Value::as_array)
        .ok_or_else(|| HdlError::new("Verilator JSON missing `modulesp` array"))?;
    let module = match module_name {
        Some(wanted) => modules
            .iter()
            .find(|m| m.get("name").and_then(Value::as_str) == Some(wanted))
            .ok_or_else(|| {
                HdlError::new(format!("module `{wanted}` not found in Verilator JSON"))
            })?,
        None => modules
            .first()
            .ok_or_else(|| HdlError::new("Verilator JSON contains no modules"))?,
    };
    let mod_name = module
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed>");

    // Walk ASSIGN* nodes to collect (lhs -> rhs) signal dependencies.
    let mut drivers: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut loads: HashMap<String, BTreeSet<String>> = HashMap::new();
    collect_verilator_assigns(module, &mut drivers, &mut loads);

    let mut edges = Vec::new();
    let mut bfs = |label: &str, adj: &HashMap<String, BTreeSet<String>>| {
        let mut q = VecDeque::new();
        let mut seen = BTreeSet::new();
        q.push_back((signal.to_owned(), 1usize));
        seen.insert(signal.to_owned());
        while let Some((cur, depth)) = q.pop_front() {
            if depth > max_depth || edges.len() >= 200 {
                break;
            }
            if let Some(nexts) = adj.get(&cur) {
                for n in nexts {
                    if edges.len() < 200 {
                        edges.push(TraceEdge {
                            depth,
                            direction: label.to_owned(),
                            cell_name: format!("assign:{cur}"),
                            cell_type: "VERILATOR_ASSIGN".to_owned(),
                            from_port: cur.clone(),
                            to_port: n.clone(),
                            connected_signal: n.clone(),
                        });
                    }
                    if depth < max_depth && seen.insert(n.clone()) {
                        q.push_back((n.clone(), depth + 1));
                    }
                }
            }
        }
    };

    if matches!(direction, TraceDirection::Drivers | TraceDirection::Both) {
        bfs("driver", &drivers);
    }
    if matches!(direction, TraceDirection::Loads | TraceDirection::Both) {
        bfs("load", &loads);
    }

    Ok(NetlistTraceReport {
        format: "verilator_tree_json".to_owned(),
        module: mod_name.to_owned(),
        signal: signal.to_owned(),
        edges,
    })
}

fn collect_verilator_varrefs(node: &Value, out: &mut BTreeSet<String>) {
    match node {
        Value::Object(map) => {
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t == "VARREF")
            {
                if let Some(name) = map.get("name").and_then(Value::as_str) {
                    out.insert(name.to_owned());
                }
            }
            for v in map.values() {
                collect_verilator_varrefs(v, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_verilator_varrefs(v, out);
            }
        }
        _ => {}
    }
}

fn collect_verilator_assigns(
    node: &Value,
    drivers: &mut HashMap<String, BTreeSet<String>>,
    loads: &mut HashMap<String, BTreeSet<String>>,
) {
    match node {
        Value::Object(map) => {
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with("ASSIGN"))
            {
                let mut lhs = BTreeSet::new();
                let mut rhs = BTreeSet::new();
                if let Some(l) = map.get("lhsp") {
                    collect_verilator_varrefs(l, &mut lhs);
                }
                if let Some(r) = map.get("rhsp") {
                    collect_verilator_varrefs(r, &mut rhs);
                }
                for l in &lhs {
                    for r in &rhs {
                        drivers.entry(l.clone()).or_default().insert(r.clone());
                        loads.entry(r.clone()).or_default().insert(l.clone());
                    }
                }
            }
            for v in map.values() {
                collect_verilator_assigns(v, drivers, loads);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_verilator_assigns(v, drivers, loads);
            }
        }
        _ => {}
    }
}

/// Extract clock/reset domains and detect potential CDC crossings in a Yosys JSON netlist.
pub fn clock_domains(
    json_text: &str,
    module_name: Option<&str>,
) -> Result<ClockDomainsReport, HdlError> {
    let root: Value = serde_json::from_str(json_text)
        .map_err(|e| HdlError::new(format!("invalid netlist JSON: {e}")))?;
    let (mod_name, module) = select_yosys_module(&root, module_name)?;
    let (bit_to_name, _) = build_bit_to_net_map(module);
    let cells = module
        .get("cells")
        .and_then(Value::as_object)
        .ok_or_else(|| HdlError::new("Yosys module missing `cells`"))?;

    let mut clocks: BTreeMap<String, usize> = BTreeMap::new();
    let mut resets: BTreeSet<String> = BTreeSet::new();
    // Map each flop output bit -> its launching clock domain name.
    let mut bit_launch_clk: HashMap<i64, String> = HashMap::new();

    struct FlopSink {
        cell_name: String,
        clk_name: String,
        data_bits: Vec<i64>,
    }
    let mut flop_sinks = Vec::new();

    for (cname, cval) in cells {
        let ctype = cval.get("type").and_then(Value::as_str).unwrap_or("");
        if !is_flop_cell_type(ctype) {
            continue;
        }
        let Some(conns) = cval.get("connections").and_then(Value::as_object) else {
            continue;
        };
        let clk_bits = conns
            .get("CLK")
            .or_else(|| conns.get("C"))
            .or_else(|| conns.get("CK"))
            .map(bit_ids)
            .unwrap_or_default();
        let Some(&clk_bit) = clk_bits.first() else {
            continue;
        };
        let clk_name = bit_to_name
            .get(&clk_bit)
            .cloned()
            .unwrap_or_else(|| format!("clk_bit_{clk_bit}"));
        *clocks.entry(clk_name.clone()).or_insert(0) += 1;

        for rst_port in ["ARST", "SRST", "RST", "R", "CLR", "PRE"] {
            if let Some(rbits) = conns.get(rst_port).map(bit_ids) {
                for b in rbits {
                    if let Some(rname) = bit_to_name.get(&b) {
                        resets.insert(rname.clone());
                    }
                }
            }
        }

        if let Some(qbits) = conns.get("Q").map(bit_ids) {
            for b in qbits {
                bit_launch_clk.insert(b, clk_name.clone());
            }
        }
        let data_bits = conns.get("D").map(bit_ids).unwrap_or_default();
        flop_sinks.push(FlopSink {
            cell_name: cname.clone(),
            clk_name,
            data_bits,
        });
    }

    let mut crossings = Vec::new();
    let mut seen_crossings: BTreeSet<(String, String, String, String)> = BTreeSet::new();
    for sink in flop_sinks {
        for b in sink.data_bits {
            if let Some(src_clk) = bit_launch_clk.get(&b) {
                if src_clk != &sink.clk_name {
                    let net_name = bit_to_name
                        .get(&b)
                        .cloned()
                        .unwrap_or_else(|| format!("net_{b}"));
                    let key = (
                        net_name.clone(),
                        src_clk.clone(),
                        sink.clk_name.clone(),
                        sink.cell_name.clone(),
                    );
                    if seen_crossings.insert(key) {
                        let sync_like = is_sync_like(&net_name) || is_sync_like(&sink.cell_name);
                        crossings.push(CdcCrossing {
                            net: net_name,
                            source_clock: src_clk.clone(),
                            dest_clock: sink.clk_name.clone(),
                            dest_cell: sink.cell_name.clone(),
                            looks_like_synchronizer: sync_like,
                        });
                    }
                }
            }
        }
    }

    Ok(ClockDomainsReport {
        format: "yosys_json".to_owned(),
        module: mod_name.to_owned(),
        clocks,
        resets: resets.into_iter().collect(),
        potential_cdc_crossings: crossings,
    })
}

/// Summarize modules, parameters, ports, and cell counts from a Yosys JSON or
/// Verilator `.tree.json` netlist.
pub fn param_matrix(
    json_text: &str,
    module_filter: Option<&str>,
) -> Result<ParamMatrixReport, HdlError> {
    let root: Value = serde_json::from_str(json_text)
        .map_err(|e| HdlError::new(format!("invalid netlist JSON: {e}")))?;

    if let Some(modules) = root.get("modules").and_then(Value::as_object) {
        let mut out = Vec::new();
        for (name, mval) in modules {
            if module_filter.is_some_and(|f| !name.contains(f)) {
                continue;
            }
            let mut parameters = BTreeMap::new();
            if let Some(params) = mval
                .get("parameter_default_values")
                .and_then(Value::as_object)
            {
                for (pk, pv) in params {
                    parameters.insert(
                        pk.clone(),
                        pv.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| pv.to_string()),
                    );
                }
            }
            let mut ports = BTreeMap::new();
            if let Some(pmap) = mval.get("ports").and_then(Value::as_object) {
                for (pk, pv) in pmap {
                    let dir = pv
                        .get("direction")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let width = pv.get("bits").and_then(Value::as_array).map_or(0, Vec::len);
                    ports.insert(pk.clone(), format!("{dir}[{width}]"));
                }
            }
            let cell_count = mval
                .get("cells")
                .and_then(Value::as_object)
                .map_or(0, serde_json::Map::len);
            out.push(ModuleParamInfo {
                name: name.clone(),
                parameters,
                ports,
                cell_count,
            });
        }
        return Ok(ParamMatrixReport {
            format: "yosys_json".to_owned(),
            modules: out,
        });
    }

    if let Some(modules) = root.get("modulesp").and_then(Value::as_array) {
        let mut out = Vec::new();
        for m in modules {
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unnamed>")
                .to_owned();
            if module_filter.is_some_and(|f| !name.contains(f)) {
                continue;
            }
            let mut parameters = BTreeMap::new();
            let mut ports = BTreeMap::new();
            if let Some(stmts) = m.get("stmtsp").and_then(Value::as_array) {
                for st in stmts {
                    if st.get("type").and_then(Value::as_str) == Some("VAR") {
                        let vname = st.get("name").and_then(Value::as_str).unwrap_or("");
                        let is_param = st.get("isParam").and_then(Value::as_bool).unwrap_or(false);
                        if is_param {
                            parameters.insert(
                                vname.to_owned(),
                                st.get("valuep")
                                    .and_then(|v| v.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("?")
                                    .to_owned(),
                            );
                        } else if let Some(dir) = st.get("direction").and_then(Value::as_str) {
                            if !dir.is_empty() && dir != "NONE" {
                                ports.insert(vname.to_owned(), dir.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
            out.push(ModuleParamInfo {
                name,
                parameters,
                ports,
                cell_count: 0,
            });
        }
        return Ok(ParamMatrixReport {
            format: "verilator_tree_json".to_owned(),
            modules: out,
        });
    }

    Err(HdlError::new(
        "unrecognized netlist JSON format (expected Yosys JSON or Verilator .tree.json)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const YOSYS_CDC_FIXTURE: &str = r#"{
      "modules": {
        "top": {
          "attributes": { "top": "00000000000000000000000000000001" },
          "parameter_default_values": { "WIDTH": "8" },
          "ports": {
            "clk_a": { "direction": "input", "bits": [2] },
            "clk_b": { "direction": "input", "bits": [3] },
            "din":   { "direction": "input", "bits": [4] },
            "dout":  { "direction": "output", "bits": [6] }
          },
          "netnames": {
            "stage_a": { "bits": [5] }
          },
          "cells": {
            "ff_a": {
              "type": "$dff",
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [2], "D": [4], "Q": [5] }
            },
            "ff_b": {
              "type": "$dff",
              "port_directions": { "CLK": "input", "D": "input", "Q": "output" },
              "connections": { "CLK": [3], "D": [5], "Q": [6] }
            }
          }
        }
      }
    }"#;

    #[test]
    fn yosys_trace_clock_domains_and_cdc_crossing() {
        let trace =
            netlist_trace(YOSYS_CDC_FIXTURE, None, "dout", TraceDirection::Drivers, 3).unwrap();
        assert_eq!(trace.module, "top");
        assert!(trace
            .edges
            .iter()
            .any(|e| e.cell_name == "ff_b" && e.connected_signal == "stage_a"));
        assert!(trace
            .edges
            .iter()
            .any(|e| e.cell_name == "ff_a" && e.connected_signal == "din"));

        let cdc = clock_domains(YOSYS_CDC_FIXTURE, None).unwrap();
        assert_eq!(cdc.clocks.get("clk_a"), Some(&1));
        assert_eq!(cdc.clocks.get("clk_b"), Some(&1));
        assert_eq!(cdc.potential_cdc_crossings.len(), 1);
        let c = &cdc.potential_cdc_crossings[0];
        assert_eq!(c.net, "stage_a");
        assert_eq!(c.source_clock, "clk_a");
        assert_eq!(c.dest_clock, "clk_b");
        assert!(!c.looks_like_synchronizer);

        let params = param_matrix(YOSYS_CDC_FIXTURE, None).unwrap();
        assert_eq!(
            params.modules[0]
                .parameters
                .get("WIDTH")
                .map(String::as_str),
            Some("8")
        );
        assert_eq!(params.modules[0].cell_count, 2);
    }
}
