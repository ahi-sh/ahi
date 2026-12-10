//! Structured parser for Vivado, Quartus, Yosys (`stat`), and `nextpnr`
//! timing, utilization, and synthesis/PnR warning reports.

use serde::{Deserialize, Serialize};

use crate::HdlError;

/// Synthesis or place-and-route toolchain flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportTool {
    Vivado,
    Quartus,
    Yosys,
    Nextpnr,
    Unknown,
}

/// Resource utilization counts extracted from a report.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UtilizationSummary {
    pub luts: Option<u64>,
    pub ffs: Option<u64>,
    pub brams: Option<u64>,
    pub dsps: Option<u64>,
    pub cells: Option<u64>,
}

/// Structured timing, resource utilization, and critical warning summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportSummary {
    pub tool: ReportTool,
    pub wns_ns: Option<f64>,
    pub tns_ns: Option<f64>,
    pub whs_ns: Option<f64>,
    pub ths_ns: Option<f64>,
    pub fmax_mhz: Option<f64>,
    pub timing_met: Option<bool>,
    pub utilization: UtilizationSummary,
    pub failing_paths: Vec<String>,
    pub warnings: Vec<String>,
}

fn detect_tool(text: &str) -> ReportTool {
    if text.contains("Vivado")
        || text.contains("Design Timing Summary")
        || text.contains("Slice LUTs")
    {
        ReportTool::Vivado
    } else if text.contains("Quartus") || text.contains("TimeQuest") || text.contains("ALM") {
        ReportTool::Quartus
    } else if text.contains("nextpnr") || text.contains("Max frequency for clock") {
        ReportTool::Nextpnr
    } else if text.contains("Printing statistics")
        || text.contains("Number of cells:")
        || text.contains("Yosys")
    {
        ReportTool::Yosys
    } else {
        ReportTool::Unknown
    }
}

fn first_float_in(s: &str) -> Option<f64> {
    for tok in
        s.split(|c: char| c.is_whitespace() || matches!(c, '|' | ',' | ';' | '(' | ')' | ':'))
    {
        let clean = tok.trim_end_matches("ns").trim_end_matches("MHz");
        if clean.is_empty() {
            continue;
        }
        if let Ok(v) = clean.parse::<f64>() {
            if v.is_finite() {
                return Some(v);
            }
        }
    }
    None
}

fn first_u64_in(s: &str) -> Option<u64> {
    for tok in s.split(|c: char| c.is_whitespace() || matches!(c, '|' | ',' | '/' | '(' | ')')) {
        if let Ok(v) = tok.parse::<u64>() {
            return Some(v);
        }
    }
    None
}

