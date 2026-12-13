//! CMSIS-SVD XML, YAML, and JSON register-map lookup and bitfield decoding.

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::HdlError;

/// One bitfield definition inside a hardware register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegFieldDef {
    pub name: String,
    pub lsb: u8,
    pub width: u8,
    pub access: Option<String>,
    pub description: Option<String>,
}

/// One hardware register definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterDef {
    pub peripheral: String,
    pub name: String,
    pub base_address: u64,
    pub offset: u64,
    pub address_hex: String,
    pub size_bits: u8,
    pub reset_value: Option<u64>,
    pub access: Option<String>,
    pub description: Option<String>,
    pub fields: Vec<RegFieldDef>,
}

/// Output of [`regmap_lookup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegMapLookupReport {
    pub format: String,
    pub query: String,
    pub total_registers: usize,
    pub matches: Vec<RegisterDef>,
}

/// One decoded bitfield value in [`RegMapDecodeReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedBitField {
    pub name: String,
    pub bits: String,
    pub value_hex: String,
    pub value_dec: u64,
    pub reset_hex: Option<String>,
    pub differs_from_reset: Option<bool>,
    pub access: Option<String>,
    pub description: Option<String>,
}

/// Output of [`regmap_decode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegMapDecodeReport {
    pub peripheral: String,
    pub register: String,
    pub address_hex: String,
    pub raw_hex: String,
    pub reset_hex: Option<String>,
    pub fields: Vec<DecodedBitField>,
}

fn parse_u64_num(s: &str) -> Option<u64> {
    let t = s.trim().replace('_', "");
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2).ok()
    } else {
        t.parse::<u64>().ok()
    }
}

fn parse_bit_range(range: &str) -> Option<(u8, u8)> {
    // Format `[msb:lsb]`
    let trimmed = range.trim().trim_start_matches('[').trim_end_matches(']');
    let (msb_s, lsb_s) = trimmed.split_once(':')?;
    let msb: u8 = msb_s.trim().parse().ok()?;
    let lsb: u8 = lsb_s.trim().parse().ok()?;
    if msb >= lsb && msb < 64 {
        Some((lsb, msb - lsb + 1))
    } else {
        None
    }
}

const MAX_YAML_EVENTS: usize = 100_000;
const MAX_YAML_DEPTH: usize = 64;

/// Reject YAML aliases/anchors, deep nesting, and excessive event counts
/// before materializing a tree with `YamlLoader` (blocks YAML alias bombs).
fn check_safe_yaml(text: &str) -> Result<(), HdlError> {
    use yaml_rust2::parser::{Event as YamlEvent, Parser};

    let mut parser = Parser::new_from_str(text);
    let mut depth = 0usize;
    let mut events = 0usize;
    let mut documents = 0usize;

    loop {
        let (event, _marker) = parser
            .next_token()
            .map_err(|e| HdlError::new(format!("invalid register-map YAML: {e}")))?;
        events += 1;
        if events > MAX_YAML_EVENTS {
            return Err(HdlError::new(
                "register-map YAML exceeds maximum event limit",
            ));
        }
        match event {
            YamlEvent::StreamEnd => break,
            YamlEvent::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err(HdlError::new("register-map YAML must be a single document"));
                }
            }
            YamlEvent::Alias(_) => {
                return Err(HdlError::new(
                    "YAML aliases and anchors are not allowed in register maps",
                ));
            }
            YamlEvent::MappingStart(anchor, _) | YamlEvent::SequenceStart(anchor, _) => {
                if anchor != 0 {
                    return Err(HdlError::new(
                        "YAML aliases and anchors are not allowed in register maps",
                    ));
                }
                depth += 1;
                if depth > MAX_YAML_DEPTH {
                    return Err(HdlError::new("register-map YAML nesting is too deep"));
                }
            }
            YamlEvent::MappingEnd | YamlEvent::SequenceEnd => {
                depth = depth.saturating_sub(1);
            }
            YamlEvent::Scalar(_, _, anchor, _) => {
                if anchor != 0 {
                    return Err(HdlError::new(
                        "YAML aliases and anchors are not allowed in register maps",
                    ));
                }
            }
            YamlEvent::Nothing | YamlEvent::StreamStart | YamlEvent::DocumentEnd => {}
        }
    }
    Ok(())
}

