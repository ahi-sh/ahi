//! Pure-Rust parsers for NumPy `.npy`, CSV, raw binary IQ/real captures, and
//! Verilog `$readmemh` `.hex` files.

use serde::{Deserialize, Serialize};

use crate::SignalError;

/// Upper bound on samples decoded per call to keep analysis bounded in memory and CPU.
pub const MAX_SAMPLES: usize = 2_000_000;

/// A double-precision complex sample (`re + j*im`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Complex {
    pub re: f64,
    pub im: f64,
}

impl Complex {
    pub const ZERO: Self = Self { re: 0.0, im: 0.0 };

    #[inline]
    pub const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    #[inline]
    pub const fn real(re: f64) -> Self {
        Self { re, im: 0.0 }
    }

    #[inline]
    pub fn norm_sq(self) -> f64 {
        self.re * self.re + self.im * self.im
    }

    #[inline]
    pub fn norm(self) -> f64 {
        self.norm_sq().sqrt()
    }

    #[inline]
    pub fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }

    #[inline]
    pub fn is_finite(self) -> bool {
        self.re.is_finite() && self.im.is_finite()
    }
}

impl std::ops::Add for Complex {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self {
            re: self.re + rhs.re,
            im: self.im + rhs.im,
        }
    }
}

impl std::ops::Sub for Complex {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: Self) -> Self {
        Self {
            re: self.re - rhs.re,
            im: self.im - rhs.im,
        }
    }
}

impl std::ops::Mul for Complex {
    type Output = Self;

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }
}

/// Supported sample capture formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureFormat {
    Npy,
    Csv,
    Cf32,
    Cs16,
    F32,
    I16,
    Hex,
}

impl CaptureFormat {
    /// Infer format from a file extension when not explicitly specified.
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "npy" => Some(Self::Npy),
            "csv" | "txt" => Some(Self::Csv),
            "cf32" | "fc32" | "cfile" => Some(Self::Cf32),
            "cs16" | "ci16" | "sc16" => Some(Self::Cs16),
            "f32" => Some(Self::F32),
            "i16" | "s16" => Some(Self::I16),
            "hex" | "mem" => Some(Self::Hex),
            _ => None,
        }
    }
}

/// Options governing Verilog `$readmemh` `.hex` sample decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HexParseOptions {
    /// Bit width of each hex word (1..=64, default 16).
    pub bit_width: u8,
    /// Number of fractional bits `Q(m, frac_bits)` (default 0).
    pub frac_bits: u8,
    /// Interpret words as two's-complement signed integers (default true).
    pub signed: bool,
    /// Interpret consecutive pairs as interleaved `(I, Q)` complex samples.
    pub interleaved_iq: bool,
}

impl Default for HexParseOptions {
    fn default() -> Self {
        Self {
            bit_width: 16,
            frac_bits: 0,
            signed: true,
            interleaved_iq: false,
        }
    }
}

/// Parsed sample series in normalized double-precision complex form.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleSeries {
    pub samples: Vec<Complex>,
    pub is_complex: bool,
    pub format: CaptureFormat,
    pub source_dtype: String,
}

/// Parse raw bytes into a [`SampleSeries`] according to `format`.
pub fn parse_capture(
    bytes: &[u8],
    format: CaptureFormat,
    hex_opts: Option<HexParseOptions>,
) -> Result<SampleSeries, SignalError> {
    match format {
        CaptureFormat::Npy => parse_npy(bytes),
        CaptureFormat::Csv => parse_csv(bytes),
        CaptureFormat::Cf32 => parse_cf32(bytes),
        CaptureFormat::Cs16 => parse_cs16(bytes),
        CaptureFormat::F32 => parse_f32(bytes),
        CaptureFormat::I16 => parse_i16(bytes),
        CaptureFormat::Hex => parse_hex(bytes, hex_opts.unwrap_or_default()),
    }
}

fn check_sample_count(n: usize) -> Result<(), SignalError> {
    if n > MAX_SAMPLES {
        return Err(SignalError::new(format!(
            "capture contains {n} samples, exceeding the {MAX_SAMPLES} sample limit"
        )));
    }
    Ok(())
}

fn parse_cf32(bytes: &[u8]) -> Result<SampleSeries, SignalError> {
    if !bytes.len().is_multiple_of(8) {
        return Err(SignalError::new(
            "cf32 capture length must be a multiple of 8 bytes (interleaved f32 I,Q)",
        ));
    }
    let count = bytes.len() / 8;
    check_sample_count(count)?;
    let mut samples = Vec::with_capacity(count);
    for chunk in bytes.as_chunks::<8>().0 {
        let re = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64;
        let im = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as f64;
        samples.push(Complex::new(re, im));
    }
    Ok(SampleSeries {
        samples,
        is_complex: true,
        format: CaptureFormat::Cf32,
        source_dtype: "<c8".to_owned(),
    })
}

