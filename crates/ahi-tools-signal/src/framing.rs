//! Pure-Rust `.pcap`/`.pcapng` summary reader, arbitrary bitfield frame decoder,
//! parameterized CRC-8/16/32, LFSR verifier, and bit-level frame differ with
//! automatic framing-bug diagnosis (byte swap, bit reversal, polarity inversion, bit slip).

use serde::{Deserialize, Serialize};

use crate::SignalError;

/// One packet preview in a [`PcapSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PacketPreview {
    pub index: usize,
    pub timestamp_sec: f64,
    pub captured_len: usize,
    pub original_len: usize,
    pub preview_hex: String,
}

/// Summary of a `.pcap` or `.pcapng` capture file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PcapSummary {
    pub format: String,
    pub link_type: u32,
    pub packet_count: usize,
    pub total_bytes: u64,
    pub min_len: usize,
    pub max_len: usize,
    pub packets: Vec<PacketPreview>,
}

/// Bit numbering convention for [`BitFieldSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BitOrder {
    #[default]
    Msb0,
    Lsb0,
}

/// Display format for a decoded bitfield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BitDisplay {
    #[default]
    Unsigned,
    Signed,
    Hex,
    Ascii,
}

/// Specification for extracting one (possibly non-byte-aligned) bitfield from a frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitFieldSpec {
    pub name: String,
    pub bit_offset: usize,
    pub bit_len: usize,
    #[serde(default)]
    pub order: BitOrder,
    #[serde(default)]
    pub display: BitDisplay,
}

/// Decoded value of a [`BitFieldSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedField {
    pub name: String,
    pub bit_offset: usize,
    pub bit_len: usize,
    pub raw_hex: String,
    pub value: String,
}

/// Parameterized CRC-8 / CRC-16 / CRC-32 configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcParams {
    pub width: u8,
    pub poly: u32,
    #[serde(default)]
    pub init: u32,
    #[serde(default)]
    pub ref_in: bool,
    #[serde(default)]
    pub ref_out: bool,
    #[serde(default)]
    pub xor_out: u32,
    #[serde(default)]
    pub start_byte: Option<usize>,
    #[serde(default)]
    pub end_byte: Option<usize>,
    #[serde(default)]
    pub expected_hex: Option<String>,
}

/// CRC computation output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrcResult {
    pub width: u8,
    pub computed_hex: String,
    pub expected_hex: Option<String>,
    pub matches: Option<bool>,
}

/// Parameterized Galois/Fibonacci LFSR (PRBS) check configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LfsrParams {
    pub width: u8,
    pub taps_mask: u32,
    pub seed: u32,
    pub length_bits: usize,
    #[serde(default)]
    pub compare_start_bit: Option<usize>,
}

/// LFSR generation / verification result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LfsrResult {
    pub length_bits: usize,
    pub generated_hex: String,
    pub compared_bits: usize,
    pub mismatch_count: Option<usize>,
    pub first_mismatch_bit: Option<usize>,
}

/// Output of [`decode_frame`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameDecodeReport {
    pub byte_len: usize,
    pub bit_len: usize,
    pub fields: Vec<DecodedField>,
    pub crc: Option<CrcResult>,
    pub lfsr: Option<LfsrResult>,
}

/// Bit-level difference report with automatic common framing-bug diagnosis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameDiffReport {
    pub expected_bytes: usize,
    pub actual_bytes: usize,
    pub compared_bits: usize,
    pub hamming_distance: usize,
    pub exact_match: bool,
    pub hypotheses: Vec<String>,
    pub first_bit_diffs: Vec<usize>,
    pub first_byte_diffs: Vec<(usize, String, String)>,
}

