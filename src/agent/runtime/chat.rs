use super::*;

pub(crate) struct ChatSession {
    runtime: Runtime,
    workdir: PathBuf,
    tools: Option<PathBuf>,
    recorded: bool,
    session: Option<String>,
    updates: mpsc::Sender<crate::session::ChildTask>,
}

impl Runtime {
    pub(crate) fn revoke_trust(&self) {
        let sessions: Vec<_> = lock(&self.inner.lives).values().cloned().collect();
        for live in sessions {
            let mut live = lock(&live);
            live.delegation_revoked = true;
            live.grants = Default::default();
        }
    }

    pub(crate) fn resume_chat<T>(
        &self,
        id: &str,
        read: impl FnOnce(&crate::session::ReadSession) -> T,
    ) -> RuntimeResult<T> {
        let live = self.live(id)?;
        let live = lock(&live);
        if live.session().header().lineage.is_some() {
            return Err(RuntimeError::new(
                "session",
                "inspect this child with ahi session show or continue it through its parent",
            ));
        }
        Ok(read(live.session()))
    }

    pub(crate) fn check_chat(&self, id: &str) -> RuntimeResult<()> {
        let live = self.live(id)?;
        let live = lock(&live);
        if live.turn.is_cancelled() {
            return Err(RuntimeError::new(
                "conflict",
                "Waiting for cancellation to settle. Draft kept.",
            ));
        }
        if let Some(error) = live.recorder.failure() {
            return Err(RuntimeError::new(
                "session",
                format!("Session recording stopped: {error}. Use /clear to start a new session."),
            ));
        }
        if live.session().pending_submission().is_some() && !live.turn.is_open() {
            return Err(RuntimeError::new("session","The previous run is unresolved. Inspect its effects before using /clear. Draft kept."));
        }
        if live.recorder.over_budget() {
            return Err(RuntimeError::new(
                "limit",
                "Session budget reached; queue paused. /clear starts a new session.",
            ));
        }
        Ok(())
    }
}

impl ChatSession {
    pub(crate) fn new(
        runtime: Runtime,
        workdir: PathBuf,
        tools: Option<PathBuf>,
        recorded: bool,
        session: Option<String>,
        updates: mpsc::Sender<crate::session::ChildTask>,
    ) -> Self {
        Self {
            runtime,
            workdir,
            tools,
            recorded,
            session,
            updates,
        }
    }

    fn ensure_session(&mut self, selection: &Selection, thinking: &str) -> RuntimeResult<String> {
        if let Some(id) = &self.session {
            return Ok(id.clone());
        }
        let id = if self.recorded {
            self.runtime
                .create_session(
                    Some(&self.workdir),
                    &selection.gateway,
                    &selection.model,
                    thinking,
                )?
                .id
        } else {
            let id = crate::session::run_id();
            let live = Live::new(Recorder::new(false, crate::agent::Origin::Tui));
            lock(&self.runtime.inner.lives).insert(id.clone(), Arc::new(Mutex::new(live)));
            id
        };
        self.session = Some(id.clone());
        Ok(id)
    }

    pub(crate) fn submit_selected(
        &mut self,
        request: ChatRequest,
        task: Option<String>,
        profile: Option<String>,
        function: Option<String>,
    ) -> Receiver<ResponseEvent> {
        let (sender, receiver) = mpsc::channel();
        if let Err(error) = self.start(request, sender.clone(), task, profile, function) {
            let _ = sender.send(ResponseEvent::Failed {
                kind: error_kind(error.kind),
                message: error.message,
            });
        }
        receiver
    }

