use super::*;

pub(crate) const MAX_TIMEOUT_SECS: u64 = 3600;
const MAX_CLIENT_LEN: usize = 64;

/// What a client asks of a session.
#[derive(Debug, Clone)]
pub(crate) struct TurnRequest {
    pub(crate) mode: crate::tool_policy::ExecutionMode,
    pub(crate) prompt: String,
    pub(crate) reads: Vec<String>,
    pub(crate) task: Option<String>,
    pub(crate) profile: Option<String>,
    pub(crate) function: Option<String>,
    pub(crate) resolved: Option<crate::agent::backend::Profile>,
    pub(crate) skills: Vec<String>,
    /// Caller-chosen; generated when absent. Idempotent per session.
    pub(crate) run_id: Option<String>,
    /// Hex SHA-256 the caller computed; the turn is refused when the prompt
    /// does not match it.
    pub(crate) prompt_sha256: Option<String>,
    /// Tool root. Must be a directory; `None` is the session's directory.
    pub(crate) workdir: Option<PathBuf>,
    /// An explicit policy file in place of the workdir's `ahi.tools.yaml`.
    pub(crate) tools: Option<PathBuf>,
    pub(crate) timeout: Option<Duration>,
    /// Overrides the session's thinking level for this turn.
    pub(crate) thinking: Option<String>,
    /// Answer every `ask` as denied at once: no human is attached.
    pub(crate) unattended: bool,
    /// The front end, for the result and the audit log.
    pub(crate) origin: crate::agent::Origin,
    pub(crate) client: String,
}

fn same_reads(recorded: &Value, reads: &[String]) -> bool {
    (recorded.is_null() && reads.is_empty()) || recorded == &json!(reads)
}

