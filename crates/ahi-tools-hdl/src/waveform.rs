//! Pure-Rust IEEE 1364 VCD waveform parser and query engine.
//!
//! Supports listing signals, clock- or event-aligned sampling with configurable
//! radices (`hex`, `bin`, `unsigned`, `signed`, `fixed`), condition search
//! (`x_or_z`, `posedge`, `negedge`, `change`, `equals`), and golden-vs-candidate
//! waveform diffing.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::HdlError;

/// Metadata for a single VCD variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdSignalInfo {
    pub full_name: String,
    pub var_type: String,
    pub width: usize,
    pub id_code: String,
}

/// Output of [`waveform_signals`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdSignalsReport {
    pub timescale: Option<String>,
    pub total_signals: usize,
    pub matched_signals: usize,
    pub end_time: u64,
    pub signals: Vec<VcdSignalInfo>,
}

/// Formatting radix for sampled VCD values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Radix {
    #[default]
    Hex,
    Bin,
    Unsigned,
    Signed,
    /// Fixed-point two's-complement with `frac_bits` fractional bits.
    Fixed {
        frac_bits: u8,
    },
}

/// One row of a sampled VCD table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdSampleRow {
    pub time: u64,
    pub cycle: Option<usize>,
    pub values: BTreeMap<String, String>,
}

/// Output of [`waveform_sample`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdSampleTable {
    pub timescale: Option<String>,
    pub clock_signal: Option<String>,
    pub signals: Vec<String>,
    pub total_rows_seen: usize,
    pub truncated: bool,
    pub rows: Vec<VcdSampleRow>,
}

/// Search predicate for [`waveform_find`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum FindCondition {
    XOrZ,
    Posedge,
    Negedge,
    Change,
    Equals { value: String },
}

/// One match returned by [`waveform_find`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdFindHit {
    pub time: u64,
    pub previous: Option<String>,
    pub value: String,
}

/// Output of [`waveform_find`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdFindReport {
    pub signal: String,
    pub timescale: Option<String>,
    pub total_hits: usize,
    pub hits: Vec<VcdFindHit>,
}

/// Output of [`waveform_diff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcdDiffReport {
    pub matched: bool,
    pub compared_points: usize,
    pub first_mismatch_time: Option<u64>,
    pub first_mismatch_cycle: Option<usize>,
    pub mismatches: Vec<SignalMismatch>,
}

/// One diverging signal value at the first mismatch point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalMismatch {
    pub signal: String,
    pub golden: String,
    pub candidate: String,
}

#[derive(Debug, Clone)]
struct ParsedVcdHeader {
    timescale: Option<String>,
    signals: Vec<VcdSignalInfo>,
    name_to_id: HashMap<String, (String, usize)>,
    body_offset: usize,
}

