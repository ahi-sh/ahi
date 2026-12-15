use super::*;

/// Maximum concurrent non-terminal local child workers per parent session.
const MAX_CONCURRENT_CHILDREN: usize = 4;

impl Runtime {
    fn create_child_session(
        &self,
        cwd: &Path,
        selection: &Selection,
        thinking: &str,
        lineage: crate::session::ChildLineage,
    ) -> RuntimeResult<Header> {
        let header = crate::session::new_child_header(
            &cwd.display().to_string(),
            &selection.gateway,
            &selection.model,
            thinking,
            lineage,
        );
        let session = self.inner.store.create(header.clone())?;
        lock(&self.inner.lives).insert(
            header.id.clone(),
            Arc::new(Mutex::new(Live::new(Recorder::resumed(
                session,
                crate::agent::Origin::Serve,
            )))),
        );
        Ok(header)
    }

    /// Folded child-task records for `id` in first-seen order.
    pub(crate) fn session_tasks(&self, id: &str) -> RuntimeResult<Vec<Value>> {
        if let Some(live) = self.existing_live(id) {
            let live = lock(&live);
            return Ok(live
                .session()
                .child_tasks()
                .into_iter()
                .map(child_task_json)
                .collect());
        }
        let session = self.inner.store.open(id)?;
        Ok(session
            .child_tasks()
            .into_iter()
            .map(child_task_json)
            .collect())
    }

    /// Explicitly cancel a delegated child task on `parent_id`, matching by
    /// `task_id`, `child_session`, or newest active `label`. Records
    /// `cancel_requested` durably before requesting child turn cancellation.
    pub(crate) fn cancel_task(&self, parent_id: &str, selector: &str) -> RuntimeResult<Value> {
        let live_arc = self.live(parent_id)?;
        let target = {
            let live = lock(&live_arc);
            let tasks = live.session().child_tasks();
            tasks
                .iter()
                .copied()
                .find(|t| t.task_id == selector || t.child_session == selector)
                .or_else(|| {
                    tasks
                        .iter()
                        .rev()
                        .copied()
                        .find(|t| !t.status.is_terminal() && t.label == selector)
                })
                .or_else(|| tasks.iter().rev().copied().find(|t| t.label == selector))
                .cloned()
        }
        .ok_or_else(|| {
            RuntimeError::new(
                "not_found",
                format!("no worker task `{selector}` on session {parent_id}"),
            )
        })?;
        if target.status.is_terminal() {
            return Ok(json!({
                "task_id": target.task_id,
                "child_session": target.child_session,
                "status": target.status.as_str(),
                "already_terminal": true,
            }));
        }
        let Some(child_run) = target.child_run.clone() else {
            return Err(RuntimeError::new(
                "conflict",
                format!(
                    "worker task `{}` has no acknowledged run id to cancel",
                    target.task_id
                ),
            ));
        };
        let mut cancel_req = target.clone();
        cancel_req.status = crate::session::ChildTaskStatus::CancelRequested;
        {
            let mut live = lock(&live_arc);
            live.recorder.child_task(cancel_req);
            live.fan_out_fresh(parent_id);
        }
        match self.cancel(&target.child_session, &child_run) {
            Ok(()) => {}
            Err(err) if err.kind == "not_found" => {
                // Child completion raced with cancel; watcher settles terminal status.
            }
            Err(err) => return Err(err),
        }
        Ok(json!({
            "task_id": target.task_id,
            "child_session": target.child_session,
            "child_run": child_run,
            "status": "cancel_requested",
        }))
    }
}
pub(super) struct ChildLauncher {
    pub(super) runtime: Runtime,
    pub(super) parent_session: String,
    pub(super) parent_run: String,
    pub(super) parent_mode: crate::tool_policy::ExecutionMode,
    pub(super) parent_policy: crate::tool_policy::ActionPolicy,
    pub(super) parent_selection: Selection,
    pub(super) parent_thinking: String,
    pub(super) workdir: PathBuf,
    pub(super) actions: Option<PathBuf>,
}