fn parse_regmap(text: &str) -> Result<(String, Vec<RegisterDef>), HdlError> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('<') {
        let regs = parse_svd_xml(text)?;
        return Ok(("cmsis_svd".to_owned(), regs));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let val: Value = serde_json::from_str(text)
            .map_err(|e| HdlError::new(format!("invalid register-map JSON: {e}")))?;
        let regs = parse_structured_value(&val)?;
        return Ok(("json".to_owned(), regs));
    }
    check_safe_yaml(text)?;
    let docs = yaml_rust2::YamlLoader::load_from_str(text)
        .map_err(|e| HdlError::new(format!("invalid register-map YAML: {e}")))?;
    let doc = docs
        .first()
        .ok_or_else(|| HdlError::new("register-map YAML is empty"))?;
    let val = yaml_to_json(doc);
    let regs = parse_structured_value(&val)?;
    Ok(("yaml".to_owned(), regs))
}

fn yaml_to_json(y: &yaml_rust2::Yaml) -> Value {
    match y {
        yaml_rust2::Yaml::Real(s) => s
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(s.clone())),
        yaml_rust2::Yaml::Integer(i) => Value::Number((*i).into()),
        yaml_rust2::Yaml::String(s) => Value::String(s.clone()),
        yaml_rust2::Yaml::Boolean(b) => Value::Bool(*b),
        yaml_rust2::Yaml::Array(arr) => Value::Array(arr.iter().map(yaml_to_json).collect()),
        yaml_rust2::Yaml::Hash(map) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in map {
                let key = match k {
                    yaml_rust2::Yaml::String(s) => s.clone(),
                    yaml_rust2::Yaml::Integer(i) => i.to_string(),
                    other => format!("{other:?}"),
                };
                obj.insert(key, yaml_to_json(v));
            }
            Value::Object(obj)
        }
        _ => Value::Null,
    }
}

fn parse_structured_value(val: &Value) -> Result<Vec<RegisterDef>, HdlError> {
    let mut out = Vec::new();
    let parse_reg_list = |periph: &str, base: u64, arr: &[Value], dst: &mut Vec<RegisterDef>| {
        for r in arr {
            let Some(name) = r.get("name").and_then(Value::as_str) else {
                continue;
            };
            let offset = r
                .get("offset")
                .or_else(|| r.get("address_offset"))
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(parse_u64_num)))
                .unwrap_or(0);
            let reset_value = r
                .get("reset")
                .or_else(|| r.get("reset_value"))
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(parse_u64_num)));
            let size_bits = r.get("size").and_then(Value::as_u64).unwrap_or(32) as u8;
            let access = r.get("access").and_then(Value::as_str).map(str::to_owned);
            let description = r
                .get("description")
                .and_then(Value::as_str)
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "));
            let mut fields = Vec::new();
            if let Some(farr) = r.get("fields").and_then(Value::as_array) {
                for f in farr {
                    let Some(fname) = f.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let (lsb, width) = if let Some(bits_str) = f.get("bits").and_then(Value::as_str)
                    {
                        parse_bit_range(bits_str).unwrap_or((0, 1))
                    } else {
                        let lsb = f
                            .get("lsb")
                            .or_else(|| f.get("bit_offset"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u8;
                        let width = f
                            .get("width")
                            .or_else(|| f.get("bit_width"))
                            .and_then(Value::as_u64)
                            .unwrap_or(1) as u8;
                        (lsb, width)
                    };
                    fields.push(RegFieldDef {
                        name: fname.to_owned(),
                        lsb,
                        width: width.max(1),
                        access: f.get("access").and_then(Value::as_str).map(str::to_owned),
                        description: f
                            .get("description")
                            .and_then(Value::as_str)
                            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")),
                    });
                }
            }
            let addr = base.wrapping_add(offset);
            dst.push(RegisterDef {
                peripheral: periph.to_owned(),
                name: name.to_owned(),
                base_address: base,
                offset,
                address_hex: format!("0x{addr:08x}"),
                size_bits,
                reset_value,
                access,
                description,
                fields,
            });
        }
    };

    if let Some(periphs) = val.get("peripherals").and_then(Value::as_array) {
        for p in periphs {
            let pname = p.get("name").and_then(Value::as_str).unwrap_or("PERIPH");
            let base = p
                .get("base_address")
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(parse_u64_num)))
                .unwrap_or(0);
            if let Some(regs) = p.get("registers").and_then(Value::as_array) {
                parse_reg_list(pname, base, regs, &mut out);
            }
        }
    } else if let Some(regs) = val.get("registers").and_then(Value::as_array) {
        let pname = val.get("name").and_then(Value::as_str).unwrap_or("BLOCK");
        let base = val
            .get("base_address")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(parse_u64_num)))
            .unwrap_or(0);
        parse_reg_list(pname, base, regs, &mut out);
    } else {
        return Err(HdlError::new(
            "register map must contain `peripherals` or `registers`",
        ));
    }

    Ok(out)
}

