//! The chat screen as a client of the session service: a
//! `CompletionBackend` whose turns run in `ahi serve` (or in an in-process
//! `Service`) and come back as the same `ResponseEvent`s the screen already
//! draws. The server records the session, so the screen's own recorder is
//! off in this mode.
//!
//! One screen, one session: the first turn creates it in the screen's
//! working directory, `/clear` starts another at the next turn, `/model` and
//! `/thinking` become `session.settings` before the next submission, and
//! `--resume` names an existing one. Approvals the policy could not decide
//! arrive as `ask` events and go back as `ask.answer` when the operator
//! decides in the dialog the screen already has.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use super::{
    ApprovalReply, ApprovalRequest, ChatRequest, CompletionBackend, ProposedAction, ResponseEvent,
    ToolDecision,
};
use crate::agent::message::TranscriptRole;
use crate::error::ErrorKind;
use crate::service::client::Client;
use crate::service::{Event, TurnRequest};
use crate::session::{Kind, Status};

/// How long a turn-starting call (`session.get`, `session.subscribe`,
/// `turn.submit`, `session.settings`, `session.create`) may wait: these
/// read local files and resolve a model from them, never the network.
const START_CALL: Duration = Duration::from_secs(5);
/// How long a tiny call (`turn.cancel`, `ask.answer`) may wait: it lands in
/// milliseconds or it is not going to.
const QUICK_CALL: Duration = Duration::from_secs(3);

pub(crate) struct ServiceBackend {
    client: Arc<Mutex<Client>>,
    /// The session turns go to; created at the first turn.
    session: Option<String>,
    workdir: PathBuf,
    actions: Option<PathBuf>,
    /// What the session's settings were last set to, so a changed
    /// selection or level is sent before the next turn.
    settings: Option<(String, String, String)>,
    /// The running turn, for `cancel`.
    running: Option<String>,
    /// True when `running` was attached via `attach_open_turn` rather than
    /// submitted by this client: exiting the screen detaches instead of cancelling.
    attached_run: bool,
    /// Bumps per approval batch, like the engine's own counter.
    batches: u64,
    /// Session currently subscribed on this connection so subsequent turns
    /// avoid re-subscribing (and the daemon's 250ms old-forwarder join).
    subscribed_session: Option<String>,
    /// Shared with the `follow` thread; cleared if the subscription lags or closes.
    subscription_alive: Arc<AtomicBool>,
    /// Shared with `ServiceHooks` so the parent screen knows the active session
    /// id and can poll child-task updates while idle or cancel workers.
    shared_session: Arc<Mutex<Option<String>>>,
    turn_active: Arc<AtomicBool>,
    task_updates: Arc<Mutex<VecDeque<crate::session::ChildTask>>>,
    /// How to reach the service again after the connection died: for the
    /// local socket, start a server if none answers and open a new client.
    /// `None` for a bridge, whose command the operator restarts.
    reconnect: Option<Reconnect>,
}

/// Parent-screen handle into `ServiceBackend` for live child-task updates
/// (both during a turn and while idle) and explicit operator worker commands.
#[derive(Clone)]
pub(crate) struct ServiceHooks {
    client: Arc<Mutex<Client>>,
    events: crate::service::client::Events,
    session: Arc<Mutex<Option<String>>>,
    turn_active: Arc<AtomicBool>,
    task_updates: Arc<Mutex<VecDeque<crate::session::ChildTask>>>,
}

