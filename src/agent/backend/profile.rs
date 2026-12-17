use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use ahi_agent::{Origin, Selection};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::harness::Protocol;

const LIMIT: u64 = 64 * 1024;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    harness: Option<String>,
    model: Option<String>,
    task: Option<String>,
    pub(super) sampling: Option<Sampling>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sampling {
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    gateway: String,
    model: String,
    origin: Origin,
    mode: Option<String>,
    task: Option<String>,
    profile: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    profiles: BTreeMap<String, Profile>,
    bindings: Vec<Binding>,
}

pub(crate) fn valid_task(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

pub(crate) fn check_exec(
    config: &Path,
    selection: &Selection,
    protocol: Protocol,
    task: Option<&str>,
) -> Result<()> {
    let mode = crate::tool_policy::ExecutionMode::default();
    let profile = Profile::load(config, selection, Origin::Exec, mode.label(), task)?;
    check_sampling(profile.sampling.as_ref(), protocol)
}

pub(super) fn check_sampling(sampling: Option<&Sampling>, protocol: Protocol) -> Result<()> {
    if sampling.is_some() && protocol != Protocol::OpenAiCompletions {
        return Err(Error::protocol(
            "profile sampling requires Chat Completions",
        ));
    }
    Ok(())
}

impl Profile {
    pub(super) fn load(
        config: &Path,
        selection: &Selection,
        origin: Origin,
        mode: &str,
        task: Option<&str>,
    ) -> Result<Self> {
        let path = config.join("profiles.json");
        match path.metadata() {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(Error::new("profiles.json must be a regular file")),
            Err(e) if e.kind() == ErrorKind::NotFound && task.is_none() => {
                return Ok(Self::default())
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::new("--task requires profiles.json"))
            }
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
        Self::resolve(&bytes, selection, origin, mode, task)
    }

    fn resolve(
        bytes: &[u8],
        selection: &Selection,
        origin: Origin,
        mode: &str,
        task: Option<&str>,
    ) -> Result<Self> {
        let mut config: Config = serde_json::from_slice(bytes).map_err(|e| {
            Error::new(format!(
                "invalid profiles.json at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?;
        if config.version != 1 {
            return Err(Error::new("unsupported profiles.json version"));
        }
        for profile in config.profiles.values() {
            if let Some(s) = &profile.sampling {
                if s.temperature.is_some_and(|v| !(0.0..=2.0).contains(&v))
                    || s.top_p.is_some_and(|v| v <= 0.0 || v > 1.0)
                    || s.top_k.is_some_and(|v| !(1..=256).contains(&v))
                {
                    return Err(Error::new("sampling value out of range in profiles.json"));
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut fallback = None;
        let mut exact = None;
        for b in &config.bindings {
            if !config.profiles.contains_key(&b.profile) {
                return Err(Error::new("unknown profile in profiles.json binding"));
            }
            if let Some(label) = &b.task {
                if b.origin != Origin::Exec || !valid_task(label) {
                    return Err(Error::new("invalid exec task binding in profiles.json"));
                }
            }
            if !seen.insert((&b.gateway, &b.model, b.origin.as_str(), &b.mode, &b.task)) {
                return Err(Error::new("duplicate profiles.json binding"));
            }
            if b.gateway == selection.gateway
                && b.model == selection.model
                && b.origin == origin
                && b.task.as_deref() == task
            {
                match b.mode.as_deref() {
                    Some(label) if label == mode => exact = Some(&b.profile),
                    None => fallback = Some(&b.profile),
                    _ => {}
                }
            }
        }
        let matched = exact.or(fallback);
        if task.is_some() && matched.is_none() {
            return Err(Error::new("no matching exec task binding in profiles.json"));
        }
        Ok(matched
            .and_then(|name| config.profiles.remove(name))
            .unwrap_or_default())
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
            "version": 1,
            "profiles": {
                "investigate": {"task": "check units", "sampling": {"temperature": 0.7}},
                "general": {"model": "be concise"}
            },
            "bindings": [
                {"gateway":"lab", "model":"org/model", "origin":"exec", "mode":"Plan", "profile":"investigate"},
                {"gateway":"lab", "model":"org/model", "origin":"exec", "profile":"general"}
            ]
        })
    }

    fn selected(
        config: &serde_json::Value,
        id: &str,
        origin: Origin,
        mode: &str,
    ) -> Result<Profile> {
        Profile::resolve(
            &serde_json::to_vec(config).unwrap(),
            &ahi_agent::parse_selection(id),
            origin,
            mode,
            None,
        )
    }

    #[test]
    fn mode_override_is_scoped_to_gateway_model_and_caller() {
        let config = fixture();
        let exact = selected(&config, "lab/org/model", Origin::Exec, "Plan").unwrap();
        assert_eq!(exact.guidance(), "\n\nTask guidance\ncheck units");
        assert_eq!(json!(exact.sampling), json!({"temperature":0.7}));
        let other = selected(&config, "lab/org/model", Origin::Exec, "Policy").unwrap();
        assert!(other.guidance().contains("be concise"));
        assert!(other.sampling.is_none());
        for (id, origin) in [
            ("other/org/model", Origin::Exec),
            ("lab/other", Origin::Exec),
            ("lab/org/model", Origin::Delegate),
            ("lab/org/model", Origin::Tui),
            ("lab/org/model", Origin::Serve),
        ] {
            let unmatched = selected(&config, id, origin, "Plan").unwrap();
            assert!(unmatched.guidance().is_empty());
            assert!(unmatched.sampling.is_none());
        }
    }

    #[test]
    fn task_labels_require_exact_exec_bindings_and_respect_mode() {
        let mut config = fixture();
        let selection = ahi_agent::parse_selection("lab/org/model");
        let resolve = |config: &serde_json::Value, mode: &str, task: Option<&str>| {
            Profile::resolve(
                &serde_json::to_vec(config).unwrap(),
                &selection,
                Origin::Exec,
                mode,
                task,
            )
        };
        config["bindings"][0]["task"] = json!("capacity");
        assert!(resolve(&config, "Plan", None)
            .unwrap()
            .guidance()
            .contains("be concise"));
        assert!(resolve(&config, "Plan", Some("capacity"))
            .unwrap()
            .guidance()
            .contains("check units"));
        assert!(resolve(&config, "Policy", Some("capacity")).is_err());
        assert!(resolve(&config, "Plan", Some("Capacity")).is_err());
        config["bindings"][0]["mode"] = serde_json::Value::Null;
        assert!(resolve(&config, "Policy", Some("capacity")).is_ok());
        config["bindings"][0]["origin"] = json!("delegate");
        assert!(resolve(&config, "Plan", None).is_err());
        config["bindings"][0]["origin"] = json!("exec");
        config["bindings"][0]["task"] = json!("invalid label");
        assert!(resolve(&config, "Plan", None).is_err());
    }

    #[test]
    fn invalid_bindings_and_unsafe_fields_are_rejected_without_echoing_values() {
        for (pointer, value) in [
            ("/version", json!(2)),
            ("/bindings/0/profile", json!("missing")),
            ("/bindings/0/mode", serde_json::Value::Null),
            ("/profiles/general", json!({"tools":"private-marker"})),
            (
                "/profiles/general",
                json!({"sampling":{"max_tokens":65536}}),
            ),
            ("/profiles/general", json!({"sampling":{"temperature":2.1}})),
            ("/profiles/general", json!({"sampling":{"top_p":0}})),
            ("/profiles/general", json!({"sampling":{"top_k":257}})),
        ] {
            let mut config = fixture();
            *config.pointer_mut(pointer).unwrap() = value;
            let error = selected(&config, "lab/org/model", Origin::Exec, "Policy")
                .err()
                .unwrap();
            assert!(!error.to_string().contains("private-marker"));
        }
    }

    #[test]
    fn unsupported_sampling_fails_while_prompt_only_profiles_work() {
        let sampling = selected(&fixture(), "lab/org/model", Origin::Exec, "Plan")
            .unwrap()
            .sampling;
        assert!(check_sampling(sampling.as_ref(), Protocol::OpenAiCompletions).is_ok());
        for protocol in [Protocol::OpenAiResponses, Protocol::AnthropicMessages] {
            assert!(check_sampling(sampling.as_ref(), protocol).is_err());
            assert!(check_sampling(None, protocol).is_ok());
        }
    }
}