    fn start(
        &mut self,
        request: ChatRequest,
        sender: mpsc::Sender<ResponseEvent>,
        task: Option<String>,
        profile: Option<String>,
        function: Option<String>,
    ) -> RuntimeResult<()> {
        let prompt = request
            .messages
            .last()
            .filter(|m| m.role == TranscriptRole::Operator)
            .ok_or_else(|| RuntimeError::new("usage", "a new turn requires an operator prompt"))?
            .text
            .clone();
        let resolved = crate::agent::backend::selected_profile(
            &self.runtime.inner.state.config,
            &request.selection,
            (crate::agent::Origin::Tui, request.mode.label()),
            task.as_deref(),
            function.as_deref(),
            profile.as_deref(),
        )
        .map_err(|e| RuntimeError::new("config", e.to_string()))?;
        let mut skills = request.skills;
        for skill in &resolved.skills {
            if !skills.contains(skill) {
                skills.push(skill.clone());
            }
        }
        let thinking = request.thinking.as_str();
        let turn_level = if thinking == "default" {
            resolved.thinking.as_deref().unwrap_or(thinking)
        } else {
            thinking
        }
        .to_owned();
        let id = self.ensure_session(&request.selection, thinking)?;
        let live = self.runtime.live(&id)?;
        {
            let mut live = lock(&live);
            live.task_updates = Some(self.updates.clone());
            if self.recorded && live.session().settings().thinking != thinking {
                drop(live);
                self.runtime.settings(&id, None, Some(thinking))?;
            }
        }
        let turn = TurnRequest {
            mode: request.mode,
            reads: resolved.reads.clone(),
            task,
            profile,
            function,
            resolved: Some(resolved),
            skills,
            prompt,
            run_id: None,
            prompt_sha256: None,
            workdir: Some(self.workdir.clone()),
            tools: self.tools.clone(),
            timeout: None,
            thinking: Some(turn_level),
            unattended: false,
            origin: crate::agent::Origin::Tui,
            client: "ahi tui".into(),
        };
        let delivery = Delivery::Chat(sender, (!self.recorded).then_some(request.messages));
        self.runtime
            .submit_inner(&id, turn, None, (&request.selection, delivery))?;
        Ok(())
    }
}

impl CompletionBackend for ChatSession {
    fn session_id(&self) -> Option<&str> {
        self.session.as_deref().filter(|_| self.recorded)
    }
    fn submit(&mut self, request: ChatRequest) -> Receiver<ResponseEvent> {
        self.submit_selected(request, None, None, None)
    }
    fn switch_model(
        &mut self,
        previous: &Selection,
        next: &Selection,
        thinking: &str,
    ) -> Result<(), String> {
        if self.recorded {
            let id = self
                .ensure_session(previous, thinking)
                .map_err(|error| error.message)?;
            self.runtime
                .settings(&id, Some((&next.gateway, &next.model)), None)
                .map_err(|error| error.message)?;
        }
        Ok(())
    }
    fn cancel(&mut self) {
        if let Some(live) = self
            .session
            .as_deref()
            .and_then(|id| self.runtime.existing_live(id))
        {
            let mut live = lock(&live);
            if let Some(backend) = live.turn.cancel() {
                lock(&backend).cancel();
            }
        }
    }
    fn reset(&mut self) {
        self.runtime.shutdown(GRACE);
        lock(&self.runtime.inner.lives).clear();
        self.session = None;
    }
}

impl Drop for ChatSession {
    fn drop(&mut self) {
        self.runtime.shutdown(GRACE);
    }
}

fn error_kind(kind: &str) -> ErrorKind {
    match kind {
        "auth" => ErrorKind::Auth,
        "transport" => ErrorKind::Transport,
        "policy" => ErrorKind::Policy,
        "protocol" => ErrorKind::Protocol,
        "limit" => ErrorKind::Limit,
        _ => ErrorKind::Other,
    }
}

pub(super) fn completion(result: &Value) -> ResponseEvent {
    if result["status"] == "ok" {
        return ResponseEvent::Completed;
    }
    let error = &result["error"];
    let message = if let Some(reason) = result["recording_error"].as_str() {
        format!("Session recording failed: {reason}. Check any tool effects before starting a new session with /clear.")
    } else {
        error["message"]
            .as_str()
            .or_else(|| result["status"].as_str())
            .unwrap_or("turn failed")
            .to_owned()
    };
    ResponseEvent::Failed {
        kind: error_kind(error["kind"].as_str().unwrap_or_default()),
        message,
    }
}
