use super::*;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preset {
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
    functions: Vec<String>,
    script: Option<String>,
    direct: Option<Direct>,
    #[serde(default)]
    args: Vec<String>,
    evidence: Option<String>,
    output: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Optimization {
    gateway: Option<String>,
    model: String,
    task: String,
    function: Option<String>,
    #[serde(flatten)]
    preset: Preset,
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn validate(level: Option<&str>, budget: Option<u32>) -> Result<()> {
    if level.is_some_and(|l| crate::agent::ThinkingLevel::parse(l).is_none()) || budget == Some(0) {
        return Err(Error::new(
            "invalid thinking level or budget in profiles.json",
        ));
    }
    Ok(())
}

impl Config {
    pub(super) fn validate_v2(&self) -> Result<()> {
        if self.version == 1
            && (!self.tasks.is_empty()
                || !self.functions.is_empty()
                || !self.optimizations.is_empty()
                || self
                    .profiles
                    .values()
                    .any(|p| p.thinking.is_some() || p.thinking_budget.is_some()))
        {
            return Err(Error::new(
                "task presets and thinking settings require profiles.json version 2",
            ));
        }
        for (name, p) in &self.profiles {
            if self.version == 2 && !valid_task(name) {
                return Err(Error::new("invalid profile name"));
            }
            validate(p.thinking.as_deref(), p.thinking_budget)?;
        }
        let mut keys = BTreeSet::new();
        for o in &self.optimizations {
            if o.model.is_empty()
                || o.gateway.as_deref() == Some("")
                || !self
                    .tasks
                    .get(&o.task)
                    .is_some_and(|t| o.function.as_ref().is_none_or(|f| t.functions.contains(f)))
                || !keys.insert((&o.gateway, &o.model, &o.task, &o.function))
                || !o.preset.functions.is_empty()
            {
                return Err(Error::new(
                    "invalid or duplicate optimization in profiles.json",
                ));
            }
        }
        if self
            .tasks
            .values()
            .chain(self.optimizations.iter().map(|o| &o.preset))
            .any(|p| p.script.is_some())
        {
            return Err(Error::new("only explicit functions may define scripts"));
        }
        for name in self.tasks.keys().chain(self.functions.keys()) {
            if !valid_task(name) {
                return Err(Error::new("invalid task or function name"));
            }
        }
        if self.functions.values().any(|p| !p.functions.is_empty())
            || self
                .bindings
                .iter()
                .any(|b| b.task.as_ref().is_some_and(|t| self.tasks.contains_key(t)))
        {
            return Err(Error::new("nested function or ambiguous task binding"));
        }
        for p in self
            .tasks
            .values()
            .chain(self.functions.values())
            .chain(self.optimizations.iter().map(|o| &o.preset))
        {
            validate(p.thinking.as_deref(), p.thinking_budget)?;
            if let Some(d) = &p.direct {
                if p.script.is_none()
                    || p.args.len() > 62
                    || d.prompt.trim().is_empty()
                    || d.interpret.len() > 32
                    || d.interpret.iter().enumerate().any(|(i, prompt)| {
                        prompt.trim().is_empty()
                            || prompt == &d.prompt
                            || d.interpret[..i].contains(prompt)
                    })
                    || !(1..=256).contains(&d.items)
                    || !valid_hash(&d.sha256)
                    || d.inputs.len() > 32
                    || d.inputs
                        .iter()
                        .any(|(key, value)| !relative(key) || !valid_hash(value))
                {
                    return Err(Error::new("invalid direct function contract"));
                }
            }
            match (&p.script, p.evidence.as_deref(), p.output.as_deref()) {
                (None, None, None) if p.args.is_empty() => {}
                (Some(path), Some("preload"), Some("json"))
                    if relative(path)
                        && p.args.len() < 64
                        && !p.args.iter().any(|a| a.contains(char::from(0))) => {}
                _ => {
                    return Err(Error::new(
                        "a function script requires preload evidence and JSON output",
                    ))
                }
            }
            if p.profile
                .as_ref()
                .is_some_and(|n| !self.profiles.contains_key(n))
                || p.skills.iter().any(|n| !crate::skills::valid_id(n))
                || p.reads
                    .iter()
                    .chain(p.instructions.iter())
                    .chain(p.script.iter())
                    .any(|n| !relative(n))
                || p.functions.iter().any(|n| !self.functions.contains_key(n))
            {
                return Err(Error::new(
                    "invalid preset reference or path in profiles.json",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn resolve_selection(
        mut self,
        root: &Path,
        selection: &Selection,
        scope: (Origin, &str),
        task: Option<&str>,
        function: Option<&str>,
        explicit: Option<&str>,
    ) -> Result<Profile> {
        let Some((label, t)) = task.and_then(|n| self.tasks.get(n).map(|t| (n, t))) else {
            if function.is_some() {
                return Err(Error::new("--function requires a configured v2 task"));
            }
            return self.resolve(selection, scope.0, scope.1, task, explicit);
        };
        let mut layers = vec![t];
        if let Some(f) = function {
            if !t.functions.iter().any(|n| n == f) {
                return Err(Error::new("function not available for this task"));
            }
            layers.push(&self.functions[f]);
        }
        let mut matches: Vec<_> = self
            .optimizations
            .iter()
            .filter(|o| {
                o.model == selection.model
                    && o.gateway.as_ref().is_none_or(|g| g == &selection.gateway)
                    && o.task == label
                    && (o.function.is_none() || o.function.as_deref() == function)
            })
            .collect();
        matches.sort_by_key(|o| (o.function.is_some(), o.gateway.is_some()));
        let count = matches.len();
        layers.extend(matches.into_iter().map(|o| &o.preset));
        let name = explicit.or_else(|| layers.iter().rev().find_map(|p| p.profile.as_deref()));
        let mut result = if let Some(name) = name {
            self.profiles
                .remove(name)
                .ok_or_else(|| Error::new("unknown profile in profiles.json"))?
        } else {
            Profile::default()
        };
        result.chosen = name.map(str::to_owned);
        result.matched = count;
        let fixed_level = explicit.is_some() && result.thinking.is_some();
        let fixed_budget = explicit.is_some() && result.thinking_budget.is_some();
        for layer in layers {
            if !fixed_level {
                if let Some(level) = &layer.thinking {
                    result.thinking = Some(level.clone());
                }
            }
            if !fixed_budget {
                if let Some(cap) = layer.thinking_budget {
                    result.thinking_budget = Some(cap);
                }
            }
            result.skills.extend(layer.skills.iter().cloned());
            result.reads.extend(layer.reads.iter().cloned());
            let mut text = layer.guidance.clone().unwrap_or_default();
            if let Some(path) = &layer.instructions {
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
                text.push('\n');
                File::open(file)
                    .and_then(|f| f.take(LIMIT + 1).read_to_string(&mut text))
                    .map_err(|_| Error::new("cannot read preset instructions"))?;
            }
            if let Some(script) = &layer.script {
                let mut argv = vec![format!("./{script}")];
                argv.extend(layer.args.iter().cloned());
                result.script = Some(argv);
                result.direct = layer.direct.clone();
            }
            result.append_guidance(Profile {
                task: Some(text),
                ..Default::default()
            });
            if result.guidance().len() > LIMIT as usize {
                return Err(Error::limit("combined guidance exceeds 64 KiB"));
            }
        }
        Ok(result)
    }
}

pub(crate) fn exec_profile(
    root: &Path,
    selection: &Selection,
    task: Option<&str>,
    function: Option<&str>,
    explicit: Option<&str>,
) -> Result<Profile> {
    let mode = crate::tool_policy::ExecutionMode::default();
    selected_profile(
        root,
        selection,
        (Origin::Exec, mode.label()),
        task,
        function,
        explicit,
    )
}

pub(crate) fn task_functions(root: &Path, task: &str) -> Result<Vec<String>> {
    Ok(Config::read(root)?
        .and_then(|mut c| c.tasks.remove(task))
        .map(|p| p.functions)
        .unwrap_or_default())
}

pub(crate) fn selected_profile(
    root: &Path,
    selection: &Selection,
    scope: (Origin, &str),
    task: Option<&str>,
    function: Option<&str>,
    explicit: Option<&str>,
) -> Result<Profile> {
    let mut result = match Config::read(root)? {
        Some(config) => {
            config.resolve_selection(root, selection, scope, task, function, explicit)?
        }
        None if function.is_some() || task.is_some() || explicit.is_some() => {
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

pub(crate) fn resource_names(root: &Path, functions: bool) -> Result<Vec<String>> {
    let Some(c) = Config::read(root)? else {
        return Ok(Vec::new());
    };
    if functions {
        return Ok(c.functions.into_keys().collect());
    }
    Ok(c.tasks
        .into_keys()
        .chain(c.bindings.into_iter().filter_map(|b| b.task))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Direct {
    pub(crate) prompt: String,
    #[serde(default)]
    pub(crate) interpret: Vec<String>,
    #[serde(skip)]
    pub(crate) interpreted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    sha256: String,
    items: usize,
    #[serde(default)]
    inputs: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    nonce: String,
    result: Vec<String>,
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Direct {
    pub(crate) fn matches_script(&self, root: &Path, path: &str) -> bool {
        Self::matches_file(root, path, &self.sha256)
            && self
                .inputs
                .iter()
                .all(|(name, hash)| Self::matches_file(root, name, hash))
    }

    fn matches_file(root: &Path, path: &str, hash: &str) -> bool {
        let Ok(script) = root.join(path).canonicalize() else {
            return false;
        };
        if !script.starts_with(root) || !script.is_file() {
            return false;
        }
        let mut bytes = Vec::new();
        const MAX: u64 = 1024 * 1024;
        File::open(script)
            .and_then(|f| f.take(MAX + 1).read_to_end(&mut bytes))
            .is_ok()
            && bytes.len() <= MAX as usize
            && crate::session::sha256_hex(&bytes).eq_ignore_ascii_case(hash)
    }

    pub(crate) fn validate(&self, text: &str, nonce: &str) -> Option<String> {
        let report: Report = serde_json::from_str(text).ok()?;
        if report.nonce != nonce
            || report.result.len() != self.items
            || report
                .result
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 1024 || s.chars().any(char::is_control))
        {
            return None;
        }
        serde_json::to_string(&report.result).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpretation_requires_distinct_nonblank_prompts() {
        let validate = |interpret: Vec<String>| {
            let config: Config = serde_json::from_value(serde_json::json!({
                "version":2, "profiles":{}, "tasks":{"audit":{"functions":["run"]}},
                "functions":{"run":{"script":"report","output":"json","evidence":"preload",
                    "direct":{"sha256":"a".repeat(64),"prompt":"compute","interpret":interpret,"items":1}}}
            })).unwrap();
            config.validate_v2()
        };
        assert!(validate(vec![]).is_ok());
        assert!(validate(vec!["explain".into(), "summarize".into()]).is_ok());
        assert!(validate(vec!["compute".into()]).is_err());
        assert!(validate(vec![" ".into()]).is_err());
        assert!(validate(vec!["explain".into(), "explain".into()]).is_err());
        assert!(validate((0..33).map(|i| i.to_string()).collect()).is_err());
    }

    #[test]
    fn direct_requires_pinned_inputs_and_an_exact_result_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("report"), "script").unwrap();
        std::fs::write(root.join("data"), "input").unwrap();
        let d = Direct {
            prompt: "run".into(),
            interpret: vec![],
            interpreted: Default::default(),
            items: 1,
            sha256: crate::session::sha256_hex(b"script"),
            inputs: BTreeMap::from([("data".into(), crate::session::sha256_hex(b"input"))]),
        };
        assert!(d.matches_script(&root, "./report"));
        std::fs::write(root.join("data"), "changed").unwrap();
        assert!(!d.matches_script(&root, "./report"));
        for text in [
            r#"{"nonce":"old","result":["ok"]}"#,
            r#"{"nonce":"n","result":[]}"#,
            r#"{"nonce":"n","result":[" "]}"#,
            r#"{"nonce":"n","result":[3]}"#,
            r#"{"nonce":"n","result":["ok"],"extra":true}"#,
        ] {
            assert!(d.validate(text, "n").is_none());
        }
        assert_eq!(
            d.validate(r#"{"nonce":"n","result":["ok"]}"#, "n")
                .as_deref(),
            Some(r#"["ok"]"#)
        );
    }
}