/// Parse a hex string (ignoring whitespace, underscores, and leading `0x`).
pub fn parse_hex_bytes(input: &str) -> Result<Vec<u8>, SignalError> {
    let cleaned: String = input
        .trim()
        .strip_prefix("0x")
        .or_else(|| input.trim().strip_prefix("0X"))
        .unwrap_or(input.trim())
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != ':' && *c != '-')
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if !cleaned.len().is_multiple_of(2) {
        return Err(SignalError::new(
            "hex input must contain an even number of hex digits",
        ));
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair)
            .map_err(|_| SignalError::new("hex input contains non-ASCII bytes"))?;
        let b = u8::from_str_radix(s, 16)
            .map_err(|_| SignalError::new(format!("invalid hex byte `{s}`")))?;
        out.push(b);
    }
    Ok(out)
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Parse a classic `.pcap` or `.pcapng` byte buffer and return a bounded summary.
pub fn pcap_summary(bytes: &[u8], limit: usize) -> Result<PcapSummary, SignalError> {
    let limit = limit.clamp(1, 100);
    if bytes.len() < 24 {
        return Err(SignalError::new(
            "capture file too short to be pcap or pcapng",
        ));
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match magic {
        0xa1b2_c3d4 => parse_classic_pcap(bytes, true, false, limit),
        0xd4c3_b2a1 => parse_classic_pcap(bytes, false, false, limit),
        0xa1b2_3c4d => parse_classic_pcap(bytes, true, true, limit),
        0x4d3c_b2a1 => parse_classic_pcap(bytes, false, true, limit),
        0x0a0d_0d0a => parse_pcapng(bytes, limit),
        _ => Err(SignalError::new(
            "unrecognized capture magic (expected classic .pcap or .pcapng)",
        )),
    }
}

fn parse_classic_pcap(
    bytes: &[u8],
    le: bool,
    nanosec: bool,
    limit: usize,
) -> Result<PcapSummary, SignalError> {
    let r32 = |off: usize| -> u32 {
        let b = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
        if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };
    let link_type = r32(20);
    let mut pos = 24usize;
    let mut packet_count = 0usize;
    let mut total_bytes = 0u64;
    let mut min_len = usize::MAX;
    let mut max_len = 0usize;
    let mut packets = Vec::new();

    while pos + 16 <= bytes.len() {
        let ts_sec = r32(pos) as f64;
        let ts_sub = r32(pos + 4) as f64;
        let incl_len = r32(pos + 8) as usize;
        let orig_len = r32(pos + 12) as usize;
        pos += 16;
        if pos.saturating_add(incl_len) > bytes.len() {
            break;
        }
        let payload = &bytes[pos..pos + incl_len];
        pos += incl_len;

        let timestamp_sec = ts_sec + ts_sub / if nanosec { 1e9 } else { 1e6 };
        total_bytes = total_bytes.saturating_add(incl_len as u64);
        min_len = min_len.min(incl_len);
        max_len = max_len.max(incl_len);
        if packets.len() < limit {
            packets.push(PacketPreview {
                index: packet_count,
                timestamp_sec,
                captured_len: incl_len,
                original_len: orig_len,
                preview_hex: to_hex(&payload[..payload.len().min(32)]),
            });
        }
        packet_count += 1;
    }

    Ok(PcapSummary {
        format: if nanosec { "pcap_ns" } else { "pcap" }.to_owned(),
        link_type,
        packet_count,
        total_bytes,
        min_len: if packet_count == 0 { 0 } else { min_len },
        max_len,
        packets,
    })
}

fn parse_pcapng(bytes: &[u8], limit: usize) -> Result<PcapSummary, SignalError> {
    if bytes.len() < 28 {
        return Err(SignalError::new("truncated pcapng section header block"));
    }
    let bom = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let le = match bom {
        0x1a2b_3c4d => true,
        0x4d3c_2b1a => false,
        _ => return Err(SignalError::new("invalid pcapng byte-order magic")),
    };
    let r16 = |off: usize| -> u16 {
        let b = [bytes[off], bytes[off + 1]];
        if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    };
    let r32 = |off: usize| -> u32 {
        let b = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
        if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };

    let mut pos = 0usize;
    let mut link_type = 0u32;
    let mut packet_count = 0usize;
    let mut total_bytes = 0u64;
    let mut min_len = usize::MAX;
    let mut max_len = 0usize;
    let mut packets = Vec::new();

    while pos + 12 <= bytes.len() {
        let block_type = r32(pos);
        let block_len = r32(pos + 4) as usize;
        if block_len < 12
            || !block_len.is_multiple_of(4)
            || pos.saturating_add(block_len) > bytes.len()
        {
            break;
        }
        match block_type {
            0x0000_0001 if block_len >= 16 => {
                // Interface Description Block
                link_type = r16(pos + 8) as u32;
            }
            0x0000_0006 if block_len >= 32 => {
                // Enhanced Packet Block
                let ts_hi = r32(pos + 12) as u64;
                let ts_lo = r32(pos + 16) as u64;
                let cap_len = r32(pos + 20) as usize;
                let orig_len = r32(pos + 24) as usize;
                let data_start = pos + 28;
                if data_start.saturating_add(cap_len) <= pos + block_len - 4 {
                    let payload = &bytes[data_start..data_start + cap_len];
                    let ts_ticks = (ts_hi << 32) | ts_lo;
                    total_bytes = total_bytes.saturating_add(cap_len as u64);
                    min_len = min_len.min(cap_len);
                    max_len = max_len.max(cap_len);
                    if packets.len() < limit {
                        packets.push(PacketPreview {
                            index: packet_count,
                            timestamp_sec: (ts_ticks as f64) * 1e-6,
                            captured_len: cap_len,
                            original_len: orig_len,
                            preview_hex: to_hex(&payload[..payload.len().min(32)]),
                        });
                    }
                    packet_count += 1;
                }
            }
            0x0000_0003 if block_len >= 16 => {
                // Simple Packet Block
                let orig_len = r32(pos + 8) as usize;
                let cap_len = orig_len.min(block_len - 16);
                let payload = &bytes[pos + 12..pos + 12 + cap_len];
                total_bytes = total_bytes.saturating_add(cap_len as u64);
                min_len = min_len.min(cap_len);
                max_len = max_len.max(cap_len);
                if packets.len() < limit {
                    packets.push(PacketPreview {
                        index: packet_count,
                        timestamp_sec: 0.0,
                        captured_len: cap_len,
                        original_len: orig_len,
                        preview_hex: to_hex(&payload[..payload.len().min(32)]),
                    });
                }
                packet_count += 1;
            }
            _ => {}
        }
        pos += block_len;
    }

    Ok(PcapSummary {
        format: "pcapng".to_owned(),
        link_type,
        packet_count,
        total_bytes,
        min_len: if packet_count == 0 { 0 } else { min_len },
        max_len,
        packets,
    })
}

fn reflect_bits(mut val: u32, width: u8) -> u32 {
    let mut out = 0u32;
    for _ in 0..width {
        out = (out << 1) | (val & 1);
        val >>= 1;
    }
    out
}

/// Compute a parameterized CRC-8, CRC-16, or CRC-32 over `data`.
pub fn compute_crc(data: &[u8], params: &CrcParams) -> Result<u32, SignalError> {
    if !matches!(params.width, 8 | 16 | 32) {
        return Err(SignalError::new("CRC width must be 8, 16, or 32"));
    }
    let width = params.width;
    let mask = if width == 32 {
        u32::MAX
    } else {
        (1u32 << width) - 1
    };
    let top_bit = 1u32 << (width - 1);
    let mut crc = params.init & mask;

    for &byte in data {
        let b = if params.ref_in {
            byte.reverse_bits()
        } else {
            byte
        };
        crc ^= (b as u32) << (width - 8);
        for _ in 0..8 {
            if (crc & top_bit) != 0 {
                crc = ((crc << 1) ^ params.poly) & mask;
            } else {
                crc = (crc << 1) & mask;
            }
        }
    }
    if params.ref_out {
        crc = reflect_bits(crc, width);
    }
    Ok((crc ^ params.xor_out) & mask)
}

/// Generate `length_bits` output bits from a right-shifting Galois/Fibonacci LFSR.
/// Returns packed MSB-first bytes along with individual bits (`0`/`1`).
pub fn generate_lfsr_bits(params: &LfsrParams) -> Result<(Vec<u8>, Vec<u8>), SignalError> {
    if !(2..=32).contains(&params.width) {
        return Err(SignalError::new("LFSR width must be between 2 and 32"));
    }
    if params.length_bits == 0 || params.length_bits > 65_536 {
        return Err(SignalError::new(
            "LFSR length_bits must be between 1 and 65536",
        ));
    }
    let mask = if params.width == 32 {
        u32::MAX
    } else {
        (1u32 << params.width) - 1
    };
    let mut state = params.seed & mask;
    if state == 0 {
        return Err(SignalError::new("LFSR seed must be non-zero"));
    }
    let taps = params.taps_mask & mask;
    let mut bits = Vec::with_capacity(params.length_bits);
    let mut packed = vec![0u8; params.length_bits.div_ceil(8)];

    for i in 0..params.length_bits {
        let out_bit = (state & 1) as u8;
        bits.push(out_bit);
        if out_bit != 0 {
            packed[i / 8] |= 1u8 << (7 - (i % 8));
        }
        let feedback = (state & taps).count_ones() & 1;
        state = (state >> 1) | (feedback << (params.width - 1));
    }
    Ok((packed, bits))
}

fn read_bit(bytes: &[u8], bit_index: usize, order: BitOrder) -> u8 {
    let byte = bytes[bit_index / 8];
    let shift = match order {
        BitOrder::Msb0 => 7 - (bit_index % 8),
        BitOrder::Lsb0 => bit_index % 8,
    };
    (byte >> shift) & 1
}

/// Decode arbitrary bitfields, optional CRC, and optional LFSR check on a hex frame.
pub fn decode_frame(
    hex: &str,
    fields: &[BitFieldSpec],
    crc: Option<&CrcParams>,
    lfsr: Option<&LfsrParams>,
) -> Result<FrameDecodeReport, SignalError> {
    let bytes = parse_hex_bytes(hex)?;
    let bit_len = bytes.len() * 8;
    let mut decoded = Vec::with_capacity(fields.len());

    for spec in fields {
        if spec.bit_len == 0 || spec.bit_len > 64 {
            return Err(SignalError::new(format!(
                "field `{}` bit_len must be between 1 and 64",
                spec.name
            )));
        }
        if spec.bit_offset.saturating_add(spec.bit_len) > bit_len {
            return Err(SignalError::new(format!(
                "field `{}` extends past end of {bit_len}-bit frame",
                spec.name
            )));
        }
        let mut val = 0u64;
        for i in 0..spec.bit_len {
            let bit = read_bit(&bytes, spec.bit_offset + i, spec.order) as u64;
            match spec.order {
                BitOrder::Msb0 => val = (val << 1) | bit,
                BitOrder::Lsb0 => val |= bit << i,
            }
        }
        let hex_digits = spec.bit_len.div_ceil(4);
        let raw_hex = format!("0x{val:0hex_digits$x}");
        let value = match spec.display {
            BitDisplay::Unsigned => val.to_string(),
            BitDisplay::Signed => {
                let sign = 1u64 << (spec.bit_len - 1);
                let signed = if (val & sign) != 0 && spec.bit_len < 64 {
                    (val | !((1u64 << spec.bit_len) - 1)) as i64
                } else {
                    val as i64
                };
                signed.to_string()
            }
            BitDisplay::Hex => raw_hex.clone(),
            BitDisplay::Ascii => {
                let byte_count = spec.bit_len.div_ceil(8);
                let mut s = String::new();
                for shift in (0..byte_count).rev() {
                    let b = ((val >> (shift * 8)) & 0xff) as u8;
                    if b.is_ascii_graphic() || b == b' ' {
                        s.push(b as char);
                    } else {
                        s.push('.');
                    }
                }
                s
            }
        };
        decoded.push(DecodedField {
            name: spec.name.clone(),
            bit_offset: spec.bit_offset,
            bit_len: spec.bit_len,
            raw_hex,
            value,
        });
    }

    let crc_result = if let Some(params) = crc {
        let start = params.start_byte.unwrap_or(0);
        let end = params.end_byte.unwrap_or(bytes.len());
        if start > end || end > bytes.len() {
            return Err(SignalError::new("CRC byte range is out of bounds"));
        }
        let computed = compute_crc(&bytes[start..end], params)?;
        let hex_width = (params.width / 4) as usize;
        let computed_hex = format!("0x{computed:0hex_width$x}");
        let (expected_hex, matches) = if let Some(exp_str) = &params.expected_hex {
            let cleaned = exp_str
                .trim()
                .strip_prefix("0x")
                .or_else(|| exp_str.trim().strip_prefix("0X"))
                .unwrap_or(exp_str.trim());
            let exp_val = u32::from_str_radix(cleaned, 16)
                .map_err(|_| SignalError::new("invalid expected_hex for CRC"))?;
            (
                Some(format!("0x{exp_val:0hex_width$x}")),
                Some(exp_val == computed),
            )
        } else {
            (None, None)
        };
        Some(CrcResult {
            width: params.width,
            computed_hex,
            expected_hex,
            matches,
        })
    } else {
        None
    };

    let lfsr_result = if let Some(params) = lfsr {
        let (packed, bits) = generate_lfsr_bits(params)?;
        let preview_bytes = packed.len().min(64);
        let generated_hex = to_hex(&packed[..preview_bytes]);
        let (compared_bits, mismatch_count, first_mismatch_bit) =
            if let Some(start_bit) = params.compare_start_bit {
                if start_bit >= bit_len {
                    return Err(SignalError::new("LFSR compare_start_bit is past frame end"));
                }
                let cmp_len = bits.len().min(bit_len - start_bit);
                let mut mismatches = 0usize;
                let mut first = None;
                for (i, &want) in bits.iter().enumerate().take(cmp_len) {
                    let got = read_bit(&bytes, start_bit + i, BitOrder::Msb0);
                    if got != want {
                        mismatches += 1;
                        if first.is_none() {
                            first = Some(i);
                        }
                    }
                }
                (cmp_len, Some(mismatches), first)
            } else {
                (0, None, None)
            };
        Some(LfsrResult {
            length_bits: params.length_bits,
            generated_hex,
            compared_bits,
            mismatch_count,
            first_mismatch_bit,
        })
    } else {
        None
    };

    Ok(FrameDecodeReport {
        byte_len: bytes.len(),
        bit_len,
        fields: decoded,
        crc: crc_result,
        lfsr: lfsr_result,
    })
}

/// Compare two hex frames at the bit level and automatically diagnose common
/// comms framing mistakes (byte-swap, bit-reversal, inverted polarity, bit-slip).
pub fn diff_frames(expected_hex: &str, actual_hex: &str) -> Result<FrameDiffReport, SignalError> {
    let expected = parse_hex_bytes(expected_hex)?;
    let actual = parse_hex_bytes(actual_hex)?;
    let cmp_bytes = expected.len().min(actual.len());
    let compared_bits = cmp_bytes * 8;

    let mut hamming = 0usize;
    let mut first_bit_diffs = Vec::new();
    let mut first_byte_diffs = Vec::new();

    for i in 0..cmp_bytes {
        let xor = expected[i] ^ actual[i];
        if xor != 0 {
            if first_byte_diffs.len() < 32 {
                first_byte_diffs.push((
                    i,
                    format!("0x{:02x}", expected[i]),
                    format!("0x{:02x}", actual[i]),
                ));
            }
            for bit in 0..8 {
                if (xor & (1 << (7 - bit))) != 0 {
                    hamming += 1;
                    if first_bit_diffs.len() < 64 {
                        first_bit_diffs.push(i * 8 + bit);
                    }
                }
            }
        }
    }

    let exact_match = expected == actual;
    let mut hypotheses = Vec::new();
    if exact_match {
        hypotheses.push("exact_match".to_owned());
    } else if cmp_bytes >= 2 {
        // 1. Inverted polarity (~expected == actual)
        if expected[..cmp_bytes]
            .iter()
            .zip(&actual[..cmp_bytes])
            .all(|(e, a)| !e == *a)
        {
            hypotheses.push("inverted_polarity: every bit is inverted (XOR 0xFF)".to_owned());
        }
        // 2. Per-byte bit reversal (MSB-first vs LSB-first)
        if expected[..cmp_bytes]
            .iter()
            .zip(&actual[..cmp_bytes])
            .all(|(e, a)| e.reverse_bits() == *a)
        {
            hypotheses.push(
                "bit_reversed_per_byte: byte bit-order is reversed (MSB0 vs LSB0)".to_owned(),
            );
        }
        // 3. 16-bit byte swap
        if cmp_bytes.is_multiple_of(2)
            && expected[..cmp_bytes]
                .as_chunks::<2>()
                .0
                .iter()
                .zip(actual[..cmp_bytes].as_chunks::<2>().0)
                .all(|(e, a)| e[0] == a[1] && e[1] == a[0])
        {
            hypotheses.push("byte_swapped_16: 16-bit endianness swap detected".to_owned());
        }
        // 4. 32-bit byte swap
        if cmp_bytes >= 4
            && cmp_bytes.is_multiple_of(4)
            && expected[..cmp_bytes]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(actual[..cmp_bytes].as_chunks::<4>().0)
                .all(|(e, a)| e[0] == a[3] && e[1] == a[2] && e[2] == a[1] && e[3] == a[0])
        {
            hypotheses.push("byte_swapped_32: 32-bit endianness swap detected".to_owned());
        }
        // 5. Bit slip (±1..±7 bits)
        if compared_bits >= 16 && hamming > 0 {
            let mut best_shift = 0isize;
            let mut best_dist = hamming;
            for shift in -7_isize..=7 {
                if shift == 0 {
                    continue;
                }
                let mut dist = 0usize;
                let mut count = 0usize;
                for b in 0..compared_bits {
                    let a_idx = (b as isize) + shift;
                    if a_idx >= 0 && (a_idx as usize) < compared_bits {
                        let eb = read_bit(&expected, b, BitOrder::Msb0);
                        let ab = read_bit(&actual, a_idx as usize, BitOrder::Msb0);
                        if eb != ab {
                            dist += 1;
                        }
                        count += 1;
                    }
                }
                if count >= 8 && dist < best_dist {
                    best_dist = dist;
                    best_shift = shift;
                }
            }
            if best_shift != 0 && best_dist * 5 <= hamming {
                hypotheses.push(format!(
                    "bit_slip({best_shift:+}): shifting actual by {best_shift:+} bits reduces mismatches from {hamming} to {best_dist}"
                ));
            }
        }
    }

    Ok(FrameDiffReport {
        expected_bytes: expected.len(),
        actual_bytes: actual.len(),
        compared_bits,
        hamming_distance: hamming,
        exact_match,
        hypotheses,
        first_bit_diffs,
        first_byte_diffs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_crc_check_values_match_catalogue() {
        let check = b"123456789";
        // CRC-32/ISO-HDLC = 0xCBF43926
        let crc32 = compute_crc(
            check,
            &CrcParams {
                width: 32,
                poly: 0x04C1_1DB7,
                init: 0xFFFF_FFFF,
                ref_in: true,
                ref_out: true,
                xor_out: 0xFFFF_FFFF,
                start_byte: None,
                end_byte: None,
                expected_hex: None,
            },
        )
        .unwrap();
        assert_eq!(crc32, 0xCBF4_3926);

        // CRC-16/CCITT-FALSE = 0x29B1
        let crc16 = compute_crc(
            check,
            &CrcParams {
                width: 16,
                poly: 0x1021,
                init: 0xFFFF,
                ref_in: false,
                ref_out: false,
                xor_out: 0x0000,
                start_byte: None,
                end_byte: None,
                expected_hex: None,
            },
        )
        .unwrap();
        assert_eq!(crc16, 0x29B1);

        // CRC-8/SMBUS = 0xF4
        let crc8 = compute_crc(
            check,
            &CrcParams {
                width: 8,
                poly: 0x07,
                init: 0x00,
                ref_in: false,
                ref_out: false,
                xor_out: 0x00,
                start_byte: None,
                end_byte: None,
                expected_hex: None,
            },
        )
        .unwrap();
        assert_eq!(crc8, 0xF4);
    }

    #[test]
    fn decode_frame_extracts_non_byte_aligned_fields_and_verifies_crc() {
        // 0xA5 = 1010_0101, 0x3C = 0011_1100
        let report = decode_frame(
            "a53c",
            &[
                BitFieldSpec {
                    name: "sync".into(),
                    bit_offset: 0,
                    bit_len: 4,
                    order: BitOrder::Msb0,
                    display: BitDisplay::Hex,
                },
                BitFieldSpec {
                    name: "mid".into(),
                    bit_offset: 4,
                    bit_len: 6, // 0101_00 = 20
                    order: BitOrder::Msb0,
                    display: BitDisplay::Unsigned,
                },
                BitFieldSpec {
                    name: "signed_tail".into(),
                    bit_offset: 10,
                    bit_len: 6, // 11_1100 = -4 in 6-bit two's complement
                    order: BitOrder::Msb0,
                    display: BitDisplay::Signed,
                },
            ],
            None,
            None,
        )
        .unwrap();
        assert_eq!(report.fields[0].value, "0xa");
        assert_eq!(report.fields[1].value, "20");
        assert_eq!(report.fields[2].value, "-4");
    }

    #[test]
    fn diff_frames_detects_bit_slip_and_byte_swap() {
        // Expected: 0x12345678; shifted left by 1 bit -> 0x2468acf0
        let slip = diff_frames("12345678", "2468acf0").unwrap();
        assert!(
            slip.hypotheses
                .iter()
                .any(|h| h.starts_with("bit_slip(-1)")),
            "expected bit_slip(-1), got {:?}",
            slip.hypotheses
        );

        let swap = diff_frames("12345678", "34127856").unwrap();
        assert!(swap
            .hypotheses
            .iter()
            .any(|h| h.starts_with("byte_swapped_16")));
    }

    #[test]
    fn classic_pcap_round_trip() {
        let mut pcap = Vec::new();
        // Global header (LE, microsecond)
        pcap.extend_from_slice(&0xa1b2_c3d4_u32.to_le_bytes());
        pcap.extend_from_slice(&2u16.to_le_bytes());
        pcap.extend_from_slice(&4u16.to_le_bytes());
        pcap.extend_from_slice(&0i32.to_le_bytes());
        pcap.extend_from_slice(&0u32.to_le_bytes());
        pcap.extend_from_slice(&65535u32.to_le_bytes());
        pcap.extend_from_slice(&1u32.to_le_bytes()); // Ethernet
                                                     // One packet: 4 bytes payload
        pcap.extend_from_slice(&1000u32.to_le_bytes());
        pcap.extend_from_slice(&500_000u32.to_le_bytes());
        pcap.extend_from_slice(&4u32.to_le_bytes());
        pcap.extend_from_slice(&4u32.to_le_bytes());
        pcap.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

        let summary = pcap_summary(&pcap, 10).unwrap();
        assert_eq!(summary.format, "pcap");
        assert_eq!(summary.link_type, 1);
        assert_eq!(summary.packet_count, 1);
        assert_eq!(summary.packets[0].preview_hex, "deadbeef");
        assert!((summary.packets[0].timestamp_sec - 1000.5).abs() < 1e-9);
    }
}