fn parse_cs16(bytes: &[u8]) -> Result<SampleSeries, SignalError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(SignalError::new(
            "cs16 capture length must be a multiple of 4 bytes (interleaved i16 I,Q)",
        ));
    }
    let count = bytes.len() / 4;
    check_sample_count(count)?;
    let mut samples = Vec::with_capacity(count);
    for chunk in bytes.as_chunks::<4>().0 {
        let re = i16::from_le_bytes([chunk[0], chunk[1]]) as f64;
        let im = i16::from_le_bytes([chunk[2], chunk[3]]) as f64;
        samples.push(Complex::new(re, im));
    }
    Ok(SampleSeries {
        samples,
        is_complex: true,
        format: CaptureFormat::Cs16,
        source_dtype: "<i2_iq".to_owned(),
    })
}

fn parse_f32(bytes: &[u8]) -> Result<SampleSeries, SignalError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(SignalError::new(
            "f32 capture length must be a multiple of 4 bytes",
        ));
    }
    let count = bytes.len() / 4;
    check_sample_count(count)?;
    let mut samples = Vec::with_capacity(count);
    for &chunk in bytes.as_chunks::<4>().0 {
        let re = f32::from_le_bytes(chunk) as f64;
        samples.push(Complex::real(re));
    }
    Ok(SampleSeries {
        samples,
        is_complex: false,
        format: CaptureFormat::F32,
        source_dtype: "<f4".to_owned(),
    })
}

fn parse_i16(bytes: &[u8]) -> Result<SampleSeries, SignalError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(SignalError::new(
            "i16 capture length must be a multiple of 2 bytes",
        ));
    }
    let count = bytes.len() / 2;
    check_sample_count(count)?;
    let mut samples = Vec::with_capacity(count);
    for &chunk in bytes.as_chunks::<2>().0 {
        let re = i16::from_le_bytes(chunk) as f64;
        samples.push(Complex::real(re));
    }
    Ok(SampleSeries {
        samples,
        is_complex: false,
        format: CaptureFormat::I16,
        source_dtype: "<i2".to_owned(),
    })
}

fn parse_csv(bytes: &[u8]) -> Result<SampleSeries, SignalError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| SignalError::new("CSV capture is not valid UTF-8"))?;
    let mut samples = Vec::new();
    let mut saw_complex = false;
    let mut first_data_line = true;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line
            .split([',', ';', '\t'])
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(first_part) = parts.next() else {
            continue;
        };
        let second_part = parts.next();
        let parsed_first = first_part.parse::<f64>();
        if first_data_line && parsed_first.is_err() {
            // Skip CSV header line such as `i,q` or `sample`.
            first_data_line = false;
            continue;
        }
        first_data_line = false;
        let re = parsed_first.map_err(|_| {
            SignalError::new(format!(
                "invalid numeric value on CSV line {}",
                line_idx + 1
            ))
        })?;
        let im = if let Some(imag_part) = second_part {
            saw_complex = true;
            imag_part.parse::<f64>().map_err(|_| {
                SignalError::new(format!(
                    "invalid imaginary/Q value on CSV line {}",
                    line_idx + 1
                ))
            })?
        } else {
            0.0
        };
        samples.push(Complex::new(re, im));
        check_sample_count(samples.len())?;
    }

    Ok(SampleSeries {
        samples,
        is_complex: saw_complex,
        format: CaptureFormat::Csv,
        source_dtype: if saw_complex { "csv_iq" } else { "csv_real" }.to_owned(),
    })
}