impl TurnRequest {
    pub(crate) fn validate(&self) -> RuntimeResult<()> {
        let usage = |message| RuntimeError::new("usage", message);
        if self.prompt.trim().is_empty() {
            return Err(usage("the prompt is empty"));
        }
        if self
            .run_id
            .as_deref()
            .is_some_and(|id| !crate::session::valid_run_id(id))
        {
            return Err(usage("run_id is 1 to 64 letters, digits, `-`, or `_`"));
        }
        if self.prompt_sha256.as_deref().is_some_and(|digest| {
            digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err(usage("prompt_sha256 is 64 hex digits"));
        }
        if self.timeout.is_some_and(|duration| {
            duration.subsec_nanos() != 0 || !(1..=MAX_TIMEOUT_SECS).contains(&duration.as_secs())
        }) {
            return Err(RuntimeError::new(
                "usage",
                format!("timeout is whole seconds, 1 to {MAX_TIMEOUT_SECS}"),
            ));
        }
        if self.client.len() > MAX_CLIENT_LEN || self.client.chars().any(char::is_control) {
            return Err(RuntimeError::new(
                "usage",
                format!("client is at most {MAX_CLIENT_LEN} bytes of printable text"),
            ));
        }
        if self.skills.len() > crate::skills::MAX_SKILLS {
            return Err(usage("too many explicit skill requests"));
        }
        if self.skills.iter().any(|id| !crate::skills::valid_id(id)) {
            return Err(usage("expected repo/<skill-name> or operator/<skill-name>"));
        }
        Ok(())
    }

    fn submission_settings(
        &self,
        settings: &Settings,
        thinking: ThinkingLevel,
        workdir: &Path,
    ) -> Value {
        json!({
            "workdir": workdir.display().to_string(),
            "mode": self.mode,
            "reads": self.reads,
            "task": self.task,
            "profile": self.profile,
            "function": self.function,
            "skills": self.skills,
            "gateway": settings.gateway,
            "model": settings.model,
            "thinking": thinking.as_str(),
            "tools": self.tools.as_ref().map(|path| path.display().to_string()),
            "timeout": self.timeout.map(|limit| limit.as_secs()),
            "unattended": self.unattended,
            "origin": self.origin,
        })
    }

    fn check_retry(
        &self,
        submission: &ahi_durable::Submission,
        digest: &str,
        settings: &Settings,
    ) -> RuntimeResult<()> {
        let recorded = &submission.settings;
        let conflict = |field: &str| {
            RuntimeError::new(
                "conflict",
                format!("run_id {} was already used with {field}", submission.run_id),
            )
        };
        if submission.prompt_sha256 != digest {
            return Err(conflict("a different prompt"));
        }
        if recorded["mode"] != json!(self.mode) {
            return Err(conflict("a different execution mode"));
        }
        if !same_reads(&recorded["reads"], &self.reads) {
            return Err(conflict("different explicit reads"));
        }
        if recorded["task"] != json!(self.task) {
            return Err(conflict("a different task label"));
        }
        if recorded["function"] != json!(self.function) {
            return Err(conflict("a different function"));
        }
        if recorded["profile"] != json!(self.profile) {
            return Err(conflict("a different profile"));
        }
        if recorded["skills"] != json!(self.skills) {
            return Err(conflict("different skill selections"));
        }
        if let Some(path) = &self.workdir {
            let workdir = path.canonicalize().unwrap_or_else(|_| path.clone());
            if recorded["workdir"] != workdir.display().to_string() {
                return Err(conflict("a different workdir"));
            }
        }
        if recorded["gateway"] != settings.gateway || recorded["model"] != settings.model {
            return Err(conflict("a different model"));
        }
        if self
            .thinking
            .as_ref()
            .is_some_and(|level| recorded["thinking"] != *level)
        {
            return Err(conflict("a different thinking level"));
        }
        if self
            .tools
            .as_ref()
            .is_some_and(|path| recorded["tools"] != path.display().to_string())
        {
            return Err(conflict("a different policy path"));
        }
        if recorded["timeout"] != json!(self.timeout.map(|limit| limit.as_secs()))
            || recorded["unattended"] != self.unattended
            || recorded["origin"] != json!(self.origin)
        {
            return Err(conflict("different execution settings"));
        }
        Ok(())
    }
}

/// The answer to `submit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Submitted {
    Running {
        run_id: String,
    },
    /// The session already holds a turn with this `run_id` and prompt: its
    /// result document, no model call made.
    Replayed(Value),
}

