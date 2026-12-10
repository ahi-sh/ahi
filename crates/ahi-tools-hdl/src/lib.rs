#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! Pure, zero-IO HDL waveform, netlist/CDC, register-map, synthesis/PnR report,
//! and SystemVerilog declaration inspection primitives for `ahi`.

pub mod netlist;
pub mod regmap;
pub mod reports;
pub mod sv;
pub mod waveform;

use std::fmt;

/// Error returned by HDL inspection operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HdlError(String);

impl HdlError {
    /// Construct a new error with a safe operator-facing message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for HdlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HdlError {}

pub use netlist::{
    clock_domains, netlist_trace, param_matrix, CdcCrossing, ClockDomainsReport, ModuleParamInfo,
    NetlistTraceReport, ParamMatrixReport, TraceDirection, TraceEdge,
};
pub use regmap::{
    regmap_decode, regmap_lookup, DecodedBitField, RegFieldDef, RegMapDecodeReport,
    RegMapLookupReport, RegisterDef,
};
pub use reports::{parse_report, ReportSummary, ReportTool, UtilizationSummary};
pub use sv::{scan_sv_source, SvScanResult, SvUnit, SvUnitKind};
pub use waveform::{
    waveform_diff, waveform_find, waveform_sample, waveform_signals, FindCondition, Radix,
    VcdDiffReport, VcdFindHit, VcdFindReport, VcdSampleRow, VcdSampleTable, VcdSignalInfo,
    VcdSignalsReport,
};
