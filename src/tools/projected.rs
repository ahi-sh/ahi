//! Declarative projection of Tier 2 CLI pack operations into first-class typed
//! model tools (`ahi-tool` Interface v1) plus optional `envelope_v1` parsing.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::Value;

use crate::tool_policy::cli_packs::{
    placeholder_name, ArgvTemplateItem, OutputProtocol, ProjectedCliTool,
};
use crate::tool_policy::normalize_relative_path;

use super::run_command::{DEFAULT_TIMEOUT_SECS, MAX_ARGV, MAX_ARGV_BYTES, MAX_STREAM_BYTES};
use super::{protected, ssh_target, Arguments, PreparedCall, ToolCall, ToolSchema, RUN_COMMAND};

/// Render the provider-facing JSON Schema definition for a projected CLI tool.
pub(super) fn schema(tool: &ProjectedCliTool) -> ToolSchema {
    ToolSchema {
        name: Cow::Owned(tool.spec.name.clone()),
        description: Cow::Owned(tool.spec.description.clone()),
        parameters: tool.spec.parameters.clone(),
    }
}

/// Validate a model tool call against a projected CLI tool's JSON Schema,
/// enforce `workspace_path` / `workspace_write_path` boundaries lexically,
/// and compile it into a concrete `run_command` `PreparedCall` (no shell).
pub(super) fn prepare(
    call: &ToolCall,
    projected: &ProjectedCliTool,
    targets: &ssh_target::Targets,
) -> Result<PreparedCall, &'static str> {
    let params = projected
        .spec
        .parameters
        .as_object()
        .ok_or("projected tool schema is invalid")?;
    let props = params
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("projected tool schema missing properties")?;

    // Strict additionalProperties: false enforcement.
    for key in call.arguments.keys() {
        if !props.contains_key(key) {
            return Err("unexpected parameter for projected CLI tool");
        }
    }

    // Required parameters must be present.
    if let Some(required) = params.get("required").and_then(Value::as_array) {
        for req in required {
            if let Some(name) = req.as_str() {
                if !call.arguments.contains_key(name) {
                    return Err("missing required parameter for projected CLI tool");
                }
            }
        }
    }

    let mut read_paths = Vec::new();
    let mut write_paths = Vec::new();
    let mut validated: std::collections::BTreeMap<String, Value> =
        std::collections::BTreeMap::new();

    for (key, value) in &call.arguments {
        let Some(prop_schema) = props.get(key).and_then(Value::as_object) else {
            return Err("unexpected parameter for projected CLI tool");
        };
        let norm_val = validate_value(
            value,
            prop_schema,
            &projected.working_dir,
            &mut read_paths,
            &mut write_paths,
        )?;
        validated.insert(key.clone(), norm_val);
    }

    // Render concrete argv without a shell.
    let mut argv: Vec<String> = Vec::with_capacity(projected.spec.argv.len() + 1);
    argv.push(projected.program.clone());
    for item in &projected.spec.argv {
        match item {
            ArgvTemplateItem::Literal(tok) => {
                if let Some(param) = placeholder_name(tok) {
                    let val = validated
                        .get(param)
                        .ok_or("missing required positional parameter")?;
                    argv.push(render_scalar(val)?);
                } else {
                    argv.push(tok.clone());
                }
            }
            ArgvTemplateItem::Flag { flag, from } => {
                let Some(val) = validated.get(from) else {
                    continue;
                };
                match val {
                    Value::Bool(true) => argv.push(flag.clone()),
                    Value::Bool(false) => {}
                    Value::Array(items) => {
                        for elem in items {
                            argv.push(flag.clone());
                            argv.push(render_scalar(elem)?);
                        }
                    }
                    _ => {
                        argv.push(flag.clone());
                        argv.push(render_scalar(val)?);
                    }
                }
            }
        }
    }

    if argv.len() > MAX_ARGV {
        return Err("projected command has more than 64 arguments");
    }
    if argv.iter().map(String::len).sum::<usize>() > MAX_ARGV_BYTES {
        return Err("projected command arguments are larger than 8 KiB");
    }
    if argv.iter().any(|tok| tok.contains('\0')) {
        return Err("projected command arguments cannot contain NUL");
    }

    let ssh = match projected.ssh_target.as_deref() {
        Some(target_name) => {
            let endpoint = targets
                .get(target_name)
                .ok_or("projected CLI tool references an unconfigured ssh_target")?
                .clone();
            Some(Box::new(ssh_target::Destination {
                name: target_name.to_string(),
                endpoint,
            }))
        }
        None => None,
    };

    Ok(PreparedCall {
        tool: RUN_COMMAND,
        path: projected.working_dir.clone(),
        arguments: Arguments::Command {
            ssh,
            argv,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            diagnostics: None,
            structured_output: false,
            protocol_envelope: projected.output_protocol == OutputProtocol::EnvelopeV1,
            projected_read_paths: read_paths,
            projected_write_paths: write_paths,
        },
    })
}

