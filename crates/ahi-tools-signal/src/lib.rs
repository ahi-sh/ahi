#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! Pure DSP, fixed-point, capture, and comms framing inspection primitives for `ahi`.
//!
//! This crate performs no filesystem or network IO: callers supply in-memory byte
//! slices or parsed numeric vectors and receive bounded, serializable reports.

pub mod capture;
pub mod fixed_point;
pub mod framing;
pub mod metrics;

use std::fmt;

/// Error returned by signal inspection operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalError(String);

impl SignalError {
    /// Construct a new signal error with a safe, operator-visible message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for SignalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SignalError {}

pub use capture::{
    parse_capture, CaptureFormat, Complex, HexParseOptions, SampleSeries, MAX_SAMPLES,
};
pub use fixed_point::{check_fixed_point, FixedPointReport, FixedPointRequest};
pub use framing::{
    compute_crc, decode_frame, diff_frames, generate_lfsr_bits, pcap_summary, BitDisplay,
    BitFieldSpec, BitOrder, CrcParams, CrcResult, DecodedField, FrameDecodeReport, FrameDiffReport,
    LfsrParams, LfsrResult, PacketPreview, PcapSummary,
};
pub use metrics::{
    compare_golden, compute_stats, fft_peaks, CompareReport, FftPeak, FftReport, SampleViolation,
    StatsReport,
};
