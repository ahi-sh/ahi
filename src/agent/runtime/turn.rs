use super::*;

#[derive(Default)]
struct TurnUsage {
    last: Option<Value>,
    attempts: u64,
    current: Option<(u64, u64)>,
    measured: u64,
    input: u64,
    cached: u64,
}

impl TurnUsage {
    fn begin_attempt(&mut self) {
        self.settle();
        self.attempts += 1;
    }

    // Streams may revise their usage. Count only the final report per attempt.
    fn settle(&mut self) {
        if let Some((input, cached)) = self.current.take() {
            if let Some(total) = self.input.checked_add(input) {
                self.input = total;
                self.cached += cached;
                self.measured += 1;
            }
        }
    }

    fn record(&mut self, input: u64, output: u64, cached: Option<u64>, cost: Option<f64>) {
        self.current = cached.filter(|n| *n <= input).map(|n| (input, n));
        self.last = Some(json!({
            "input_tokens": input,
            "output_tokens": output,
            "cached_input_tokens": cached,
            "cost_usd": cost,
        }));
    }

    fn write(mut self, doc: &mut Value) {
        self.settle();
        if let Some(last) = self.last {
            doc["usage"] = last;
        }
        if self.attempts > 0 {
            doc["input_cache"] = json!({
                "attempts": self.attempts,
                "measured_attempts": self.measured,
                "input_tokens": (self.measured > 0).then_some(self.input),
                "cached_input_tokens": (self.measured > 0).then_some(self.cached),
                "fraction": (self.input > 0).then(|| self.cached as f64 / self.input as f64),
            });
        }
    }
}

/// One turn, on its own thread.
pub(super) struct Turn {
    pub(super) messages: Option<Vec<ChatMessage>>,
    pub(super) runtime: Arc<Inner>,
    pub(super) session: String,
    pub(super) live: Arc<Mutex<Live>>,
    pub(super) run_id: String,
    pub(super) request: TurnRequest,
    pub(super) selection: Selection,
    pub(super) thinking: ThinkingLevel,
    pub(super) backend: BackendHandle,
    pub(super) deadline: Option<Instant>,
    pub(super) digest: String,
}