fn parse_svd_xml(xml: &str) -> Result<Vec<RegisterDef>, HdlError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut regs = Vec::new();

    // Active builders
    let mut periph_name = String::new();
    let mut periph_base = 0u64;
    let mut periph_derived_from: Option<String> = None;
    let mut derived_periphs: Vec<(String, u64, String)> = Vec::new();
    let mut in_register = false;
    let mut reg_name = String::new();
    let mut reg_offset = 0u64;
    let mut reg_size = 32u8;
    let mut reg_reset: Option<u64> = None;
    let mut reg_access: Option<String> = None;
    let mut reg_desc: Option<String> = None;
    let mut reg_fields: Vec<RegFieldDef> = Vec::new();

    let mut in_field = false;
    let mut f_name = String::new();
    let mut f_lsb = 0u8;
    let mut f_width = 1u8;
    let mut f_access: Option<String> = None;
    let mut f_desc: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag: String = e.name().as_ref().to_owned();
                if tag == "peripheral" {
                    periph_name.clear();
                    periph_base = 0;
                    periph_derived_from = None;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == "derivedFrom" && !attr.value.is_empty() {
                            periph_derived_from = Some(attr.value.into_owned());
                        }
                    }
                } else if tag == "register" {
                    in_register = true;
                    reg_name.clear();
                    reg_offset = 0;
                    reg_size = 32;
                    reg_reset = None;
                    reg_access = None;
                    reg_desc = None;
                    reg_fields.clear();
                } else if tag == "field" && in_register {
                    in_field = true;
                    f_name.clear();
                    f_lsb = 0;
                    f_width = 1;
                    f_access = None;
                    f_desc = None;
                }
                stack.push(tag);
            }
            Ok(Event::Text(t)) => {
                let raw: &str = t.as_ref();
                let text = quick_xml::escape::unescape(raw)
                    .map(std::borrow::Cow::into_owned)
                    .unwrap_or_else(|_| raw.to_owned());
                let current = stack.last().map(String::as_str).unwrap_or("");
                let parent = stack
                    .len()
                    .checked_sub(2)
                    .and_then(|i| stack.get(i))
                    .map(String::as_str)
                    .unwrap_or("");
                if in_field && parent == "field" {
                    match current {
                        "name" => f_name = text,
                        "bitOffset" => {
                            if let Some(v) = parse_u64_num(&text) {
                                f_lsb = v as u8;
                            }
                        }
                        "bitWidth" => {
                            if let Some(v) = parse_u64_num(&text) {
                                f_width = (v as u8).max(1);
                            }
                        }
                        "lsb" => {
                            if let Some(v) = parse_u64_num(&text) {
                                f_lsb = v as u8;
                            }
                        }
                        "msb" => {
                            if let Some(v) = parse_u64_num(&text) {
                                f_width = (v as u8).saturating_sub(f_lsb).saturating_add(1).max(1);
                            }
                        }
                        "bitRange" => {
                            if let Some((lsb, width)) = parse_bit_range(&text) {
                                f_lsb = lsb;
                                f_width = width;
                            }
                        }
                        "access" => f_access = Some(text),
                        "description" => {
                            f_desc = Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                        }
                        _ => {}
                    }
                } else if in_register && parent == "register" {
                    match current {
                        "name" => reg_name = text,
                        "addressOffset" => {
                            if let Some(v) = parse_u64_num(&text) {
                                reg_offset = v;
                            }
                        }
                        "size" => {
                            if let Some(v) = parse_u64_num(&text) {
                                reg_size = v as u8;
                            }
                        }
                        "resetValue" => reg_reset = parse_u64_num(&text),
                        "access" => reg_access = Some(text),
                        "description" => {
                            reg_desc = Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                        }
                        _ => {}
                    }
                } else if parent == "peripheral" {
                    match current {
                        "name" => periph_name = text,
                        "baseAddress" => {
                            if let Some(v) = parse_u64_num(&text) {
                                periph_base = v;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag: String = e.name().as_ref().to_owned();
                if tag == "field" && in_field {
                    if !f_name.is_empty() {
                        reg_fields.push(RegFieldDef {
                            name: f_name.clone(),
                            lsb: f_lsb,
                            width: f_width,
                            access: f_access.take(),
                            description: f_desc.take(),
                        });
                    }
                    in_field = false;
                } else if tag == "register" && in_register {
                    if !reg_name.is_empty() {
                        let addr = periph_base.wrapping_add(reg_offset);
                        regs.push(RegisterDef {
                            peripheral: periph_name.clone(),
                            name: reg_name.clone(),
                            base_address: periph_base,
                            offset: reg_offset,
                            address_hex: format!("0x{addr:08x}"),
                            size_bits: reg_size,
                            reset_value: reg_reset,
                            access: reg_access.take(),
                            description: reg_desc.take(),
                            fields: std::mem::take(&mut reg_fields),
                        });
                    }
                    in_register = false;
                } else if tag == "peripheral" {
                    if let Some(base_periph) = periph_derived_from.take() {
                        if !periph_name.is_empty() {
                            derived_periphs.push((periph_name.clone(), periph_base, base_periph));
                        }
                    }
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(HdlError::new(format!("invalid SVD XML: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    // Resolve `<peripheral derivedFrom="BASE">` inheritance (single pass in order).
    for (child_name, child_base, parent_name) in derived_periphs {
        let existing_names: std::collections::BTreeSet<String> = regs
            .iter()
            .filter(|r| r.peripheral == child_name)
            .map(|r| r.name.clone())
            .collect();
        let inherited: Vec<RegisterDef> = regs
            .iter()
            .filter(|r| r.peripheral == parent_name && !existing_names.contains(&r.name))
            .map(|r| {
                let mut cloned = r.clone();
                let addr = child_base.wrapping_add(cloned.offset);
                cloned.peripheral = child_name.clone();
                cloned.base_address = child_base;
                cloned.address_hex = format!("0x{addr:08x}");
                cloned
            })
            .collect();
        regs.extend(inherited);
    }

    Ok(regs)
}

/// Look up registers in an SVD, YAML, or JSON register map by name substring,
/// `PERIPH.REG`, or hex address/offset.
pub fn regmap_lookup(
    text: &str,
    query: &str,
    limit: usize,
) -> Result<RegMapLookupReport, HdlError> {
    let (format, all) = parse_regmap(text)?;
    let q_lower = query.trim().to_ascii_lowercase();
    let q_addr = parse_u64_num(query);
    let limit = limit.clamp(1, 50);

    let matches: Vec<RegisterDef> = all
        .iter()
        .filter(|r| {
            if q_lower.is_empty() {
                return true;
            }
            let full = format!("{}.{}", r.peripheral, r.name).to_ascii_lowercase();
            let full_addr = r.base_address.wrapping_add(r.offset);
            full.contains(&q_lower)
                || r.name.to_ascii_lowercase().contains(&q_lower)
                || r.peripheral.to_ascii_lowercase().contains(&q_lower)
                || q_addr.is_some_and(|a| a == full_addr || a == r.offset)
        })
        .take(limit)
        .cloned()
        .collect();

    Ok(RegMapLookupReport {
        format,
        query: query.to_owned(),
        total_registers: all.len(),
        matches,
    })
}

/// Decode a raw register value (hex or decimal string) into named bitfields for
/// the matching register.
pub fn regmap_decode(
    text: &str,
    register_query: &str,
    raw_value: &str,
) -> Result<RegMapDecodeReport, HdlError> {
    let (_, all) = parse_regmap(text)?;
    let raw = parse_u64_num(raw_value)
        .ok_or_else(|| HdlError::new(format!("invalid raw register value `{raw_value}`")))?;
    let q_lower = register_query.trim().to_ascii_lowercase();
    let q_addr = parse_u64_num(register_query);

    let matched = all
        .iter()
        .find(|r| {
            let full = format!("{}.{}", r.peripheral, r.name).to_ascii_lowercase();
            let full_addr = r.base_address.wrapping_add(r.offset);
            full == q_lower
                || r.name.to_ascii_lowercase() == q_lower
                || q_addr.is_some_and(|a| a == full_addr || a == r.offset)
        })
        .ok_or_else(|| {
            HdlError::new(format!(
                "register `{register_query}` not found in register map"
            ))
        })?;

    let mut fields = Vec::with_capacity(matched.fields.len());
    for f in &matched.fields {
        let mask = if f.width >= 64 {
            u64::MAX
        } else {
            (1u64 << f.width) - 1
        };
        let val = (raw >> f.lsb) & mask;
        let hex_digits = (f.width as usize).div_ceil(4).max(1);
        let value_hex = format!("0x{val:0hex_digits$x}");
        let (reset_hex, differs_from_reset) = match matched.reset_value {
            Some(rv) => {
                let rf = (rv >> f.lsb) & mask;
                (Some(format!("0x{rf:0hex_digits$x}")), Some(rf != val))
            }
            None => (None, None),
        };
        let msb = f.lsb.saturating_add(f.width).saturating_sub(1);
        let bits = if f.width == 1 {
            format!("[{}]", f.lsb)
        } else {
            format!("[{msb}:{}]", f.lsb)
        };
        fields.push(DecodedBitField {
            name: f.name.clone(),
            bits,
            value_hex,
            value_dec: val,
            reset_hex,
            differs_from_reset,
            access: f.access.clone().or_else(|| matched.access.clone()),
            description: f.description.clone(),
        });
    }

    Ok(RegMapDecodeReport {
        peripheral: matched.peripheral.clone(),
        register: matched.name.clone(),
        address_hex: matched.address_hex.clone(),
        raw_hex: format!("0x{raw:08x}"),
        reset_hex: matched.reset_value.map(|r| format!("0x{r:08x}")),
        fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SVD_FIXTURE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<device>
  <peripherals>
    <peripheral>
      <name>MODEM</name>
      <baseAddress>0x40001000</baseAddress>
      <registers>
        <register>
          <name>CTRL</name>
          <addressOffset>0x04</addressOffset>
          <size>32</size>
          <resetValue>0x00000001</resetValue>
          <fields>
            <field>
              <name>EN</name>
              <bitOffset>0</bitOffset>
              <bitWidth>1</bitWidth>
              <access>read-write</access>
            </field>
            <field>
              <name>MODE</name>
              <bitRange>[7:4]</bitRange>
              <access>read-write</access>
            </field>
          </fields>
        </register>
      </registers>
    </peripheral>
  </peripherals>
</device>
"#;

    #[test]
    fn svd_lookup_and_decode_extract_bitfields_and_reset_diff() {
        let lookup = regmap_lookup(SVD_FIXTURE, "0x40001004", 10).unwrap();
        assert_eq!(lookup.format, "cmsis_svd");
        assert_eq!(lookup.matches.len(), 1);
        assert_eq!(lookup.matches[0].name, "CTRL");

        let decoded = regmap_decode(SVD_FIXTURE, "MODEM.CTRL", "0x00000051").unwrap();
        assert_eq!(decoded.fields.len(), 2);
        assert_eq!(decoded.fields[0].name, "EN");
        assert_eq!(decoded.fields[0].value_dec, 1);
        assert_eq!(decoded.fields[0].differs_from_reset, Some(false));
        assert_eq!(decoded.fields[1].name, "MODE");
        assert_eq!(decoded.fields[1].bits, "[7:4]");
        assert_eq!(decoded.fields[1].value_dec, 5);
        assert_eq!(decoded.fields[1].differs_from_reset, Some(true));
    }

    #[test]
    fn yaml_regmap_parses_normal_input_and_rejects_alias_bombs_and_deep_nesting() {
        let valid = r#"
name: UART
base_address: "0x40000000"
registers:
  - name: STATUS
    offset: "0x00"
    fields:
      - name: TX_READY
        bits: "[0:0]"
"#;
        let lookup = regmap_lookup(valid, "STATUS", 10).unwrap();
        assert_eq!(lookup.format, "yaml");
        assert_eq!(lookup.matches.len(), 1);

        let bomb = "a: &a [1, 2]\nb: [*a, *a]\n";
        let err = regmap_lookup(bomb, "", 10).unwrap_err();
        assert!(err.to_string().contains("aliases and anchors"));

        let deep = format!("root: {}{}", "[".repeat(70), "]".repeat(70));
        let err = regmap_lookup(&deep, "", 10).unwrap_err();
        assert!(err.to_string().contains("nesting is too deep"), "{err}");
    }
}