fn validate_value(
    value: &Value,
    schema: &serde_json::Map<String, Value>,
    working_dir: &str,
    read_paths: &mut Vec<String>,
    write_paths: &mut Vec<String>,
) -> Result<Value, &'static str> {
    let ty = schema
        .get("type")
        .and_then(Value::as_str)
        .ok_or("invalid parameter schema")?;
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|candidate| candidate == value) {
            return Err("parameter value is not in allowed enum");
        }
    }
    match ty {
        "string" => {
            let s = value.as_str().ok_or("expected string parameter")?;
            if s.contains('\0') {
                return Err("string parameter cannot contain NUL");
            }
            if let Some(fmt) = schema.get("format").and_then(Value::as_str) {
                let norm = normalize_relative_path(s)
                    .filter(|p| !p.is_empty())
                    .ok_or("path must be relative to the working directory, without `..`")?;
                let workspace_path = if working_dir.is_empty() {
                    norm.clone()
                } else {
                    format!("{working_dir}/{norm}")
                };
                if fmt == "workspace_write_path" {
                    if protected(&norm) || protected(&workspace_path) {
                        return Err(
                            "path is protected and cannot be written by projected CLI tools",
                        );
                    }
                    write_paths.push(workspace_path);
                } else {
                    read_paths.push(workspace_path);
                }
                return Ok(Value::String(norm));
            }
            Ok(value.clone())
        }
        "integer" => {
            let n = value.as_i64().ok_or("expected integer parameter")?;
            if let Some(min) = schema.get("minimum").and_then(Value::as_i64) {
                if n < min {
                    return Err("integer parameter is below minimum");
                }
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_i64) {
                if n > max {
                    return Err("integer parameter exceeds maximum");
                }
            }
            Ok(value.clone())
        }
        "number" => {
            let n = value.as_f64().ok_or("expected number parameter")?;
            if !n.is_finite() {
                return Err("number parameter must be finite");
            }
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
                if n < min {
                    return Err("number parameter is below minimum");
                }
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
                if n > max {
                    return Err("number parameter exceeds maximum");
                }
            }
            Ok(value.clone())
        }
        "boolean" => {
            if !value.is_boolean() {
                return Err("expected boolean parameter");
            }
            Ok(value.clone())
        }
        "array" => {
            let arr = value.as_array().ok_or("expected array parameter")?;
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64) {
                if (arr.len() as u64) < min {
                    return Err("array parameter has too few items");
                }
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64) {
                if (arr.len() as u64) > max {
                    return Err("array parameter has too many items");
                }
            }
            let item_schema = schema
                .get("items")
                .and_then(Value::as_object)
                .ok_or("invalid array item schema")?;
            let mut normalized = Vec::with_capacity(arr.len());
            for item in arr {
                normalized.push(validate_value(
                    item,
                    item_schema,
                    working_dir,
                    read_paths,
                    write_paths,
                )?);
            }
            Ok(Value::Array(normalized))
        }
        _ => Err("unsupported parameter schema type"),
    }
}

fn render_scalar(value: &Value) -> Result<String, &'static str> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err("unsupported non-scalar parameter value in argv template"),
    }
}

/// Parsed `envelope_v1` stdout object returned by a conforming CLI when invoked
/// with `AHI_TOOL_PROTOCOL=1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvelopeV1 {
    version: u32,
    content: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    details: Option<Value>,
}

/// Result of parsing `envelope_v1`: `(model_content, human_display_stdout)`.
pub(super) fn parse_envelope_v1(stdout: &str) -> Option<(String, String)> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_STREAM_BYTES {
        return None;
    }
    let parsed: EnvelopeV1 = serde_json::from_str(trimmed).ok()?;
    if parsed.version != 1 || parsed.content.len() > MAX_STREAM_BYTES {
        return None;
    }
    let mut display = String::new();
    if let Some(summary) = parsed.summary.as_deref() {
        let line = summary.trim();
        if !line.is_empty() {
            display.push_str(line);
        }
    }
    if let Some(details) = &parsed.details {
        if let Ok(pretty) = serde_json::to_string_pretty(details) {
            if !display.is_empty() {
                display.push('\n');
            }
            display.push_str(&pretty);
        }
    }
    if display.is_empty() {
        display = parsed.content.clone();
    }
    if display.len() > MAX_STREAM_BYTES {
        let mut end = MAX_STREAM_BYTES;
        while !display.is_char_boundary(end) {
            end -= 1;
        }
        display.truncate(end);
    }
    Some((parsed.content, display))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_policy::cli_packs::{parse_manifest, CliPackScope};
    use serde_json::json;

    const PDF_MANIFEST: &str = r#"