impl Turn {
    pub(super) fn run(self) {
        let live = Arc::clone(&self.live);
        let session = self.session.clone();
        let run_id = self.run_id.clone();
        let drove = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.drive()));
        if drove.is_err() {
            close_failed(&live, &session, &run_id, "the turn thread panicked");
        }
    }

    fn drive(mut self) {
        let receiver = {
            let live = lock(&self.live);
            let messages = self.messages.take().unwrap_or_else(|| {
                let mut messages = crate::session::active_messages(live.session(), None);
                messages.push(ChatMessage::new(
                    TranscriptRole::Operator,
                    self.request.prompt.clone(),
                ));
                messages
            });
            let mut backend = lock(&self.backend);
            let events = backend.submit(ChatRequest {
                mode: self.request.mode.clone(),
                skills: self.request.skills.clone(),
                selection: self.selection.clone(),
                thinking: self.thinking,
                messages,
            });
            if live.turn.is_cancelled() {
                backend.cancel();
            }
            events
        };
        let mut ledger = Ledger::default();
        let mut text = String::new();
        let mut usage = TurnUsage::default();
        let mut context_window = None;
        let mut timed_out = false;
        // Set when the turn was cancelled or timed out: the engine gets
        // `CANCEL_GRACE` to report, then the turn closes without it, since a
        // request blocked on a silent server ends only at its own timeout.
        let mut closing_at: Option<Instant> = None;
        let mut outcome: Option<Result<(), (ErrorKind, String)>> = None;
        while outcome.is_none() {
            let now = self.runtime.clock.now();
            if closing_at.is_some_and(|at| now >= at) {
                outcome = Some(Err((ErrorKind::Other, "cancelled".into())));
                break;
            }
            let wait = closing_at
                .or(self.deadline)
                .map(|deadline| deadline.saturating_duration_since(now))
                .unwrap_or(Duration::from_secs(1))
                .min(Duration::from_millis(250));
            match receiver.recv_timeout(wait) {
                Ok(event) => self.handle(
                    event,
                    &mut ledger,
                    &mut text,
                    &mut usage,
                    &mut context_window,
                    &mut outcome,
                ),
                Err(RecvTimeoutError::Timeout) => {
                    lock(&self.live).recorder.checkpoint();
                }
                Err(RecvTimeoutError::Disconnected) => {
                    outcome = Some(Err((
                        ErrorKind::Other,
                        "the turn ended without a result".into(),
                    )))
                }
            }
            self.settle_asks(&mut ledger);
            if closing_at.is_none() {
                let mut live = lock(&self.live);
                let cancelled = live.turn.is_cancelled();
                let past_deadline = self
                    .deadline
                    .is_some_and(|deadline| self.runtime.clock.now() >= deadline);
                if cancelled || past_deadline {
                    timed_out = past_deadline && !cancelled;
                    if timed_out {
                        live.turn.cancel();
                    }
                    lock(&self.backend).cancel();
                    closing_at = Some(self.runtime.clock.now() + CANCEL_GRACE);
                }
            }
        }
        // Nothing the engine says after this point is recorded.
        drop(receiver);
        ledger.close();
        let mut live = lock(&self.live);
        let cancelled = live.turn.is_cancelled();
        let (status, error) = match outcome.expect("the loop ends with an outcome") {
            Ok(()) => (Status::Ok, None),
            Err(_) if timed_out => (Status::Timeout, None),
            Err(_) if cancelled => (Status::Cancelled, None),
            Err((kind, message)) => (Status::Failed, Some((kind, message))),
        };
        let mut doc = json!({
            "schema": 1,
            "ahi_version": crate::VERSION,
            "run_id": self.run_id,
            "session": self.session,
            "status": status.as_str(),
            "origin": self.request.origin,
            "client": self.request.client,
            "gateway": self.selection.gateway,
            "model": self.selection.model,
            "execution_mode": self.request.mode,
        });
        if let Some((kind, message)) = &error {
            doc["error"] = json!({
                "kind": error_kind_name(*kind),
                "message": message,
            });
        }
        if let Some(direct) = self
            .request
            .resolved
            .as_ref()
            .and_then(|p| p.direct.as_ref())
            .filter(|_| status == Status::Ok)
        {
            doc["function_execution"] = json!(if usage.attempts == 0 {
                "direct"
            } else if direct
                .interpreted
                .load(std::sync::atomic::Ordering::Acquire)
            {
                "hybrid"
            } else {
                "model_fallback"
            });
        }
        usage.write(&mut doc);
        if let Some(window) = context_window {
            doc["context_window"] = json!(window);
        }
        for (key, value) in ledger.to_json().as_object().into_iter().flatten() {
            doc[key] = value.clone();
        }
        if !self.request.reads.is_empty() {
            doc["requested_reads"] = json!(self.request.reads);
        }
        if let Some(f) = &self.request.function {
            doc["requested_function"] = json!(f);
        }
        if let Some(profile) = &self.request.profile {
            doc["requested_profile"] = json!(profile);
        }
        if let Some(task) = &self.request.task {
            doc["requested_task"] = json!(task);
        }
        if !self.request.skills.is_empty() {
            doc["requested_skills"] = json!(self.request.skills);
        }
        if status == Status::Ok {
            let truncated = cap(&mut text);
            doc["text"] = json!(text);
            doc["text_truncated"] = json!(truncated);
        }
        doc["prompt_sha256"] = json!(self.digest);
        live.recorder.finish_turn(status, doc.clone());
        let status = if let Some(error) = live.recorder.failure() {
            if let Some(result) = doc.as_object_mut() {
                result.remove("text");
                result.remove("text_truncated");
            }
            doc["recording_error"] = json!(error);
            doc["status"] = json!(Status::Failed.as_str());
            doc["error"] =
                json!({"kind": "session", "message": format!("session recording failed: {error}")});
            if ledger.effects() != "none" {
                doc["effects"] = json!("unknown");
            }
            live.recording_failure = Some(doc.clone());
            Status::Failed
        } else {
            status
        };
        let _ = live.turn.close();
        live.finish(doc);
        self.runtime.emit_trace(
            self.runtime
                .trace_event("turn.completed")
                .with_session(self.session.clone())
                .with_run(self.run_id.clone())
                .with_detail(json!({"status": status.as_str()})),
        );
    }

    fn handle(
        &self,
        event: ResponseEvent,
        ledger: &mut Ledger,
        text: &mut String,
        usage: &mut TurnUsage,
        context_window: &mut Option<u64>,
        outcome: &mut Option<Result<(), (ErrorKind, String)>>,
    ) {
        let mut live = lock(&self.live);
        match event {
            ResponseEvent::TextDelta(delta) => {
                live.recorder.text(&delta);
                if text.len() <= TEXT_CAP {
                    text.push_str(&delta);
                }
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::TextDelta(delta));
                }
            }
            ResponseEvent::CommandStdout { call_id, bytes } => {
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::CommandStdout { call_id, bytes });
                }
            }
            ResponseEvent::CommandStarted { call_id } => {
                live.recorder.command_started(call_id.clone());
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::CommandStarted { call_id });
                }
            }
            ResponseEvent::ToolCallsRequested { calls, native } => {
                ledger.requested(calls.len());
                live.recorder.calls(&calls, native.as_ref());
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::ToolCallsRequested { calls, native });
                }
            }
            ResponseEvent::ProviderAttempt(reply) => {
                let result = live.recorder.provider_attempt();
                if result.is_ok() {
                    usage.begin_attempt();
                }
                reply.send(result);
            }
            ResponseEvent::ConfirmRecording(reply) => {
                let result = live.recorder.confirm();
                if result.is_err() {
                    ledger.abandon_unstarted();
                }
                reply.send(result);
            }
            ResponseEvent::ToolApprovalRequested(request) => {
                if self.request.unattended || live.turn.is_cancelled() {
                    ledger.unattended(request.calls.len());
                    request
                        .reply
                        .send(vec![ToolDecision::Unattended; request.calls.len()]);
                } else if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::ToolApprovalRequested(request));
                } else {
                    let ask_id = format!("{}-{}", self.run_id, request.batch);
                    let count = request.calls.len();
                    if !live.turn.insert_ask(
                        ask_id.clone(),
                        PendingAsk {
                            reply: request.reply,
                            calls: count,
                            since: self.runtime.clock.now(),
                        },
                    ) {
                        ledger.unattended(count);
                        return;
                    }
                    self.runtime.emit_trace(
                        self.runtime
                            .trace_event("turn.ask_opened")
                            .with_session(self.session.clone())
                            .with_run(self.run_id.clone())
                            .with_detail(json!({"ask_id": ask_id, "calls": count})),
                    );
                    let delivered = live.progress.as_ref().is_some_and(|progress| {
                        progress
                            .send(Progress::Approval {
                                ask_id: ask_id.clone(),
                                calls: request.calls,
                            })
                            .is_ok()
                    });
                    if !delivered {
                        live.settle_ask(&ask_id, ledger);
                    }
                }
            }
            ResponseEvent::ToolResult {
                call_id,
                tool,
                output,
                content,
                exit_code,
                record,
                mut detail,
                elapsed,
            } => {
                ledger.returned(exit_code, record.as_deref());
                self.runtime.emit_trace(
                    self.runtime
                        .trace_event("turn.tool_result")
                        .with_session(self.session.clone())
                        .with_run(self.run_id.clone())
                        .with_call(call_id.clone())
                        .with_detail(json!({
                            "tool": tool,
                            "exit_code": exit_code,
                            "elapsed_ms": elapsed.as_millis() as u64,
                        })),
                );
                let presentation = if live.chat.is_some() {
                    detail.clone()
                } else {
                    detail.take()
                };
                live.recorder.tool_result(
                    &call_id,
                    &tool,
                    &output,
                    &content,
                    exit_code,
                    ahi_durable::ToolPresentation::new(presentation, elapsed),
                );
                if let Some(record) = record.as_deref() {
                    live.recorder.skill_load(record);
                }
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::ToolResult {
                        call_id,
                        tool,
                        output,
                        content,
                        exit_code,
                        detail,
                        elapsed,
                        record,
                    });
                } else if let Some(progress) = live
                    .progress
                    .as_ref()
                    .filter(|_| live.recorder.failure().is_none())
                {
                    let preview = output
                        .strip_prefix(crate::agent::MODEL_CUT_PREFIX)
                        .unwrap_or(&output)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    let _ = progress.send(Progress::Tool {
                        name: tool,
                        preview,
                        exit_code,
                    });
                }
            }
            ResponseEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cost_usd,
            } => {
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cached_input_tokens,
                        cost_usd,
                    });
                }
                usage.record(input_tokens, output_tokens, cached_input_tokens, cost_usd);
            }
            ResponseEvent::ContextWindow(window) => {
                *context_window = Some(window);
                if let Some(chat) = &live.chat {
                    let _ = chat.send(ResponseEvent::ContextWindow(window));
                }
            }
            ResponseEvent::ToolCallReturned | ResponseEvent::Reconnecting { .. } => {
                if let Some(chat) = &live.chat {
                    let _ = chat.send(event);
                }
            }
            ResponseEvent::Completed => *outcome = Some(Ok(())),
            ResponseEvent::Failed { message, kind } => *outcome = Some(Err((kind, message))),
        }
    }
}