impl crate::tools::delegate::LocalDelegator for ChildLauncher {
    fn spawn(
        &self,
        worker: &str,
        prompt: &str,
        task: Option<&str>,
        timeout_secs: u64,
    ) -> Result<crate::tools::delegate::Outcome, &'static str> {
        let started = Instant::now();
        let parent_live = self
            .runtime
            .live(&self.parent_session)
            .map_err(|_| "cannot open parent session for worker delegation")?;
        {
            let parent = lock(&parent_live);
            let active_children = parent
                .session()
                .child_tasks()
                .into_iter()
                .filter(|t| !t.status.is_terminal())
                .count();
            if active_children >= MAX_CONCURRENT_CHILDREN {
                return Err("maximum concurrent worker tasks reached for this session; wait for one to finish or cancel it");
            }
        }
        let child_session = match task {
            Some(existing) => {
                if !crate::session::valid_id(existing) {
                    return Err("task is a session id from an earlier delegate result");
                }
                let child_header = self
                    .runtime
                    .inner
                    .store
                    .open(existing)
                    .map_err(|_| "unknown worker task session id")?
                    .header()
                    .clone();
                let owned = child_header
                    .lineage
                    .as_ref()
                    .is_some_and(|l| l.parent_session == self.parent_session);
                if !owned {
                    return Err("worker task does not belong to this parent session");
                }
                existing.to_string()
            }
            None => {
                self.runtime
                    .create_child_session(
                        &self.workdir,
                        &self.parent_selection,
                        &self.parent_thinking,
                        crate::session::ChildLineage {
                            parent_session: self.parent_session.clone(),
                            parent_run: Some(self.parent_run.clone()),
                            label: Some(worker.to_string()),
                        },
                    )
                    .map_err(|_| "cannot create durable worker session")?
                    .id
            }
        };

        let task_id = crate::session::run_id();
        let child_run = crate::session::run_id();
        let summary = truncate_summary(prompt);
        let child_events = self
            .runtime
            .subscribe(&child_session, 0)
            .map_err(|_| "cannot subscribe to worker session")?;

        let mut record = crate::session::ChildTask {
            task_id: task_id.clone(),
            label: worker.to_string(),
            summary,
            child_session: child_session.clone(),
            child_run: None,
            connector: None,
            status: crate::session::ChildTaskStatus::Submitted,
            effects: None,
            detail: None,
        };
        {
            let mut parent = lock(&parent_live);
            parent.recorder.child_task(record.clone());
            if parent.recorder.failure().is_some() {
                return Err("cannot record worker submission");
            }
            parent.fan_out_fresh(&self.parent_session);
        }

        // Narrow policy strictly: never inherit Full Access, never allow recursive delegation.
        let child_mode = match &self.parent_mode {
            crate::tool_policy::ExecutionMode::FullAccess => {
                crate::tool_policy::ExecutionMode::ReadWrite
            }
            other => other.clone(),
        };
        let mut child_policy = self.parent_policy.clone();
        child_policy
            .rules
            .retain(|rule| rule.action != crate::tool_policy::ActionKind::Delegate);
        child_policy.named.clear();