/// Parse a Vivado, Quartus, Yosys, or `nextpnr` timing/utilization log into a
/// compact, uniform [`ReportSummary`].
pub fn parse_report(text: &str, hint: Option<ReportTool>) -> Result<ReportSummary, HdlError> {
    if text.trim().is_empty() {
        return Err(HdlError::new("report text is empty"));
    }
    let tool = hint.unwrap_or_else(|| detect_tool(text));
    let mut wns_ns: Option<f64> = None;
    let mut tns_ns: Option<f64> = None;
    let mut whs_ns: Option<f64> = None;
    let mut ths_ns: Option<f64> = None;
    let mut fmax_mhz: Option<f64> = None;
    let mut util = UtilizationSummary::default();
    let mut failing_paths: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let lines: Vec<&str> = text.lines().collect();
    for (idx, &raw_line) in lines.iter().enumerate() {
        let line = raw_line.trim();
        let lower = line.to_ascii_lowercase();

        // Vivado Design Timing Summary table header:
        // `WNS(ns) TNS(ns) TNS Failing Endpoints ... WHS(ns) THS(ns)`
        if line.contains("WNS(ns)") && line.contains("TNS(ns)") {
            for lookahead in lines.iter().skip(idx + 1).take(4) {
                let nums: Vec<f64> = lookahead
                    .split_whitespace()
                    .filter_map(|t| t.parse::<f64>().ok())
                    .collect();
                if nums.len() >= 2 {
                    wns_ns = Some(nums[0]);
                    tns_ns = Some(nums[1]);
                    if nums.len() >= 6 {
                        whs_ns = Some(nums[4]);
                        ths_ns = Some(nums[5]);
                    }
                    break;
                }
            }
        }

        // Key-value slack lines (Quartus / generic / Vivado path summary)
        if wns_ns.is_none()
            && (lower.contains("worst-case setup slack")
                || lower.starts_with("wns")
                || lower.contains("setup slack:"))
        {
            wns_ns = first_float_in(line);
        }
        if whs_ns.is_none()
            && (lower.contains("worst-case hold slack")
                || lower.starts_with("whs")
                || lower.contains("hold slack:"))
        {
            whs_ns = first_float_in(line);
        }

        // nextpnr / Quartus Fmax line: `Info: Max frequency for clock 'clk': 142.35 MHz (PASS at 100.00 MHz)`
        if lower.contains("max frequency for clock") || lower.contains("fmax") {
            if let Some(after) = line.split(':').next_back() {
                if let Some(mhz) = first_float_in(after) {
                    fmax_mhz = Some(fmax_mhz.map_or(mhz, |cur| cur.min(mhz)));
                }
            }
        }

        // Failing paths (VIOLATED slack lines)
        if (line.contains("VIOLATED") || lower.contains("slack (violated)"))
            && failing_paths.len() < 16
        {
            failing_paths.push(line.to_owned());
        }

        // Utilization table rows (Vivado, Yosys stat, nextpnr)
        if line.starts_with("| Slice LUTs") || line.starts_with("| CLB LUTs") {
            let cols: Vec<&str> = line.split('|').collect();
            if let Some(used) = cols.get(2).and_then(|s| first_u64_in(s)) {
                util.luts = Some(used);
            }
        } else if line.starts_with("| Slice Registers") || line.starts_with("| CLB Registers") {
            let cols: Vec<&str> = line.split('|').collect();
            if let Some(used) = cols.get(2).and_then(|s| first_u64_in(s)) {
                util.ffs = Some(used);
            }
        } else if line.starts_with("| Block RAM Tile") || line.starts_with("| RAMB") {
            let cols: Vec<&str> = line.split('|').collect();
            if let Some(used) = cols.get(2).and_then(|s| first_u64_in(s)) {
                util.brams = Some(used);
            }
        } else if line.starts_with("| DSPs") || line.starts_with("| DSP48") {
            let cols: Vec<&str> = line.split('|').collect();
            if let Some(used) = cols.get(2).and_then(|s| first_u64_in(s)) {
                util.dsps = Some(used);
            }
        } else if line.starts_with("Number of cells:") {
            util.cells = first_u64_in(line);
        } else if lower.contains("icestorm_lc:") || lower.contains("trellis_comb:") {
            util.luts = first_u64_in(line);
        } else if line.starts_with("$dff")
            || line.starts_with("$_DFF")
            || line.starts_with("SB_DFF")
        {
            if let Some(n) = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                util.ffs = Some(util.ffs.unwrap_or(0).saturating_add(n));
            }
        } else if line.starts_with("SB_LUT4")
            || line.starts_with("LUT4")
            || line.starts_with("LUT6")
        {
            if let Some(n) = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                util.luts = Some(util.luts.unwrap_or(0).saturating_add(n));
            }
        }

        // High-signal hardware warnings (latches, multi-drivers, comb loops, unconstrained clocks)
        if warnings.len() < 32
            && (lower.contains("inferred latch")
                || lower.contains("inferring latch")
                || lower.contains("latch inferred")
                || lower.contains("multiple drivers")
                || lower.contains("multi-driven")
                || lower.contains("combinational loop")
                || lower.contains("unconstrained"))
        {
            warnings.push(line.to_owned());
        }
    }

    let timing_met = match (wns_ns, whs_ns) {
        (Some(wns), Some(whs)) => Some(wns >= 0.0 && whs >= 0.0),
        (Some(wns), None) => Some(wns >= 0.0),
        _ => {
            if !failing_paths.is_empty() {
                Some(false)
            } else if text.contains("(PASS at") {
                Some(true)
            } else if text.contains("(FAIL at") {
                Some(false)
            } else {
                None
            }
        }
    };

    Ok(ReportSummary {
        tool,
        wns_ns,
        tns_ns,
        whs_ns,
        ths_ns,
        fmax_mhz,
        timing_met,
        utilization: util,
        failing_paths,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vivado_timing_utilization_and_latch_warning() {
        let report = r#"
Vivado v2024.2
Design Timing Summary
WNS(ns)      TNS(ns)  TNS Failing Endpoints  TNS Total Endpoints      WHS(ns)      THS(ns)
-------      -------  ---------------------  -------------------      -------      -------
 -0.412       -3.250                      4                 1024        0.085        0.000
Slack (VIOLATED) : -0.412ns (required time - arrival time)
| Slice LUTs | 1240 | 0 | 53200 | 2.33 |
| Slice Registers | 890 | 0 | 106400 | 0.84 |
| Block RAM Tile | 4 | 0 | 140 | 2.86 |
| DSPs | 12 | 0 | 220 | 5.45 |
WARNING: [Synth 8-327] inferring latch for variable 'next_state_reg'
"#;
        let parsed = parse_report(report, None).unwrap();
        assert_eq!(parsed.tool, ReportTool::Vivado);
        assert_eq!(parsed.wns_ns, Some(-0.412));
        assert_eq!(parsed.tns_ns, Some(-3.25));
        assert_eq!(parsed.whs_ns, Some(0.085));
        assert_eq!(parsed.timing_met, Some(false));
        assert_eq!(parsed.utilization.luts, Some(1240));
        assert_eq!(parsed.utilization.ffs, Some(890));
        assert_eq!(parsed.utilization.brams, Some(4));
        assert_eq!(parsed.utilization.dsps, Some(12));
        assert_eq!(parsed.failing_paths.len(), 1);
    }

    #[test]
    fn parses_nextpnr_and_yosys_reports() {
        let nextpnr = "Info: Max frequency for clock 'clk$SB_IO_IN_$glb_clk': 128.45 MHz (PASS at 100.00 MHz)\nInfo: ICESTORM_LC: 412/5280 7%\n";
        let p = parse_report(nextpnr, None).unwrap();
        assert_eq!(p.tool, ReportTool::Nextpnr);
        assert_eq!(p.fmax_mhz, Some(128.45));
        assert_eq!(p.timing_met, Some(true));
        assert_eq!(p.utilization.luts, Some(412));

        let yosys =
            "=== top ===\nPrinting statistics.\nNumber of cells: 256\n  SB_LUT4 180\n  SB_DFF 76\n";
        let y = parse_report(yosys, None).unwrap();
        assert_eq!(y.tool, ReportTool::Yosys);
        assert_eq!(y.utilization.cells, Some(256));
        assert_eq!(y.utilization.luts, Some(180));
        assert_eq!(y.utilization.ffs, Some(76));
    }
}