impl Turn {
    fn settle_asks(&self, ledger: &mut Ledger) {
        let mut live = lock(&self.live);
        if live.turn.asks().is_none() {
            return;
        }
        let now = self.runtime.clock.now();
        let settled: Vec<String> = live
            .turn
            .asks()
            .into_iter()
            .flatten()
            .filter(|(_, ask)| now.duration_since(ask.since) >= ASK_CEILING)
            .map(|(id, _)| id.clone())
            .collect();
        for ask_id in settled {
            live.settle_ask(&ask_id, ledger);
        }
    }
}

impl Live {
    /// Answer one waiting ask `Unattended`, counting it in the ledger.
    fn settle_ask(&mut self, ask_id: &str, ledger: &mut Ledger) {
        if let Some(ask) = self.turn.take_ask(ask_id) {
            ledger.unattended(ask.calls);
            ask.reply.send(vec![ToolDecision::Unattended; ask.calls]);
        }
    }
}

pub(super) fn close_failed(live: &Arc<Mutex<Live>>, session: &str, run_id: &str, message: &str) {
    let mut live = lock(live);
    if !live.turn.is_run_open(run_id) {
        return;
    }
    for ask in live.turn.close() {
        ask.reply.send(vec![ToolDecision::Unattended; ask.calls]);
    }
    let mut doc = json!({
        "schema": 1,
        "ahi_version": crate::VERSION,
        "run_id": run_id,
        "session": session,
        "status": Status::Failed.as_str(),
        "effects": "unknown",
        "error": {
            "kind": "turn",
            "message": message,
        },
    });
    if let Some(submission) = live.recorder.session().and_then(|s| s.submission(run_id)) {
        doc["prompt_sha256"] = json!(submission.prompt_sha256);
        if let Some(reads) = submission.settings["reads"]
            .as_array()
            .filter(|r| !r.is_empty())
        {
            doc["requested_reads"] = json!(reads);
        }
        if let Some(f) = submission.settings["function"].as_str() {
            doc["requested_function"] = json!(f);
        }
        if let Some(profile) = submission.settings["profile"].as_str() {
            doc["requested_profile"] = json!(profile);
        }
        if let Some(task) = submission.settings["task"].as_str() {
            doc["requested_task"] = json!(task);
        }
        if let Some(skills) = submission.settings["skills"]
            .as_array()
            .filter(|skills| !skills.is_empty())
        {
            doc["requested_skills"] = json!(skills);
        }
    }
    live.recorder.finish_turn(Status::Failed, doc.clone());
    if let Some(error) = live.recorder.failure() {
        doc["recording_error"] = json!(error);
        doc["error"] = json!({"kind": "session", "message": error});
        live.recording_failure = Some(doc.clone());
    }
    live.finish(doc);
}

/// The result document's name for an engine failure.
fn error_kind_name(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Auth => "auth",
        ErrorKind::Policy => "policy",
        ErrorKind::Transport => "transport",
        ErrorKind::Protocol => "protocol",
        ErrorKind::Limit => "limit",
        ErrorKind::Other => "turn",
    }
}

/// Cut `text` at `TEXT_CAP` on a character boundary. Returns whether it was cut.
fn cap(text: &mut String) -> bool {
    if text.len() <= TEXT_CAP {
        return false;
    }
    let mut cut = TEXT_CAP;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    true
}
