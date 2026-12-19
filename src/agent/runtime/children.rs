use super::*;

use crate::session::{ChildTask, ChildTaskStatus};
use crate::tool_policy::{ActionKind, ActionPolicy, ExecutionMode, WORKSPACE_DELEGATION_SELECTOR};
use crate::tools::delegate;
use std::sync::atomic::{AtomicBool, Ordering};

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
            Arc::new(Mutex::new(Live::new(Recorder::resumed(session)))),
        );
        Ok(header)
    }

    pub(crate) fn tasks(&self, id: &str) -> RuntimeResult<Vec<ChildTask>> {
        let mut tasks = self.inspect(id, |session, _| {
            session
                .child_tasks()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })?;
        for task in tasks.iter_mut().filter(|task| {
            task.label == WORKSPACE_DELEGATION_SELECTOR
                && task.connector.is_none()
                && !task.status.is_terminal()
        }) {
            let Some(run_id) = &task.child_run else {
                continue;
            };
            let state = self.inspect(&task.child_session, |child, open| {
                if !child.header().lineage.as_ref().is_some_and(|lineage| {
                    lineage.parent_session == id && lineage.label.as_deref() == Some(&task.label)
                }) {
                    return None;
                }
                if open == Some(run_id) {
                    return Some(task.clone());
                }
                let crate::session::Kind::Turn(turn) = &child.find_turn(run_id)?.kind else {
                    return None;
                };
                let mut completed = task.clone();
                settle(&mut completed, &turn.result);
                Some(completed)
            });
            if let Ok(Some(recovered)) = state {
                *task = recovered;
            } else {
                task.status = ChildTaskStatus::Unknown;
                task.effects = Some("unknown".into());
            }
        }
        Ok(tasks)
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
                .rev()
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
        let active = target.label == WORKSPACE_DELEGATION_SELECTOR
            && target.connector.is_none()
            && self
                .existing_live(&target.child_session)
                .is_some_and(|child| {
                    let child = lock(&child);
                    child.turn.is_run_open(&child_run)
                        && child
                            .session()
                            .header()
                            .lineage
                            .as_ref()
                            .is_some_and(|lineage| {
                                lineage.parent_session == parent_id
                                    && lineage.label.as_ref() == Some(&target.label)
                            })
                });
        if !active {
            return Err(RuntimeError::new(
                "conflict",
                "this process does not own an active run for this child",
            ));
        }
        let mut cancel_req = target.clone();
        cancel_req.status = crate::session::ChildTaskStatus::CancelRequested;
        {
            let mut live = lock(&live_arc);
            if live
                .session()
                .child_tasks()
                .into_iter()
                .any(|task| task.task_id == target.task_id && task.status.is_terminal())
            {
                return Err(RuntimeError::new(
                    "conflict",
                    "worker finished before cancellation",
                ));
            }
            live.record_task(&cancel_req)?;
        }
        if let Err(error) = self.cancel(&target.child_session, &child_run) {
            if error.kind != "not_found" {
                return Err(error);
            }
        }
        Ok(json!({
            "task_id": target.task_id,
            "child_session": target.child_session,
            "child_run": child_run,
            "status": "cancel_requested",
        }))
    }
}

impl Live {
    fn record_task(&mut self, task: &ChildTask) -> RuntimeResult<()> {
        self.recorder.child_task(task.clone());
        if let Some(message) = self.recorder.failure() {
            return Err(RuntimeError::new("session", message));
        }
        if let Some(updates) = &self.task_updates {
            let _ = updates.send(task.clone());
        }
        Ok(())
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

impl ChildLauncher {
    fn check_parent(&self, parent: &Live, cancel: &AtomicBool) -> Result<(), &'static str> {
        if !parent.turn.is_run_open(&self.parent_run)
            || parent.turn.is_cancelled()
            || cancel.load(Ordering::Acquire)
        {
            return Err("parent turn is no longer active");
        }
        if parent.delegation_revoked {
            return Err("parent authority was revoked before child admission");
        }
        Ok(())
    }

    fn child_policy(&self) -> Result<ActionPolicy, &'static str> {
        let mut current = crate::tool_policy::resolve_policy(
            &self.workdir,
            self.actions.as_deref(),
            &self.parent_mode,
        )
        .map_err(|_| "parent policy is unavailable for child admission")?;
        if current != self.parent_policy {
            return Err("parent policy changed before child admission");
        }
        current
            .rules
            .retain(|rule| rule.action != ActionKind::Delegate);
        current.named.clear();
        Ok(current)
    }

    fn child_session(&self, previous: Option<&str>) -> Result<String, &'static str> {
        if let Some(id) = previous {
            if !crate::session::valid_id(id) || id == self.parent_session {
                return Err("invalid worker task session id");
            }
            let child = self
                .runtime
                .live(id)
                .map_err(|_| "cannot acquire worker session")?;
            let child = lock(&child);
            let header = child.session().header();
            if !header.lineage.as_ref().is_some_and(|lineage| {
                lineage.parent_session == self.parent_session
                    && lineage.label.as_deref() == Some(WORKSPACE_DELEGATION_SELECTOR)
            }) {
                return Err("worker task does not belong to this parent session");
            }
            if Path::new(&header.cwd) != self.workdir {
                return Err("worker task belongs to another workspace");
            }
            if child.turn.is_open() || child.session().pending_submission().is_some() {
                return Err("worker task has an unfinished run");
            }
            return Ok(id.to_owned());
        }
        self.runtime
            .create_child_session(
                &self.workdir,
                &self.parent_selection,
                &self.parent_thinking,
                crate::session::ChildLineage {
                    parent_session: self.parent_session.clone(),
                    parent_run: Some(self.parent_run.clone()),
                    label: Some(WORKSPACE_DELEGATION_SELECTOR.to_owned()),
                },
            )
            .map(|header| header.id)
            .map_err(|_| "cannot create durable worker session")
    }
}