impl ServiceHooks {
    /// Drain any `ChildTask` updates observed since the last frame.
    /// When no parent turn is active, also drains idle session events
    /// non-blockingly so background worker completions appear immediately
    /// without starting a parent turn.
    pub(crate) fn drain_task_updates(&self) -> Vec<crate::session::ChildTask> {
        let mut updates = Vec::new();
        if let Ok(mut queue) = self.task_updates.lock() {
            updates.extend(queue.drain(..));
        }
        if !self.turn_active.load(Ordering::Acquire) {
            let session_id = self.session.lock().ok().and_then(|s| s.clone());
            if let Some(session_id) = session_id {
                loop {
                    match crate::service::client::next_event(&self.events, Duration::ZERO) {
                        Ok(Event::Entry { session, entry }) if session == session_id => {
                            if let Ok(parsed) = crate::session::Entry::from_json(&entry) {
                                if let Kind::ChildTask(task) = parsed.kind {
                                    updates.push(task);
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        }
        updates
    }

    /// Query the service for the current parent session's folded worker tasks.
    pub(crate) fn list_tasks(&self) -> Result<Vec<crate::session::ChildTask>, String> {
        let Some(session) = self.session.lock().ok().and_then(|s| s.clone()) else {
            return Ok(Vec::new());
        };
        let mut client = self
            .client
            .lock()
            .map_err(|_| "client poisoned".to_string())?;
        let value = client
            .call_within("session.tasks", json!({"session": session}), QUICK_CALL)
            .map_err(|err| err.message)?;
        let Some(rows) = value.as_array() else {
            return Ok(Vec::new());
        };
        let mut tasks = Vec::new();
        for row in rows {
            let synthetic = json!({
                "seq": 1,
                "parent": null,
                "time": "",
                "type": "child_task",
                "task_id": row["task_id"],
                "label": row["label"],
                "summary": row["summary"],
                "child_session": row["child_session"],
                "child_run": row["child_run"],
                "connector": row["connector"],
                "status": row["status"],
                "effects": row["effects"],
                "detail": row["detail"],
            });
            if let Ok(entry) = crate::session::Entry::from_json(&synthetic) {
                if let Kind::ChildTask(task) = entry.kind {
                    tasks.push(task);
                }
            }
        }
        Ok(tasks)
    }

    /// Request explicit cancellation of one worker task (`task_id`, `child_session`, or `label`).
    pub(crate) fn cancel_task(&self, selector: &str) -> Result<Value, String> {
        let Some(session) = self.session.lock().ok().and_then(|s| s.clone()) else {
            return Err("no active session yet".to_string());
        };
        let mut client = self
            .client
            .lock()
            .map_err(|_| "client poisoned".to_string())?;
        client
            .call_within(
                "task.cancel",
                json!({"session": session, "selector": selector}),
                QUICK_CALL,
            )
            .map_err(|err| err.message)
    }

    /// Local daemon socket path when connected over a Unix socket (`None` for
    /// in-process or `--via` bridges).
    pub(crate) fn socket(&self) -> Option<PathBuf> {
        self.client
            .lock()
            .ok()
            .and_then(|client| client.socket().map(PathBuf::from))
    }
}

struct ActiveTurnGuard(Arc<AtomicBool>);

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A way to a fresh client. The session id is kept, so the server reopens
/// the same session from disk and the chat continues where it was.
pub(crate) type Reconnect = Box<dyn FnMut() -> Result<Client, String> + Send>;

/// How a resumed screen attaches to an already-running turn on `ahi serve`.
pub(crate) struct AttachedTurn {
    pub(crate) snapshot_tip: u64,
    pub(crate) active_parent: Option<u64>,
    pub(crate) receiver: Receiver<ResponseEvent>,
}

/// Active run metadata returned by `open_run`.
pub(crate) struct OpenRun {
    pub(crate) run_id: String,
    pub(crate) settings: Option<(String, String, String)>,
}

/// Query `session.get` for an active turn on `session_id`, returning its
/// `open_run_id` and current settings when a turn is in flight.
pub(crate) fn open_run(client: &mut Client, session_id: &str) -> Option<OpenRun> {
    let info = client
        .call_within("session.get", json!({"session": session_id}), START_CALL)
        .ok()?;
    let run_id = info["open_run_id"].as_str()?.to_string();
    let settings = info.get("settings").and_then(|s| {
        Some((
            s["gateway"].as_str()?.to_string(),
            s["model"].as_str()?.to_string(),
            s["thinking"].as_str().unwrap_or("off").to_string(),
        ))
    });
    Some(OpenRun { run_id, settings })
}

impl ServiceBackend {
    pub(crate) fn new(
        client: Client,
        session: Option<String>,
        workdir: PathBuf,
        actions: Option<PathBuf>,
    ) -> Self {
        let shared_session = Arc::new(Mutex::new(session.clone()));
        Self {
            client: Arc::new(Mutex::new(client)),
            session,
            workdir,
            actions,
            settings: None,
            running: None,
            attached_run: false,
            batches: 0,
            subscribed_session: None,
            subscription_alive: Arc::new(AtomicBool::new(false)),
            shared_session,
            turn_active: Arc::new(AtomicBool::new(false)),
            task_updates: Arc::new(Mutex::new(VecDeque::new())),
            reconnect: None,
        }
    }

    pub(crate) fn hooks(&self) -> ServiceHooks {
        let events = self
            .client
            .lock()
            .map(|client| client.events())
            .unwrap_or_default();
        ServiceHooks {
            client: Arc::clone(&self.client),
            events,
            session: Arc::clone(&self.shared_session),
            turn_active: Arc::clone(&self.turn_active),
            task_updates: Arc::clone(&self.task_updates),
        }
    }

    pub(crate) fn seed_settings(&mut self, settings: Option<(String, String, String)>) {
        if let Some(settings) = settings {
            self.settings = Some(settings);
        }
    }

    /// Subscribe atomically to an in-flight turn on `self.session` and start
    /// forwarding its live events. Returns `Ok(None)` if the turn already
    /// closed before subscribing or if an older service ignored `attach_run_id`.
    pub(crate) fn attach_open_turn(
        &mut self,
        run_id: &str,
    ) -> Result<Option<AttachedTurn>, String> {
        let Some(session) = self.session.clone() else {
            return Ok(None);
        };
        let reply = self.call(
            "session.subscribe",
            json!({"session": session, "attach_run_id": run_id}),
        )?;
        if reply["attached"].as_bool() != Some(true) {
            return Ok(None);
        }
        self.subscribed_session = Some(session.clone());
        self.subscription_alive.store(true, Ordering::Release);
        if reply["open"].as_bool() != Some(true) {
            return Ok(None);
        }
        let snapshot_tip = reply["snapshot_tip"].as_u64().unwrap_or(0);
        let active_parent = reply["active_parent"].as_u64();
        let (sender, receiver) = mpsc::channel();
        self.running = Some(run_id.to_string());
        self.attached_run = true;
        let client = Arc::clone(&self.client);
        let events = self
            .client
            .lock()
            .map(|client| client.events())
            .unwrap_or_default();
        let batch_base = self.batches;
        self.batches += 64;
        let subscription_alive = Arc::clone(&self.subscription_alive);
        let turn_active = Arc::clone(&self.turn_active);
        turn_active.store(true, Ordering::Release);
        let task_updates = Arc::clone(&self.task_updates);
        let run_id = run_id.to_string();
        thread::spawn(move || {
            let _guard = ActiveTurnGuard(turn_active);
            follow(
                client,
                events,
                session,
                run_id,
                snapshot_tip,
                batch_base,
                subscription_alive,
                task_updates,
                sender,
            )
        });
        Ok(Some(AttachedTurn {
            snapshot_tip,
            active_parent,
            receiver,
        }))
    }

    /// Reconnect through the local socket: `ensure_running`, then a new
    /// client, then the protocol check, on the next turn after a dead one.
    pub(crate) fn with_local_reconnect(
        mut self,
        state: crate::directories::Directories,
        socket: PathBuf,
    ) -> Self {
        self.reconnect = Some(Box::new(move || {
            let path = crate::serve::ensure_running(&state, Some(&socket))
                .map_err(|err| err.to_string())?;
            let mut client = Client::open(&state, Some(&path), false).map_err(|err| err.message)?;
            let health = client
                .call_within("health", json!({}), QUICK_CALL)
                .map_err(|err| err.message)?;
            crate::serve::check_protocol(&health, &path).map_err(|err| err.to_string())?;
            Ok(client)
        }));
        self
    }

    #[cfg(test)]
    fn with_reconnect(mut self, reconnect: Reconnect) -> Self {
        self.reconnect = Some(reconnect);
        self
    }

    /// Replace the dead client with a fresh one, when there is a way to one.
    /// The settings cache is dropped so the next turn reads them from the
    /// server, which reopened the session from disk.
    fn reconnect(&mut self) -> Result<(), String> {
        let Some(reconnect) = self.reconnect.as_mut() else {
            return Err("the connection to the service closed; restart the chat".to_string());
        };
        let client = reconnect()?;
        if let Ok(mut slot) = self.client.lock() {
            *slot = client;
        }
        self.settings = None;
        self.subscribed_session = None;
        self.subscription_alive.store(false, Ordering::Release);
        Ok(())
    }

    /// A call that starts a turn: settings, the subscription, the submit.
    /// Bounded, so a wedged server is a `Failed` row within seconds, never a
    /// frozen screen.
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut client = self
            .client
            .lock()
            .map_err(|_| "client poisoned".to_string())?;
        client
            .call_within(method, params, START_CALL)
            .map_err(|err| err.message)
    }

    /// Make sure a session exists and its settings match the request.
    /// Returns `(session_id, known_tip, made_rpc)` so callers avoid an extra
    /// `session.get` while knowing whether the connection was exercised.
    fn prepare(
        &mut self,
        selection: &super::Selection,
        thinking: &str,
    ) -> Result<(String, Option<u64>, bool), String> {
        let wanted = (
            selection.gateway.clone(),
            selection.model.clone(),
            thinking.to_owned(),
        );
        let mut known_tip = None;
        let mut made_rpc = false;
        let session = match &self.session {
            Some(id) => id.clone(),
            None => {
                let header = self.call(
                    "session.create",
                    json!({
                        "cwd": self.workdir.display().to_string(),
                        "gateway": wanted.0,
                        "model": wanted.1,
                        "thinking": wanted.2,
                    }),
                )?;
                made_rpc = true;
                let id = header["id"]
                    .as_str()
                    .ok_or("the service returned no session id")?
                    .to_string();
                self.session = Some(id.clone());
                if let Ok(mut slot) = self.shared_session.lock() {
                    *slot = Some(id.clone());
                }
                self.settings = Some(wanted.clone());
                self.subscribed_session = None;
                self.subscription_alive.store(false, Ordering::Release);
                known_tip = Some(0);
                id
            }
        };
        if self.settings.is_none() {
            let info = self.call("session.get", json!({"session": session}))?;
            made_rpc = true;
            known_tip = info["tip"].as_u64();
            let settings = &info["settings"];
            self.settings = Some((
                settings["gateway"].as_str().unwrap_or_default().to_string(),
                settings["model"].as_str().unwrap_or_default().to_string(),
                settings["thinking"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            ));
        }
        if self.settings.as_ref() != Some(&wanted) {
            let current = self.settings.clone().unwrap_or_default();
            let mut params = json!({"session": session});
            if (current.0, current.1) != (wanted.0.clone(), wanted.1.clone()) {
                params["gateway"] = json!(wanted.0);
                params["model"] = json!(wanted.1);
            }
            if current.2 != wanted.2 {
                params["thinking"] = json!(wanted.2);
            }
            self.call("session.settings", params)?;
            made_rpc = true;
            self.settings = Some(wanted);
            // Settings appends an entry, advancing tip if we later subscribe.
            known_tip = None;
        }
        Ok((session, known_tip, made_rpc))
    }
    /// Reconnectable setup. Nothing here may submit work to the model.
    fn prepare_turn(
        &mut self,
        request: &ChatRequest,
        prompt: &str,
        run_id: &str,
    ) -> Result<(String, Value), String> {
        let need_modes = request.mode != crate::tool_policy::ExecutionMode::Policy;
        let need_skills = !request.skills.is_empty();
        let mut checked_connection = false;
        if need_modes || need_skills {
            let health = self.call("health", json!({}))?;
            checked_connection = true;
            if need_modes {
                if health["execution_modes"] != true {
                    return Err(
                        "session service does not support execution modes; upgrade or restart it"
                            .into(),
                    );
                }
                // An older service would parse `full-access` as a workspace mode
                // name and fail, or worse, a future one might read it differently.
                // Refuse before submitting unless the service names the capability.
                if request.mode.host_paths() {
                    crate::service::wire::require_full_access(&health)
                        .map_err(|err| err.message)?;
                }
            }
            if need_skills {
                crate::service::wire::require_skill_selection(&health)
                    .map_err(|err| err.message)?;
            }
        }
        let (session, known_tip, made_rpc) =
            self.prepare(&request.selection, request.thinking.as_str())?;
        checked_connection |= made_rpc;
        let turn = TurnRequest {
            mode: request.mode.clone(),
            prompt: prompt.to_string(),
            skills: request.skills.clone(),
            run_id: Some(run_id.into()),
            prompt_sha256: None,
            workdir: Some(self.workdir.clone()),
            tools: self.actions.clone(),
            timeout: None,
            thinking: Some(request.thinking.as_str().to_string()),
            unattended: false,
            origin: crate::agent::Origin::Tui,
            client: "ahi tui".to_string(),
        };
        let already_subscribed = self.subscribed_session.as_deref() == Some(session.as_str())
            && self.subscription_alive.load(Ordering::Acquire);
        if !already_subscribed {
            let tip = match known_tip {
                Some(tip) => tip,
                None => self.call("session.get", json!({"session": session}))?["tip"]
                    .as_u64()
                    .unwrap_or(0),
            };
            self.call(
                "session.subscribe",
                json!({"session": session, "after": tip}),
            )?;
            self.subscribed_session = Some(session.clone());
            self.subscription_alive.store(true, Ordering::Release);
        } else if !checked_connection {
            // Reuse the live subscription (no `session.get` or 250ms
            // resubscribe join), while verifying the server is still alive
            // before `turn.submit` so a dead daemon triggers safe reconnect.
            let _ = self.call("health", json!({}))?;
        }
        let params = crate::service::wire::turn_params(&session, &turn);
        Ok((session, params))
    }
}

impl CompletionBackend for ServiceBackend {
    fn switch_model(
        &mut self,
        previous: &super::Selection,
        next: &super::Selection,
        thinking: &str,
    ) -> Result<(), String> {
        if self.session.is_none() {
            self.prepare(previous, thinking)?;
        }
        self.prepare(next, thinking).map(|_| ())
    }

    fn submit(&mut self, request: ChatRequest) -> Receiver<ResponseEvent> {
        let (sender, receiver) = mpsc::channel();
        let prompt = request
            .messages
            .iter()
            .rev()
            .find(|message| !message.role.is_notice())
            .filter(|message| message.role == TranscriptRole::Operator)
            .map(|message| message.text.clone());
        let Some(prompt) = prompt else {
            let _ = sender.send(ResponseEvent::Failed {
                message: "nothing to send: the last message is not yours".to_string(),
                kind: ErrorKind::Other,
            });
            return receiver;
        };
        // Prepare, subscribe from the tip, submit. A dead server fails the
        // first call of that; one reconnect and one retry, then the failure
        // is the operator's to read.
        let run_id = crate::session::run_id();
        let (session, params) = match self.prepare_turn(&request, &prompt, &run_id) {
            Ok(started) => started,
            Err(first) => match self
                .reconnect()
                .and_then(|()| self.prepare_turn(&request, &prompt, &run_id))
            {
                Ok(started) => started,
                Err(message) => {
                    let _ = sender.send(ResponseEvent::Failed {
                        message: if message == first {
                            message
                        } else {
                            format!("{first}; {message}")
                        },
                        kind: ErrorKind::Transport,
                    });
                    return receiver;
                }
            },
        };
        // Once submit is sent, losing the reply is not evidence it failed.
        // Never re-submit here or offer a blind blank-Enter retry.
        let failure = match self.call("turn.submit", params) {
            Ok(reply) if reply["run_id"].as_str() == Some(&run_id) => None,
            Ok(_) => Some("unexpected run id in submit reply".to_string()),
            Err(err) => Some(err),
        };
        if let Some(err) = failure {
            let _ = sender.send(ResponseEvent::Failed {
                kind: ErrorKind::Other,
                message: format!("{err}; not resubmitted. Check session {session}, run {run_id} before retrying."),
            });
            return receiver;
        }
        self.running = Some(run_id.clone());
        self.attached_run = false;
        let client = Arc::clone(&self.client);
        let events = self
            .client
            .lock()
            .map(|client| client.events())
            .unwrap_or_default();
        let batch_base = self.batches;
        self.batches += 64;
        let subscription_alive = Arc::clone(&self.subscription_alive);
        let turn_active = Arc::clone(&self.turn_active);
        turn_active.store(true, Ordering::Release);
        let task_updates = Arc::clone(&self.task_updates);
        thread::spawn(move || {
            let _guard = ActiveTurnGuard(turn_active);
            follow(
                client,
                events,
                session,
                run_id,
                0,
                batch_base,
                subscription_alive,
                task_updates,
                sender,
            )
        });
        receiver
    }

    /// Esc. The cancel goes out on its own thread: the screen is free at
    /// once, its receiver already dropped, and a server that never answers
    /// closes the turn by its own grace and deadline. Nothing it says after
    /// this reaches the transcript.
    fn cancel(&mut self) {
        self.attached_run = false;
        self.subscription_alive.store(false, Ordering::Release);
        if let (Some(session), Some(run_id)) = (self.session.clone(), self.running.take()) {
            let client = Arc::clone(&self.client);
            thread::spawn(move || {
                if let Ok(mut client) = client.lock() {
                    let _ = client.call_within(
                        "turn.cancel",
                        json!({"session": session, "run_id": run_id}),
                        QUICK_CALL,
                    );
                }
            });
        }
    }

    fn cancel_on_exit(&mut self) -> Result<(), String> {
        if self.attached_run {
            // Detach cleanly without cancelling a turn started by another client
            // (e.g. a sub-agent or `ahi exec`). Explicit Esc still cancels.
            self.running = None;
            self.attached_run = false;
            self.subscription_alive.store(false, Ordering::Release);
            return Ok(());
        }
        let (Some(session), Some(run_id)) = (self.session.clone(), self.running.take()) else {
            return Ok(());
        };
        let params = json!({"session": session, "run_id": run_id});
        let client = Arc::clone(&self.client);
        let (reply, wait) = mpsc::channel();
        // Bound even contention with the approval/subscription client lock.
        thread::spawn(move || {
            let result = (|| {
                let mut client = client.lock().map_err(|_| "client poisoned".to_string())?;
                match client.call_within("turn.cancel", params.clone(), QUICK_CALL) {
                    Ok(_) => {}
                    Err(err) if err.kind == "not_found" => {} // completion raced quit
                    Err(err) => return Err(err.message),
                }
                let deadline = std::time::Instant::now()
                    + crate::service::CANCEL_GRACE
                    + Duration::from_secs(1);
                while std::time::Instant::now() < deadline {
                    let doc = client
                        .call_within("turn.get", params.clone(), QUICK_CALL)
                        .map_err(|err| err.message)?;
                    if let Some(error) = doc["recording_error"].as_str() {
                        return Err(format!("session was not saved: {error}"));
                    }
                    if matches!(
                        doc["status"].as_str(),
                        Some("cancelled" | "ok" | "failed" | "timeout")
                    ) {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(40));
                }
                Err("service did not confirm turn closure".to_string())
            })();
            let _ = reply.send(result);
        });
        wait.recv_timeout(QUICK_CALL + crate::service::CANCEL_GRACE + Duration::from_secs(2))
            .map_err(|_| {
                format!("could not confirm closure of run {run_id} in session {session}")
            })?
    }

    fn session_id(&self) -> Option<&str> {
        self.session.as_deref()
    }

    fn reset(&mut self) {
        self.session = None;
        if let Ok(mut slot) = self.shared_session.lock() {
            *slot = None;
        }
        self.settings = None;
        self.running = None;
        self.attached_run = false;
        self.subscribed_session = None;
        self.subscription_alive.store(false, Ordering::Release);
    }
}

/// Turn the session's events into the screen's events until the turn closes.
#[allow(clippy::too_many_arguments)]
fn follow(
    client: Arc<Mutex<Client>>,
    events: crate::service::client::Events,
    session: String,
    run_id: String,
    initial_last_seq: u64,
    mut batch: u64,
    subscription_alive: Arc<AtomicBool>,
    task_updates: Arc<Mutex<VecDeque<crate::session::ChildTask>>>,
    sender: Sender<ResponseEvent>,
) {
    let mut last_seq = initial_last_seq;
    loop {
        // Wait on the events alone, never holding the client: the approval
        // thread needs it to answer, and so does `cancel`.
        let event = crate::service::client::next_event(&events, Duration::from_millis(100));
        let event = match event {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                subscription_alive.store(false, Ordering::Release);
                let _ = sender.send(ResponseEvent::Failed {
                    message: format!("the connection to the service closed; outcome unknown. Check session {session}, run {run_id} before retrying."),
                    kind: ErrorKind::Other,
                });
                return;
            }
        };
        let done = match event {
            Event::CommandStdout {
                session: s,
                run_id: id,
                call_id,
                bytes,
            } if s == session && id == run_id => sender
                .send(ResponseEvent::CommandStdout { call_id, bytes })
                .is_err(),
            Event::Text {
                run_id: ref id,
                delta,
                ..
            } if *id == run_id => sender.send(ResponseEvent::TextDelta(delta)).is_err(),
            Event::Entry { entry, .. } => {
                let fresh = match entry["seq"].as_u64() {
                    Some(seq) if seq <= last_seq => false,
                    Some(seq) => {
                        last_seq = seq;
                        true
                    }
                    None => true,
                };
                if fresh {
                    if let Ok(parsed) = crate::session::Entry::from_json(&entry) {
                        if let Kind::ChildTask(task) = parsed.kind {
                            if let Ok(mut queue) = task_updates.lock() {
                                queue.push_back(task);
                            }
                        }
                    }
                    match entry_event(&entry) {
                        Some(events) => events.into_iter().any(|event| sender.send(event).is_err()),
                        None => false,
                    }
                } else {
                    false
                }
            }
            // Fell behind: pick the stream up again from the last entry seen,
            // or tell the screen the turn is lost.
            Event::Lagged {
                session: ref lagged,
            } if *lagged == session => {
                let resubscribed = client.lock().ok().and_then(|mut client| {
                    client
                        .call(
                            "session.subscribe",
                            json!({"session": session, "after": last_seq}),
                        )
                        .ok()
                });
                if resubscribed.is_some() {
                    false
                } else {
                    subscription_alive.store(false, Ordering::Release);
                    let _ = sender.send(ResponseEvent::Failed {
                        message: format!("could not resubscribe; outcome unknown. Check session {session}, run {run_id} before retrying."),
                        kind: ErrorKind::Other,
                    });
                    true
                }
            }
            Event::Ask {
                run_id: ref id,
                ask_id,
                calls,
                ..
            } if *id == run_id => {
                batch += 1;
                let (reply, decisions) = mpsc::channel::<Vec<ToolDecision>>();
                let proposed = calls
                    .iter()
                    .map(|call| ProposedAction {
                        call_id: call["call_id"].as_str().unwrap_or_default().to_string(),
                        tool: call["tool"].as_str().unwrap_or_default().to_string(),
                        target: call["target"].as_str().unwrap_or(".").to_string(),
                        grant_prefix: String::new(),
                        detail: call["detail"].as_str().unwrap_or_default().to_string(),
                    })
                    .collect();
                let count = calls.len();
                let answer_to = Arc::clone(&client);
                let answer_session = session.clone();
                thread::spawn(move || {
                    // A dropped reply denies the batch, as the engine does.
                    let allow: Vec<bool> = match decisions.recv() {
                        Ok(decisions) if decisions.len() == count => decisions
                            .into_iter()
                            .map(|decision| {
                                matches!(
                                    decision,
                                    ToolDecision::Approve | ToolDecision::ApproveForSession
                                )
                            })
                            .collect(),
                        _ => vec![false; count],
                    };
                    if let Ok(mut client) = answer_to.lock() {
                        let _ = client.call_within(
                            "ask.answer",
                            json!({"session": answer_session, "ask_id": ask_id, "allow": allow}),
                            QUICK_CALL,
                        );
                    }
                });
                sender
                    .send(ResponseEvent::ToolApprovalRequested(ApprovalRequest {
                        batch,
                        calls: proposed,
                        reply: ApprovalReply::new(batch, reply),
                    }))
                    .is_err()
            }
            Event::Turn {
                run_id: ref id,
                status,
                result,
                ..
            } if *id == run_id => {
                if let Some(window) = result.get("context_window").and_then(Value::as_u64) {
                    let _ = sender.send(ResponseEvent::ContextWindow(window));
                }
                if let Some(usage) = result.get("usage").filter(|usage| !usage.is_null()) {
                    let _ = sender.send(ResponseEvent::Usage {
                        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                        cached_input_tokens: usage["cached_input_tokens"].as_u64(),
                        cost_usd: usage["cost_usd"].as_f64(),
                    });
                }
                let final_event = match status {
                    Status::Ok => ResponseEvent::Completed,
                    Status::Cancelled => ResponseEvent::Failed {
                        message: "response cancelled".to_string(),
                        kind: ErrorKind::Other,
                    },
                    Status::Timeout => ResponseEvent::Failed {
                        message: "the turn timed out".to_string(),
                        kind: ErrorKind::Other,
                    },
                    Status::Failed => ResponseEvent::Failed {
                        message: result["error"]["message"]
                            .as_str()
                            .unwrap_or("the turn failed")
                            .to_string(),
                        kind: match result["error"]["kind"].as_str() {
                            Some("auth") => ErrorKind::Auth,
                            Some("policy") => ErrorKind::Policy,
                            Some("transport") => ErrorKind::Transport,
                            Some("protocol") => ErrorKind::Protocol,
                            Some("limit") => ErrorKind::Limit,
                            _ => ErrorKind::Other,
                        },
                    },
                };
                let _ = sender.send(final_event);
                return;
            }
            _ => false,
        };
        if done {
            return;
        }
    }
}

/// The screen events an entry stands for: a tool round's request, or one
/// result. Operator and plain assistant lines are already on screen.
fn entry_event(entry: &Value) -> Option<Vec<ResponseEvent>> {
    let entry = crate::session::Entry::from_json(entry).ok()?;
    if let Kind::CommandStarted { call_id } = entry.kind {
        return Some(vec![ResponseEvent::CommandStarted { call_id }]);
    }
    if let Kind::ToolStarted { call_id, name } = entry.kind {
        return Some(vec![ResponseEvent::ToolStarted {
            call_id,
            tool: name,
        }]);
    }
    let Kind::Message(message) = entry.kind else {
        return None;
    };
    let (detail, elapsed) = message
        .presentation
        .map(|presentation| (presentation.detail, presentation.elapsed))
        .unwrap_or((None, Duration::ZERO));
    match (message.role, message.tool) {
        (
            crate::session::Role::Assistant,
            Some(crate::session::StoredToolPayload::Calls { calls, native }),
        ) => Some(vec![ResponseEvent::ToolCallsRequested {
            calls: calls
                .into_iter()
                .map(|c| ahi_agent::ToolCall {
                    id: c.id,
                    name: c.name,
                    arguments: c.arguments,
                })
                .collect(),
            native: native.and_then(|n| {
                Some(ahi_agent::NativeReplay {
                    protocol: ahi_agent::Protocol::parse(&n.protocol)?,
                    items: n.items,
                })
            }),
        }]),
        (
            crate::session::Role::Tool { exit_code },
            Some(crate::session::StoredToolPayload::Result {
                call_id,
                name,
                content,
            }),
        ) => Some(vec![
            ResponseEvent::ToolResult {
                call_id,
                tool: name,
                output: message.text,
                content,
                exit_code,
                detail,
                elapsed,
                record: None,
            },
            ResponseEvent::ToolCallReturned,
        ]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::message::ChatMessage;
    use crate::directories::Directories;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// One SSE response per connection, in order.
    fn gateway(bodies: Vec<String>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            for body in bodies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut discard = vec![0; length];
                reader.read_exact(&mut discard).unwrap();
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .unwrap();
            }
        });
        (url, handle)
    }

    fn text_stream(text: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]})
        )
    }