version: 2
name: ahi-pdf
program: ahi-pdf
summary: Read PDFs
output_protocol: envelope_v1
read_only: [inspect, read, search]
tools:
  - name: pdf_read
    label: PDF Read
    description: Read pages from a local PDF.
    prompt_snippet: Use pdf_read to read bounded pages of a PDF.
    parameters:
      type: object
      required: [path]
      additionalProperties: false
      properties:
        path:
          type: string
          format: workspace_path
        pages:
          type: string
        max_chars:
          type: integer
          minimum: 100
          maximum: 60000
    argv:
      - read
      - "{path}"
      - { flag: "--pages", from: pages }
      - { flag: "--max-chars", from: max_chars }
  - name: pdf_export
    description: Write text export.
    effect: mutate
    parameters:
      type: object
      required: [out]
      additionalProperties: false
      properties:
        out:
          type: string
          format: workspace_write_path
    argv:
      - export
      - "{out}"
"#;

    #[test]
    fn prepares_argv_validates_paths_and_refuses_protected_writes() {
        let pack = parse_manifest(
            PDF_MANIFEST,
            "ahi-pdf.yaml",
            CliPackScope::Operator,
            "ahi-pdf",
        )
        .unwrap();
        let read_tool = ProjectedCliTool {
            pack_id: pack.id(),
            program: pack.program.clone(),
            working_dir: String::new(),
            ssh_target: None,
            output_protocol: pack.output_protocol,
            spec: pack.tools[0].clone(),
        };
        let call = ToolCall {
            id: "c1".into(),
            name: "pdf_read".into(),
            arguments: json!({"path": "./docs/manual.pdf", "pages": "1-3", "max_chars": 5000})
                .as_object()
                .unwrap()
                .clone(),
        };
        let prepared = prepare(&call, &read_tool, &ssh_target::Targets::new()).unwrap();
        assert_eq!(prepared.tool, RUN_COMMAND);
        match prepared.arguments {
            Arguments::Command {
                argv,
                protocol_envelope,
                projected_read_paths,
                ..
            } => {
                assert_eq!(
                    argv,
                    vec![
                        "ahi-pdf",
                        "read",
                        "docs/manual.pdf",
                        "--pages",
                        "1-3",
                        "--max-chars",
                        "5000"
                    ]
                );
                assert!(protocol_envelope);
                assert_eq!(projected_read_paths, vec!["docs/manual.pdf"]);
            }
            other => panic!("unexpected arguments: {other:?}"),
        }

        // Parent traversal refused before spawn.
        let esc = ToolCall {
            id: "c2".into(),
            name: "pdf_read".into(),
            arguments: json!({"path": "../secret.pdf"})
                .as_object()
                .unwrap()
                .clone(),
        };
        assert!(prepare(&esc, &read_tool, &ssh_target::Targets::new()).is_err());

        // Protected write path refused before spawn.
        let write_tool = ProjectedCliTool {
            pack_id: pack.id(),
            program: pack.program.clone(),
            working_dir: String::new(),
            ssh_target: None,
            output_protocol: pack.output_protocol,
            spec: pack.tools[1].clone(),
        };
        let bad_write = ToolCall {
            id: "c3".into(),
            name: "pdf_export".into(),
            arguments: json!({"out": "AGENTS.md"}).as_object().unwrap().clone(),
        };
        assert!(prepare(&bad_write, &write_tool, &ssh_target::Targets::new()).is_err());
    }

    #[test]
    fn parses_valid_envelope_v1_and_rejects_wrong_version() {
        let ok = r#"{"version":1,"content":"page 1 text","summary":"doc.pdf: 2 pages","details":{"pages":2}}"#;
        let (content, display) = parse_envelope_v1(ok).unwrap();
        assert_eq!(content, "page 1 text");
        assert!(display.starts_with("doc.pdf: 2 pages"));
        assert!(display.contains("\"pages\": 2"));

        assert!(parse_envelope_v1(r#"{"version":2,"content":"x"}"#).is_none());
        assert!(parse_envelope_v1("plain text").is_none());
    }
}