        let child_request = TurnRequest {
            mode: child_mode,
            prompt: prompt.to_string(),
            skills: Vec::new(),
            run_id: Some(child_run.clone()),
            prompt_sha256: None,
            workdir: Some(self.workdir.clone()),
            tools: self.actions.clone(),
            timeout: Some(Duration::from_secs(timeout_secs)),
            thinking: Some(self.parent_thinking.clone()),
            unattended: true,
            origin: crate::agent::Origin::Delegate,
            client: format!("ahi subagent ({})", self.parent_session),
        };
        match self
            .runtime
            .submit_inner(&child_session, child_request, Some(child_policy), None)
        {
            Ok(Submitted::Running { run_id }) => {
                record.child_run = Some(run_id.clone());
                record.status = crate::session::ChildTaskStatus::Running;
                {
                    let mut parent = lock(&parent_live);
                    parent.recorder.child_task(record.clone());
                    parent.fan_out_fresh(&self.parent_session);
                }
                let runtime = self.runtime.clone();
                let parent_session = self.parent_session.clone();
                let watch_run = run_id.clone();
                std::thread::spawn(move || {
                    watch_child_turn(runtime, parent_session, watch_run, record, child_events);
                });
                let content = crate::tools::delegate::format_local_started(
                    &task_id,
                    worker,
                    &child_session,
                    &run_id,
                );
                Ok(crate::tools::delegate::Outcome {
                    content,
                    report: crate::tools::delegate::DelegationReport {
                        via: vec!["local".into()],
                        worker: worker.to_string(),
                        session: child_session,
                        run_id,
                        status: "running".into(),
                        effects: "unknown".into(),
                        duration_ms: started.elapsed().as_millis(),
                    },
                })
            }
            Ok(Submitted::Replayed(_)) => Err("unexpected replayed run id for worker task"),
            Err(err) => {
                record.status = crate::session::ChildTaskStatus::Failed;
                record.detail = Some(err.message);
                {
                    let mut parent = lock(&parent_live);
                    parent.recorder.child_task(record);
                    parent.fan_out_fresh(&self.parent_session);
                }
                Err("cannot start local worker turn; check session logs or wait for an active run to finish")
            }
        }
    }
}

/// Event-driven watcher thread for one in-process detached child turn.
/// Blocks on `child_events.recv()` (zero polling) and writes the terminal
/// `Kind::ChildTask` record back to the parent session.
fn watch_child_turn(
    runtime: Runtime,
    parent_session: String,
    child_run: String,
    mut record: crate::session::ChildTask,
    child_events: Receiver<Event>,
) {
    loop {
        match child_events.recv() {
            Ok(Event::Turn {
                run_id,
                status,
                result,
                ..
            }) if run_id == child_run => {
                record.status = match status {
                    Status::Ok => crate::session::ChildTaskStatus::Ok,
                    Status::Failed => crate::session::ChildTaskStatus::Failed,
                    Status::Cancelled => crate::session::ChildTaskStatus::Cancelled,
                    Status::Timeout => crate::session::ChildTaskStatus::Timeout,
                };
                record.effects = result["effects"].as_str().map(str::to_string);
                record.detail = match status {
                    Status::Ok => result["text"]
                        .as_str()
                        .map(truncate_summary)
                        .filter(|s| !s.is_empty()),
                    Status::Failed => result["error"]["message"].as_str().map(truncate_summary),
                    Status::Cancelled | Status::Timeout => None,
                };
                break;
            }
            Ok(_) => {}
            Err(_) => {
                record.status = crate::session::ChildTaskStatus::Disconnected;
                break;
            }
        }
    }
    if let Ok(parent_live) = runtime.live(&parent_session) {
        let mut parent = lock(&parent_live);
        parent.recorder.child_task(record);
        parent.fan_out_fresh(&parent_session);
    }
}

fn truncate_summary(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut out = String::new();
    for ch in line.chars().take(120) {
        out.push(ch);
    }
    if line.chars().count() > 120 {
        out.push('…');
    }
    out
}

fn child_task_json(task: &crate::session::ChildTask) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("task_id".into(), json!(task.task_id));
    object.insert("label".into(), json!(task.label));
    object.insert("summary".into(), json!(task.summary));
    object.insert("child_session".into(), json!(task.child_session));
    if let Some(child_run) = &task.child_run {
        object.insert("child_run".into(), json!(child_run));
    }
    if let Some(connector) = &task.connector {
        object.insert("connector".into(), json!(connector));
    }
    object.insert("status".into(), json!(task.status.as_str()));
    if let Some(effects) = &task.effects {
        object.insert("effects".into(), json!(effects));
    }
    if let Some(detail) = &task.detail {
        object.insert("detail".into(), json!(detail));
    }
    Value::Object(object)
}