fn parse_header(vcd: &str) -> Result<ParsedVcdHeader, HdlError> {
    let mut timescale = None;
    let mut scope_stack: Vec<String> = Vec::new();
    let mut signals = Vec::new();
    let mut name_to_id = HashMap::new();

    // Scan header tokens up to `$enddefinitions ... $end`.
    let mut pos = 0usize;
    let bytes = vcd.as_bytes();
    let next_token = |p: &mut usize| -> Option<&str> {
        while *p < bytes.len() && bytes[*p].is_ascii_whitespace() {
            *p += 1;
        }
        if *p >= bytes.len() {
            return None;
        }
        let start = *p;
        while *p < bytes.len() && !bytes[*p].is_ascii_whitespace() {
            *p += 1;
        }
        Some(&vcd[start..*p])
    };

    let mut found_enddefs = false;
    while let Some(tok) = next_token(&mut pos) {
        match tok {
            "$timescale" => {
                let mut parts = Vec::new();
                while let Some(t) = next_token(&mut pos) {
                    if t == "$end" {
                        break;
                    }
                    parts.push(t);
                }
                if !parts.is_empty() {
                    timescale = Some(parts.join(" "));
                }
            }
            "$scope" => {
                let _kind = next_token(&mut pos);
                if let Some(name) = next_token(&mut pos) {
                    scope_stack.push(name.to_owned());
                }
                while let Some(t) = next_token(&mut pos) {
                    if t == "$end" {
                        break;
                    }
                }
            }
            "$upscope" => {
                scope_stack.pop();
                while let Some(t) = next_token(&mut pos) {
                    if t == "$end" {
                        break;
                    }
                }
            }
            "$var" => {
                let var_type = next_token(&mut pos).unwrap_or("wire").to_owned();
                let width: usize = next_token(&mut pos)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
                let id_code = next_token(&mut pos).unwrap_or("").to_owned();
                let mut ref_parts = Vec::new();
                while let Some(t) = next_token(&mut pos) {
                    if t == "$end" {
                        break;
                    }
                    ref_parts.push(t);
                }
                if !id_code.is_empty() && !ref_parts.is_empty() {
                    let short_name = ref_parts[0];
                    let full_name = if scope_stack.is_empty() {
                        short_name.to_owned()
                    } else {
                        format!("{}.{short_name}", scope_stack.join("."))
                    };
                    name_to_id.insert(full_name.clone(), (id_code.clone(), width));
                    signals.push(VcdSignalInfo {
                        full_name,
                        var_type,
                        width,
                        id_code,
                    });
                }
            }
            "$enddefinitions" => {
                while let Some(t) = next_token(&mut pos) {
                    if t == "$end" {
                        break;
                    }
                }
                found_enddefs = true;
                break;
            }
            t if t.starts_with('$') => {
                while let Some(inner) = next_token(&mut pos) {
                    if inner == "$end" {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    if !found_enddefs {
        return Err(HdlError::new(
            "invalid VCD: missing `$enddefinitions $end` header terminator",
        ));
    }

    Ok(ParsedVcdHeader {
        timescale,
        signals,
        name_to_id,
        body_offset: pos,
    })
}

/// Iterate VCD body timestamps and value-change batches, invoking `on_step(time, changes)`
/// once all changes at timestamp `time` have been applied to `state`.
fn stream_vcd_body<F>(
    body: &str,
    tracked_ids: &HashMap<String, usize>,
    mut on_step: F,
) -> Result<u64, HdlError>
where
    F: FnMut(u64, &[String], bool) -> bool,
{
    let mut state: Vec<String> = vec!["x".to_owned(); tracked_ids.len()];
    let mut current_time: Option<u64> = None;
    let mut end_time: u64 = 0;
    let mut changed_at_time = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('$') {
            // Skip $dumpvars, $dumpoff, $dumpall, $comment, $end
            continue;
        }
        if let Some(ts_str) = line.strip_prefix('#') {
            if let Some(prev_t) = current_time {
                if !on_step(prev_t, &state, changed_at_time) {
                    return Ok(end_time);
                }
            }
            let ts: u64 = ts_str
                .trim()
                .parse()
                .map_err(|_| HdlError::new(format!("invalid VCD timestamp `{line}`")))?;
            current_time = Some(ts);
            end_time = end_time.max(ts);
            changed_at_time = false;
            continue;
        }

        // Vector change: `b1010 id` or `r1.23 id`
        let first = line.as_bytes()[0];
        if matches!(first, b'b' | b'B' | b'r' | b'R') {
            if let Some((val_part, id_part)) = line[1..].split_once(char::is_whitespace) {
                let id = id_part.trim();
                if let Some(&slot) = tracked_ids.get(id) {
                    let normalized = if matches!(first, b'b' | b'B') {
                        val_part.to_ascii_lowercase()
                    } else {
                        format!("r{val_part}")
                    };
                    if state[slot] != normalized {
                        state[slot] = normalized;
                        changed_at_time = true;
                    }
                }
            }
        } else if matches!(first, b'0' | b'1' | b'x' | b'X' | b'z' | b'Z') {
            // Scalar change: `0!`, `1#`, `x"` — look up `tracked_ids` first so
            // untracked signals (and `waveform_signals`) perform zero allocations.
            let id = line[1..].trim();
            if let Some(&slot) = tracked_ids.get(id) {
                let val = match first {
                    b'0' => "0",
                    b'1' => "1",
                    b'x' | b'X' => "x",
                    _ => "z",
                };
                if state[slot] != val {
                    state[slot].clear();
                    state[slot].push_str(val);
                    changed_at_time = true;
                }
            }
        }
    }

    if let Some(last_t) = current_time {
        let _ = on_step(last_t, &state, changed_at_time);
    }
    Ok(end_time)
}

fn format_bits(raw: &str, width: usize, radix: Radix) -> String {
    if let Some(real_str) = raw.strip_prefix('r') {
        return real_str.to_owned();
    }
    let clean = raw.to_ascii_lowercase();
    let has_xz = clean.bytes().any(|b| b != b'0' && b != b'1');
    match radix {
        Radix::Bin => format!("0b{clean}"),
        Radix::Hex => {
            if has_xz {
                return format!("0b{clean}");
            }
            bits_to_hex(&clean, width)
        }
        Radix::Unsigned => {
            if has_xz {
                return format!("0b{clean}");
            }
            u128::from_str_radix(&clean, 2)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| format!("0b{clean}"))
        }
        Radix::Signed => {
            if has_xz {
                return format!("0b{clean}");
            }
            format_signed_int(&clean, width)
                .map(|v| v.to_string())
                .unwrap_or_else(|| format!("0b{clean}"))
        }
        Radix::Fixed { frac_bits } => {
            if has_xz {
                return format!("0b{clean}");
            }
            format_signed_int(&clean, width)
                .map(|v| {
                    let scaled = (v as f64) * 2_f64.powi(-(frac_bits as i32));
                    format!("{scaled:.6}")
                })
                .unwrap_or_else(|| format!("0b{clean}"))
        }
    }
}

fn bits_to_hex(bits: &str, width: usize) -> String {
    let target_bits = width.max(bits.len()).max(1);
    let nibbles = target_bits.div_ceil(4);
    let padded_bits = nibbles * 4;
    let pad = padded_bits.saturating_sub(bits.len());
    let bytes = bits.as_bytes();
    let mut out = String::with_capacity(2 + nibbles);
    out.push_str("0x");
    for n in 0..nibbles {
        let mut val = 0u8;
        for b in 0..4 {
            let idx = n * 4 + b;
            let bit = if idx < pad {
                0
            } else {
                u8::from(bytes[idx - pad] == b'1')
            };
            val = (val << 1) | bit;
        }
        let ch = match val {
            0..=9 => (b'0' + val) as char,
            _ => (b'a' + (val - 10)) as char,
        };
        out.push(ch);
    }
    out
}

fn format_signed_int(bits: &str, width: usize) -> Option<i128> {
    if width == 0 || width > 128 {
        return None;
    }
    let raw = u128::from_str_radix(bits, 2).ok()?;
    let sign_bit = 1u128 << (width - 1);
    if (raw & sign_bit) != 0 && width < 128 {
        let mask = (1u128 << width) - 1;
        Some((raw | !mask) as i128)
    } else {
        Some(raw as i128)
    }
}

fn resolve_signal<'a>(
    header: &'a ParsedVcdHeader,
    query: &'a str,
) -> Result<(&'a str, &'a str, usize), HdlError> {
    if let Some((id, width)) = header.name_to_id.get(query) {
        return Ok((query, id.as_str(), *width));
    }
    // Allow unambiguous suffix match (e.g. `clk` matching `tb.dut.clk`).
    let suffix = format!(".{query}");
    let matches: Vec<&VcdSignalInfo> = header
        .signals
        .iter()
        .filter(|s| s.full_name.ends_with(&suffix))
        .collect();
    match matches.as_slice() {
        [only] => Ok((only.full_name.as_str(), only.id_code.as_str(), only.width)),
        [] => Err(HdlError::new(format!("signal `{query}` not found in VCD"))),
        _ => Err(HdlError::new(format!(
            "signal `{query}` is ambiguous ({} matches); specify full hierarchical name",
            matches.len()
        ))),
    }
}

/// List signals declared in a VCD header, optionally filtering by substring.
pub fn waveform_signals(
    vcd: &str,
    scope_filter: Option<&str>,
    limit: usize,
) -> Result<VcdSignalsReport, HdlError> {
    let header = parse_header(vcd)?;
    let limit = limit.clamp(1, 500);
    let empty_tracked = HashMap::new();
    let end_time = stream_vcd_body(&vcd[header.body_offset..], &empty_tracked, |_, _, _| true)?;

    let mut matched = Vec::new();
    let mut matched_count = 0usize;
    for sig in &header.signals {
        let keep = scope_filter.is_none_or(|f| sig.full_name.contains(f));
        if keep {
            matched_count += 1;
            if matched.len() < limit {
                matched.push(sig.clone());
            }
        }
    }

    Ok(VcdSignalsReport {
        timescale: header.timescale,
        total_signals: header.signals.len(),
        matched_signals: matched_count,
        end_time,
        signals: matched,
    })
}

/// Sample selected signals from a VCD trace over `[start_time, end_time]`.
/// When `clock_signal` is provided, emits one row per rising edge (`0 -> 1`) of
/// that clock; otherwise emits rows whenever any requested signal changes.
pub fn waveform_sample(
    vcd: &str,
    signal_names: &[String],
    start_time: u64,
    end_time: Option<u64>,
    clock_signal: Option<&str>,
    radix: Radix,
    limit: usize,
) -> Result<VcdSampleTable, HdlError> {
    if signal_names.is_empty() || signal_names.len() > 64 {
        return Err(HdlError::new("select between 1 and 64 signals to sample"));
    }
    let header = parse_header(vcd)?;
    let limit = limit.clamp(1, 500);

    let mut tracked_ids: HashMap<String, usize> = HashMap::new();
    let mut resolved_signals: Vec<(String, usize, usize)> = Vec::new(); // (full_name, slot, width)
    for name in signal_names {
        let (full, id, width) = resolve_signal(&header, name)?;
        let next_slot = tracked_ids.len();
        let slot = *tracked_ids.entry(id.to_owned()).or_insert(next_slot);
        resolved_signals.push((full.to_owned(), slot, width));
    }

    let clock_slot = if let Some(clk) = clock_signal {
        let (_, id, _) = resolve_signal(&header, clk)?;
        let next_slot = tracked_ids.len();
        Some(*tracked_ids.entry(id.to_owned()).or_insert(next_slot))
    } else {
        None
    };

    let mut rows = Vec::new();
    let mut total_rows_seen = 0usize;
    let mut truncated = false;
    let mut prev_clk = String::from("0");
    let mut cycle_idx = 0usize;

    stream_vcd_body(
        &vcd[header.body_offset..],
        &tracked_ids,
        |t, state, changed| {
            if let Some(end) = end_time {
                if t > end {
                    return false;
                }
            }
            let emit = if let Some(cslot) = clock_slot {
                let cur = &state[cslot];
                let posedge = prev_clk != "1" && cur == "1";
                prev_clk.clone_from(cur);
                if posedge {
                    cycle_idx += 1;
                }
                posedge && t >= start_time
            } else {
                changed && t >= start_time
            };

            if emit {
                total_rows_seen += 1;
                if rows.len() < limit {
                    let mut values = BTreeMap::new();
                    for (name, slot, width) in &resolved_signals {
                        values.insert(name.clone(), format_bits(&state[*slot], *width, radix));
                    }
                    rows.push(VcdSampleRow {
                        time: t,
                        cycle: clock_slot.map(|_| cycle_idx),
                        values,
                    });
                } else {
                    truncated = true;
                }
            }
            true
        },
    )?;

    Ok(VcdSampleTable {
        timescale: header.timescale,
        clock_signal: clock_signal.map(str::to_owned),
        signals: resolved_signals.into_iter().map(|(n, _, _)| n).collect(),
        total_rows_seen,
        truncated,
        rows,
    })
}

/// Find timestamps where `signal` satisfies `condition`.
pub fn waveform_find(
    vcd: &str,
    signal_name: &str,
    condition: &FindCondition,
    start_time: u64,
    limit: usize,
) -> Result<VcdFindReport, HdlError> {
    let header = parse_header(vcd)?;
    let (full_name, id, width) = resolve_signal(&header, signal_name)?;
    let full_name = full_name.to_owned();
    let limit = limit.clamp(1, 200);

    let mut tracked_ids = HashMap::new();
    tracked_ids.insert(id.to_owned(), 0usize);

    let mut hits = Vec::new();
    let mut total_hits = 0usize;
    let mut prev: Option<String> = None;

    let normalized_target = match condition {
        FindCondition::Equals { value } => Some(normalize_compare_value(value, width)),
        _ => None,
    };

    stream_vcd_body(&vcd[header.body_offset..], &tracked_ids, |t, state, _| {
        let cur = &state[0];
        let matched = if t >= start_time {
            match condition {
                FindCondition::XOrZ => cur.contains('x') || cur.contains('z'),
                FindCondition::Posedge => prev.as_deref().is_some_and(|p| p != "1") && cur == "1",
                FindCondition::Negedge => prev.as_deref().is_some_and(|p| p != "0") && cur == "0",
                FindCondition::Change => prev.as_deref().is_some_and(|p| p != cur.as_str()),
                FindCondition::Equals { .. } => {
                    let formatted = format_bits(cur, width, Radix::Hex);
                    normalized_target
                        .as_deref()
                        .is_some_and(|want| want == formatted || want == cur.as_str())
                }
            }
        } else {
            false
        };

        if matched {
            total_hits += 1;
            if hits.len() < limit {
                hits.push(VcdFindHit {
                    time: t,
                    previous: prev.as_deref().map(|p| format_bits(p, width, Radix::Hex)),
                    value: format_bits(cur, width, Radix::Hex),
                });
            }
        }
        prev = Some(cur.clone());
        true
    })?;

    Ok(VcdFindReport {
        signal: full_name,
        timescale: header.timescale,
        total_hits,
        hits,
    })
}

fn normalize_compare_value(value: &str, width: usize) -> String {
    let trimmed = value.trim().to_ascii_lowercase();
    if let Some(hex) = trimmed.strip_prefix("0x") {
        if let Ok(v) = u128::from_str_radix(hex, 16) {
            let digits = width.div_ceil(4).max(1);
            return format!("0x{v:0digits$x}");
        }
    }
    if let Ok(v) = trimmed.parse::<u128>() {
        let digits = width.div_ceil(4).max(1);
        return format!("0x{v:0digits$x}");
    }
    trimmed
}

/// Compare two VCD traces over `signals` (clock-aligned when `clock_signal` is
/// supplied) and pinpoint the first diverging timestamp/cycle.
pub fn waveform_diff(
    golden_vcd: &str,
    candidate_vcd: &str,
    signals: &[String],
    clock_signal: Option<&str>,
    start_time: u64,
) -> Result<VcdDiffReport, HdlError> {
    let g_table = waveform_sample(
        golden_vcd,
        signals,
        start_time,
        None,
        clock_signal,
        Radix::Hex,
        500,
    )?;
    let c_table = waveform_sample(
        candidate_vcd,
        signals,
        start_time,
        None,
        clock_signal,
        Radix::Hex,
        500,
    )?;

    let compare_len = g_table.rows.len().min(c_table.rows.len());
    for i in 0..compare_len {
        let gr = &g_table.rows[i];
        let cr = &c_table.rows[i];
        let mut mismatches = Vec::new();
        for (sig, gval) in &gr.values {
            let cval = cr
                .values
                .get(sig)
                .map(String::as_str)
                .unwrap_or("<missing>");
            if gval != cval {
                mismatches.push(SignalMismatch {
                    signal: sig.clone(),
                    golden: gval.clone(),
                    candidate: cval.to_owned(),
                });
            }
        }
        if !mismatches.is_empty() {
            return Ok(VcdDiffReport {
                matched: false,
                compared_points: i + 1,
                first_mismatch_time: Some(gr.time),
                first_mismatch_cycle: gr.cycle,
                mismatches,
            });
        }
    }

    if g_table.rows.len() != c_table.rows.len() {
        return Ok(VcdDiffReport {
            matched: false,
            compared_points: compare_len,
            first_mismatch_time: g_table
                .rows
                .get(compare_len)
                .or_else(|| c_table.rows.get(compare_len))
                .map(|r| r.time),
            first_mismatch_cycle: g_table
                .rows
                .get(compare_len)
                .or_else(|| c_table.rows.get(compare_len))
                .and_then(|r| r.cycle),
            mismatches: vec![SignalMismatch {
                signal: "<trace_length>".to_owned(),
                golden: format!("{} points", g_table.rows.len()),
                candidate: format!("{} points", c_table.rows.len()),
            }],
        });
    }

    Ok(VcdDiffReport {
        matched: true,
        compared_points: compare_len,
        first_mismatch_time: None,
        first_mismatch_cycle: None,
        mismatches: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_VCD: &str = r#"$timescale 1ns $end
$scope module tb $end
$var wire 1 ! clk $end
$var reg 8 " data $end
$upscope $end
$enddefinitions $end
#0
$dumpvars
0!
b00000000 "
$end
#5
1!
b00001010 "
#10
0!
#15
1!
b11111111 "
#20
0!
#25
1!
bxxxxxxxx "
"#;

    #[test]
    fn vcd_signals_sample_find_and_diff_work_end_to_end() {
        let sigs = waveform_signals(SAMPLE_VCD, None, 20).unwrap();
        assert_eq!(sigs.timescale.as_deref(), Some("1ns"));
        assert_eq!(sigs.total_signals, 2);
        assert_eq!(sigs.end_time, 25);

        let table = waveform_sample(
            SAMPLE_VCD,
            &["tb.data".into()],
            0,
            None,
            Some("tb.clk"),
            Radix::Hex,
            10,
        )
        .unwrap();
        assert_eq!(table.rows.len(), 3);
        assert_eq!(table.rows[0].time, 5);
        assert_eq!(table.rows[0].values["tb.data"], "0x0a");
        assert_eq!(table.rows[1].values["tb.data"], "0xff");

        // Signed radix interprets 0xff as -1.
        let signed = waveform_sample(
            SAMPLE_VCD,
            &["data".into()],
            0,
            None,
            Some("clk"),
            Radix::Signed,
            10,
        )
        .unwrap();
        assert_eq!(signed.rows[1].values["tb.data"], "-1");

        // Find X propagation at #25.
        let xhits = waveform_find(SAMPLE_VCD, "data", &FindCondition::XOrZ, 0, 10).unwrap();
        assert_eq!(xhits.total_hits, 1);
        assert_eq!(xhits.hits[0].time, 25);

        // Diff against modified candidate trace pinpoints cycle 2 (#15).
        let candidate = SAMPLE_VCD.replace("b11111111", "b11111110");
        let diff = waveform_diff(
            SAMPLE_VCD,
            &candidate,
            &["tb.data".into()],
            Some("tb.clk"),
            0,
        )
        .unwrap();
        assert!(!diff.matched);
        assert_eq!(diff.first_mismatch_time, Some(15));
        assert_eq!(diff.first_mismatch_cycle, Some(2));
        assert_eq!(diff.mismatches[0].golden, "0xff");
        assert_eq!(diff.mismatches[0].candidate, "0xfe");
    }
}