fn parse_hex(bytes: &[u8], opts: HexParseOptions) -> Result<SampleSeries, SignalError> {
    if opts.bit_width == 0 || opts.bit_width > 64 {
        return Err(SignalError::new("hex bit_width must be between 1 and 64"));
    }
    if opts.frac_bits > 63 {
        return Err(SignalError::new("hex frac_bits must be at most 63"));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| SignalError::new("hex capture is not valid UTF-8"))?;
    let scale = 2_f64.powi(-(opts.frac_bits as i32));
    let mask = if opts.bit_width == 64 {
        u64::MAX
    } else {
        (1_u64 << opts.bit_width) - 1
    };
    let sign_bit = 1_u64 << (opts.bit_width - 1);

    let mut scalars = Vec::new();
    for raw_line in text.lines() {
        let no_comment = raw_line.split("//").next().unwrap_or("").trim();
        for token in no_comment.split_whitespace() {
            if token.starts_with('@') {
                // Verilog $readmemh address marker.
                continue;
            }
            let stripped = token
                .strip_prefix("0x")
                .or_else(|| token.strip_prefix("0X"))
                .unwrap_or(token);
            let cleaned_owned;
            let cleaned = if stripped.contains('_') {
                cleaned_owned = stripped.replace('_', "");
                cleaned_owned.as_str()
            } else {
                stripped
            };
            if cleaned.is_empty() {
                continue;
            }
            let raw = u64::from_str_radix(cleaned, 16)
                .map_err(|_| SignalError::new(format!("invalid hex sample token `{token}`")))?;
            let masked = raw & mask;
            let value = if opts.signed && (masked & sign_bit) != 0 {
                let extended = masked | !mask;
                (extended as i64) as f64 * scale
            } else {
                masked as f64 * scale
            };
            scalars.push(value);
            check_sample_count(scalars.len())?;
        }
    }

    if opts.interleaved_iq {
        if !scalars.len().is_multiple_of(2) {
            return Err(SignalError::new(
                "interleaved IQ hex capture has an odd number of scalar entries",
            ));
        }
        let samples = scalars
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| Complex::new(c[0], c[1]))
            .collect();
        Ok(SampleSeries {
            samples,
            is_complex: true,
            format: CaptureFormat::Hex,
            source_dtype: format!(
                "{}q{}_iq",
                if opts.signed { "s" } else { "u" },
                opts.frac_bits
            ),
        })
    } else {
        let samples = scalars.into_iter().map(Complex::real).collect();
        Ok(SampleSeries {
            samples,
            is_complex: false,
            format: CaptureFormat::Hex,
            source_dtype: format!(
                "{}{}q{}",
                if opts.signed { "s" } else { "u" },
                opts.bit_width,
                opts.frac_bits
            ),
        })
    }
}

/// Pure-Rust NumPy `.npy` v1.0 / v2.0 parser.
fn parse_npy(bytes: &[u8]) -> Result<SampleSeries, SignalError> {
    if bytes.len() < 10 || &bytes[0..6] != b"\x93NUMPY" {
        return Err(SignalError::new("not a valid NumPy .npy file"));
    }
    let major = bytes[6];
    let minor = bytes[7];
    let (header_len, data_offset) = match major {
        1 => {
            let len = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
            (len, 10 + len)
        }
        2 => {
            if bytes.len() < 12 {
                return Err(SignalError::new("truncated .npy v2 header"));
            }
            let len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
            (len, 12 + len)
        }
        _ => {
            return Err(SignalError::new(format!(
                "unsupported .npy format version {major}.{minor}"
            )));
        }
    };
    if data_offset > bytes.len() {
        return Err(SignalError::new("truncated .npy header payload"));
    }
    let header_bytes = &bytes[(data_offset - header_len)..data_offset];
    let header = std::str::from_utf8(header_bytes)
        .map_err(|_| SignalError::new(".npy header is not valid UTF-8"))?;

    let descr = extract_npy_descr(header)
        .ok_or_else(|| SignalError::new("missing 'descr' field in .npy header"))?;
    let data = &bytes[data_offset..];

    let (elem_size, is_complex) = match descr.as_str() {
        "<f4" | ">f4" | "<i4" | ">i4" => (4usize, false),
        "<f8" | ">f8" => (8usize, false),
        "<i2" | ">i2" => (2usize, false),
        "<c8" | ">c8" => (8usize, true),
        "<c16" | ">c16" => (16usize, true),
        other => {
            return Err(SignalError::new(format!(
                "unsupported .npy dtype `{other}` (supported: <f4, >f4, <f8, >f8, <i2, >i2, <i4, >i4, <c8, >c8, <c16, >c16)"
            )));
        }
    };

    if !data.len().is_multiple_of(elem_size) {
        return Err(SignalError::new(
            ".npy data length is not a multiple of the element size",
        ));
    }
    let count = data.len() / elem_size;
    check_sample_count(count)?;

    let mut samples = Vec::with_capacity(count);
    match descr.as_str() {
        "<f4" => {
            for &c in data.as_chunks::<4>().0 {
                samples.push(Complex::real(f32::from_le_bytes(c) as f64));
            }
        }
        ">f4" => {
            for &c in data.as_chunks::<4>().0 {
                samples.push(Complex::real(f32::from_be_bytes(c) as f64));
            }
        }
        "<f8" => {
            for &c in data.as_chunks::<8>().0 {
                samples.push(Complex::real(f64::from_le_bytes(c)));
            }
        }
        ">f8" => {
            for &c in data.as_chunks::<8>().0 {
                samples.push(Complex::real(f64::from_be_bytes(c)));
            }
        }
        "<i2" => {
            for &c in data.as_chunks::<2>().0 {
                samples.push(Complex::real(i16::from_le_bytes(c) as f64));
            }
        }
        ">i2" => {
            for &c in data.as_chunks::<2>().0 {
                samples.push(Complex::real(i16::from_be_bytes(c) as f64));
            }
        }
        "<i4" => {
            for &c in data.as_chunks::<4>().0 {
                samples.push(Complex::real(i32::from_le_bytes(c) as f64));
            }
        }
        ">i4" => {
            for &c in data.as_chunks::<4>().0 {
                samples.push(Complex::real(i32::from_be_bytes(c) as f64));
            }
        }
        "<c8" => {
            for c in data.as_chunks::<8>().0 {
                let re = f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64;
                let im = f32::from_le_bytes([c[4], c[5], c[6], c[7]]) as f64;
                samples.push(Complex::new(re, im));
            }
        }
        ">c8" => {
            for c in data.as_chunks::<8>().0 {
                let re = f32::from_be_bytes([c[0], c[1], c[2], c[3]]) as f64;
                let im = f32::from_be_bytes([c[4], c[5], c[6], c[7]]) as f64;
                samples.push(Complex::new(re, im));
            }
        }
        "<c16" => {
            for c in data.as_chunks::<16>().0 {
                let re = f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
                let im = f64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
                samples.push(Complex::new(re, im));
            }
        }
        ">c16" => {
            for c in data.as_chunks::<16>().0 {
                let re = f64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
                let im = f64::from_be_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
                samples.push(Complex::new(re, im));
            }
        }
        _ => unreachable!(),
    }

    Ok(SampleSeries {
        samples,
        is_complex,
        format: CaptureFormat::Npy,
        source_dtype: descr,
    })
}