impl Runtime {
    pub(super) fn submit_inner(
        &self,
        id: &str,
        mut request: TurnRequest,
        policy_override: Option<crate::tool_policy::ActionPolicy>,
        (selection, delivery): (&Selection, Delivery),
    ) -> RuntimeResult<Submitted> {
        request.validate()?;
        let live_arc = self.live(id)?;
        let mut live = lock(&live_arc);
        let recorded = live.recorder.enabled();
        if live
            .recorder
            .session()
            .is_some_and(|stored| stored.header().lineage.is_some())
            && policy_override.is_none()
        {
            return Err(RuntimeError::new(
                "session",
                "a child session requires admission through its parent",
            ));
        }
        let settings = match live.recorder.session() {
            Some(session) => session.settings(),
            None => {
                let Delivery::Chat(_, Some(_)) = &delivery else {
                    return Err(RuntimeError::new(
                        "session",
                        "missing in-memory chat history",
                    ));
                };
                Settings {
                    gateway: selection.gateway.clone(),
                    model: selection.model.clone(),
                    thinking: request.thinking.clone().unwrap_or_else(|| "default".into()),
                }
            }
        };
        if live.turn.is_open() {
            return Err(RuntimeError::new(
                "conflict",
                "a turn is running on this session",
            ));
        }
        if settings.gateway != selection.gateway || settings.model != selection.model {
            return Err(RuntimeError::new(
                "session",
                format!(
                    "session {id} uses a different model than --model {}/{}",
                    selection.gateway, selection.model
                ),
            ));
        }
        let digest = crate::session::sha256_hex(request.prompt.as_bytes());
        if request
            .prompt_sha256
            .as_deref()
            .is_some_and(|given| !given.eq_ignore_ascii_case(&digest))
        {
            return Err(RuntimeError::new(
                "usage",
                "the prompt does not match prompt_sha256; it may have arrived changed",
            ));
        }
        if let Some(run_id) = request.run_id.as_deref().filter(|_| recorded) {
            if let Some(submission) = live.session().submission(run_id) {
                request.check_retry(submission, &digest, &settings)?;
                return live
                    .result_of(run_id)
                    .map(Submitted::Replayed)
                    .ok_or_else(|| {
                        RuntimeError::new(
                            "session",
                            format!("run {run_id} has no recorded outcome"),
                        )
                    });
            }
            if let Some(found) = live.result_of(run_id) {
                let recorded = found["prompt_sha256"].as_str().unwrap_or_default();
                if recorded != digest {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used for a different prompt"),
                    ));
                }
                let recorded_mode = found
                    .get("execution_mode")
                    .cloned()
                    .unwrap_or(json!("policy"));
                if recorded_mode != json!(request.mode) {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with a different execution mode"),
                    ));
                }
                if !same_reads(&found["requested_reads"], &request.reads) {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with different explicit reads"),
                    ));
                }
                if found["requested_task"] != json!(request.task) {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with a different task label"),
                    ));
                }
                if found["requested_function"] != json!(request.function) {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with a different function"),
                    ));
                }
                if found["requested_profile"] != json!(request.profile) {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with a different profile"),
                    ));
                }
                let recorded_skills = found["requested_skills"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if !recorded_skills
                    .iter()
                    .map(Value::as_str)
                    .eq(request.skills.iter().map(|id| Some(id.as_str())))
                {
                    return Err(RuntimeError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with different skill selections"),
                    ));
                }
                return Ok(Submitted::Replayed(found));
            }
        }
        if recorded {
            live.check_interruption()?;
        }
        if live.recorder.over_budget() {
            return Err(RuntimeError::new(
                "limit",
                format!(
                    "session {id} is {} MiB, its budget; start a new session",
                    live.session().bytes() / (1024 * 1024)
                ),
            ));
        }
        let requested = request
            .workdir
            .clone()
            .or_else(|| {
                live.recorder
                    .session()
                    .map(|s| PathBuf::from(&s.header().cwd))
            })
            .ok_or_else(|| RuntimeError::new("usage", "missing working directory"))?;
        let workdir = requested
            .canonicalize()
            .ok()
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                RuntimeError::new(
                    "usage",
                    format!("workdir {} is not a directory", requested.display()),
                )
            })?;
        if let Some(tools) = &request.tools {
            crate::agent::check_actions_file(tools)
                .map_err(|err| RuntimeError::new("policy", err.to_string()))?;
            if tools
                .canonicalize()
                .is_ok_and(|path| path.starts_with(&workdir))
            {
                return Err(RuntimeError::new(
                    "usage",
                    "the policy file must lie outside the working directory",
                ));
            }
        }
        let thinking = match request.thinking.as_deref() {
            Some(level) => ThinkingLevel::parse(level).ok_or_else(|| {
                RuntimeError::new("usage", format!("unknown thinking level `{level}`"))
            })?,
            None => ThinkingLevel::parse(&settings.thinking).unwrap_or(ThinkingLevel::Default),
        };
        // The connection is resolved again inside the engine; resolving it
        // here first turns a bad model or credential into a refusal instead
        // of a failed turn, so nothing is written for it.
        crate::harness::completion_connection(
            &self.inner.state,
            &settings.gateway,
            &settings.model,
        )
        .and_then(|connection| connection.check_thinking(thinking.as_str()))
        .map_err(|err| {
            RuntimeError::new(
                if err.kind() == ErrorKind::Auth {
                    "auth"
                } else {
                    "config"
                },
                err.to_string(),
            )
        })?;
        let run_id = request
            .run_id
            .clone()
            .unwrap_or_else(crate::session::run_id);
        let policy = match policy_override {
            Some(policy) => policy,
            None => crate::tool_policy::resolve_policy(
                &workdir,
                request.tools.as_deref(),
                &request.mode,
            )
            .map_err(|e| RuntimeError::new("policy", e.to_string()))?,
        };
        let identity = request.submission_settings(&settings, thinking, &workdir);
        let selection = Selection {
            gateway: settings.gateway,
            model: settings.model,
        };
        let delegator = (recorded && request.origin != crate::agent::Origin::Delegate).then(|| {
            Arc::new(ChildLauncher {
                runtime: self.clone(),
                parent_session: id.to_string(),
                parent_run: run_id.clone(),
                parent_mode: request.mode.clone(),
                parent_policy: policy.clone(),
                parent_selection: selection.clone(),
                parent_thinking: thinking.as_str().to_string(),
                workdir: workdir.clone(),
                actions: request.tools.clone(),
            }) as Arc<dyn crate::tools::delegate::LocalDelegator>
        });
        let deadline = request
            .timeout
            .map(|timeout| self.inner.clock.now() + timeout);
        if matches!(delivery, Delivery::Chat(..)) {
            let scope = (policy.clone(), request.mode.clone(), workdir.clone());
            if live.grant_scope.as_ref() != Some(&scope) {
                live.grants = Default::default();
                live.grant_scope = Some(scope);
            }
        }
        // Share the execution outcome with this turn only, even for cloned requests.
        if let Some(direct) = request.resolved.as_mut().and_then(|p| p.direct.as_mut()) {
            direct.interpreted = Default::default();
        }
        let backend = Arc::new(Mutex::new(completion_backend(BackendConfig {
            recorded,
            grants: live.grants.clone(),
            state: self.inner.state.clone(),
            workdir,
            policy,
            scratch: live.scratch.clone(),
            caller: Caller {
                origin: request.origin,
                run_id: Some(run_id.clone()),
            },
            reads: request.reads.clone(),
            task: request.task.clone(),
            profile: request.profile.clone(),
            resolved: request.resolved.clone(),
            actions: request.tools.clone(),
            deadline,
            delegator,
        })));
        if recorded {
            live.recorder
                .begin_turn_as(run_id.clone(), &request.prompt, identity);
            live.recorder
                .confirm()
                .map_err(|message| RuntimeError::new("session", message))?;
        }
        let messages = match delivery {
            Delivery::Exec(sender) => {
                live.progress = Some(sender);
                None
            }
            Delivery::Chat(sender, history) => {
                live.chat = Some(sender);
                history
            }
        };
        live.delegation_revoked = false;
        live.turn.start(OpenTurn {
            run_id: run_id.clone(),
            backend: Arc::clone(&backend),
        });
        let origin = request.origin;
        let turn = Turn {
            messages,
            runtime: self.inner.clone(),
            session: id.to_string(),
            live: Arc::clone(&live_arc),
            run_id: run_id.clone(),
            request,
            selection,
            thinking,
            backend,
            deadline,
            digest,
        };
        drop(live);
        self.inner.emit_trace(
            self.inner
                .trace_event("turn.submitted")
                .with_session(id)
                .with_run(run_id.clone())
                .with_detail(json!({"origin": origin.as_str()})),
        );
        if let Err(err) = std::thread::Builder::new()
            .name(format!("turn-{run_id}"))
            .spawn(move || turn.run())
        {
            let message = format!("cannot start the turn: {err}");
            close_failed(&live_arc, id, &run_id, &message);
            if !recorded {
                return Err(RuntimeError::new("session", message));
            }
            return lock(&live_arc)
                .result_of(&run_id)
                .map(Submitted::Replayed)
                .ok_or_else(|| RuntimeError::new("session", message));
        }
        Ok(Submitted::Running { run_id })
    }
}
