//! Session ownership and execution shared by direct callers and the session protocol.

mod admission;
mod chat;
mod children;
pub(crate) use chat::ChatSession;
mod observation;
#[cfg(test)]
mod tests;
mod turn;

pub(crate) use admission::{Submitted, TurnRequest, MAX_TIMEOUT_SECS};
use children::ChildLauncher;
pub(crate) use observation::Event;
use turn::{close_failed, Turn};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::backend::{
    completion_backend, ApprovalReply, BackendConfig, Caller, ChatRequest, CompletionBackend,
    ProposedAction, ResponseEvent, Selection, ToolDecision,
};
use crate::agent::message::{ChatMessage, TranscriptRole};
use crate::agent::ThinkingLevel;
use crate::directories::Directories;
use crate::error::ErrorKind;
use crate::session::recorder::Recorder;
use crate::session::{Header, Settings, Status, Store, StoreError};
use ahi_durable::Ledger;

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

/// Why a request was refused. `kind` is one of the result document's
/// error kinds plus `not_found` and `conflict`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeError {
    pub(crate) kind: &'static str,
    pub(crate) message: String,
}

impl RuntimeError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<StoreError> for RuntimeError {
    fn from(err: StoreError) -> Self {
        let kind = match err {
            StoreError::NotFound(_) => "not_found",
            StoreError::Conflict(_) => "conflict",
            _ => "session",
        };
        Self::new(kind, err.to_string())
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) type RuntimeResult<T> = Result<T, RuntimeError>;

#[derive(Clone)]
pub(crate) struct Runtime {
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
enum Delivery {
    Exec(mpsc::Sender<Progress>),
    Chat(mpsc::Sender<ResponseEvent>, Option<Vec<ChatMessage>>),
}

struct Live {
    delegation_revoked: bool,
    chat: Option<mpsc::Sender<ResponseEvent>>,
    task_updates: Option<mpsc::Sender<crate::session::ChildTask>>,
    grants: crate::tool_policy::grants::SessionGrants,
    grant_scope: Option<(
        crate::tool_policy::ActionPolicy,
        crate::tool_policy::ExecutionMode,
        PathBuf,
    )>,
    progress: Option<mpsc::Sender<Progress>>,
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
    fn cancel(&mut self) -> Option<BackendHandle> {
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

type BackendHandle = Arc<Mutex<Box<dyn CompletionBackend + Send>>>;

struct OpenTurn {
    run_id: String,
    backend: BackendHandle,
}

/// An `ask` a client has not answered yet.
struct PendingAsk {
    reply: ApprovalReply,
    calls: usize,
    calls_json: Vec<Value>,
    since: Instant,
}

impl Runtime {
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
    ) -> RuntimeResult<Header> {
        if ThinkingLevel::parse(thinking).is_none() {
            return Err(RuntimeError::new(
                "usage",
                format!("unknown thinking level `{thinking}`"),
            ));
        }
        let cwd = match cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => std::env::current_dir().map_err(|err| {
                RuntimeError::new("config", format!("no working directory: {err}"))
            })?,
        };
        let (gateway, model) = match (gateway, model) {
            (Some(gateway), Some(model)) => (gateway.to_string(), model.to_string()),
            _ => {
                let saved = crate::agent::saved_selection(&self.inner.state).ok_or_else(|| {
                    RuntimeError::new(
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

    /// Change the session's model or thinking level between turns.
    pub(crate) fn settings(
        &self,
        id: &str,
        gateway_model: Option<(&str, &str)>,
        thinking: Option<&str>,
    ) -> RuntimeResult<Settings> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        if live.turn.is_open() {
            return Err(RuntimeError::new(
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
                return Err(RuntimeError::new(
                    "usage",
                    format!("unknown thinking level `{level}`"),
                ));
            }
            live.recorder.thinking_changed(level);
        }
        if let Some(error) = live.recorder.failure() {
            return Err(RuntimeError::new("session", error.to_owned()));
        }
        live.fan_out_fresh(id);
        Ok(live.session().settings())
    }

    /// The result document of a closed turn, or `None` while it runs.
    pub(crate) fn turn(&self, id: &str, run_id: &str) -> RuntimeResult<Option<Value>> {
        let live = self.live(id)?;
        let live = lock(&live);
        if live.turn.is_run_open(run_id) {
            return Ok(None);
        }
        live.result_of(run_id).map(Some).ok_or_else(|| {
            RuntimeError::new("not_found", format!("no turn {run_id} on session {id}"))
        })
    }

    /// Stop the running turn. It closes as `cancelled`.
    pub(crate) fn cancel(&self, id: &str, run_id: &str) -> RuntimeResult<()> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        if !live.turn.is_run_open(run_id) {
            return Err(RuntimeError::new(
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
    pub(crate) fn answer(&self, id: &str, ask_id: &str, allow: &[bool]) -> RuntimeResult<()> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        let Some(ask) = live.turn.take_ask(ask_id) else {
            return Err(RuntimeError::new(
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

    pub(crate) fn inspect<T>(
        &self,
        id: &str,
        read: impl FnOnce(&crate::session::ReadSession, Option<&str>) -> T,
    ) -> RuntimeResult<T> {
        if let Some(live) = self.existing_live(id) {
            let live = lock(&live);
            Ok(read(live.session(), live.turn.open_run_id()))
        } else {
            Ok(read(&self.inner.store.open(id)?, None))
        }
    }

    pub(crate) fn summaries(&self) -> RuntimeResult<Vec<ahi_durable::Summary>> {
        Ok(self.inner.store.list()?.0)
    }

    fn existing_live(&self, id: &str) -> Option<Arc<Mutex<Live>>> {
        lock(&self.inner.lives).get(id).cloned()
    }

    fn live(&self, id: &str) -> RuntimeResult<Arc<Mutex<Live>>> {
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
            progress: None,
            delegation_revoked: false,
            chat: None,
            task_updates: None,
            grants: Default::default(),
            grant_scope: None,
            recording_failure: None,
        }
    }

    fn session(&self) -> &crate::session::ReadSession {
        self.recorder
            .session()
            .expect("a live session always holds its store")
    }

    fn check_interruption(&self) -> RuntimeResult<()> {
        if let Some(submission) = self.session().pending_submission() {
            return Err(RuntimeError::new(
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

    fn finish(&mut self, session: &str, run_id: &str, status: Status, result: Value) {
        if let Some(chat) = self.chat.take() {
            let _ = chat.send(chat::completion(&result));
        } else if let Some(progress) = self.progress.take() {
            let _ = progress.send(Progress::Finished(result));
        } else {
            self.emit(Event::Turn {
                session: session.to_owned(),
                run_id: run_id.to_owned(),
                status,
                result,
            });
        }
    }

    fn emit(&mut self, event: Event) {
        self.subscribers
            .retain(|subscriber| subscriber.try_send(event.clone()).is_ok());
    }

    fn fan_out_fresh(&mut self, session: &str) {
        let entries = self.recorder.take_fresh();
        for entry in entries {
            if let (Some(updates), crate::session::Kind::ChildTask(task)) =
                (&self.task_updates, &entry.kind)
            {
                let _ = updates.send(task.clone());
            }
            if self.subscribers.is_empty() {
                continue;
            }
            let event = Event::Entry {
                session: session.to_owned(),
                entry: entry.to_json(),
            };
            self.subscribers
                .retain(|subscriber| subscriber.try_send(event.clone()).is_ok());
        }
    }
}

/// A poisoned lock means a turn thread panicked while holding it; the data
/// is still the data, and a panic is a bug to see, not a reason to hang.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) enum Progress {
    Tool {
        name: String,
        preview: String,
        exit_code: i32,
    },
    Approval {
        ask_id: String,
        calls: Vec<ProposedAction>,
    },
    Finished(Value),
}

pub(crate) enum Execution {
    Running {
        session: String,
        run_id: String,
        progress: Receiver<Progress>,
    },
    Replayed(Value),
}

impl Runtime {
    pub(crate) fn execute(
        &self,
        session: Option<&str>,
        selection: &Selection,
        request: TurnRequest,
    ) -> RuntimeResult<Execution> {
        let id = match session {
            Some(id) => id.to_owned(),
            None => {
                request.validate()?;
                self.create_session(
                    request.workdir.as_deref(),
                    Some(&selection.gateway),
                    Some(&selection.model),
                    request.thinking.as_deref().unwrap_or("off"),
                )?
                .id
            }
        };
        let (sender, progress) = mpsc::channel();
        match self.submit_inner(
            &id,
            request,
            None,
            Some((selection, Delivery::Exec(sender))),
        )? {
            Submitted::Replayed(result) => Ok(Execution::Replayed(result)),
            Submitted::Running { run_id } => Ok(Execution::Running {
                session: id,
                run_id,
                progress,
            }),
        }
    }
}