fn extract_npy_descr(header: &str) -> Option<String> {
    let key_idx = header
        .find("'descr'")
        .or_else(|| header.find("\"descr\""))?;
    let after_key = &header[key_idx + 7..];
    let colon = after_key.find(':')?;
    let rest = after_key[colon + 1..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = &rest[quote.len_utf8()..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_npy(descr: &str, shape: &str, payload: &[u8]) -> Vec<u8> {
        let mut dict =
            format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': {shape}, }}");
        while (10 + dict.len() + 1) % 64 != 0 {
            dict.push(' ');
        }
        dict.push('\n');
        let mut out = Vec::new();
        out.extend_from_slice(b"\x93NUMPY");
        out.push(1);
        out.push(0);
        out.extend_from_slice(&(dict.len() as u16).to_le_bytes());
        out.extend_from_slice(dict.as_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn npy_complex64_and_float32_round_trip() {
        let mut payload = Vec::new();
        for (re, im) in [(1.5_f32, -0.25_f32), (0.0_f32, 2.0_f32)] {
            payload.extend_from_slice(&re.to_le_bytes());
            payload.extend_from_slice(&im.to_le_bytes());
        }
        let npy = make_npy("<c8", "(2,)", &payload);
        let parsed = parse_capture(&npy, CaptureFormat::Npy, None).unwrap();
        assert!(parsed.is_complex);
        assert_eq!(parsed.samples.len(), 2);
        assert!((parsed.samples[0].re - 1.5).abs() < 1e-6);
        assert!((parsed.samples[0].im + 0.25).abs() < 1e-6);
        assert!((parsed.samples[1].im - 2.0).abs() < 1e-6);
    }

    #[test]
    fn hex_signed_fixed_point_and_csv_iq_parse() {
        // 16-bit Q1.15: 0x4000 = +0.5, 0xC000 = -0.5
        let hex = b"// test vector\n@0000\n4000\nC000\n";
        let series = parse_capture(
            hex,
            CaptureFormat::Hex,
            Some(HexParseOptions {
                bit_width: 16,
                frac_bits: 15,
                signed: true,
                interleaved_iq: false,
            }),
        )
        .unwrap();
        assert_eq!(series.samples.len(), 2);
        assert!((series.samples[0].re - 0.5).abs() < 1e-12);
        assert!((series.samples[1].re + 0.5).abs() < 1e-12);

        let csv = b"i,q\n1.0,-2.0\n0.5,0.25\n";
        let iq = parse_capture(csv, CaptureFormat::Csv, None).unwrap();
        assert!(iq.is_complex);
        assert_eq!(iq.samples.len(), 2);
        assert_eq!(iq.samples[0], Complex::new(1.0, -2.0));
    }
}
