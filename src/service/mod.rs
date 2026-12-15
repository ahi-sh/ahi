//! The session service: one object that owns the session store and runs
//! turns through the chat engine, for every front end.
//!
//! `ahi serve` wraps a `Service` in a listener on a Unix socket; `ahi exec`
//! with no server on the host constructs one in its own process and calls
//! the same methods. A session is the resource: a turn is submitted to it,
//! its entries and the streamed text are events a subscriber follows, an
//! approval the policy could not decide is an `ask` event a client
//! answers, and a cancel is a request. One session has at most one open
//! turn. Every turn runs on its own thread through the same `HttpBackend`,
//! `ToolRuntime`, and `Recorder` the chat screen uses.
//!

// Without a Unix socket nothing on this platform speaks the wire form yet;
// the in-process client still goes through `dispatch`.
#![cfg_attr(not(unix), allow(dead_code))]

pub(crate) mod client;
pub(crate) mod via;
pub(crate) mod wire;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::backend::{
    ApprovalReply, Caller, ChatRequest, CompletionBackend, HttpBackend, ResponseEvent, Selection,
    ToolDecision,
};
use crate::agent::message::{ChatMessage, TranscriptRole};
use crate::agent::ThinkingLevel;
use crate::directories::Directories;
use crate::error::ErrorKind;
use crate::session::recorder::Recorder;
use crate::session::{Header, Settings, Status, Store, StoreError};
use ahi_durable::Ledger;

/// Events a subscriber keeps for a session.
const SUBSCRIBER_CAPACITY: usize = 256;
/// Maximum concurrent non-terminal local child workers per parent session.
const MAX_CONCURRENT_CHILDREN: usize = 4;
/// How long `shutdown` waits for cancelled turns to close.
pub(crate) const GRACE: Duration = Duration::from_secs(5);
/// After a cancel, how long a turn waits for the engine's last word before
/// closing on its own.
pub(crate) const CANCEL_GRACE: Duration = Duration::from_secs(3);
/// The longest an `ask` waits for a client before it is answered `Unattended`.
const ASK_CEILING: Duration = Duration::from_secs(600);
/// While an `ask` waits, how often the subscribers are probed with a
/// keepalive: only a send finds one whose connection has ended.
const ASK_PROBE: Duration = Duration::from_secs(1);
/// The answer text kept in a result document.
const TEXT_CAP: usize = 64 * 1024;

/// What a client asks of a session.
#[derive(Debug, Clone)]
pub(crate) struct TurnRequest {
    pub(crate) mode: crate::tool_policy::ExecutionMode,
    pub(crate) prompt: String,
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
    /// A client-supplied name, for telling a space from a shell.
    pub(crate) client: String,
}

