use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use ahi_agent::{Origin, Selection};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::harness::Protocol;

const LIMIT: u64 = 64 * 1024;
const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExecutionKind {
    #[default]
    Agent,
    SingleShot,
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandPlan {
    pub(crate) argv: Vec<String>,
    pub(crate) sha256: Option<String>,
}

impl CommandPlan {
    pub(crate) fn verify(&self, root: &Path) -> Result<()> {
        let Some(expected) = &self.sha256 else {
            return Ok(());
        };
        let path = self
            .argv
            .first()
            .ok_or_else(|| Error::policy("task command is missing an executable"))?;
        let executable = root.join(path).canonicalize().map_err(|_| {
            Error::policy("task command could not be resolved inside the workspace")
        })?;
        if !executable.starts_with(root) || !executable.is_file() {
            return Err(Error::policy(
                "task command with command_sha256 must be a regular file inside the workspace",
            ));
        }
        let mut bytes = Vec::new();
        File::open(executable)
            .and_then(|f| f.take(MAX_SCRIPT_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|_| {
                Error::policy("task command could not be read for SHA-256 verification")
            })?;
        if bytes.len() as u64 > MAX_SCRIPT_BYTES
            || !crate::session::sha256_hex(&bytes).eq_ignore_ascii_case(expected)
        {
            return Err(Error::policy("task command SHA-256 mismatch"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskTarget {
    pub(crate) model: Option<String>,
    pub(crate) execution: ExecutionKind,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Profile {
    pub(crate) chosen: Option<String>,
    pub(crate) task_model: Option<String>,
    pub(crate) execution: ExecutionKind,
    pub(crate) thinking: Option<String>,
    pub(crate) thinking_budget: Option<u32>,
    pub(crate) matched: usize,
    pub(crate) skills: Vec<String>,
    pub(crate) reads: Vec<String>,
    pub(crate) command: Option<CommandPlan>,
    harness: Option<String>,
    model: Option<String>,
    task: Option<String>,
    pub(crate) sampling: Option<Sampling>,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sampling {
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    thinking_budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSpec {
    thinking: Option<String>,
    thinking_budget: Option<u32>,
    harness: Option<String>,
    model: Option<String>,
    task: Option<String>,
    sampling: Option<Sampling>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskSpec {
    model: Option<String>,
    profile: Option<String>,
    thinking: Option<String>,
    thinking_budget: Option<u32>,
    instructions: Option<String>,
    guidance: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
    #[serde(default)]
    command: Vec<String>,
    command_sha256: Option<String>,
    #[serde(default)]
    execution: ExecutionKind,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OverrideRule {
    gateway: Option<String>,
    model: Option<String>,
    origin: Option<Origin>,
    mode: Option<String>,
    task: Option<String>,
    profile: Option<String>,
    thinking: Option<String>,
    thinking_budget: Option<u32>,
    instructions: Option<String>,
    guidance: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileSpec>,
    #[serde(default)]
    tasks: BTreeMap<String, TaskSpec>,
    #[serde(default)]
    overrides: Vec<OverrideRule>,
}

struct Layer<'a> {
    profile: Option<&'a str>,
    thinking: Option<&'a str>,
    thinking_budget: Option<u32>,
    instructions: Option<&'a str>,
    guidance: Option<&'a str>,
    skills: &'a [String],
    reads: &'a [String],
    include_evidence: bool,
}

pub(crate) fn valid_task(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_thinking(level: Option<&str>, budget: Option<u32>) -> Result<()> {
    if level.is_some_and(|l| crate::agent::ThinkingLevel::parse(l).is_none()) || budget == Some(0) {
        return Err(Error::new(
            "invalid thinking level or budget in profiles.json",
        ));
    }
    Ok(())
}

pub(crate) fn check_sampling(sampling: Option<&Sampling>, protocol: Protocol) -> Result<()> {
    if sampling.is_some() && protocol != Protocol::OpenAiCompletions {
        return Err(Error::protocol(
            "profile sampling requires Chat Completions",
        ));
    }
    Ok(())
}

pub(crate) fn profile_names(config: &Path) -> Result<Vec<String>> {
    Ok(Config::read(config)?
        .into_iter()
        .flat_map(|config| config.profiles.into_keys())
        .collect())
}

pub(crate) fn task_names(config: &Path) -> Result<Vec<String>> {
    Ok(Config::read(config)?
        .into_iter()
        .flat_map(|config| config.tasks.into_keys())
        .collect())
}

pub(crate) fn task_target(config: &Path, task: &str) -> Result<TaskTarget> {
    if !valid_task(task) {
        return Err(Error::new("invalid task name"));
    }
    let cfg = Config::read(config)?
        .ok_or_else(|| Error::new("explicit selection requires profiles.json"))?;
    let spec = cfg
        .tasks
        .get(task)
        .ok_or_else(|| Error::new("unknown task in profiles.json"))?;
    Ok(TaskTarget {
        model: spec.model.clone(),
        execution: spec.execution,
    })
}

pub(crate) fn exec_profile(
    root: &Path,
    selection: &Selection,
    task: Option<&str>,
    explicit: Option<&str>,
) -> Result<Profile> {
    let mode = crate::tool_policy::ExecutionMode::default();
    selected_profile(
        root,
        selection,
        (Origin::Exec, mode.label()),
        task,
        explicit,
    )
}

pub(crate) fn selected_profile(
    root: &Path,
    selection: &Selection,
    scope: (Origin, &str),
    task: Option<&str>,
    explicit: Option<&str>,
) -> Result<Profile> {
    let mut result = match Config::read(root)? {
        Some(config) => config.resolve(root, selection, scope, task, explicit)?,
        None if task.is_some() || explicit.is_some() => {
            return Err(Error::new("explicit selection requires profiles.json"))
        }
        None => Profile::default(),
    };
    let mut seen = BTreeSet::new();
    result.reads.retain(|p| seen.insert(p.clone()));
    if result.reads.len() > 16 {
        return Err(Error::limit("too many preset reads"));
    }
    seen.clear();
    result.skills.retain(|s| seen.insert(s.clone()));
    if let Some(cap) = result.thinking_budget {
        result
            .sampling
            .get_or_insert_with(Default::default)
            .thinking_budget = Some(cap);
    }
    Ok(result)
}

impl Config {
    fn read(config: &Path) -> Result<Option<Self>> {
        let path = config.join("profiles.json");
        match path.metadata() {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(Error::new("profiles.json must be a regular file")),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Error::new("cannot inspect profiles.json")),
        }
        let file = File::open(path).map_err(|_| Error::new("cannot open profiles.json"))?;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::new("cannot read profiles.json"))?;
        if bytes.len() as u64 > LIMIT {
            return Err(Error::limit("profiles.json exceeds 64 KiB"));
        }
        Self::parse(&bytes).map(Some)
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let config: Config = serde_json::from_slice(bytes).map_err(|e| {
            Error::new(format!(
                "invalid profiles.json at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?;
        if config.version != 2 {
            return Err(Error::new("unsupported profiles.json version (expected 2)"));
        }
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        for (name, p) in &self.profiles {
            if !valid_task(name) {
                return Err(Error::new("invalid profile name in profiles.json"));
            }
            validate_thinking(p.thinking.as_deref(), p.thinking_budget)?;
            if let Some(s) = &p.sampling {
                if s.temperature.is_some_and(|v| !(0.0..=2.0).contains(&v))
                    || s.top_p.is_some_and(|v| v <= 0.0 || v > 1.0)
                    || s.top_k.is_some_and(|v| !(1..=256).contains(&v))
                {
                    return Err(Error::new("sampling value out of range in profiles.json"));
                }
            }
        }
        for (name, t) in &self.tasks {
            if !valid_task(name) {
                return Err(Error::new("invalid task name in profiles.json"));
            }
            validate_thinking(t.thinking.as_deref(), t.thinking_budget)?;
            if let Some(model) = &t.model {
                let parsed = ahi_agent::parse_selection(model);
                if parsed.gateway.is_empty() || parsed.model.is_empty() {
                    return Err(Error::new(
                        "task model in profiles.json must be gateway/model-id",
                    ));
                }
            }
            if t.profile
                .as_ref()
                .is_some_and(|n| !self.profiles.contains_key(n))
                || t.skills.iter().any(|n| !crate::skills::valid_id(n))
                || t.reads
                    .iter()
                    .chain(t.instructions.iter())
                    .any(|n| !relative(n))
            {
                return Err(Error::new(
                    "invalid task reference or path in profiles.json",
                ));
            }
            if t.command.is_empty() {
                if t.command_sha256.is_some() {
                    return Err(Error::new("command_sha256 requires a task command"));
                }
                if t.execution == ExecutionKind::Direct {
                    return Err(Error::new("direct task execution requires a command"));
                }
            } else {
                if t.command.len() > 64
                    || t.command[0].trim().is_empty()
                    || t.command
                        .iter()
                        .any(|a| a.len() > 4096 || a.contains(char::from(0)))
                {
                    return Err(Error::new("invalid command arguments in profiles.json"));
                }
                if let Some(hash) = &t.command_sha256 {
                    let program = t.command[0].strip_prefix("./").unwrap_or(&t.command[0]);
                    if !valid_hash(hash) || !relative(program) {
                        return Err(Error::new(
                            "command_sha256 requires a workspace-relative executable and 64 hexadecimal characters",
                        ));
                    }
                }
            }
            if t.execution == ExecutionKind::Direct && (!t.reads.is_empty() || !t.skills.is_empty())
            {
                return Err(Error::new("direct tasks cannot preload reads or skills"));
            }
        }
        let mut seen = BTreeSet::new();
        for o in &self.overrides {
            if o.gateway.is_none()
                && o.model.is_none()
                && o.origin.is_none()
                && o.mode.is_none()
                && o.task.is_none()
            {
                return Err(Error::new(
                    "override in profiles.json must set at least one selector",
                ));
            }
            if o.gateway.as_deref() == Some("")
                || o.model.as_deref() == Some("")
                || o.mode.as_deref() == Some("")
            {
                return Err(Error::new("empty override selector in profiles.json"));
            }
            if let Some(task) = &o.task {
                let Some(spec) = self.tasks.get(task) else {
                    return Err(Error::new("unknown task in profiles.json override"));
                };
                if spec.execution == ExecutionKind::Direct
                    && (!o.reads.is_empty() || !o.skills.is_empty())
                {
                    return Err(Error::new(
                        "overrides for direct tasks cannot preload reads or skills",
                    ));
                }
            }
            if o.profile
                .as_ref()
                .is_some_and(|n| !self.profiles.contains_key(n))
                || o.skills.iter().any(|n| !crate::skills::valid_id(n))
                || o.reads
                    .iter()
                    .chain(o.instructions.iter())
                    .any(|n| !relative(n))
            {
                return Err(Error::new(
                    "invalid override reference or path in profiles.json",
                ));
            }
            validate_thinking(o.thinking.as_deref(), o.thinking_budget)?;
            let key = (
                &o.gateway,
                &o.model,
                o.origin.map(Origin::as_str),
                &o.mode,
                &o.task,
            );
            if !seen.insert(key) {
                return Err(Error::new("duplicate override selector in profiles.json"));
            }
        }
        Ok(())
    }

    fn resolve(
        mut self,
        root: &Path,
        selection: &Selection,
        (origin, mode): (Origin, &str),
        task: Option<&str>,
        explicit: Option<&str>,
    ) -> Result<Profile> {
        if let Some(name) = explicit {
            if !valid_task(name) || !matches!(origin, Origin::Exec | Origin::Tui) {
                return Err(Error::new("invalid explicit profile selection"));
            }
            if !self.profiles.contains_key(name) {
                return Err(Error::new("unknown profile in profiles.json"));
            }
        }
        if let Some(name) = task {
            if !valid_task(name) || !matches!(origin, Origin::Exec | Origin::Tui) {
                return Err(Error::new("invalid explicit task selection"));
            }
            if !self.tasks.contains_key(name) {
                return Err(Error::new("unknown task in profiles.json"));
            }
        }
        if let (Some(name), None) = (explicit, task) {
            let spec = self
                .profiles
                .remove(name)
                .ok_or_else(|| Error::new("unknown profile in profiles.json"))?;
            return Ok(Profile::from_spec(name, spec));
        }

        let task_spec = task.map(|name| &self.tasks[name]);
        let direct = task_spec.is_some_and(|t| t.execution == ExecutionKind::Direct);
        let matches_rule = |o: &&OverrideRule| {
            o.gateway.as_deref().is_none_or(|g| g == selection.gateway)
                && o.model.as_deref().is_none_or(|m| m == selection.model)
                && o.origin.is_none_or(|org| org == origin)
                && o.mode.as_deref().is_none_or(|m| m == mode)
                && (o.task.is_none() || o.task.as_deref() == task)
        };
        let specificity = |o: &&OverrideRule| {
            (
                o.task.is_some(),
                o.model.is_some(),
                o.gateway.is_some(),
                o.origin.is_some(),
                o.mode.is_some(),
            )
        };
        let mut untasked: Vec<&OverrideRule> = self
            .overrides
            .iter()
            .filter(|o| o.task.is_none() && matches_rule(o))
            .collect();
        untasked.sort_by_key(specificity);
        let mut tasked: Vec<&OverrideRule> = self
            .overrides
            .iter()
            .filter(|o| o.task.is_some() && matches_rule(o))
            .collect();
        tasked.sort_by_key(specificity);

        let matched = untasked.len() + tasked.len();
        let mut layers: Vec<Layer<'_>> = Vec::with_capacity(matched + usize::from(task.is_some()));
        for o in untasked {
            layers.push(Layer {
                profile: o.profile.as_deref(),
                thinking: o.thinking.as_deref(),
                thinking_budget: o.thinking_budget,
                instructions: o.instructions.as_deref(),
                guidance: o.guidance.as_deref(),
                skills: &o.skills,
                reads: &o.reads,
                include_evidence: !direct,
            });
        }
        if let Some(t) = task_spec {
            layers.push(Layer {
                profile: t.profile.as_deref(),
                thinking: t.thinking.as_deref(),
                thinking_budget: t.thinking_budget,
                instructions: t.instructions.as_deref(),
                guidance: t.guidance.as_deref(),
                skills: &t.skills,
                reads: &t.reads,
                include_evidence: true,
            });
        }
        for o in tasked {
            layers.push(Layer {
                profile: o.profile.as_deref(),
                thinking: o.thinking.as_deref(),
                thinking_budget: o.thinking_budget,
                instructions: o.instructions.as_deref(),
                guidance: o.guidance.as_deref(),
                skills: &o.skills,
                reads: &o.reads,
                include_evidence: !direct,
            });
        }

        let base_name = explicit
            .or_else(|| layers.iter().rev().find_map(|layer| layer.profile))
            .map(str::to_owned);
        let mut result = if let Some(name) = &base_name {
            let spec = self
                .profiles
                .remove(name)
                .ok_or_else(|| Error::new("unknown profile in profiles.json"))?;
            Profile::from_spec(name, spec)
        } else {
            Profile::default()
        };
        result.matched = matched;
        if let Some(t) = task_spec {
            result.task_model = t.model.clone();
            result.execution = t.execution;
            if !t.command.is_empty() {
                result.command = Some(CommandPlan {
                    argv: t.command.clone(),
                    sha256: t.command_sha256.clone(),
                });
            }
        }

        let fixed_level = explicit.is_some() && result.thinking.is_some();
        let fixed_budget = explicit.is_some() && result.thinking_budget.is_some();
        for layer in layers {
            if !fixed_level {
                if let Some(level) = layer.thinking {
                    result.thinking = Some(level.to_owned());
                }
            }
            if !fixed_budget {
                if let Some(cap) = layer.thinking_budget {
                    result.thinking_budget = Some(cap);
                }
            }
            if layer.include_evidence {
                result.skills.extend(layer.skills.iter().cloned());
                result.reads.extend(layer.reads.iter().cloned());
            }
            let mut text = layer.guidance.unwrap_or_default().to_owned();
            if let Some(path) = layer.instructions {
                let file = root
                    .join(path)
                    .canonicalize()
                    .map_err(|_| Error::new("cannot resolve preset instructions"))?;
                if !file.starts_with(
                    root.canonicalize()
                        .map_err(|_| Error::new("cannot resolve config directory"))?,
                ) || !file.is_file()
                {
                    return Err(Error::new(
                        "preset instructions must be a file under the config directory",
                    ));
                }
                if !text.is_empty() {
                    text.push('\n');
                }
                File::open(file)
                    .and_then(|f| f.take(LIMIT + 1).read_to_string(&mut text))
                    .map_err(|_| Error::new("cannot read preset instructions"))?;
            }
            result.append_task_guidance(&text);
            if result.guidance().len() > LIMIT as usize {
                return Err(Error::limit("combined guidance exceeds 64 KiB"));
            }
        }
        Ok(result)
    }
}

impl Profile {
    fn from_spec(name: &str, spec: ProfileSpec) -> Self {
        Self {
            chosen: Some(name.to_owned()),
            thinking: spec.thinking,
            thinking_budget: spec.thinking_budget,
            harness: spec.harness,
            model: spec.model,
            task: spec.task,
            sampling: spec.sampling,
            ..Default::default()
        }
    }

    fn append_task_guidance(&mut self, addition: &str) {
        let trimmed = addition.trim();
        if trimmed.is_empty() {
            return;
        }
        let current = self.task.get_or_insert_with(String::new);
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(trimmed);
    }

    pub(super) fn load(
        config: &Path,
        selection: &Selection,
        origin: Origin,
        mode: &str,
        task: Option<&str>,
        profile: Option<&str>,
    ) -> Result<Self> {
        selected_profile(config, selection, (origin, mode), task, profile)
    }

    pub(super) fn guidance(&self) -> String {
        let mut text = String::new();
        for (label, layer) in [
            ("Harness", &self.harness),
            ("Model", &self.model),
            ("Task", &self.task),
        ] {
            if let Some(value) = layer.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                text.push_str(&format!("\n\n{label} guidance\n{value}"));
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> serde_json::Value {
        json!({
            "version": 2,
            "profiles": {
                "investigate": {
                    "task": "check units",
                    "thinking": "low",
                    "sampling": {"temperature": 0.7}
                },
                "general": {"model": "be concise"}
            },
            "tasks": {
                "capacity": {
                    "model": "lab/fast-model",
                    "profile": "general",
                    "guidance": "Compare normalized utilization.",
                    "command": ["./scripts/capacity", "--json"],
                    "execution": "single_shot"
                },
                "status": {
                    "command": ["git", "status", "--short"],
                    "execution": "direct"
                }
            },
            "overrides": [
                {"gateway": "lab", "model": "org/model", "origin": "exec", "mode": "Plan", "profile": "investigate"},
                {"gateway": "lab", "model": "org/model", "origin": "exec", "profile": "general"},
                {"model": "org/model", "task": "capacity", "thinking_budget": 448, "guidance": "Prefer tables."}
            ]
        })
    }

    fn resolve(
        config: &serde_json::Value,
        id: &str,
        origin: Origin,
        mode: &str,
        task: Option<&str>,
        profile: Option<&str>,
    ) -> Result<Profile> {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("profiles.json"), config.to_string()).unwrap();
        selected_profile(
            tmp.path(),
            &ahi_agent::parse_selection(id),
            (origin, mode),
            task,
            profile,
        )
    }

    #[test]
    fn overrides_apply_in_specificity_order_and_scope_to_caller_and_mode() {
        let config = fixture();
        let exact = resolve(&config, "lab/org/model", Origin::Exec, "Plan", None, None).unwrap();
        assert_eq!(exact.chosen.as_deref(), Some("investigate"));
        assert_eq!(exact.guidance(), "\n\nTask guidance\ncheck units");
        assert_eq!(json!(exact.sampling), json!({"temperature": 0.7}));

        let fallback =
            resolve(&config, "lab/org/model", Origin::Exec, "Policy", None, None).unwrap();
        assert_eq!(fallback.chosen.as_deref(), Some("general"));
        assert!(fallback.guidance().contains("be concise"));
        assert!(fallback.sampling.is_none());

        for (id, origin) in [
            ("other/org/model", Origin::Exec),
            ("lab/other", Origin::Exec),
            ("lab/org/model", Origin::Delegate),
            ("lab/org/model", Origin::Tui),
            ("lab/org/model", Origin::Serve),
        ] {
            let unmatched = resolve(&config, id, origin, "Plan", None, None).unwrap();
            assert!(unmatched.guidance().is_empty());
            assert!(unmatched.sampling.is_none());
        }
    }

    #[test]
    fn task_layers_with_model_overrides_and_explicit_profile_locks_base() {
        let config = fixture();
        let auto = resolve(
            &config,
            "lab/org/model",
            Origin::Exec,
            "Policy",
            Some("capacity"),
            None,
        )
        .unwrap();
        assert_eq!(auto.chosen.as_deref(), Some("general"));
        assert_eq!(auto.execution, ExecutionKind::SingleShot);
        assert_eq!(auto.task_model.as_deref(), Some("lab/fast-model"));
        assert_eq!(auto.thinking_budget, Some(448));
        assert_eq!(
            auto.command.as_ref().map(|c| c.argv.as_slice()),
            Some(&["./scripts/capacity".to_string(), "--json".to_string()][..])
        );
        assert!(auto
            .guidance()
            .contains("Compare normalized utilization.\nPrefer tables."));

        let explicit = resolve(
            &config,
            "lab/org/model",
            Origin::Exec,
            "Policy",
            Some("capacity"),
            Some("investigate"),
        )
        .unwrap();
        assert_eq!(explicit.chosen.as_deref(), Some("investigate"));
        assert_eq!(explicit.thinking.as_deref(), Some("low"));
        assert_eq!(explicit.thinking_budget, Some(448));
        assert_eq!(
            json!(explicit.sampling),
            json!({"thinking_budget": 448, "temperature": 0.7})
        );
    }

    #[test]
    fn explicit_profile_overrides_automatic_defaults_without_requiring_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let selection = ahi_agent::parse_selection("lab/org/model");
        assert!(profile_names(dir.path()).unwrap().is_empty());
        assert!(task_names(dir.path()).unwrap().is_empty());
        assert!(selected_profile(
            dir.path(),
            &selection,
            (Origin::Exec, "Plan"),
            None,
            Some("general")
        )
        .is_err());

        std::fs::write(dir.path().join("profiles.json"), fixture().to_string()).unwrap();
        let direct = selected_profile(
            dir.path(),
            &selection,
            (Origin::Exec, "Plan"),
            None,
            Some("general"),
        )
        .unwrap();
        assert_eq!(direct.guidance(), "\n\nModel guidance\nbe concise");
        assert!(direct.sampling.is_none());
        assert!(selected_profile(
            dir.path(),
            &selection,
            (Origin::Delegate, "Plan"),
            None,
            Some("general")
        )
        .is_err());
        assert_eq!(
            profile_names(dir.path()).unwrap(),
            ["general", "investigate"]
        );
        assert_eq!(task_names(dir.path()).unwrap(), ["capacity", "status"]);
    }

    #[test]
    fn command_sha256_verification_accepts_matching_file_and_rejects_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("report"), "script").unwrap();
        let plan = CommandPlan {
            argv: vec!["./report".into()],
            sha256: Some(crate::session::sha256_hex(b"script")),
        };
        assert!(plan.verify(&root).is_ok());
        std::fs::write(root.join("report"), "changed").unwrap();
        assert!(plan.verify(&root).is_err());
    }

    #[test]
    fn invalid_configs_are_rejected_without_echoing_values() {
        for (pointer, value) in [
            ("/version", json!(1)),
            ("/version", json!(3)),
            ("/overrides/0/profile", json!("missing")),
            ("/overrides/2/task", json!("missing")),
            ("/profiles/general", json!({"tools": "private-marker"})),
            (
                "/profiles/general",
                json!({"sampling": {"max_tokens": 65536}}),
            ),
            (
                "/profiles/general",
                json!({"sampling": {"temperature": 2.1}}),
            ),
            ("/profiles/general", json!({"sampling": {"top_p": 0}})),
            ("/profiles/general", json!({"sampling": {"top_k": 257}})),
            ("/tasks/status", json!({"execution": "direct"})),
            (
                "/tasks/status",
                json!({"command": ["./scripts/status"], "execution": "direct", "reads": ["a.txt"]}),
            ),
            ("/tasks/capacity/model", json!("missing-gateway")),
            (
                "/tasks/capacity",
                json!({"command": ["./scripts/capacity"], "command_sha256": "not-hex"}),
            ),
            (
                "/tasks/status",
                json!({"command": ["../escape"], "command_sha256": "a".repeat(64)}),
            ),
        ] {
            let mut config = fixture();
            *config.pointer_mut(pointer).unwrap() = value;
            let err = resolve(&config, "lab/org/model", Origin::Exec, "Policy", None, None)
                .err()
                .unwrap();
            assert!(!err.to_string().contains("private-marker"), "{err}");
        }
    }

    #[test]
    fn unsupported_sampling_fails_while_prompt_only_profiles_work() {
        let sampling = resolve(
            &fixture(),
            "lab/org/model",
            Origin::Exec,
            "Plan",
            None,
            None,
        )
        .unwrap()
        .sampling;
        assert!(check_sampling(sampling.as_ref(), Protocol::OpenAiCompletions).is_ok());
        for protocol in [Protocol::OpenAiResponses, Protocol::AnthropicMessages] {
            assert!(check_sampling(sampling.as_ref(), protocol).is_err());
            assert!(check_sampling(None, protocol).is_ok());
        }
    }
}
