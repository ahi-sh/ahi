//! Loadable Tier 2 CLI pack discovery and manifest validation.
//!
//! Packs are declarative YAML manifests stored in two separate scopes:
//! - Operator scope: `<config_dir>/clis/<name>.yaml` -> `operator/<name>`
//! - Repository scope: `<workspace>/.ahi/clis/<name>.yaml` -> `repo/<name>`
//!
//! Discovery never grants permissions. A mode in `ahi.modes.yaml` must
//! explicitly reference a pack by scoped ID under `cli_packs:` and may only
//! narrow its rules (never widen).

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::config::{parse_cli_summary, validate_command_sha256};
use super::{normalize_relative_path, path_within, BUILTIN};
use crate::error::{Error, Result};
use crate::yaml_safe::check_config_yaml;

/// Maximum byte size of a single CLI pack manifest file.
pub(crate) const MAX_PACK_BYTES: usize = 32 * 1024;
/// Maximum number of valid CLI packs discovered from each root.
pub(crate) const MAX_PACKS_PER_ROOT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CliPackScope {
    Operator,
    Repo,
}

impl CliPackScope {
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Repo => "repo",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutputProtocol {
    #[default]
    Plain,
    EnvelopeV1,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolEffectHint {
    #[default]
    ReadOnly,
    Mutate,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum ArgvTemplateItem {
    Literal(String),
    Flag { flag: String, from: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectedToolSpec {
    pub(crate) name: String,
    pub(crate) label: Option<String>,
    pub(crate) description: String,
    pub(crate) prompt_snippet: Option<String>,
    pub(crate) effect: ToolEffectHint,
    pub(crate) parameters: Value,
    pub(crate) argv: Vec<ArgvTemplateItem>,
}

impl ProjectedToolSpec {
    /// Leading literal tokens before the first parameter placeholder or flag
    /// binding, used to check whether policy permits this tool's subcommand.
    pub(crate) fn leading_literals(&self) -> Vec<String> {
        let mut out = Vec::new();
        for item in &self.argv {
            match item {
                ArgvTemplateItem::Literal(tok) if !is_placeholder(tok) => out.push(tok.clone()),
                _ => break,
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectedCliTool {
    pub(crate) pack_id: String,
    pub(crate) program: String,
    pub(crate) working_dir: String,
    pub(crate) ssh_target: Option<String>,
    pub(crate) output_protocol: OutputProtocol,
    pub(crate) spec: ProjectedToolSpec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliPack {
    pub(crate) scope: CliPackScope,
    pub(crate) name: String,
    pub(crate) program: String,
    pub(crate) summary: Option<String>,
    pub(crate) introspect: bool,
    pub(crate) output_protocol: OutputProtocol,
    pub(crate) read_only: Vec<Vec<String>>,
    pub(crate) ask: Vec<Vec<String>>,
    pub(crate) deny: Vec<Vec<String>>,
    pub(crate) working_dirs: Vec<String>,
    pub(crate) toolchain_env: Vec<String>,
    pub(crate) command_sha256: Option<String>,
    pub(crate) tools: Vec<ProjectedToolSpec>,
}

impl CliPack {
    pub(crate) fn id(&self) -> String {
        format!("{}/{}", self.scope.prefix(), self.name)
    }

    /// Check that every requested `working_dir` is contained inside at least
    /// one normalized working directory permitted by the pack manifest.
    pub(crate) fn allows_working_dir(&self, candidate: &str) -> bool {
        let Some(norm_candidate) = normalize_relative_path(candidate) else {
            return false;
        };
        self.working_dirs.iter().any(|allowed| {
            normalize_relative_path(allowed)
                .is_some_and(|norm_allowed| path_within(&norm_allowed, &norm_candidate))
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CliPackCatalog {
    packs: BTreeMap<String, CliPack>,
    rejected: Vec<(String, String)>,
}

impl CliPackCatalog {
    /// Discover CLI packs from the operator config root (`<config>/clis`) and
    /// the workspace root (`<workspace>/.ahi/clis`).
    pub(crate) fn discover(workspace_root: &Path, config_dir: Option<&Path>) -> Self {
        let operator_dir = config_dir.map(|dir| dir.join("clis")).or_else(|| {
            crate::directories::Directories::resolve(None, None)
                .ok()
                .map(|dirs| dirs.config.join("clis"))
        });
        let repo_dir = Some(workspace_root.join(".ahi").join("clis"));
        Self::discover_in_roots(operator_dir.as_deref(), repo_dir.as_deref())
    }

    /// Pure-root discovery entry point for deterministic tests and callers
    /// with explicit config/workspace directories.
    pub(crate) fn discover_in_roots(operator_dir: Option<&Path>, repo_dir: Option<&Path>) -> Self {
        let mut catalog = Self::default();
        if let Some(dir) = operator_dir {
            catalog.scan_root(dir, CliPackScope::Operator, true);
        }
        if let Some(dir) = repo_dir {
            catalog.scan_root(dir, CliPackScope::Repo, false);
        }
        catalog
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, pack: CliPack) {
        self.packs.insert(pack.id(), pack);
    }

    pub(crate) fn get(&self, id: &str) -> Option<&CliPack> {
        self.packs.get(id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.packs.is_empty() && self.rejected.is_empty()
    }

    /// Concise summary of discovered (and any rejected) packs for `ahi doctor`
    /// and `ahi tools list`.
    pub(crate) fn doctor_summary(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !self.packs.is_empty() {
            let names: Vec<String> = self
                .packs
                .values()
                .map(|pack| format!("{} ({})", pack.id(), pack.program))
                .collect();
            parts.push(names.join(", "));
        }
        if !self.rejected.is_empty() {
            let bad: Vec<String> = self
                .rejected
                .iter()
                .map(|(path, err)| format!("{path}: {err}"))
                .collect();
            parts.push(format!("rejected: {}", bad.join("; ")));
        }
        Some(parts.join(" | "))
    }

    fn scan_root(&mut self, dir: &Path, scope: CliPackScope, allow_symlinks: bool) {
        if !allow_symlinks {
            // Refuse symlinked `.ahi` or `.ahi/clis` in repository roots.
            if let Some(parent) = dir.parent() {
                if let Ok(meta) = fs::symlink_metadata(parent) {
                    if meta.file_type().is_symlink() {
                        self.rejected.push((
                            parent.display().to_string(),
                            "repository .ahi directory cannot be a symlink".to_string(),
                        ));
                        return;
                    }
                }
            }
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    self.rejected.push((
                        dir.display().to_string(),
                        "repository .ahi/clis directory cannot be a symlink".to_string(),
                    ));
                    return;
                }
                Ok(meta) if !meta.is_dir() => return,
                Err(_) => return,
                Ok(_) => {}
            }
        } else if !dir.is_dir() {
            return;
        }

        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml"))
            })
            .collect();
        paths.sort();

        let mut loaded = 0usize;
        for path in paths {
            if loaded >= MAX_PACKS_PER_ROOT {
                break;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            match read_bounded_manifest(&path, allow_symlinks)
                .and_then(|text| parse_manifest(&text, &path.display().to_string(), scope, stem))
            {
                Ok(pack) => {
                    self.packs.insert(pack.id(), pack);
                    loaded += 1;
                }
                Err(err) => {
                    self.rejected
                        .push((path.display().to_string(), err.to_string()));
                }
            }
        }
    }
}

fn read_bounded_manifest(path: &Path, allow_symlinks: bool) -> Result<String> {
    let meta = if allow_symlinks {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    }
    .map_err(|err| Error::new(format!("cannot stat {}: {err}", path.display())))?;
    if !allow_symlinks && meta.file_type().is_symlink() {
        return Err(Error::new(format!(
            "{}: repository CLI pack cannot be a symlink",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(Error::new(format!(
            "{}: CLI pack must be a regular file",
            path.display()
        )));
    }
    if meta.len() as usize > MAX_PACK_BYTES {
        return Err(Error::new(format!(
            "{}: CLI pack exceeds {MAX_PACK_BYTES} byte limit",
            path.display()
        )));
    }
    let file = fs::File::open(path)
        .map_err(|err| Error::new(format!("cannot open {}: {err}", path.display())))?;
    let mut buf = Vec::new();
    file.take((MAX_PACK_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| Error::new(format!("cannot read {}: {err}", path.display())))?;
    if buf.len() > MAX_PACK_BYTES {
        return Err(Error::new(format!(
            "{}: CLI pack exceeds {MAX_PACK_BYTES} byte limit",
            path.display()
        )));
    }
    String::from_utf8(buf)
        .map_err(|_| Error::new(format!("{}: CLI pack must be valid UTF-8", path.display())))
}

fn default_true() -> bool {
    true
}

fn default_workspace_root() -> Vec<String> {
    vec![".".into()]
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SubcommandPrefix {
    Single(String),
    Tokens(Vec<String>),
}

impl SubcommandPrefix {
    fn into_tokens(self) -> Vec<String> {
        match self {
            Self::Single(token) => vec![token],
            Self::Tokens(tokens) => tokens,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectedTool {
    name: String,
    #[serde(default)]
    label: Option<String>,
    description: String,
    #[serde(default)]
    prompt_snippet: Option<String>,
    #[serde(default)]
    effect: ToolEffectHint,
    parameters: Value,
    argv: Vec<ArgvTemplateItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCliPack {
    version: u32,
    name: String,
    program: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default = "default_true")]
    introspect: bool,
    #[serde(default)]
    output_protocol: OutputProtocol,
    #[serde(default)]
    read_only: Vec<SubcommandPrefix>,
    #[serde(default)]
    ask: Vec<SubcommandPrefix>,
    #[serde(default)]
    deny: Vec<SubcommandPrefix>,
    #[serde(default = "default_workspace_root")]
    working_dirs: Vec<String>,
    #[serde(default)]
    toolchain_env: Vec<String>,
    #[serde(default)]
    command_sha256: Option<String>,
    #[serde(default)]
    tools: Vec<RawProjectedTool>,
}

/// Validate a scoped CLI pack ID (`operator/<name>` or `repo/<name>`).
pub(crate) fn valid_scoped_pack_id(id: &str) -> bool {
    let Some((scope, name)) = id.split_once('/') else {
        return false;
    };
    matches!(scope, "operator" | "repo") && crate::util::rule_id::valid_rule_id(name)
}

/// Parse and validate one CLI pack YAML manifest.
pub(crate) fn parse_manifest(
    src: &str,
    origin: &str,
    scope: CliPackScope,
    expected_name: &str,
) -> Result<CliPack> {
    check_config_yaml(src, origin)?;
    let raw: RawCliPack = crate::yaml_safe::typed(src, origin)?;
    if !matches!(raw.version, 1 | 2) {
        return Err(Error::new(format!(
            "{origin}: CLI pack version {} is not supported (expected 1 or 2)",
            raw.version
        )));
    }
    if raw.version == 1 && (!raw.tools.is_empty() || raw.output_protocol != OutputProtocol::Plain) {
        return Err(Error::new(format!(
            "{origin}: `tools` and `output_protocol` require CLI pack `version: 2`"
        )));
    }
    if !crate::util::rule_id::valid_rule_id(&raw.name) {
        return Err(Error::new(format!(
            "{origin}: CLI pack name `{}` must be 1-64 ASCII letters, digits, '-', '_', or '.'",
            raw.name
        )));
    }
    if raw.name != expected_name {
        return Err(Error::new(format!(
            "{origin}: CLI pack name `{}` must match filename `{expected_name}.yaml`",
            raw.name
        )));
    }
    if raw.program.is_empty()
        || raw
            .program
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::new(format!(
            "{origin}: CLI pack program must be a single non-empty token"
        )));
    }
    if raw.working_dirs.is_empty()
        || raw
            .working_dirs
            .iter()
            .any(|dir| dir.trim().is_empty() || normalize_relative_path(dir).is_none())
    {
        return Err(Error::new(format!(
            "{origin}: CLI pack working_dirs requires normalized workspace-relative directories"
        )));
    }
    if !raw.introspect && raw.read_only.is_empty() && raw.ask.is_empty() && raw.deny.is_empty() {
        return Err(Error::new(format!(
            "{origin}: CLI pack `{}` must enable introspect or list read_only, ask, or deny subcommands",
            raw.name
        )));
    }

    let summary = parse_cli_summary(
        raw.summary,
        origin,
        &format!("CLI pack `{}` summary", raw.name),
    )?;
    let command_sha256 =
        validate_command_sha256(raw.command_sha256, &raw.program, origin, &raw.name)?;

    let parse_prefixes = |items: Vec<SubcommandPrefix>, field: &str| -> Result<Vec<Vec<String>>> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let tokens = item.into_tokens();
            if tokens.is_empty()
                || tokens
                    .iter()
                    .any(|token| token.is_empty() || token.contains(char::from(0)))
            {
                return Err(Error::new(format!(
                    "{origin}: CLI pack `{}`.{field} requires non-empty tokens",
                    raw.name
                )));
            }
            out.push(tokens);
        }
        Ok(out)
    };

    let read_only = parse_prefixes(raw.read_only, "read_only")?;
    let ask = parse_prefixes(raw.ask, "ask")?;
    let deny = parse_prefixes(raw.deny, "deny")?;

    let toolchain_env = crate::execution::environment::parse_toolchain_names(
        &raw.toolchain_env,
        origin,
        &format!("CLI pack `{}`: toolchain_env", raw.name),
    )?;

    let tools = parse_projected_tools(raw.tools, origin, &raw.name)?;

    Ok(CliPack {
        scope,
        name: raw.name,
        program: raw.program,
        summary,
        introspect: raw.introspect,
        output_protocol: raw.output_protocol,
        read_only,
        ask,
        deny,
        working_dirs: raw.working_dirs,
        toolchain_env,
        command_sha256,
        tools,
    })
}

pub(crate) fn is_placeholder(token: &str) -> bool {
    token.starts_with('{') && token.ends_with('}') && token.len() > 2
}

pub(crate) fn placeholder_name(token: &str) -> Option<&str> {
    is_placeholder(token).then(|| &token[1..token.len() - 1])
}

fn parse_projected_tools(
    raw_tools: Vec<RawProjectedTool>,
    origin: &str,
    pack_name: &str,
) -> Result<Vec<ProjectedToolSpec>> {
    if raw_tools.len() > 32 {
        return Err(Error::new(format!(
            "{origin}: CLI pack `{pack_name}` declares more than 32 projected tools"
        )));
    }
    let mut out = Vec::with_capacity(raw_tools.len());
    let mut seen = std::collections::BTreeSet::new();
    for raw in raw_tools {
        if !crate::util::rule_id::valid_rule_id(&raw.name) {
            return Err(Error::new(format!(
                "{origin}: projected tool name `{}` must be 1-64 ASCII letters, digits, '-', '_', or '.'",
                raw.name
            )));
        }
        if BUILTIN.contains(&raw.name.as_str()) {
            return Err(Error::new(format!(
                "{origin}: projected tool `{}` cannot shadow builtin tool",
                raw.name
            )));
        }
        if !seen.insert(raw.name.clone()) {
            return Err(Error::new(format!(
                "{origin}: duplicate projected tool `{}` in CLI pack `{pack_name}`",
                raw.name
            )));
        }
        let description = parse_cli_summary(
            Some(raw.description),
            origin,
            &format!("tool `{}` description", raw.name),
        )?
        .unwrap_or_default();
        let label = parse_cli_summary(raw.label, origin, &format!("tool `{}` label", raw.name))?;
        let prompt_snippet = parse_cli_summary(
            raw.prompt_snippet,
            origin,
            &format!("tool `{}` prompt_snippet", raw.name),
        )?;
        let declared_props = validate_parameters_schema(&raw.parameters, origin, &raw.name)?;
        if raw.argv.is_empty() || raw.argv.len() > 64 {
            return Err(Error::new(format!(
                "{origin}: projected tool `{}` argv template must contain 1-64 items",
                raw.name
            )));
        }
        for item in &raw.argv {
            match item {
                ArgvTemplateItem::Literal(tok) => {
                    if tok.is_empty() || tok.contains('\0') {
                        return Err(Error::new(format!(
                            "{origin}: projected tool `{}` argv token must be non-empty without NUL",
                            raw.name
                        )));
                    }
                    if let Some(param) = placeholder_name(tok) {
                        if !declared_props.contains(param) {
                            return Err(Error::new(format!(
                                "{origin}: projected tool `{}` argv placeholder `{{{param}}}` references undeclared parameter",
                                raw.name
                            )));
                        }
                    }
                }
                ArgvTemplateItem::Flag { flag, from } => {
                    if flag.is_empty() || flag.chars().any(|c| c.is_whitespace() || c.is_control())
                    {
                        return Err(Error::new(format!(
                            "{origin}: projected tool `{}` argv flag `{flag}` must be a single non-empty token",
                            raw.name
                        )));
                    }
                    if !declared_props.contains(from.as_str()) {
                        return Err(Error::new(format!(
                            "{origin}: projected tool `{}` argv flag `{flag}` references undeclared parameter `{from}`",
                            raw.name
                        )));
                    }
                }
            }
        }
        out.push(ProjectedToolSpec {
            name: raw.name,
            label,
            description,
            prompt_snippet,
            effect: raw.effect,
            parameters: raw.parameters,
            argv: raw.argv,
        });
    }
    Ok(out)
}

fn validate_parameters_schema(
    schema: &Value,
    origin: &str,
    tool_name: &str,
) -> Result<std::collections::BTreeSet<String>> {
    let obj = schema.as_object().ok_or_else(|| {
        Error::new(format!(
            "{origin}: projected tool `{tool_name}` parameters must be a JSON Schema object"
        ))
    })?;
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(Error::new(format!(
            "{origin}: projected tool `{tool_name}` parameters.type must be `object`"
        )));
    }
    if obj.get("additionalProperties").and_then(Value::as_bool) != Some(false) {
        return Err(Error::new(format!(
            "{origin}: projected tool `{tool_name}` parameters must set `additionalProperties: false`"
        )));
    }
    let props = obj
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Error::new(format!(
                "{origin}: projected tool `{tool_name}` parameters.properties must be an object"
            ))
        })?;
    let mut names = std::collections::BTreeSet::new();
    for (prop_name, prop_schema) in props {
        if !crate::util::rule_id::valid_rule_id(prop_name) {
            return Err(Error::new(format!(
                "{origin}: projected tool `{tool_name}` has invalid parameter name `{prop_name}`"
            )));
        }
        let prop_obj = prop_schema.as_object().ok_or_else(|| {
            Error::new(format!(
                "{origin}: projected tool `{tool_name}` parameter `{prop_name}` must be an object"
            ))
        })?;
        let ty = prop_obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::new(format!(
                "{origin}: projected tool `{tool_name}` parameter `{prop_name}` requires `type`"
            ))
            })?;
        match ty {
            "string" => {
                if let Some(fmt) = prop_obj.get("format").and_then(Value::as_str) {
                    if !matches!(fmt, "workspace_path" | "workspace_write_path") {
                        return Err(Error::new(format!(
                            "{origin}: projected tool `{tool_name}` parameter `{prop_name}` uses unsupported format `{fmt}` (expected workspace_path or workspace_write_path)"
                        )));
                    }
                }
            }
            "integer" | "number" | "boolean" => {}
            "array" => {
                let item_ty = prop_obj
                    .get("items")
                    .and_then(Value::as_object)
                    .and_then(|i| i.get("type"))
                    .and_then(Value::as_str);
                if !matches!(item_ty, Some("string" | "integer" | "number" | "boolean")) {
                    return Err(Error::new(format!(
                        "{origin}: projected tool `{tool_name}` array parameter `{prop_name}` requires scalar items.type"
                    )));
                }
            }
            other => {
                return Err(Error::new(format!(
                    "{origin}: projected tool `{tool_name}` parameter `{prop_name}` uses unsupported type `{other}`"
                )));
            }
        }
        names.insert(prop_name.clone());
    }
    if let Some(required) = obj.get("required") {
        let arr = required.as_array().ok_or_else(|| {
            Error::new(format!(
                "{origin}: projected tool `{tool_name}` parameters.required must be an array"
            ))
        })?;
        for item in arr {
            let Some(name) = item.as_str() else {
                return Err(Error::new(format!(
                    "{origin}: projected tool `{tool_name}` parameters.required entries must be strings"
                )));
            };
            if !names.contains(name) {
                return Err(Error::new(format!(
                    "{origin}: projected tool `{tool_name}` parameters.required names undeclared `{name}`"
                )));
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PACK: &str = "\
version: 1
name: ahi-signal
program: ahi-signal
summary: Inspect DSP captures and PCAP frames
read_only:
  - stats
  - [fft-peaks]
ask:
  - export
deny:
  - purge
working_dirs:
  - .
";

    #[test]
    fn parses_valid_manifest_and_enforces_filename_and_scope() {
        let pack = parse_manifest(
            SAMPLE_PACK,
            "ahi-signal.yaml",
            CliPackScope::Operator,
            "ahi-signal",
        )
        .unwrap();
        assert_eq!(pack.id(), "operator/ahi-signal");
        assert_eq!(pack.program, "ahi-signal");
        assert_eq!(
            pack.summary.as_deref(),
            Some("Inspect DSP captures and PCAP frames")
        );
        assert!(pack.introspect);
        assert_eq!(pack.read_only, vec![vec!["stats"], vec!["fft-peaks"]]);
        assert_eq!(pack.ask, vec![vec!["export"]]);
        assert_eq!(pack.deny, vec![vec!["purge"]]);
        assert!(pack.allows_working_dir("captures/run1"));

        let err = parse_manifest(SAMPLE_PACK, "wrong.yaml", CliPackScope::Repo, "wrong")
            .unwrap_err()
            .to_string();
        assert!(err.contains("must match filename"), "{err}");
    }

    #[test]
    fn validates_command_sha256_only_for_workspace_relative_executables() {
        let digest = "a".repeat(64);
        let ok_src = format!(
            "version: 1\nname: ops\nprogram: ./scripts/ops\nread_only: [status]\ncommand_sha256: {digest}\n"
        );
        let pack = parse_manifest(&ok_src, "ops.yaml", CliPackScope::Repo, "ops").unwrap();
        assert_eq!(pack.command_sha256.as_deref(), Some(digest.as_str()));

        // PATH binary cannot declare command_sha256.
        let bad_path = format!(
            "version: 1\nname: ops\nprogram: opsctl\nread_only: [status]\ncommand_sha256: {digest}\n"
        );
        assert!(parse_manifest(&bad_path, "ops.yaml", CliPackScope::Repo, "ops").is_err());

        // Malformed hex rejected.
        let bad_hex = "version: 1\nname: ops\nprogram: ./scripts/ops\nread_only: [status]\ncommand_sha256: nothex\n";
        assert!(parse_manifest(bad_hex, "ops.yaml", CliPackScope::Repo, "ops").is_err());
    }

    #[test]
    fn discovers_operator_and_repo_roots_independently_and_rejects_repo_symlinks() {
        let root = crate::fixture_directory::create_unique_fixture_directory("cli-packs");
        let op_dir = root.join("op-clis");
        let repo_dir = root.join("repo/.ahi/clis");
        fs::create_dir_all(&op_dir).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();

        fs::write(op_dir.join("ahi-signal.yaml"), SAMPLE_PACK).unwrap();
        fs::write(repo_dir.join("ahi-signal.yaml"), SAMPLE_PACK).unwrap();

        #[cfg(unix)]
        {
            let target = root.join("outside.yaml");
            fs::write(&target, SAMPLE_PACK.replace("ahi-signal", "linked")).unwrap();
            std::os::unix::fs::symlink(&target, repo_dir.join("linked.yaml")).unwrap();
        }

        let catalog = CliPackCatalog::discover_in_roots(Some(&op_dir), Some(&repo_dir));
        assert!(catalog.get("operator/ahi-signal").is_some());
        assert!(catalog.get("repo/ahi-signal").is_some());
        #[cfg(unix)]
        {
            assert!(catalog.get("repo/linked").is_none());
            assert!(catalog
                .doctor_summary()
                .unwrap()
                .contains("cannot be a symlink"));
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