impl delegate::LocalDelegator for ChildLauncher {
    fn execute(
        &self,
        prompt: &str,
        previous: Option<&str>,
        timeout_secs: u64,
        cancel: &AtomicBool,
    ) -> Result<delegate::Outcome, &'static str> {
        let started = Instant::now();
        let parent = self
            .runtime
            .existing_live(&self.parent_session)
            .ok_or("parent session is no longer open")?;
        self.check_parent(&lock(&parent), cancel)?;
        if let Some(id) = previous {
            let tasks = self
                .runtime
                .tasks(&self.parent_session)
                .map_err(|_| "cannot inspect parent task history")?;
            let task = tasks
                .iter()
                .rev()
                .find(|task| {
                    task.child_session == id
                        && task.connector.is_none()
                        && task.label == WORKSPACE_DELEGATION_SELECTOR
                })
                .ok_or("worker task does not belong to this parent session")?;
            if !task.status.is_terminal()
                || !matches!(task.effects.as_deref(), Some("none" | "some"))
            {
                return Err("inspect the unresolved worker task before starting a new task");
            }
        }
        let policy = self.child_policy()?;
        let child_session = self.child_session(previous)?;
        let child_run = crate::session::run_id();
        let mut task = ChildTask {
            task_id: crate::session::run_id(),
            label: WORKSPACE_DELEGATION_SELECTOR.to_owned(),
            summary: truncate_summary(prompt),
            child_session: child_session.clone(),
            child_run: Some(child_run.clone()),
            connector: None,
            status: ChildTaskStatus::Submitted,
            effects: None,
            detail: None,
        };
        let request = TurnRequest {
            mode: match self.parent_mode {
                ExecutionMode::FullAccess => ExecutionMode::ReadWrite,
                _ => self.parent_mode.clone(),
            },
            prompt: prompt.to_owned(),
            reads: Vec::new(),
            task: None,
            profile: None,
            function: None,
            resolved: None,
            skills: Vec::new(),
            run_id: Some(child_run.clone()),
            prompt_sha256: None,
            workdir: Some(self.workdir.clone()),
            tools: self.actions.clone(),
            timeout: Some(Duration::from_secs(timeout_secs)),
            thinking: Some(self.parent_thinking.clone()),
            unattended: true,
            origin: crate::agent::Origin::Delegate,
            client: format!("ahi child ({})", self.parent_session),
        };
        {
            let mut parent = lock(&parent);
            self.check_parent(&parent, cancel)?;
            parent
                .record_task(&task)
                .map_err(|_| "cannot record child task")?;
        }

        let (sender, updates) = mpsc::channel();
        let result = self.runtime.submit_inner(
            &child_session,
            request,
            Some(policy),
            (&self.parent_selection, Delivery::Exec(sender)),
        );
        let document = match result {
            Ok(Submitted::Running { .. }) => {
                task.status = ChildTaskStatus::Running;
                let mut stopping = lock(&parent).record_task(&task).is_err();
                if stopping {
                    let _ = self.runtime.cancel(&child_session, &child_run);
                }
                loop {
                    if !stopping && cancel.load(Ordering::Acquire) {
                        stopping = true;
                        let _ = self.runtime.cancel(&child_session, &child_run);
                    }
                    match updates.recv_timeout(Duration::from_millis(50)) {
                        Ok(Progress::Finished(result)) => break result,
                        Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            task.status = ChildTaskStatus::Unknown;
                            task.effects = Some("unknown".into());
                            lock(&parent)
                                .record_task(&task)
                                .map_err(|_| "cannot record child task")?;
                            return Err("child closed without a recorded outcome");
                        }
                    }
                }
            }
            Ok(Submitted::Replayed(result)) => result,
            Err(error) => {
                task.status = ChildTaskStatus::Failed;
                task.detail = Some(truncate_summary(&error.message));
                task.effects = Some("none".into());
                lock(&parent)
                    .record_task(&task)
                    .map_err(|_| "cannot record child task")?;
                return Err("cannot admit child turn");
            }
        };
        settle(&mut task, &document);
        lock(&parent)
            .record_task(&task)
            .map_err(|_| "cannot record child task")?;
        Ok(delegate::outcome(
            &child_session,
            &child_run,
            &document,
            started.elapsed().as_millis(),
        ))
    }
}

fn settle(task: &mut ChildTask, result: &Value) {
    task.status = result["status"]
        .as_str()
        .and_then(ChildTaskStatus::parse)
        .unwrap_or(ChildTaskStatus::Unknown);
    task.effects = result["effects"].as_str().map(str::to_owned);
    task.detail = match task.status {
        ChildTaskStatus::Ok => result["text"]
            .as_str()
            .map(truncate_summary)
            .filter(|text| !text.is_empty()),
        ChildTaskStatus::Failed => result["error"]["message"].as_str().map(truncate_summary),
        _ => None,
    };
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