impl TurnRequest {
    fn submission_settings(
        &self,
        settings: &Settings,
        thinking: ThinkingLevel,
        workdir: &Path,
    ) -> Value {
        json!({
            "workdir": workdir.display().to_string(),
            "mode": self.mode,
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
    ) -> ServiceResult<()> {
        let recorded = &submission.settings;
        let conflict = |field: &str| {
            ServiceError::new(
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

/// What a subscriber receives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event {
    CommandStdout {
        session: String,
        run_id: String,
        call_id: String,
        bytes: Vec<u8>,
    },
    /// A line written to the session.
    Entry {
        session: String,
        entry: Value,
    },
    /// Streamed assistant text that is not yet an entry.
    Text {
        session: String,
        run_id: String,
        delta: String,
    },
    /// Calls waiting on a human; answered with `answer`.
    Ask {
        session: String,
        run_id: String,
        ask_id: String,
        calls: Vec<Value>,
    },
    /// The turn closed; `result` is its document.
    Turn {
        session: String,
        run_id: String,
        status: Status,
        result: Value,
    },
    Keepalive,
    /// The subscription fell `SUBSCRIBER_CAPACITY` events behind and was
    /// dropped. The last word on it: a client resubscribes from the last
    /// `seq` it saw, or fails.
    Lagged {
        session: String,
    },
}

/// Why a request was refused. `kind` is one of the result document's
/// error kinds plus `not_found` and `conflict`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceError {
    pub(crate) kind: &'static str,
    pub(crate) message: String,
}

impl ServiceError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<StoreError> for ServiceError {
    fn from(err: StoreError) -> Self {
        let kind = match err {
            StoreError::NotFound(_) => "not_found",
            StoreError::Conflict(_) => "conflict",
            _ => "session",
        };
        Self::new(kind, err.to_string())
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) type ServiceResult<T> = Result<T, ServiceError>;

#[derive(Clone)]
pub(crate) struct Service {
    inner: Arc<Inner>,
}

struct Inner {
    state: Directories,
    store: Store,
    clock: Arc<dyn ahi_agent::Clock>,
    trace: Arc<dyn ahi_agent::TraceSink>,
    lives: Mutex<HashMap<String, Arc<Mutex<Live>>>>,
}

impl Inner {
    fn trace_event(&self, event: &str) -> ahi_agent::TraceEvent {
        ahi_agent::TraceEvent::new(self.clock.unix_seconds(), event)
    }

    fn emit_trace(&self, event: ahi_agent::TraceEvent) {
        self.trace.emit(event);
    }
}

/// One session this process has open.
struct Live {
    scratch: crate::tools::Scratch,
    recorder: Recorder,
    turn: LiveTurn,
    subscribers: Vec<SyncSender<Event>>,
    /// A failed recorder cannot persist its own error report.
    recording_failure: Option<Value>,
}

/// Single-session turn concurrency statechart mirroring
/// `specs/ServiceTurnProtocol.tla` 1-to-1:
/// - `Idle`: no active turn and no pending asks (orphaned asks are unrepresentable).
/// - `Running`: turn executing with zero pending asks.
/// - `AwaitingAsk`: turn paused waiting on one or more pending asks (`asks` is
///   always non-empty; removing the last ask transitions back to `Running`).
/// - `Cancelling`: cancellation requested; any asks open at cancel time are
///   immediately settled `Unattended` so `Cancelling` holds zero asks.
enum LiveTurn {
    Idle,
    Running(Box<OpenTurn>),
    AwaitingAsk {
        turn: Box<OpenTurn>,
        asks: HashMap<String, PendingAsk>,
    },
    Cancelling(Box<OpenTurn>),
}

impl LiveTurn {
    fn is_open(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelling(_))
    }

    fn open_turn(&self) -> Option<&OpenTurn> {
        match self {
            Self::Idle => None,
            Self::Running(turn) | Self::AwaitingAsk { turn, .. } | Self::Cancelling(turn) => {
                Some(turn)
            }
        }
    }

    fn open_run_id(&self) -> Option<&str> {
        self.open_turn().map(|turn| turn.run_id.as_str())
    }

    fn is_run_open(&self, run_id: &str) -> bool {
        self.open_run_id() == Some(run_id)
    }

    fn asks(&self) -> Option<&HashMap<String, PendingAsk>> {
        match self {
            Self::AwaitingAsk { asks, .. } => Some(asks),
            Self::Idle | Self::Running(_) | Self::Cancelling(_) => None,
        }
    }

    fn start(&mut self, turn: OpenTurn) {
        debug_assert!(
            matches!(self, Self::Idle),
            "LiveTurn::start called while a turn is already open"
        );
        *self = Self::Running(Box::new(turn));
    }

    /// Record a pending ask if the turn is still running/awaiting asks.
    /// Returns `false` (and immediately answers `Unattended`) if the turn is
    /// already cancelling or idle.
    fn insert_ask(&mut self, ask_id: String, ask: PendingAsk) -> bool {
        match std::mem::replace(self, Self::Idle) {
            Self::Running(turn) => {
                let mut asks = HashMap::new();
                asks.insert(ask_id, ask);
                *self = Self::AwaitingAsk { turn, asks };
                true
            }
            Self::AwaitingAsk { turn, mut asks } => {
                asks.insert(ask_id, ask);
                *self = Self::AwaitingAsk { turn, asks };
                true
            }
            other => {
                *self = other;
                ask.reply.send(vec![ToolDecision::Unattended; ask.calls]);
                false
            }
        }
    }

    fn take_ask(&mut self, ask_id: &str) -> Option<PendingAsk> {
        if !matches!(self, Self::AwaitingAsk { .. }) {
            return None;
        }
        let Self::AwaitingAsk { turn, mut asks } = std::mem::replace(self, Self::Idle) else {
            unreachable!("checked AwaitingAsk above");
        };
        let removed = asks.remove(ask_id);
        *self = if asks.is_empty() {
            Self::Running(turn)
        } else {
            Self::AwaitingAsk { turn, asks }
        };
        removed
    }

    /// Transition an active turn to `Cancelling`, immediately settling any
    /// waiting asks as `Unattended` and returning the backend handle to cancel.
    fn cancel(&mut self) -> Option<Arc<Mutex<HttpBackend>>> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Running(turn) => {
                let backend = Arc::clone(&turn.backend);
                *self = Self::Cancelling(turn);
                Some(backend)
            }
            Self::AwaitingAsk { turn, asks } => {
                for (_, ask) in asks {
                    ask.reply.send(vec![ToolDecision::Unattended; ask.calls]);
                }
                let backend = Arc::clone(&turn.backend);
                *self = Self::Cancelling(turn);
                Some(backend)
            }
            Self::Cancelling(turn) => {
                let backend = Arc::clone(&turn.backend);
                *self = Self::Cancelling(turn);
                Some(backend)
            }
        }
    }

    /// Close the turn back to `Idle`, returning any pending asks to drain.
    fn close(&mut self) -> Vec<PendingAsk> {
        match std::mem::replace(self, Self::Idle) {
            Self::AwaitingAsk { asks, .. } => asks.into_values().collect(),
            Self::Idle | Self::Running(_) | Self::Cancelling(_) => Vec::new(),
        }
    }
}

struct OpenTurn {
    run_id: String,
    backend: Arc<Mutex<HttpBackend>>,
}

/// An `ask` a client has not answered yet.
struct PendingAsk {
    reply: ApprovalReply,
    calls: usize,
    calls_json: Vec<Value>,
    since: Instant,
}

impl Service {
    pub(crate) fn open(state: &Directories) -> Self {
        let trace: Arc<dyn ahi_agent::TraceSink> = std::env::var_os("AHI_TRACE_JSONL")
            .filter(|path| !path.is_empty())
            .and_then(|path| ahi_agent::JsonlFileTraceSink::open(PathBuf::from(path)).ok())
            .map(|sink| Arc::new(sink) as Arc<dyn ahi_agent::TraceSink>)
            .unwrap_or_else(|| Arc::new(ahi_agent::NoopTraceSink));
        Self {
            inner: Arc::new(Inner {
                state: state.clone(),
                store: crate::session::open_store(state),
                clock: Arc::new(ahi_agent::SystemClock),
                trace,
                lives: Mutex::new(HashMap::new()),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn open_with_ports(
        state: &Directories,
        clock: Arc<dyn ahi_agent::Clock>,
        trace: Arc<dyn ahi_agent::TraceSink>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: state.clone(),
                store: crate::session::open_store(state),
                clock,
                trace,
                lives: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Where sessions live, for `health`.
    pub(crate) fn store_dir(&self) -> &Path {
        self.inner.store.dir()
    }

    /// Sessions with a turn running.
    pub(crate) fn open_turns(&self) -> usize {
        lock(&self.inner.lives)
            .values()
            .filter(|live| lock(live).turn.is_open())
            .count()
    }

    /// A session in `cwd`, or in the directory this process runs in, which
    /// is how a worker started by hc inside a checkout gets that checkout.
    /// `gateway` and `model` default to the process's saved selection.
    pub(crate) fn create_session(
        &self,
        cwd: Option<&Path>,
        gateway: Option<&str>,
        model: Option<&str>,
        thinking: &str,
    ) -> ServiceResult<Header> {
        if ThinkingLevel::parse(thinking).is_none() {
            return Err(ServiceError::new(
                "usage",
                format!("unknown thinking level `{thinking}`"),
            ));
        }
        let cwd = match cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => std::env::current_dir().map_err(|err| {
                ServiceError::new("config", format!("no working directory: {err}"))
            })?,
        };
        let (gateway, model) = match (gateway, model) {
            (Some(gateway), Some(model)) => (gateway.to_string(), model.to_string()),
            _ => {
                let saved = crate::agent::saved_selection(&self.inner.state).ok_or_else(|| {
                    ServiceError::new(
                        "config",
                        "no model named and none selected on this host; run `ahi tui` once or name gateway and model",
                    )
                })?;
                let selection = crate::agent::backend::parse_selection(&saved);
                (selection.gateway, selection.model)
            }
        };
        let header =
            crate::session::new_header(&cwd.display().to_string(), &gateway, &model, thinking);
        let session = self.inner.store.create(header.clone())?;
        lock(&self.inner.lives).insert(
            header.id.clone(),
            Arc::new(Mutex::new(Live::new(Recorder::resumed(
                session,
                crate::agent::Origin::Serve,
            )))),
        );
        self.inner.emit_trace(
            self.inner
                .trace_event("session.created")
                .with_session(header.id.clone())
                .with_detail(json!({
                    "gateway": header.gateway,
                    "model": header.model,
                    "thinking": header.thinking,
                })),
        );
        Ok(header)
    }

    fn create_child_session(
        &self,
        cwd: &Path,
        selection: &Selection,
        thinking: &str,
        lineage: crate::session::ChildLineage,
    ) -> ServiceResult<Header> {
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
    pub(crate) fn session_tasks(&self, id: &str) -> ServiceResult<Vec<Value>> {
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
    pub(crate) fn cancel_task(&self, parent_id: &str, selector: &str) -> ServiceResult<Value> {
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
            ServiceError::new(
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
            return Err(ServiceError::new(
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

    pub(crate) fn list_sessions(&self) -> ServiceResult<Vec<Value>> {
        let (rows, _) = self.inner.store.list()?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let mut object = row.header.to_json();
                object["entries"] = json!(row.entries);
                object["turns"] = json!(row.turns);
                if let Some((run_id, status)) = row.last_turn {
                    object["last_status"] = json!(status.as_str());
                    object["last_run_id"] = json!(run_id);
                }
                object
            })
            .collect())
    }

    /// Header, tip, active parent, settings, and the open turn's run id.
    /// Reads from an active live handle when already loaded, or falls back to
    /// an unlocked read-only `ReadSession` so read queries never flock/pin.
    pub(crate) fn session_info(&self, id: &str) -> ServiceResult<Value> {
        if let Some(live) = self.existing_live(id) {
            let live = lock(&live);
            let session = live.session();
            let settings = session.settings();
            return Ok(json!({
                "header": session.header().to_json(),
                "tip": session.tip(),
                "active_parent": session.active_parent(),
                "settings": {"gateway": settings.gateway, "model": settings.model, "thinking": settings.thinking},
                "open_run_id": live.turn.open_run_id(),
            }));
        }
        let session = self.inner.store.open(id)?;
        let settings = session.settings();
        Ok(json!({
            "header": session.header().to_json(),
            "tip": session.tip(),
            "active_parent": session.active_parent(),
            "settings": {"gateway": settings.gateway, "model": settings.model, "thinking": settings.thinking},
            "open_run_id": Value::Null,
        }))
    }

    /// Entries after `after` in write order, or the branch ending at
    /// `branch` back to the root. Uses an unlocked read when the session is
    /// not currently live.
    pub(crate) fn entries(
        &self,
        id: &str,
        after: u64,
        branch: Option<u64>,
    ) -> ServiceResult<Vec<Value>> {
        if let Some(live) = self.existing_live(id) {
            let live = lock(&live);
            let session = live.session();
            return Ok(match branch {
                Some(seq) => session
                    .path_to_root(Some(seq))
                    .into_iter()
                    .map(|entry| entry.to_json())
                    .collect(),
                None => session
                    .entries_after(after)
                    .iter()
                    .map(|entry| entry.to_json())
                    .collect(),
            });
        }
        let session = self.inner.store.open(id)?;
        Ok(match branch {
            Some(seq) => session
                .path_to_root(Some(seq))
                .into_iter()
                .map(|entry| entry.to_json())
                .collect(),
            None => session
                .entries_after(after)
                .iter()
                .map(|entry| entry.to_json())
                .collect(),
        })
    }

    /// Follow a session: every entry after `after` is delivered first, then
    /// everything as it happens. A subscriber that falls `SUBSCRIBER_CAPACITY`
    /// events behind is dropped and resumes with the last `seq` it saw.
    pub(crate) fn subscribe(&self, id: &str, after: u64) -> ServiceResult<Receiver<Event>> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        let (sender, receiver) = mpsc::sync_channel(SUBSCRIBER_CAPACITY);
        for entry in live.session().entries_after(after) {
            // The channel is empty and bounded; past its capacity the caller
            // should page with `entries` first.
            if sender
                .try_send(Event::Entry {
                    session: id.to_string(),
                    entry: entry.to_json(),
                })
                .is_err()
            {
                break;
            }
        }
        live.subscribers.push(sender);
        Ok(receiver)
    }

    /// Atomically attach to an active turn on `id` without gaps or duplicate entries.
    ///
    /// While holding the session lock, captures `snapshot_tip` and `active_parent`,
    /// replays any in-progress assistant text segment and pending approval requests
    /// directly onto the new subscriber's channel, and registers the subscriber so all
    /// subsequent events (`seq > snapshot_tip`, live deltas, tool calls, asks, turn
    /// completion) arrive strictly after the returned snapshot boundary.
    pub(crate) fn subscribe_attach(
        &self,
        id: &str,
        run_id: &str,
    ) -> ServiceResult<(Receiver<Event>, Value)> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        let (sender, receiver) = mpsc::sync_channel(SUBSCRIBER_CAPACITY);
        let snapshot_tip = live.session().tip().unwrap_or(0);
        let active_parent = live.session().active_parent();
        let open = live.turn.is_run_open(run_id);
        if open {
            send_text_chunks(&sender, id, run_id, live.recorder.current_segment());
            if let Some(asks) = live.turn.asks() {
                let mut ordered: Vec<(&String, &PendingAsk)> = asks.iter().collect();
                ordered.sort_by_key(|(a, _)| *a);
                for (ask_id, ask) in ordered {
                    let _ = sender.try_send(Event::Ask {
                        session: id.to_string(),
                        run_id: run_id.to_string(),
                        ask_id: ask_id.clone(),
                        calls: ask.calls_json.clone(),
                    });
                }
            }
        }
        live.subscribers.push(sender);
        Ok((
            receiver,
            json!({
                "attached": true,
                "open": open,
                "snapshot_tip": snapshot_tip,
                "active_parent": active_parent,
            }),
        ))
    }

    /// Change the session's model or thinking level between turns.
    pub(crate) fn settings(
        &self,
        id: &str,
        gateway_model: Option<(&str, &str)>,
        thinking: Option<&str>,
    ) -> ServiceResult<Settings> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        if live.turn.is_open() {
            return Err(ServiceError::new(
                "conflict",
                "a turn is running; settings change between turns",
            ));
        }
        live.check_interruption()?;
        if let Some((gateway, model)) = gateway_model {
            live.recorder.model_changed(&Selection {
                gateway: gateway.to_string(),
                model: model.to_string(),
            });
        }
        if let Some(level) = thinking {
            if ThinkingLevel::parse(level).is_none() {
                return Err(ServiceError::new(
                    "usage",
                    format!("unknown thinking level `{level}`"),
                ));
            }
            live.recorder.thinking_changed(level);
        }
        if let Some(error) = live.recorder.failure() {
            return Err(ServiceError::new("session", error.to_owned()));
        }
        live.fan_out_fresh(id);
        Ok(live.session().settings())
    }

    /// Run a turn on the session, or answer a repeated `run_id` from the
    /// record. The turn runs on its own thread; follow it with `subscribe`
    /// or poll `turn`.
    pub(crate) fn submit(&self, id: &str, request: TurnRequest) -> ServiceResult<Submitted> {
        self.submit_inner(id, request, None)
    }

    fn submit_inner(
        &self,
        id: &str,
        request: TurnRequest,
        policy_override: Option<crate::tool_policy::ActionPolicy>,
    ) -> ServiceResult<Submitted> {
        let live_arc = self.live(id)?;
        let mut live = lock(&live_arc);
        let digest = crate::session::sha256_hex(request.prompt.as_bytes());
        if request
            .prompt_sha256
            .as_deref()
            .is_some_and(|given| !given.eq_ignore_ascii_case(&digest))
        {
            return Err(ServiceError::new(
                "usage",
                "the prompt does not match prompt_sha256; it may have arrived changed",
            ));
        }
        if let Some(run_id) = request.run_id.as_deref() {
            if let Some(submission) = live.session().submission(run_id) {
                request.check_retry(submission, &digest, &live.session().settings())?;
                if live.turn.is_run_open(run_id) {
                    return Ok(Submitted::Running {
                        run_id: run_id.to_owned(),
                    });
                }
                return live
                    .result_of(run_id)
                    .map(Submitted::Replayed)
                    .ok_or_else(|| {
                        ServiceError::new(
                            "session",
                            format!("run {run_id} has no recorded outcome"),
                        )
                    });
            }
            if let Some(found) = live.result_of(run_id) {
                let recorded = found["prompt_sha256"].as_str().unwrap_or_default();
                if recorded != digest {
                    return Err(ServiceError::new(
                        "conflict",
                        format!("run_id {run_id} was already used for a different prompt"),
                    ));
                }
                let recorded_mode = found
                    .get("execution_mode")
                    .cloned()
                    .unwrap_or(json!("policy"));
                if recorded_mode != json!(request.mode) {
                    return Err(ServiceError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with a different execution mode"),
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
                    return Err(ServiceError::new(
                        "conflict",
                        format!("run_id {run_id} was already used with different skill selections"),
                    ));
                }
                return Ok(Submitted::Replayed(found));
            }
            if live.turn.is_run_open(run_id) {
                return Err(ServiceError::new(
                    "conflict",
                    format!("run_id {run_id} is running"),
                ));
            }
        }
        if live.turn.is_open() {
            return Err(ServiceError::new(
                "conflict",
                "a turn is running on this session",
            ));
        }
        live.check_interruption()?;
        if live.session().over_budget() {
            return Err(ServiceError::new(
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
            .unwrap_or_else(|| PathBuf::from(&live.session().header().cwd));
        let workdir = requested
            .canonicalize()
            .ok()
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                ServiceError::new(
                    "usage",
                    format!("workdir {} is not a directory", requested.display()),
                )
            })?;
        if let Some(tools) = &request.tools {
            crate::agent::check_actions_file(tools)
                .map_err(|err| ServiceError::new("policy", err.to_string()))?;
            if tools
                .canonicalize()
                .is_ok_and(|path| path.starts_with(&workdir))
            {
                return Err(ServiceError::new(
                    "usage",
                    "the policy file must lie outside the working directory",
                ));
            }
        }
        let settings = live.session().settings();
        let thinking = match request.thinking.as_deref() {
            Some(level) => ThinkingLevel::parse(level).ok_or_else(|| {
                ServiceError::new("usage", format!("unknown thinking level `{level}`"))
            })?,
            None => ThinkingLevel::parse(&settings.thinking).unwrap_or(ThinkingLevel::Off),
        };
        // The connection is resolved again inside the engine; resolving it
        // here first turns a bad model or credential into a refusal instead
        // of a failed turn, so nothing is written for it.
        crate::harness::completion_connection(
            &self.inner.state,
            &settings.gateway,
            &settings.model,
        )
        .map_err(|err| {
            ServiceError::new(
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
            .map_err(|e| ServiceError::new("policy", e.to_string()))?,
        };
        let identity = request.submission_settings(&settings, thinking, &workdir);
        let mut backend = HttpBackend::new(self.inner.state.clone(), true)
            .with_frozen_policy(policy.clone())
            .with_scratch(live.scratch.clone())
            .in_workspace(workdir.clone())
            .with_actions(request.tools.clone())
            .with_caller(Caller {
                origin: request.origin,
                run_id: Some(run_id.clone()),
            });
        if request.origin != crate::agent::Origin::Delegate {
            backend = backend.with_local_delegator(Arc::new(ServiceLocalDelegator {
                service: self.clone(),
                parent_session: id.to_string(),
                parent_run: run_id.clone(),
                parent_mode: request.mode.clone(),
                parent_policy: policy,
                parent_selection: Selection {
                    gateway: settings.gateway.clone(),
                    model: settings.model.clone(),
                },
                parent_thinking: thinking.as_str().to_string(),
                workdir,
                actions: request.tools.clone(),
            }));
        }
        let deadline = request
            .timeout
            .map(|timeout| self.inner.clock.now() + timeout);
        let backend = match deadline {
            Some(deadline) => backend.with_deadline(deadline),
            None => backend,
        };
        let backend = Arc::new(Mutex::new(backend));
        // Persist the operator prompt before returning `Running` so any client
        // attaching immediately sees the prompt on disk at `<= snapshot_tip`.
        live.recorder
            .begin_turn_as(run_id.clone(), &request.prompt, identity);
        live.recorder
            .confirm()
            .map_err(|message| ServiceError::new("session", message))?;
        live.fan_out_fresh(id);
        live.turn.start(OpenTurn {
            run_id: run_id.clone(),
            backend: Arc::clone(&backend),
        });
        let origin = request.origin;
        let turn = Turn {
            service: self.inner.clone(),
            session: id.to_string(),
            live: Arc::clone(&live_arc),
            run_id: run_id.clone(),
            request,
            selection: Selection {
                gateway: settings.gateway,
                model: settings.model,
            },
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
            return lock(&live_arc)
                .result_of(&run_id)
                .map(Submitted::Replayed)
                .ok_or_else(|| ServiceError::new("session", message));
        }
        Ok(Submitted::Running { run_id })
    }

    /// The result document of a closed turn, or `None` while it runs.
    pub(crate) fn turn(&self, id: &str, run_id: &str) -> ServiceResult<Option<Value>> {
        let live = self.live(id)?;
        let live = lock(&live);
        if live.turn.is_run_open(run_id) {
            return Ok(None);
        }
        live.result_of(run_id).map(Some).ok_or_else(|| {
            ServiceError::new("not_found", format!("no turn {run_id} on session {id}"))
        })
    }

    /// Stop the running turn. It closes as `cancelled`.
    pub(crate) fn cancel(&self, id: &str, run_id: &str) -> ServiceResult<()> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        if !live.turn.is_run_open(run_id) {
            return Err(ServiceError::new(
                "not_found",
                format!("no turn {run_id} is running on session {id}"),
            ));
        }
        if let Some(backend) = live.turn.cancel() {
            lock(&backend).cancel();
        }
        Ok(())
    }

    /// Answer an `ask` event: one decision per call, in order.
    pub(crate) fn answer(&self, id: &str, ask_id: &str, allow: &[bool]) -> ServiceResult<()> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        let Some(ask) = live.turn.take_ask(ask_id) else {
            return Err(ServiceError::new(
                "not_found",
                format!("no ask {ask_id} is waiting on session {id}"),
            ));
        };
        ask.reply.send(
            allow
                .iter()
                .map(|&yes| {
                    if yes {
                        ToolDecision::Approve
                    } else {
                        ToolDecision::Deny
                    }
                })
                .collect(),
        );
        Ok(())
    }

    /// Let go of sessions nobody is using: no open turn and no subscriber.
    /// Each idle session's subscribers are probed with a keepalive first,
    /// since only a send finds one whose connection has ended. Dropping a
    /// session releases its file for `import`, a standalone chat, or
    /// another server. Returns how many were released.
    pub(crate) fn release_idle(&self) -> usize {
        let mut lives = lock(&self.inner.lives);
        let before = lives.len();
        lives.retain(|_, live| {
            let mut live = lock(live);
            if live.turn.is_open() {
                return true;
            }
            live.emit(Event::Keepalive);
            !live.subscribers.is_empty()
        });
        before - lives.len()
    }

    /// Cancel every open turn and wait up to `grace` for them to close.
    pub(crate) fn shutdown(&self, grace: Duration) {
        let lives: Vec<Arc<Mutex<Live>>> = lock(&self.inner.lives).values().cloned().collect();
        let mut cancelled_turns = 0usize;
        for live in &lives {
            let mut live = lock(live);
            if let Some(backend) = live.turn.cancel() {
                cancelled_turns += 1;
                lock(&backend).cancel();
            }
        }
        self.inner.emit_trace(
            self.inner
                .trace_event("service.shutdown")
                .with_detail(json!({"cancelled_turns": cancelled_turns})),
        );
        let deadline = self.inner.clock.now() + grace;
        while self.inner.clock.now() < deadline
            && lives.iter().any(|live| lock(live).turn.is_open())
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn existing_live(&self, id: &str) -> Option<Arc<Mutex<Live>>> {
        lock(&self.inner.lives).get(id).cloned()
    }

    fn live(&self, id: &str) -> ServiceResult<Arc<Mutex<Live>>> {
        let mut lives = lock(&self.inner.lives);
        if let Some(live) = lives.get(id) {
            return Ok(Arc::clone(live));
        }
        let session = self.inner.store.hold(id)?;
        let live = Arc::new(Mutex::new(Live::new(Recorder::resumed(
            session,
            crate::agent::Origin::Serve,
        ))));
        lives.insert(id.to_string(), Arc::clone(&live));
        Ok(live)
    }
}

impl Live {
    fn new(recorder: Recorder) -> Self {
        Self {
            recorder,
            scratch: Default::default(),
            turn: LiveTurn::Idle,
            subscribers: Vec::new(),
            recording_failure: None,
        }
    }

    fn session(&self) -> &crate::session::ReadSession {
        self.recorder
            .session()
            .expect("a live session always holds its store")
    }

    fn check_interruption(&self) -> ServiceResult<()> {
        if let Some(submission) = self.session().pending_submission() {
            return Err(ServiceError::new(
                "session",
                format!(
                    "run {} is unresolved. Inspect its effects before starting a new session",
                    submission.run_id
                ),
            ));
        }
        Ok(())
    }

    fn result_of(&self, run_id: &str) -> Option<Value> {
        if let Some(found) = self
            .recording_failure
            .as_ref()
            .filter(|doc| doc["run_id"] == run_id)
        {
            return Some(found.clone());
        }
        let session = self.session();
        if let Some(pending) = session
            .pending_submission()
            .filter(|run| run.run_id == run_id)
        {
            return Some(json!({
                "schema": 1,
                "session": session.id(),
                "run_id": run_id,
                "prompt_sha256": pending.prompt_sha256,
                "status": "failed",
                "effects": "unknown",
                "error": {
                    "kind": "session",
                    "message": "The run was interrupted before its result was recorded. Inspect its effects before starting a new session."
                },
            }));
        }
        let entry = session.find_turn(run_id)?;
        let crate::session::Kind::Turn(turn) = &entry.kind else {
            return None;
        };
        let mut doc = turn.result.clone();
        if session.submission(run_id).is_some() {
            return Some(doc);
        }
        if !doc.is_object() {
            doc = json!({});
        }
        doc["run_id"] = json!(run_id);
        doc["session"] = json!(session.id());
        doc["status"] = json!(turn.status.as_str());
        if turn.status == Status::Ok {
            doc["text"] = json!(session.answer_of(entry.seq).unwrap_or_default());
        }
        doc["prompt_sha256"] = if turn.prompt_sha256.is_empty() {
            session
                .path_to_root(entry.parent)
                .into_iter()
                .rev()
                .take_while(|prior| !matches!(prior.kind, crate::session::Kind::Turn(_)))
                .find_map(|prior| match &prior.kind {
                    crate::session::Kind::Message(message)
                        if message.role == crate::session::Role::Operator =>
                    {
                        Some(json!(crate::session::sha256_hex(message.text.as_bytes())))
                    }
                    _ => None,
                })
                .unwrap_or(Value::Null)
        } else {
            json!(turn.prompt_sha256)
        };
        Some(doc)
    }

    fn emit(&mut self, event: Event) {
        self.subscribers
            .retain(|subscriber| subscriber.try_send(event.clone()).is_ok());
    }

    fn fan_out_fresh(&mut self, session: &str) {
        for entry in self.recorder.take_fresh() {
            self.emit(Event::Entry {
                session: session.to_string(),
                entry: entry.to_json(),
            });
        }
    }
}

/// One turn, on its own thread.
struct Turn {
    service: Arc<Inner>,
    session: String,
    live: Arc<Mutex<Live>>,
    run_id: String,
    request: TurnRequest,
    selection: Selection,
    thinking: ThinkingLevel,
    backend: Arc<Mutex<HttpBackend>>,
    deadline: Option<Instant>,
    digest: String,
}

impl Turn {
    /// Runs the turn to its close. A panic on the way is a bug, and the
    /// session must not stay `conflict` for it: the turn is closed `failed`
    /// and the next `turn.submit` is accepted.
    fn run(self) {
        let live = Arc::clone(&self.live);
        let session = self.session.clone();
        let run_id = self.run_id.clone();
        let drove = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.drive()));
        if drove.is_err() {
            close_failed(&live, &session, &run_id, "the turn thread panicked");
        }
    }

    fn drive(self) {
        let _ = &self.service;
        let receiver = {
            let live = lock(&self.live);
            let mut messages = crate::session::active_messages(live.session(), None);
            messages.push(ChatMessage::new(
                TranscriptRole::Operator,
                self.request.prompt.clone(),
            ));
            lock(&self.backend).submit(ChatRequest {
                mode: self.request.mode.clone(),
                skills: self.request.skills.clone(),
                selection: self.selection.clone(),
                thinking: self.thinking,
                messages,
            })
        };
        let mut ledger = Ledger::default();
        let mut text = String::new();
        let mut usage = None;
        let mut context_window = None;
        let mut timed_out = false;
        // Set when the turn was cancelled or timed out: the engine gets
        // `CANCEL_GRACE` to report, then the turn closes without it, since a
        // request blocked on a silent server ends only at its own timeout.
        let mut closing_at: Option<Instant> = None;
        let mut probe_at = self.service.clock.now() + ASK_PROBE;
        let mut outcome: Option<Result<(), (ErrorKind, String)>> = None;
        while outcome.is_none() {
            let now = self.service.clock.now();
            if closing_at.is_some_and(|at| now >= at) {
                outcome = Some(Err((ErrorKind::Other, "cancelled".into())));
                break;
            }
            let wait = self
                .deadline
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
                    let mut live = lock(&self.live);
                    live.recorder.checkpoint();
                    live.fan_out_fresh(&self.session);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    outcome = Some(Err((
                        ErrorKind::Other,
                        "the turn ended without a result".into(),
                    )))
                }
            }
            self.settle_asks(&mut ledger, &mut probe_at);
            if closing_at.is_none() {
                let cancelled = lock(&self.live).turn.is_cancelled();
                let past_deadline = self
                    .deadline
                    .is_some_and(|deadline| self.service.clock.now() >= deadline);
                if cancelled || past_deadline {
                    timed_out = past_deadline && !cancelled;
                    lock(&self.backend).cancel();
                    closing_at = Some(self.service.clock.now() + CANCEL_GRACE);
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
            Err(_) if cancelled => (Status::Cancelled, None),
            Err(_) if timed_out => (Status::Timeout, None),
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
        if let Some(usage) = &usage {
            doc["usage"] = usage.clone();
        }
        if let Some(window) = context_window {
            doc["context_window"] = json!(window);
        }
        for (key, value) in ledger.to_json().as_object().into_iter().flatten() {
            doc[key] = value.clone();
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
        live.fan_out_fresh(&self.session);
        let _ = live.turn.close();
        live.emit(Event::Turn {
            session: self.session.clone(),
            run_id: self.run_id.clone(),
            status,
            result: doc,
        });
        self.service.emit_trace(
            self.service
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
        usage: &mut Option<Value>,
        context_window: &mut Option<u64>,
        outcome: &mut Option<Result<(), (ErrorKind, String)>>,
    ) {
        let mut live = lock(&self.live);
        match event {
            ResponseEvent::TextDelta(delta) => {
                live.recorder.text(&delta);
                live.fan_out_fresh(&self.session);
                if text.len() <= TEXT_CAP {
                    text.push_str(&delta);
                }
                live.emit(Event::Text {
                    session: self.session.clone(),
                    run_id: self.run_id.clone(),
                    delta,
                });
            }
            ResponseEvent::CommandStdout { call_id, bytes } => live.emit(Event::CommandStdout {
                session: self.session.clone(),
                run_id: self.run_id.clone(),
                call_id,
                bytes,
            }),
            ResponseEvent::CommandStarted { call_id } => {
                live.recorder.command_started(call_id);
                live.fan_out_fresh(&self.session);
            }
            ResponseEvent::ToolCallsRequested { calls, native } => {
                ledger.requested(calls.len());
                live.recorder.calls(&calls, native.as_ref());
                live.fan_out_fresh(&self.session);
            }
            ResponseEvent::ConfirmRecording(reply) => {
                let result = live.recorder.confirm();
                if result.is_err() {
                    ledger.abandon_unstarted();
                }
                reply.send(result);
            }
            ResponseEvent::ToolApprovalRequested(request) => {
                if self.request.unattended {
                    ledger.unattended(request.calls.len());
                    request
                        .reply
                        .send(vec![ToolDecision::Unattended; request.calls.len()]);
                } else {
                    let ask_id = format!("{}-{}", self.run_id, request.batch);
                    let count = request.calls.len();
                    let calls: Vec<Value> = request
                        .calls
                        .iter()
                        .map(|call| {
                            json!({
                                "call_id": call.call_id,
                                "tool": call.tool,
                                "target": call.target,
                                "detail": call.detail,
                            })
                        })
                        .collect();
                    if !live.turn.insert_ask(
                        ask_id.clone(),
                        PendingAsk {
                            reply: request.reply,
                            calls: count,
                            calls_json: calls.clone(),
                            since: self.service.clock.now(),
                        },
                    ) {
                        ledger.unattended(count);
                        return;
                    }
                    self.service.emit_trace(
                        self.service
                            .trace_event("turn.ask_opened")
                            .with_session(self.session.clone())
                            .with_run(self.run_id.clone())
                            .with_detail(json!({"ask_id": ask_id, "calls": count})),
                    );
                    // The send is the test: a subscriber whose connection
                    // ended is pruned by it, and an ask nobody heard is
                    // answered at once instead of waiting on nobody.
                    live.emit(Event::Ask {
                        session: self.session.clone(),
                        run_id: self.run_id.clone(),
                        ask_id: ask_id.clone(),
                        calls,
                    });
                    if live.subscribers.is_empty() {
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
                detail,
                elapsed,
            } => {
                ledger.returned(exit_code, record.as_deref());
                self.service.emit_trace(
                    self.service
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
                live.recorder.tool_result(
                    &call_id,
                    &tool,
                    &output,
                    &content,
                    exit_code,
                    ahi_durable::ToolPresentation::new(detail, elapsed),
                );
                if let Some(record) = record.as_deref() {
                    live.recorder.skill_load(record);
                }
                live.fan_out_fresh(&self.session);
            }
            ResponseEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cost_usd,
            } => {
                *usage = Some(json!({
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "cached_input_tokens": cached_input_tokens,
                    "cost_usd": cost_usd,
                }));
            }
            ResponseEvent::ContextWindow(window) => *context_window = Some(window),
            ResponseEvent::ToolCallReturned | ResponseEvent::Reconnecting { .. } => {}
            ResponseEvent::Completed => *outcome = Some(Ok(())),
            ResponseEvent::Failed { message, kind } => *outcome = Some(Err((kind, message))),
        }
    }
}

impl Turn {
    /// Answer `Unattended` for every ask no client will answer: all of them
    /// once the last subscriber has left, and any older than `ASK_CEILING`.
    fn settle_asks(&self, ledger: &mut Ledger, probe_at: &mut Instant) {
        let mut live = lock(&self.live);
        if live.turn.asks().is_none() {
            return;
        }
        let now = self.service.clock.now();
        if now >= *probe_at {
            live.emit(Event::Keepalive);
            *probe_at = now + ASK_PROBE;
        }
        let orphaned = live.subscribers.is_empty();
        let settled: Vec<String> = live
            .turn
            .asks()
            .into_iter()
            .flatten()
            .filter(|(_, ask)| orphaned || now.duration_since(ask.since) >= ASK_CEILING)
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

fn close_failed(live: &Arc<Mutex<Live>>, session: &str, run_id: &str, message: &str) {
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
    if let Some(submission) = live.session().submission(run_id) {
        doc["prompt_sha256"] = json!(submission.prompt_sha256);
        if let Some(skills) = submission.settings["skills"]
            .as_array()
            .filter(|skills| !skills.is_empty())
        {
            doc["requested_skills"] = json!(skills);
        }
    }
    live.recorder.finish_turn(Status::Failed, doc.clone());
    live.fan_out_fresh(session);
    if let Some(error) = live.recorder.failure() {
        doc["recording_error"] = json!(error);
        doc["error"] = json!({"kind": "session", "message": error});
        live.recording_failure = Some(doc.clone());
    }
    live.emit(Event::Turn {
        session: session.to_string(),
        run_id: run_id.to_string(),
        status: Status::Failed,
        result: doc,
    });
}

/// The result document's name for an engine failure.
pub(crate) fn error_kind_name(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Auth => "auth",
        ErrorKind::Policy => "policy",
        ErrorKind::Transport => "transport",
        ErrorKind::Protocol => "protocol",
        ErrorKind::Limit => "limit",
        ErrorKind::Other => "turn",
    }
}

struct ServiceLocalDelegator {
    service: Service,
    parent_session: String,
    parent_run: String,
    parent_mode: crate::tool_policy::ExecutionMode,
    parent_policy: crate::tool_policy::ActionPolicy,
    parent_selection: Selection,
    parent_thinking: String,
    workdir: PathBuf,
    actions: Option<PathBuf>,
}

impl crate::tools::delegate::LocalDelegator for ServiceLocalDelegator {
    fn spawn(
        &self,
        worker: &str,
        prompt: &str,
        task: Option<&str>,
        timeout_secs: u64,
    ) -> Result<crate::tools::delegate::Outcome, &'static str> {
        let started = Instant::now();
        let parent_live = self
            .service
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
                    .service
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
                self.service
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
            .service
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
            .service
            .submit_inner(&child_session, child_request, Some(child_policy))
        {
            Ok(Submitted::Running { run_id }) => {
                record.child_run = Some(run_id.clone());
                record.status = crate::session::ChildTaskStatus::Running;
                {
                    let mut parent = lock(&parent_live);
                    parent.recorder.child_task(record.clone());
                    parent.fan_out_fresh(&self.parent_session);
                }
                let service = self.service.clone();
                let parent_session = self.parent_session.clone();
                let watch_run = run_id.clone();
                std::thread::spawn(move || {
                    watch_child_turn(service, parent_session, watch_run, record, child_events);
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
    service: Service,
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
    if let Ok(parent_live) = service.live(&parent_session) {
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

/// Replay `text` to an attaching subscriber in UTF-8 chunks bounded by `TEXT_CAP`
/// so every wire frame stays well below `wire::MAX_LINE`.
fn send_text_chunks(sender: &SyncSender<Event>, session: &str, run_id: &str, mut text: &str) {
    while !text.is_empty() {
        let mut end = text.len().min(TEXT_CAP);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, rest) = text.split_at(end);
        if sender
            .try_send(Event::Text {
                session: session.to_string(),
                run_id: run_id.to_string(),
                delta: chunk.to_string(),
            })
            .is_err()
        {
            break;
        }
        text = rest;
    }
}

/// A poisoned lock means a turn thread panicked while holding it; the data
/// is still the data, and a panic is a bug to see, not a reason to hang.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicked_turn_is_closed_failed_and_the_session_takes_the_next() {
        let root = std::env::temp_dir().join(format!("ahi-service-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = Directories::single_root(&root);
        let service = Service::open(&state);
        let header = service
            .create_session(Some(&root), Some("local"), Some("vendor/model"), "off")
            .unwrap();
        let live = service.live(&header.id).unwrap();
        let events = service.subscribe(&header.id, 0).unwrap();
        let (reply, decisions) = mpsc::channel();
        {
            let mut live = lock(&live);
            live.recorder
                .begin_turn_as("r1".into(), "hello", serde_json::json!({}));
            live.turn.start(OpenTurn {
                run_id: "r1".into(),
                backend: Arc::new(Mutex::new(HttpBackend::new(state.clone(), true))),
            });
            assert!(live.turn.insert_ask(
                "r1-0".into(),
                PendingAsk {
                    reply: ApprovalReply::new(0, reply),
                    calls: 2,
                    calls_json: Vec::new(),
                    since: Instant::now(),
                },
            ));
        }
        assert_eq!(service.open_turns(), 1);

        close_failed(&live, &header.id, "r1", "the turn thread panicked");

        assert_eq!(
            decisions.recv().unwrap(),
            vec![ToolDecision::Unattended; 2],
            "the waiting ask is answered"
        );
        assert_eq!(service.open_turns(), 0);
        assert!(lock(&live).turn.asks().is_none());
        let doc = service.turn(&header.id, "r1").unwrap().unwrap();
        assert_eq!(doc["status"], "failed");
        assert_eq!(doc["error"]["kind"], "turn");
        assert_eq!(doc["error"]["message"], "the turn thread panicked");
        let info = service.session_info(&header.id).unwrap();
        assert!(info["open_run_id"].is_null());
        let mut closed = None;
        while let Ok(event) = events.try_recv() {
            if let Event::Turn { status, run_id, .. } = event {
                closed = Some((status, run_id));
            }
        }
        assert_eq!(closed, Some((Status::Failed, "r1".to_string())));
        // The record says the same to a fresh reader.
        let session = crate::session::open_store(&state).open(&header.id).unwrap();
        let entry = session.find_turn("r1").unwrap();
        let crate::session::Kind::Turn(turn) = &entry.kind else {
            panic!("a turn entry");
        };
        assert_eq!(turn.status, Status::Failed);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_idle_session_is_released_once_its_last_subscriber_is_gone() {
        let root = std::env::temp_dir().join(format!("ahi-service-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = Directories::single_root(&root);
        let service = Service::open(&state);
        let header = service
            .create_session(Some(&root), Some("local"), Some("vendor/model"), "off")
            .unwrap();
        let store = crate::session::open_store(&state);
        #[cfg(unix)]
        assert!(
            matches!(store.hold(&header.id), Err(StoreError::Conflict(_))),
            "the service holds the file"
        );
        let events = service.subscribe(&header.id, 0).unwrap();
        assert_eq!(service.release_idle(), 0, "a subscriber keeps it");
        drop(events);
        assert_eq!(service.release_idle(), 1);
        assert!(lock(&service.inner.lives).is_empty());
        drop(store.hold(&header.id).unwrap());
        // It comes back from the record when asked for again.
        let info = service.session_info(&header.id).unwrap();
        assert_eq!(info["header"]["id"], header.id);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn service_uses_injected_clock_and_emits_correlated_trace_events() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct FixedClock {
            base: Instant,
            unix: AtomicU64,
        }
        impl ahi_agent::Clock for FixedClock {
            fn now(&self) -> Instant {
                self.base
            }
            fn unix_seconds(&self) -> u64 {
                self.unix.load(Ordering::Relaxed)
            }
        }

        struct RecordingSink {
            events: Mutex<Vec<ahi_agent::TraceEvent>>,
        }
        impl ahi_agent::TraceSink for RecordingSink {
            fn emit(&self, event: ahi_agent::TraceEvent) {
                lock(&self.events).push(event);
            }
        }

        let root = std::env::temp_dir().join(format!("ahi-service-trace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = Directories::single_root(&root);
        let clock = Arc::new(FixedClock {
            base: Instant::now(),
            unix: AtomicU64::new(1_700_000_123),
        });
        let sink = Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
        });
        let service = Service::open_with_ports(
            &state,
            Arc::clone(&clock) as Arc<dyn ahi_agent::Clock>,
            Arc::clone(&sink) as Arc<dyn ahi_agent::TraceSink>,
        );
        let header = service
            .create_session(Some(&root), Some("local"), Some("vendor/model"), "low")
            .unwrap();
        clock.unix.store(1_700_000_456, Ordering::Relaxed);
        service.shutdown(Duration::from_secs(1));

        let events = lock(&sink.events).clone();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "session.created");
        assert_eq!(events[0].unix_seconds, 1_700_000_123);
        assert_eq!(events[0].session_id.as_deref(), Some(header.id.as_str()));
        assert_eq!(events[1].event, "service.shutdown");
        assert_eq!(events[1].unix_seconds, 1_700_000_456);
        assert_eq!(events[1].detail["cancelled_turns"], 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mbt_service_live_turn_refines_tla_protocol() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestRunner};
        use std::collections::BTreeSet;
        use std::sync::atomic::{AtomicU64, Ordering};

        static MBT_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

        #[derive(Debug, Clone)]
        enum SvcOp {
            StartTurn,
            RaiseAsk { calls: usize },
            AnswerAsk { idx: usize, allow: bool },
            CancelTurn,
            PanicTurn,
            CloseTurnOk,
            ChangeSettings { model_idx: u8, thinking_idx: u8 },
            Subscribe,
            Unsubscribe,
            ReleaseIdle,
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum RefPhase {
            Idle,
            Running(String),
            AwaitingAsk(String, BTreeSet<String>),
            Cancelling(String),
        }

        impl RefPhase {
            fn is_open(&self) -> bool {
                !matches!(self, Self::Idle)
            }
            fn run_id(&self) -> Option<&str> {
                match self {
                    Self::Idle => None,
                    Self::Running(r) | Self::AwaitingAsk(r, _) | Self::Cancelling(r) => Some(r),
                }
            }
        }

        let op_strategy = prop_oneof![
            3 => Just(SvcOp::StartTurn),
            3 => (1usize..=3).prop_map(|calls| SvcOp::RaiseAsk { calls }),
            3 => (0usize..4, any::<bool>()).prop_map(|(idx, allow)| SvcOp::AnswerAsk { idx, allow }),
            2 => Just(SvcOp::CancelTurn),
            1 => Just(SvcOp::PanicTurn),
            3 => Just(SvcOp::CloseTurnOk),
            2 => (0u8..3, 0u8..4).prop_map(|(model_idx, thinking_idx)| SvcOp::ChangeSettings {
                model_idx,
                thinking_idx,
            }),
            2 => Just(SvcOp::Subscribe),
            2 => Just(SvcOp::Unsubscribe),
            2 => Just(SvcOp::ReleaseIdle),
        ];

        let mut runner = TestRunner::new(Config {
            cases: 48,
            failure_persistence: None,
            ..Config::default()
        });
        runner
            .run(&prop::collection::vec(op_strategy, 1..=20), |ops| {
                let n = MBT_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let root = std::env::temp_dir()
                    .join(format!("ahi-service-mbt-{}-{n}", std::process::id()));
                let _ = std::fs::remove_dir_all(&root);
                std::fs::create_dir_all(&root).unwrap();
                let state = Directories::single_root(&root);
                let service = Service::open(&state);
                let header = service
                    .create_session(Some(&root), Some("local"), Some("vendor/m0"), "off")
                    .unwrap();
                let mut ref_phase = RefPhase::Idle;
                let mut ref_model = "vendor/m0".to_string();
                let mut ref_thinking = "off".to_string();
                let mut next_run = 1u64;
                let mut next_ask = 1u64;
                let mut subs: Vec<Receiver<Event>> = Vec::new();
                let mut ask_rxs: HashMap<String, Receiver<Vec<ToolDecision>>> = HashMap::new();

                for op in ops {
                    match op {
                        SvcOp::StartTurn => {
                            if !ref_phase.is_open() {
                                let run_id = format!("r{next_run}");
                                next_run += 1;
                                let live = service.live(&header.id).unwrap();
                                let mut live = lock(&live);
                                live.recorder.begin_turn_as(
                                    run_id.clone(),
                                    "prompt",
                                    serde_json::json!({}),
                                );
                                live.turn.start(OpenTurn {
                                    run_id: run_id.clone(),
                                    backend: Arc::new(Mutex::new(HttpBackend::new(
                                        state.clone(),
                                        true,
                                    ))),
                                });
                                ref_phase = RefPhase::Running(run_id);
                            }
                        }
                        SvcOp::RaiseAsk { calls } => {
                            let ask_id = format!("a{next_ask}");
                            next_ask += 1;
                            let (tx, rx) = mpsc::channel();
                            let live = service.live(&header.id).unwrap();
                            let inserted = lock(&live).turn.insert_ask(
                                ask_id.clone(),
                                PendingAsk {
                                    reply: ApprovalReply::new(0, tx),
                                    calls,
                                    calls_json: Vec::new(),
                                    since: Instant::now(),
                                },
                            );
                            match &mut ref_phase {
                                RefPhase::Running(run) => {
                                    prop_assert!(inserted);
                                    let mut set = BTreeSet::new();
                                    set.insert(ask_id.clone());
                                    let run = run.clone();
                                    ref_phase = RefPhase::AwaitingAsk(run, set);
                                    ask_rxs.insert(ask_id, rx);
                                }
                                RefPhase::AwaitingAsk(_, set) => {
                                    prop_assert!(inserted);
                                    set.insert(ask_id.clone());
                                    ask_rxs.insert(ask_id, rx);
                                }
                                RefPhase::Idle | RefPhase::Cancelling(_) => {
                                    // Statechart invariant: asks cannot attach to Idle or Cancelling;
                                    // the channel is immediately answered Unattended.
                                    prop_assert!(!inserted);
                                    prop_assert_eq!(
                                        rx.recv().unwrap(),
                                        vec![ToolDecision::Unattended; calls]
                                    );
                                }
                            }
                        }
                        SvcOp::AnswerAsk { idx, allow } => {
                            let target_ask = match &ref_phase {
                                RefPhase::AwaitingAsk(_, set) => {
                                    set.iter().nth(idx % set.len()).cloned()
                                }
                                _ => None,
                            };
                            if let Some(ask_id) = target_ask {
                                service.answer(&header.id, &ask_id, &[allow]).unwrap();
                                let expected = if allow {
                                    ToolDecision::Approve
                                } else {
                                    ToolDecision::Deny
                                };
                                let rx = ask_rxs.remove(&ask_id).unwrap();
                                prop_assert_eq!(rx.recv().unwrap(), vec![expected]);
                                if let RefPhase::AwaitingAsk(run, mut set) = ref_phase {
                                    set.remove(&ask_id);
                                    ref_phase = if set.is_empty() {
                                        RefPhase::Running(run)
                                    } else {
                                        RefPhase::AwaitingAsk(run, set)
                                    };
                                }
                            } else {
                                let err = service.answer(&header.id, "nonexistent", &[allow]);
                                prop_assert!(err.is_err());
                            }
                        }
                        SvcOp::CancelTurn => {
                            if let Some(run_id) = ref_phase.run_id().map(str::to_string) {
                                service.cancel(&header.id, &run_id).unwrap();
                                if let RefPhase::AwaitingAsk(_, asks) = &ref_phase {
                                    for ask_id in asks {
                                        let rx = ask_rxs.remove(ask_id).unwrap();
                                        let decisions = rx.recv().unwrap();
                                        prop_assert!(decisions
                                            .iter()
                                            .all(|d| *d == ToolDecision::Unattended));
                                    }
                                }
                                ref_phase = RefPhase::Cancelling(run_id);
                            } else {
                                prop_assert!(service.cancel(&header.id, "r999").is_err());
                            }
                        }
                        SvcOp::PanicTurn => {
                            if let Some(run_id) = ref_phase.run_id().map(str::to_string) {
                                let live = service.live(&header.id).unwrap();
                                close_failed(
                                    &live,
                                    &header.id,
                                    &run_id,
                                    "the turn thread panicked",
                                );
                                if let RefPhase::AwaitingAsk(_, asks) = &ref_phase {
                                    for ask_id in asks {
                                        let rx = ask_rxs.remove(ask_id).unwrap();
                                        let decisions = rx.recv().unwrap();
                                        prop_assert!(decisions
                                            .iter()
                                            .all(|d| *d == ToolDecision::Unattended));
                                    }
                                }
                                ref_phase = RefPhase::Idle;
                            }
                        }
                        SvcOp::CloseTurnOk => {
                            if let Some(run_id) = ref_phase.run_id().map(str::to_string) {
                                let live = service.live(&header.id).unwrap();
                                let mut live = lock(&live);
                                let drained = live.turn.close();
                                for ask in drained {
                                    ask.reply.send(vec![ToolDecision::Unattended; ask.calls]);
                                }
                                live.recorder.finish_turn(
                                    Status::Ok,
                                    json!({"status": "ok", "run_id": run_id}),
                                );
                                ask_rxs.clear();
                                ref_phase = RefPhase::Idle;
                            }
                        }
                        SvcOp::ChangeSettings {
                            model_idx,
                            thinking_idx,
                        } => {
                            let model = format!("vendor/m{model_idx}");
                            let thinking = ["off", "low", "medium", "high"][thinking_idx as usize];
                            let res = service.settings(
                                &header.id,
                                Some(("local", &model)),
                                Some(thinking),
                            );
                            if ref_phase.is_open() {
                                let is_conflict = matches!(res, Err(ref e) if e.kind == "conflict");
                                prop_assert!(is_conflict);
                            } else {
                                let updated = res.unwrap();
                                prop_assert_eq!(&updated.model, &model);
                                prop_assert_eq!(&updated.thinking, thinking);
                                ref_model = model;
                                ref_thinking = thinking.to_string();
                            }
                        }
                        SvcOp::Subscribe => {
                            let rx = service.subscribe(&header.id, 0).unwrap();
                            subs.push(rx);
                        }
                        SvcOp::Unsubscribe => {
                            let _ = subs.pop();
                        }
                        SvcOp::ReleaseIdle => {
                            let released = service.release_idle();
                            if ref_phase.is_open() || !subs.is_empty() {
                                prop_assert_eq!(released, 0);
                            }
                        }
                    }

                    // Step-by-step TLA+ refinement invariant assertions against real Service.
                    prop_assert_eq!(service.open_turns(), usize::from(ref_phase.is_open()));
                    let info = service.session_info(&header.id).unwrap();
                    prop_assert_eq!(info["open_run_id"].as_str(), ref_phase.run_id());
                    prop_assert_eq!(info["settings"]["model"].as_str(), Some(ref_model.as_str()));
                    prop_assert_eq!(
                        info["settings"]["thinking"].as_str(),
                        Some(ref_thinking.as_str())
                    );
                    let live = service.live(&header.id).unwrap();
                    let live = lock(&live);
                    match &ref_phase {
                        RefPhase::Idle => {
                            prop_assert!(!live.turn.is_open());
                            prop_assert!(live.turn.asks().is_none());
                            prop_assert!(!live.turn.is_cancelled());
                        }
                        RefPhase::Running(_) => {
                            prop_assert!(live.turn.is_open());
                            prop_assert!(live.turn.asks().is_none());
                            prop_assert!(!live.turn.is_cancelled());
                        }
                        RefPhase::AwaitingAsk(_, expected_asks) => {
                            prop_assert!(live.turn.is_open());
                            prop_assert!(!live.turn.is_cancelled());
                            let actual: BTreeSet<String> =
                                live.turn.asks().unwrap().keys().cloned().collect();
                            prop_assert_eq!(&actual, expected_asks);
                        }
                        RefPhase::Cancelling(_) => {
                            prop_assert!(live.turn.is_open());
                            prop_assert!(live.turn.is_cancelled());
                            prop_assert!(live.turn.asks().is_none());
                        }
                    }
                }

                let _ = std::fs::remove_dir_all(&root);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn subscribe_attach_replays_live_segment_and_pending_asks_and_reports_closed_turn() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("svc-attach");
        let state = Directories::single_root(dir.clone());
        let service = Service::open(&state);
        let header = service
            .create_session(Some(&dir), Some("g"), Some("m"), "off")
            .unwrap();
        let live = service.live(&header.id).unwrap();
        let (reply_tx, _reply_rx) = mpsc::channel();
        {
            let mut live = lock(&live);
            live.recorder
                .begin_turn_as("r1".into(), "check status", serde_json::json!({}));
            live.recorder.text("halfway through");
            live.turn.start(OpenTurn {
                run_id: "r1".into(),
                backend: Arc::new(Mutex::new(HttpBackend::new(state.clone(), true))),
            });
            assert!(live.turn.insert_ask(
                "r1-0".into(),
                PendingAsk {
                    reply: ApprovalReply::new(0, reply_tx),
                    calls: 1,
                    calls_json: vec![json!({
                        "call_id": "c1",
                        "tool": "run_command",
                        "target": ".",
                        "detail": "cargo test"
                    })],
                    since: Instant::now(),
                },
            ));
        }

        let (rx, reply) = service.subscribe_attach(&header.id, "r1").unwrap();
        assert_eq!(reply["attached"], json!(true));
        assert_eq!(reply["open"], json!(true));
        assert_eq!(reply["snapshot_tip"], json!(1));
        assert!(reply["active_parent"].is_null());

        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Event::Text {
                session,
                run_id,
                delta,
            } => {
                assert_eq!(session, header.id);
                assert_eq!(run_id, "r1");
                assert_eq!(delta, "halfway through");
            }
            other => panic!("expected replayed Event::Text, got {other:?}"),
        }
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Event::Ask {
                session,
                run_id,
                ask_id,
                calls,
            } => {
                assert_eq!(session, header.id);
                assert_eq!(run_id, "r1");
                assert_eq!(ask_id, "r1-0");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["tool"], json!("run_command"));
            }
            other => panic!("expected replayed Event::Ask, got {other:?}"),
        }

        // Once the turn closes, subscribe_attach reports open=false without stale replays.
        close_failed(&live, &header.id, "r1", "the turn thread panicked");
        let (rx2, reply2) = service.subscribe_attach(&header.id, "r1").unwrap();
        assert_eq!(reply2["attached"], json!(true));
        assert_eq!(reply2["open"], json!(false));
        assert!(rx2.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