    fn calls_stream(name: &str, arguments: Value) -> String {
        format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "id": "c1", "type": "function",
                 "function": {"name": name, "arguments": arguments.to_string()}}]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
        )
    }

    fn request(prompt: &str) -> ChatRequest {
        ChatRequest {
            mode: Default::default(),
            skills: Vec::new(),
            selection: super::super::parse_selection("local/vendor/model"),
            thinking: crate::agent::thinking::ThinkingLevel::Off,
            messages: vec![ChatMessage::new(TranscriptRole::Operator, prompt)],
        }
    }

    fn collect(
        receiver: &Receiver<ResponseEvent>,
        mut on_ask: impl FnMut(ApprovalRequest),
    ) -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let event = receiver
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|err| panic!("{err}; seen so far: {seen:?}"));
            let done = matches!(
                event,
                ResponseEvent::Completed | ResponseEvent::Failed { .. }
            );
            match event {
                ResponseEvent::ToolApprovalRequested(request) => {
                    seen.push(format!("ask {}", request.calls[0].target));
                    on_ask(request);
                }
                ResponseEvent::TextDelta(text) => seen.push(format!("text {text}")),
                ResponseEvent::ToolCallsRequested { calls, .. } => {
                    seen.push(format!("calls {}", calls[0].name))
                }
                ResponseEvent::ToolResult { exit_code, .. } => {
                    seen.push(format!("result {exit_code}"))
                }
                ResponseEvent::Failed { message, .. } => seen.push(format!("failed {message}")),
                other => seen.push(
                    format!("{other:?}")
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .to_string(),
                ),
            }
            if done {
                return seen;
            }
        }
    }

    #[test]
    fn service_entries_relay_tool_presentation_without_changing_the_model_result() {
        let mut value = json!({
            "type": "message", "seq": 1, "role": "tool", "exit_code": 0,
            "text": "edit_file src/a.rs",
            "result": {"call_id": "c1", "name": "edit_file", "content": "written"},
            "presentation": {"detail": {"kind": "write", "before": "old", "after": "new"},
                "elapsed": {"secs": 3, "nanos": 800000000}}
        });
        let events = entry_event(&value).unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], ResponseEvent::ToolResult { detail, elapsed, content, .. }
            if detail == &Some(ahi_durable::ToolDetail::Write { before: Some("old".into()), after: "new".into() })
            && *elapsed == Duration::from_millis(3800) && content == "written")
        );
        assert!(matches!(events[1], ResponseEvent::ToolCallReturned));
        value.as_object_mut().unwrap().remove("presentation");
        let legacy = entry_event(&value).unwrap();
        assert!(
            matches!(&legacy[0], ResponseEvent::ToolResult { detail: None, elapsed, .. } if elapsed.is_zero())
        );
    }

    #[test]
    fn the_screen_backend_runs_turns_through_the_service_and_relays_asks() {
        let (url, gateway) = gateway(vec![
            calls_stream("read_file", json!({"path": "src/a.rs"})),
            text_stream("read it"),
            text_stream("fresh"),
            text_stream("back"),
        ]);
        let dir = crate::fixture_directory::create_unique_fixture_directory("service-backend");
        fs::create_dir_all(dir.join("work/src")).unwrap();
        fs::create_dir_all(dir.join("state")).unwrap();
        fs::write(dir.join("work/src/a.rs"), "1 | source text\n").unwrap();
        fs::write(
            dir.join("work/ahi.tools.yaml"),
            "version: 1\nrules:\n- {id: reads, action: tool_call, match: {tool: read_file}, effect: approve, ask: true}\n",
        )
        .unwrap();
        fs::write(
            dir.join("state/models.json"),
            format!(
                r#"{{"providers":{{"local":{{"baseUrl":"{url}","api":"openai-completions","apiKey":"gateway","models":[{{"id":"vendor/model"}}]}}}}}}"#
            ),
        )
        .unwrap();
        let state = Directories::single_root(dir.join("state"));
        let client = Client::open(&state, None, true).unwrap();
        let mut backend = ServiceBackend::new(client, None, dir.join("work"), None);

        let receiver = backend.submit(request("read a"));
        let seen = collect(&receiver, |ask| {
            ask.reply.send(vec![ToolDecision::Approve]);
        });
        assert_eq!(
            seen,
            [
                "calls read_file",
                "ask src/a.rs",
                "ToolStarted",
                "result 0",
                "ToolCallReturned",
                "text read it",
                "Completed"
            ]
        );
        let session = backend.session_id().unwrap().to_owned();
        let store = crate::session::open_store(&state);
        let stored = store.open(&session).unwrap();
        assert_eq!(
            stored.entries().len(),
            6,
            "operator, calls, tool_started, result, answer, turn"
        );
        assert_eq!(stored.summary().last_turn.unwrap().1, Status::Ok);
        assert!(matches!(
            &stored.entries()[2].kind,
            Kind::ToolStarted { call_id, name }
                if call_id == "c1" && name == "read_file"
        ));
        let Kind::Message(tool) = &stored.entries()[3].kind else {
            panic!("expected tool result")
        };
        assert_eq!(
            tool.presentation.as_ref().unwrap().detail,
            Some(ahi_durable::ToolDetail::Read {
                offset: None,
                limit: None,
                lines: 1,
            })
        );
        let replayed = crate::session::stored_to_chat(tool, None);
        assert_eq!(
            replayed.text,
            "read_file src/a.rs\n[lines 1-1 of 1]\n1 | source text"
        );
        assert!(matches!(
            &replayed.tool,
            Some(crate::agent::message::ToolPayload::Result { content, .. })
                if content == "[lines 1-1 of 1]\n1 | 1 | source text\n"
        ));
        assert_eq!(
            replayed.elapsed,
            Some(tool.presentation.as_ref().unwrap().elapsed)
        );
        assert_eq!(
            fs::read_to_string(dir.join("work/src/a.rs")).unwrap(),
            "1 | source text\n"
        );

        // /clear: the next turn is a new session; a changed model is a setting.
        backend.reset();
        assert_eq!(backend.session_id(), None);
        let mut changed = request("new");
        changed.thinking = crate::agent::thinking::ThinkingLevel::High;
        let receiver = backend.submit(changed);
        assert_eq!(collect(&receiver, |_| {}), ["text fresh", "Completed"]);
        let second = backend.session_id().unwrap().to_owned();
        assert_ne!(second, session);
        assert_eq!(store.open(&second).unwrap().settings().thinking, "high");
        assert_eq!(store.list().unwrap().0.len(), 2);

        // The server dies: the next turn reconnects and continues the same
        // session, which the fresh service reopens from disk.
        let dead = Client::via(&["false".to_string()]).unwrap();
        *backend.client.lock().unwrap() = dead;
        let reconnect_state = state.clone();
        let mut backend = backend.with_reconnect(Box::new(move || {
            Client::open(&reconnect_state, None, true).map_err(|err| err.message)
        }));
        let mut again = request("again");
        again.thinking = crate::agent::thinking::ThinkingLevel::High;
        let receiver = backend.submit(again);
        assert_eq!(collect(&receiver, |_| {}), ["text back", "Completed"]);
        assert_eq!(backend.session.as_deref(), Some(second.as_str()));
        let continued = store.open(&second).unwrap();
        assert_eq!(
            continued.summary().turns,
            2,
            "the same session, one turn more"
        );
        assert_eq!(
            continued.settings().thinking,
            "high",
            "settings read back from the server"
        );
        // Without a way back, the failure names the remedy.
        let dead = Client::via(&["false".to_string()]).unwrap();
        *backend.client.lock().unwrap() = dead;
        backend.reconnect = None;
        let receiver = backend.submit(request("lost"));
        let seen = collect(&receiver, |_| {});
        assert_eq!(seen.len(), 1);
        assert!(seen[0].contains("restart the chat"), "{}", seen[0]);
        gateway.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn losing_the_submit_reply_never_reconnects_and_submits_again() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("lost-submit");
        let state = Directories::single_root(dir.clone());
        let socket =
            std::env::temp_dir().join(format!("ahi-submit-{}.sock", crate::session::run_id()));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let reader = BufReader::new(stream.try_clone().unwrap());
            for line in reader.lines() {
                let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if req["method"] == "turn.submit" {
                    // Accept the request, then drop the connection without a reply.
                    return req["params"]["run_id"].as_str().unwrap().to_owned();
                }
                writeln!(stream, "{}", json!({"id":req["id"], "result":{"tip":0}})).unwrap();
            }
            panic!("no submit");
        });
        let client = Client::listening(&state, &socket).unwrap();
        let mut backend = ServiceBackend::new(client, Some("session-A".into()), dir.clone(), None)
            .with_reconnect(Box::new(|| panic!("must not reconnect to retry a submit")));
        let rx = backend.submit(request("write a marker"));
        let run_id = peer.join().unwrap();
        assert!(crate::session::valid_run_id(&run_id));
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(8)).unwrap(), ResponseEvent::Failed {kind: ErrorKind::Other,message} if message.contains(&format!("session session-A, run {run_id}")))
        );
        fs::remove_file(socket).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_wedged_server_fails_the_turn_in_seconds_and_cancel_never_waits() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("service-wedged");
        fs::create_dir_all(dir.join("state")).unwrap();
        let socket = std::env::temp_dir().join(format!("ahi-wedged-{}.sock", std::process::id()));
        let _ = fs::remove_file(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // Accepts, reads every line, answers none: the connection thread of a
        // server that is alive but not listening. The lines it saw are shared,
        // since neither side will ever close first.
        let seen_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen_lines);
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut lines = std::io::BufRead::lines(std::io::BufReader::new(stream));
            while let Some(Ok(line)) = lines.next() {
                sink.lock().unwrap().push(line);
            }
        });
        let state = Directories::single_root(dir.join("state"));
        let client = Client::open(&state, Some(&socket), false).unwrap();
        assert!(client.socket().is_some(), "connected to the fake server");
        let mut backend = ServiceBackend::new(client, None, dir.join("work"), None);
        let started = std::time::Instant::now();
        let receiver = backend.submit(request("hello"));
        let seen = collect(&receiver, |_| {});
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "one bounded call, not a 30 s wait: {:?}",
            started.elapsed()
        );
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].contains("did not answer session.create within 5 s"),
            "{}",
            seen[0]
        );
        // Esc with the same server: the screen thread is back at once.
        backend.session = Some("s1".into());
        backend.running = Some("r1".into());
        let started = std::time::Instant::now();
        backend.cancel();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        assert!(backend.running.is_none());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let seen = seen_lines.lock().unwrap().clone();
            if seen.iter().any(|line| line.contains("session.create"))
                && seen.iter().any(|line| line.contains("turn.cancel"))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "both requests reach the server: {seen:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        drop(backend);
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn live_attach_streams_in_flight_turn_detaches_on_exit_and_cancels_on_esc() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("service-live-attach");
        let state_dir = dir.join("state");
        let work_dir = dir.join("work");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        let state = Directories::single_root(state_dir);

        // Controllable SSE server: writes chunk 1 immediately, waits on a gate
        // channel, then writes chunk 2 and closes.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (chunk1_sent_tx, chunk1_sent_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let gw = thread::spawn(move || {
            for turn in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut discard = vec![0; length];
                reader.read_exact(&mut discard).unwrap();
                let first = format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":format!("hello-{turn} ")}}]})
                );
                let second = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":"world"},"finish_reason":"stop"}]})
                );
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                let _ = stream.write_all(header.as_bytes());
                let _ = write!(stream, "{:x}\r\n{}\r\n", first.len(), first);
                let _ = stream.flush();
                let _ = chunk1_sent_tx.send(());
                let _ = release_rx.recv();
                let _ = write!(stream, "{:x}\r\n{}\r\n0\r\n\r\n", second.len(), second);
                let _ = stream.flush();
            }
        });

        let config = serde_json::json!({
            "providers": {
                "local": {
                    "api": "openai-completions",
                    "baseUrl": url,
                    "apiKey": "gateway",
                    "models": [{"id": "vendor/model"}]
                }
            }
        });
        fs::write(
            state.config.join("models.json"),
            serde_json::to_string(&config).unwrap(),
        )
        .unwrap();

        let socket = std::env::temp_dir().join(format!(
            "ahi-attach-{}-{}.sock",
            std::process::id(),
            crate::session::run_id()
        ));
        let _ = fs::remove_file(&socket);
        let serve_state = state.clone();
        let serve_socket = socket.clone();
        let server = thread::spawn(move || {
            let _ = crate::serve::run(&serve_state, Some(&serve_socket), false);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crate::serve::try_connect(&socket).is_none() {
            assert!(std::time::Instant::now() < deadline, "server never bound");
            thread::sleep(Duration::from_millis(20));
        }

        // 1) Client 1 starts a turn; Client 2 attaches mid-stream and observes
        //    both the replayed first chunk and the live second chunk.
        let client1 = Client::listening(&state, &socket).unwrap();
        let mut backend1 = ServiceBackend::new(client1, None, work_dir.clone(), None);
        let rx1 = backend1.submit(request("first"));
        chunk1_sent_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Wait until the service has processed chunk 1 into the live turn.
        assert_eq!(
            match rx1.recv_timeout(Duration::from_secs(5)).unwrap() {
                ResponseEvent::TextDelta(t) => t,
                other => panic!("expected first delta on client1, got {other:?}"),
            },
            "hello-0 "
        );
        let session_id = backend1.session_id().unwrap().to_string();

        let mut client2 = Client::listening(&state, &socket).unwrap();
        let open = open_run(&mut client2, &session_id).expect("open run");
        let mut backend2 =
            ServiceBackend::new(client2, Some(session_id.clone()), work_dir.clone(), None);
        backend2.seed_settings(open.settings);
        let attached = backend2
            .attach_open_turn(&open.run_id)
            .unwrap()
            .expect("attached to live turn");
        assert!(attached.snapshot_tip >= 1);
        assert!(attached.active_parent.is_none());

        release_tx.send(()).unwrap();
        let seen2 = collect(&attached.receiver, |_| {});
        assert_eq!(seen2, ["text hello-0 ", "text world", "Completed"]);
        let rest1 = collect(&rx1, |_| {});
        assert_eq!(rest1, ["text world", "Completed"]);

        // 2) Quitting an attached TUI (`cancel_on_exit`) detaches without cancelling.
        let rx1 = backend1.submit(request("second"));
        chunk1_sent_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = rx1.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut client3 = Client::listening(&state, &socket).unwrap();
        let open2 = open_run(&mut client3, &session_id).expect("second open run");
        let mut backend3 =
            ServiceBackend::new(client3, Some(session_id.clone()), work_dir.clone(), None);
        let attached3 = backend3
            .attach_open_turn(&open2.run_id)
            .unwrap()
            .expect("attached to second turn");
        backend3.cancel_on_exit().unwrap();
        drop(attached3);
        release_tx.send(()).unwrap();
        assert_eq!(collect(&rx1, |_| {}), ["text world", "Completed"]);

        // 3) Explicit Esc (`cancel`) from an attached TUI cancels the turn.
        let rx1 = backend1.submit(request("third"));
        chunk1_sent_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = rx1.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut client4 = Client::listening(&state, &socket).unwrap();
        let open3 = open_run(&mut client4, &session_id).expect("third open run");
        let mut backend4 =
            ServiceBackend::new(client4, Some(session_id.clone()), work_dir.clone(), None);
        let _attached4 = backend4
            .attach_open_turn(&open3.run_id)
            .unwrap()
            .expect("attached to third turn");
        backend4.cancel();
        let seen_cancelled = collect(&rx1, |_| {});
        let _ = release_tx.send(());
        assert!(
            seen_cancelled.iter().any(|item| item.contains("cancelled")),
            "expected cancellation on client1, got {seen_cancelled:?}"
        );

        drop(backend1);
        drop(backend2);
        drop(backend3);
        drop(backend4);
        let _ = crate::serve::stop(&state, Some(&socket));
        server.join().unwrap();
        gw.join().unwrap();
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn detached_local_subagent_allows_second_parent_turn_updates_idle_parent_and_supports_followup_and_cancel(
    ) {
        let dir = crate::fixture_directory::create_unique_fixture_directory("local-subagent");
        let state_dir = dir.join("state");
        let work_dir = dir.join("work");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        // Policy permits delegating to `reviewer` and reading files.
        fs::write(
            work_dir.join("ahi.tools.yaml"),
            "version: 1\nrules:\n- {id: del, action: delegate, match: {worker: reviewer}, effect: approve}\n- {id: rd, action: tool_call, match: {tool: read_file}, effect: approve}\n",
        )
        .unwrap();
        let state = Directories::single_root(state_dir);

        // Request-routed mock SSE server so parent and child requests can
        // interleave concurrently without ordering assumptions!
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (worker1_started_tx, worker1_started_rx) = mpsc::channel::<()>();
        let (worker1_release_tx, worker1_release_rx) = mpsc::channel::<()>();
        let (worker2_started_tx, worker2_started_rx) = mpsc::channel::<()>();
        let (worker2_release_tx, worker2_release_rx) = mpsc::channel::<()>();
        let worker1_release = Arc::new(Mutex::new(worker1_release_rx));
        let worker2_release = Arc::new(Mutex::new(worker2_release_rx));
        let child_saw_delegate_tool = Arc::new(AtomicBool::new(false));
        let child_saw_delegate_clone = Arc::clone(&child_saw_delegate_tool);
        let stop_gw = Arc::new(AtomicBool::new(false));
        let stop_gw_clone = Arc::clone(&stop_gw);

        let gw = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut handlers = Vec::new();
            while !stop_gw_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let w1_started = worker1_started_tx.clone();
                        let w1_release = Arc::clone(&worker1_release);
                        let w2_started = worker2_started_tx.clone();
                        let w2_release = Arc::clone(&worker2_release);
                        let saw_delegate = Arc::clone(&child_saw_delegate_clone);
                        handlers.push(thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut length = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                    return;
                                }
                                if let Some((name, value)) = line.split_once(':') {
                                    if name.eq_ignore_ascii_case("content-length") {
                                        length = value.trim().parse().unwrap_or(0);
                                    }
                                }
                                if line == "\r\n" {
                                    break;
                                }
                            }
                            let mut body_bytes = vec![0; length];
                            reader.read_exact(&mut body_bytes).unwrap();
                            let body = String::from_utf8_lossy(&body_bytes);

                            let write_sse = |stream: &mut std::net::TcpStream, payload: &str| {
                                let _ = stream.write_all(
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                        payload.len()
                                    )
                                    .as_bytes(),
                                );
                            };

                            if body.contains("\"content\":\"audit module two\"")
                                && !body.contains("follow up worker:")
                            {
                                // Worker follow-up run 2: hold open until cancelled.
                                let _ = w2_started.send(());
                                let _ = w2_release.lock().unwrap().recv();
                                write_sse(&mut stream, &text_stream("should be cancelled"));
                            } else if body.contains("\"content\":\"audit module one\"")
                                && !body.contains("start first worker")
                            {
                                // Worker run 1: verify `delegate` is NOT advertised to child!
                                if body.contains("\"name\":\"delegate\"") {
                                    saw_delegate.store(true, Ordering::Relaxed);
                                }
                                let _ = w1_started.send(());
                                let _ = w1_release.lock().unwrap().recv();
                                write_sse(&mut stream, &text_stream("audit clean"));
                            } else if body.contains("follow up worker:") {
                                if body.matches("Detached local worker started").count() >= 2 {
                                    write_sse(&mut stream, &text_stream("parent ack 2"));
                                } else {
                                    let session_id = body
                                        .split("follow up worker:")
                                        .nth(1)
                                        .unwrap()
                                        .chars()
                                        .take(36)
                                        .collect::<String>();
                                    write_sse(
                                        &mut stream,
                                        &calls_stream(
                                            "delegate",
                                            json!({
                                                "worker": "reviewer",
                                                "prompt": "audit module two",
                                                "task": session_id
                                            }),
                                        ),
                                    );
                                }
                            } else if body.contains("second parent turn") {
                                write_sse(
                                    &mut stream,
                                    &text_stream("parent answered while worker ran"),
                                );
                            } else if body.contains("Detached local worker started")
                                && body.contains("start first worker")
                            {
                                write_sse(&mut stream, &text_stream("parent ack 1"));
                            } else if body.contains("start first worker") {
                                write_sse(
                                    &mut stream,
                                    &calls_stream(
                                        "delegate",
                                        json!({"worker": "reviewer", "prompt": "audit module one"}),
                                    ),
                                );
                            } else {
                                write_sse(&mut stream, &text_stream("fallback"));
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let config = serde_json::json!({
            "providers": {
                "local": {
                    "api": "openai-completions",
                    "baseUrl": url,
                    "apiKey": "gateway",
                    "models": [{"id": "vendor/model"}]
                }
            }
        });
        fs::write(
            state.config.join("models.json"),
            serde_json::to_string(&config).unwrap(),
        )
        .unwrap();

        let client = Client::open(&state, None, true).unwrap();
        let mut backend = ServiceBackend::new(client, None, work_dir.clone(), None);
        let hooks = backend.hooks();

        // Turn 1: parent delegates to local `reviewer`; returns immediately while worker is held open.
        let rx1 = backend.submit(request("start first worker"));
        worker1_started_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let seen1 = collect(&rx1, |_| {});
        assert!(
            seen1.iter().any(|s| s == "text parent ack 1")
                && seen1.iter().any(|s| s == "Completed"),
            "parent Turn 1 must finish while worker is still running: {seen1:?}"
        );
        let parent_id = backend.session_id().unwrap().to_string();

        // Confirm child did NOT receive `delegate` tool (no recursive delegation).
        assert!(
            !child_saw_delegate_tool.load(Ordering::Relaxed),
            "child worker must never inherit recursive delegate authority"
        );

        // Turn 2: complete a SECOND parent turn while worker 1 is STILL running!
        let rx2 = backend.submit(request("second parent turn"));
        assert_eq!(
            collect(&rx2, |_| {}),
            ["text parent answered while worker ran", "Completed"]
        );

        // Verify worker 1 is still Running in `session.tasks`.
        let tasks = hooks.list_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].label, "reviewer");
        assert_eq!(tasks[0].status, crate::session::ChildTaskStatus::Running);
        let child_session = tasks[0].child_session.clone();
        let first_child_run = tasks[0].child_run.clone().unwrap();

        // Release worker 1 while parent is IDLE; confirm idle parent receives Ok
        // update without starting a new parent turn.
        worker1_release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_ok = false;
        while std::time::Instant::now() < deadline {
            for update in hooks.drain_task_updates() {
                if update.task_id == tasks[0].task_id
                    && update.status == crate::session::ChildTaskStatus::Ok
                {
                    assert_eq!(update.effects.as_deref(), Some("none"));
                    assert_eq!(update.detail.as_deref(), Some("audit clean"));
                    saw_ok = true;
                }
            }
            if saw_ok {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_ok, "idle parent must observe worker completion live");

        // Parent still has exactly 2 turns (no automatic parent turn on completion),
        // and child durable session has full transcript + ChildLineage!
        let store = crate::session::open_store(&state);
        assert_eq!(store.open(&parent_id).unwrap().summary().turns, 2);
        let stored_child = store.open(&child_session).unwrap();
        assert_eq!(
            stored_child
                .header()
                .lineage
                .as_ref()
                .map(|l| l.parent_session.as_str()),
            Some(parent_id.as_str())
        );
        assert_eq!(stored_child.summary().turns, 1);

        // Turn 3: send a follow-up to the SAME child session (new run ID) and
        // explicitly cancel it via `hooks.cancel_task`.
        let rx3 = backend.submit(request(&format!("follow up worker:{child_session}")));
        worker2_started_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let seen3 = collect(&rx3, |_| {});
        assert!(seen3.iter().any(|s| s == "Completed"), "{seen3:?}");

        let tasks_after = hooks.list_tasks().unwrap();
        assert_eq!(tasks_after.len(), 2);
        assert_eq!(tasks_after[1].child_session, child_session);
        assert_ne!(
            tasks_after[1].child_run.as_deref(),
            Some(first_child_run.as_str())
        );
        let second_task_id = tasks_after[1].task_id.clone();

        let cancel_reply = hooks.cancel_task(&second_task_id).unwrap();
        assert_eq!(cancel_reply["status"], json!("cancel_requested"));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_cancelled = false;
        while std::time::Instant::now() < deadline {
            for update in hooks.drain_task_updates() {
                if update.task_id == second_task_id
                    && update.status == crate::session::ChildTaskStatus::Cancelled
                {
                    saw_cancelled = true;
                }
            }
            if saw_cancelled {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_cancelled,
            "explicit cancel_task must settle child as cancelled"
        );

        let _ = worker2_release_tx.send(());
        stop_gw.store(true, Ordering::Relaxed);
        gw.join().unwrap();
        let _ = fs::remove_dir_all(dir);
    }
}
