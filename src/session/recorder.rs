//! Recording a conversation as it happens.
//!
//! The screen owns one of these for its lifetime. The session is created at
//! the first turn, so a chat that is opened and closed again leaves nothing
//! behind; `/clear` starts a new one at the next turn. Every step is
//! appended when it happens: the operator's message before the request,
//! each assistant message with its calls before the tools run, each tool
//! result after, and a `turn` line that closes the branch, also when the
//! turn is cancelled. A write failure stops the recorded turn and prevents
//! further execution in the damaged session.

use std::path::Path;
use std::time::{Duration, Instant};

// Bound both time at risk and individual writes, without journaling tokens.
const CHECKPOINT_INTERVAL: Duration = Duration::from_millis(500);
const CHECKPOINT_BYTES: usize = 8 * 1024;

use ahi_durable::Submission;
use serde_json::{json, Value};

use super::{HeldSession, Kind, ReadSession, Role, Status, Store, StoredMessage, Turn};
use crate::agent::backend::Selection;
use crate::agent::{NativeReplay, Origin, ToolPayload};
use crate::tools::ToolCall;

/// Write-failure lifecycle of a `Recorder`: either healthy, failed and not yet
/// surfaced to the operator, or already surfaced once.
enum RecordFailure {
    None,
    Pending(String),
    Reported(String),
}

impl RecordFailure {
    fn is_failed(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn message(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Pending(msg) | Self::Reported(msg) => Some(msg.as_str()),
        }
    }

    fn take_once(&mut self) -> Option<String> {
        match std::mem::replace(self, Self::None) {
            Self::None => None,
            Self::Pending(msg) => {
                *self = Self::Reported(msg.clone());
                Some(msg)
            }
            Self::Reported(msg) => {
                *self = Self::Reported(msg);
                None
            }
        }
    }
}

pub(crate) struct Recorder {
    /// Named in every `turn` result.
    origin: Origin,
    state: RecorderState,
}

/// Lifecycle statechart of a `Recorder`:
/// - `Disabled`: `--no-history`; never opens or writes a session.
/// - `Deferred`: enabled, waiting for the first turn to create a session file.
/// - `Attached`: holds an exclusive session lock and optional active turn state.
enum RecorderState {
    Disabled,
    Deferred { failure: RecordFailure },
    Attached(Box<AttachedSession>),
}

struct AttachedSession {
    session: HeldSession,
    /// Where the next entry hangs.
    parent: Option<u64>,
    /// Next entry to publish to service subscribers. Standalone TUI sessions
    /// do not need a second in-memory copy of the journal.
    published: usize,
    /// Active turn buffering assistant text and checkpoints. Dropping this
    /// clears `segment`, `checkpointed`, and `checkpoint_due` automatically.
    turn: Option<ActiveRecordTurn>,
    failure: RecordFailure,
}

struct ActiveRecordTurn {
    run_id: String,
    attempts: u64,
    prompt_sha256: String,
    /// Assistant text since the last tool round.
    segment: String,
    checkpointed: usize,
    checkpoint_due: Option<Instant>,
}

impl ActiveRecordTurn {
    fn new(run_id: String, prompt_sha256: String) -> Self {
        Self {
            run_id,
            attempts: 0,
            prompt_sha256,
            segment: String::new(),
            checkpointed: 0,
            checkpoint_due: None,
        }
    }

    fn take_segment(&mut self) -> String {
        self.checkpointed = 0;
        self.checkpoint_due = None;
        std::mem::take(&mut self.segment)
    }
}

impl AttachedSession {
    fn record(&mut self, kind: Kind) {
        self.record_batch(vec![kind]);
    }

    fn record_batch(&mut self, kinds: Vec<Kind>) {
        if self.failure.is_failed() {
            return;
        }
        match super::append_now(&mut self.session, self.parent, kinds) {
            Ok(entries) => {
                self.parent = entries.last().map(|entry| entry.seq);
            }
            Err(err) => self.failure = RecordFailure::Pending(err.to_string()),
        }
    }

    /// Record a session-wide entry off `active_parent()` without moving
    /// `self.parent`, so background worker updates never splice into an
    /// active parent turn's branch chain.
    fn record_detached(&mut self, kind: Kind) {
        if self.failure.is_failed() {
            return;
        }
        let anchor = self.session.active_parent();
        if let Err(err) = super::append_now(&mut self.session, anchor, vec![kind]) {
            self.failure = RecordFailure::Pending(err.to_string());
        }
    }
}

impl Recorder {
    /// Records into the store from the first turn on; `enabled = false` is
    /// `--no-history`.
    pub(crate) fn new(enabled: bool, origin: Origin) -> Self {
        Self {
            origin,
            state: if enabled {
                RecorderState::Deferred {
                    failure: RecordFailure::None,
                }
            } else {
                RecorderState::Disabled
            },
        }
    }

    /// Continues an existing session: new turns hang off its active parent.
    pub(crate) fn resumed(session: HeldSession, origin: Origin) -> Self {
        let parent = session.active_parent();
        let published = session.entries().len();
        Self {
            origin,
            state: RecorderState::Attached(Box::new(AttachedSession {
                session,
                parent,
                published,
                turn: None,
                failure: RecordFailure::None,
            })),
        }
    }

    fn attached(&self) -> Option<&AttachedSession> {
        match &self.state {
            RecorderState::Attached(attached) => Some(attached),
            RecorderState::Disabled | RecorderState::Deferred { .. } => None,
        }
    }

    fn attached_mut(&mut self) -> Option<&mut AttachedSession> {
        match &mut self.state {
            RecorderState::Attached(attached) => Some(attached),
            RecorderState::Disabled | RecorderState::Deferred { .. } => None,
        }
    }

    /// The session being written, once it exists.
    pub(crate) fn session_id(&self) -> Option<&str> {
        self.attached().map(|a| a.session.id())
    }

    /// The session being written, for readers that share the recorder.
    pub(crate) fn session(&self) -> Option<&ReadSession> {
        self.attached().map(|a| &*a.session)
    }

    /// Un-flushed assistant text accumulated in the active turn's current segment.
    pub(crate) fn current_segment(&self) -> &str {
        self.attached()
            .and_then(|a| a.turn.as_ref())
            .map_or("", |turn| turn.segment.as_str())
    }

    pub(crate) fn take_fresh(&mut self) -> &[super::Entry] {
        let Some(attached) = self.attached_mut() else {
            return &[];
        };
        let entries = attached.session.entries();
        let start = std::mem::replace(&mut attached.published, entries.len());
        &entries[start..]
    }

    /// `/clear`: the next turn starts a new session.
    pub(crate) fn reset(&mut self) {
        if !matches!(self.state, RecorderState::Disabled) {
            self.state = RecorderState::Deferred {
                failure: RecordFailure::None,
            };
        }
    }

    /// The first write failure, once. The screen shows it as an alert.
    pub(crate) fn take_failure(&mut self) -> Option<String> {
        match &mut self.state {
            RecorderState::Disabled => None,
            RecorderState::Deferred { failure } => failure.take_once(),
            RecorderState::Attached(attached) => attached.failure.take_once(),
        }
    }

    pub(crate) fn failure(&self) -> Option<&str> {
        match &self.state {
            RecorderState::Disabled => None,
            RecorderState::Deferred { failure } => failure.message(),
            RecorderState::Attached(attached) => attached.failure.message(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        !matches!(self.state, RecorderState::Disabled)
    }

    pub(crate) fn confirm(&mut self) -> Result<(), String> {
        if let Some(problem) = self.failure() {
            return Err(problem.to_owned());
        }
        let attached = self
            .attached_mut()
            .filter(|a| a.turn.is_some())
            .ok_or_else(|| "no active recorded turn".to_owned())?;
        attached.session.sync_data().map_err(|error| {
            let message = error.to_string();
            attached.failure = RecordFailure::Pending(message.clone());
            message
        })
    }

    /// The operator sent `prompt`: open the session when this is its first
    /// turn, then put the message on disk before the request goes out.
    pub(crate) fn begin_turn(
        &mut self,
        store: &Store,
        cwd: &Path,
        selection: &Selection,
        thinking: &str,
        prompt: &str,
        mut settings: Value,
    ) {
        self.ensure_session(store, cwd, selection, thinking);
        settings["origin"] = json!(self.origin);
        settings["workdir"] = json!(cwd.display().to_string());
        settings["gateway"] = json!(selection.gateway);
        settings["model"] = json!(selection.model);
        settings["thinking"] = json!(thinking);
        self.begin_turn_as(super::run_id(), prompt, settings);
    }

    pub(crate) fn ensure_session(
        &mut self,
        store: &Store,
        cwd: &Path,
        selection: &Selection,
        thinking: &str,
    ) {
        let RecorderState::Deferred { failure } = &mut self.state else {
            return;
        };
        if failure.is_failed() {
            return;
        }
        let header = super::new_header(
            &cwd.display().to_string(),
            &selection.gateway,
            &selection.model,
            thinking,
        );
        match store.create(header) {
            Ok(session) => {
                self.state = RecorderState::Attached(Box::new(AttachedSession {
                    session,
                    parent: None,
                    published: 0,
                    turn: None,
                    failure: RecordFailure::None,
                }));
            }
            Err(err) => *failure = RecordFailure::Pending(err.to_string()),
        }
    }

    /// Open a turn with a caller's run id on a session that already exists.
    /// Nothing is written when there is no session or recording stopped.
    pub(crate) fn begin_turn_as(&mut self, run_id: String, prompt: &str, settings: Value) {
        let Some(attached) = self.attached_mut() else {
            return;
        };
        if attached.failure.is_failed() {
            return;
        }
        if let Some(pending) = attached.session.pending_submission() {
            attached.failure = RecordFailure::Pending(format!(
                "run {} is unresolved. Inspect its effects before starting a new session",
                pending.run_id
            ));
            return;
        }
        let prompt_sha256 = super::sha256_hex(prompt.as_bytes());
        let submission = Submission {
            run_id: run_id.clone(),
            prompt_sha256: prompt_sha256.clone(),
            settings,
        };
        match attached.session.submit_at(
            attached.parent,
            crate::util::rfc3339::now(),
            submission,
            prompt.to_owned(),
        ) {
            Ok(entries) => {
                attached.parent = entries.last().map(|entry| entry.seq);
                attached.turn = Some(ActiveRecordTurn::new(run_id, prompt_sha256));
            }
            Err(err) => attached.failure = RecordFailure::Pending(err.to_string()),
        }
    }

    pub(crate) fn text(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Some(turn) = self.attached_mut().and_then(|a| a.turn.as_mut()) {
            turn.segment.push_str(delta);
            turn.checkpoint_due
                .get_or_insert_with(|| Instant::now() + CHECKPOINT_INTERVAL);
            self.checkpoint();
        }
    }

    pub(crate) fn checkpoint(&mut self) {
        let Some(attached) = self.attached_mut() else {
            return;
        };
        if attached.failure.is_failed() {
            return;
        }
        loop {
            let next_delta = {
                let Some(turn) = attached.turn.as_mut() else {
                    break;
                };
                if turn.checkpointed >= turn.segment.len() {
                    break;
                }
                let pending = &turn.segment[turn.checkpointed..];
                if pending.len() < CHECKPOINT_BYTES
                    && !turn.checkpoint_due.is_some_and(|at| Instant::now() >= at)
                {
                    break;
                }
                let mut end = CHECKPOINT_BYTES.min(pending.len());
                while !pending.is_char_boundary(end) {
                    end -= 1;
                }
                let delta = pending[..end].to_owned();
                turn.checkpointed += end;
                turn.checkpoint_due = (turn.checkpointed < turn.segment.len())
                    .then(|| Instant::now() + CHECKPOINT_INTERVAL);
                delta
            };
            attached.record(Kind::TextCheckpoint { delta: next_delta });
            if attached.failure.is_failed() {
                break;
            }
        }
    }

    pub(crate) fn provider_attempt(&mut self) -> Result<(), String> {
        let attached = self.attached_mut().ok_or("no recorded session")?;
        let turn = attached.turn.as_mut().ok_or("no recorded turn")?;
        turn.attempts += 1;
        let entry = Kind::ProviderAttempt {
            run_id: turn.run_id.clone(),
            attempt: turn.attempts,
        };
        attached.record(entry);
        self.confirm()
    }

    pub(crate) fn command_started(&mut self, call_id: String) {
        if let Some(attached) = self.attached_mut().filter(|a| a.turn.is_some()) {
            attached.record(Kind::CommandStarted { call_id });
        }
    }

    /// The assistant asked for tools: its message is on disk before any runs.
    pub(crate) fn calls(&mut self, calls: &[ToolCall], native: Option<&NativeReplay>) {
        let Some(attached) = self.attached_mut() else {
            return;
        };
        let Some(turn) = attached.turn.as_mut() else {
            return;
        };
        let text = turn.take_segment();
        attached.record(Kind::Message(StoredMessage {
            role: Role::Assistant,
            text,
            tool: Some(
                ToolPayload::Calls {
                    calls: calls.to_vec(),
                    native: native.cloned(),
                }
                .into(),
            ),
            presentation: None,
        }));
    }

    pub(crate) fn tool_result(
        &mut self,
        call_id: &str,
        name: &str,
        output: &str,
        content: &str,
        exit_code: i32,
        presentation: ahi_durable::ToolPresentation,
    ) {
        if let Some(attached) = self.attached_mut().filter(|a| a.turn.is_some()) {
            attached.record(Kind::Message(StoredMessage {
                role: Role::Tool { exit_code },
                text: output.to_string(),
                tool: Some(super::StoredToolPayload::Result {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    content: content.to_string(),
                }),
                presentation: Some(presentation),
            }));
        }
    }

    /// Whether the session has reached its size budget, so the next turn is
    /// refused before anything is sent.
    pub(crate) fn over_budget(&self) -> bool {
        self.attached().is_some_and(|a| a.session.over_budget())
    }

    /// The model read a skill; written after the tool result it accompanies.
    pub(crate) fn skill_load(&mut self, record: &ahi_durable::ToolRecord) {
        let Some(attached) = self.attached_mut().filter(|a| a.turn.is_some()) else {
            return;
        };
        if let ahi_durable::ToolRecord::Skill {
            name,
            root,
            file,
            outcome,
            sha256,
            bytes,
        } = record
        {
            if outcome != "ok" {
                return;
            }
            attached.record(Kind::SkillLoad {
                name: name.clone(),
                root: root.clone(),
                file: file.clone(),
                sha256: sha256.clone(),
                bytes: *bytes,
            });
        }
    }

    /// The turn completed.
    pub(crate) fn end_turn(&mut self) {
        self.close(
            Status::Ok,
            json!({"status": "ok", "origin": self.origin.as_str()}),
        );
    }

    /// The turn failed with an error of `kind`.
    pub(crate) fn fail_turn(&mut self, kind: &str, message: &str) {
        self.close(
            Status::Failed,
            json!({"status": "failed", "origin": self.origin.as_str(), "error": {"kind": kind, "message": message}}),
        );
    }

    /// The operator cancelled the turn. The partial reply, if any, is kept
    /// as an assistant message so the branch shows what was said.
    pub(crate) fn cancel_turn(&mut self) {
        self.close(
            Status::Cancelled,
            json!({"status": "cancelled", "origin": self.origin.as_str()}),
        );
    }

    /// The turn ended with the exact document returned to the caller.
    pub(crate) fn finish_turn(&mut self, status: Status, result: serde_json::Value) {
        self.close(status, result);
    }

    fn close(&mut self, status: Status, result: serde_json::Value) {
        let Some(attached) = self.attached_mut() else {
            return;
        };
        let Some(open) = attached.turn.take() else {
            return;
        };
        let mut entries = Vec::with_capacity(2);
        if !open.segment.is_empty() {
            entries.push(Kind::Message(StoredMessage {
                role: Role::Assistant,
                text: open.segment,
                tool: None,
                presentation: None,
            }));
        }
        entries.push(Kind::Turn(Turn {
            run_id: open.run_id,
            status,
            prompt_sha256: open.prompt_sha256,
            result,
        }));
        attached.record_batch(entries);
        attached.parent = attached.session.active_parent();
    }

    /// `/model`: recorded on the active path so a resume knows what to use.
    pub(crate) fn model_changed(&mut self, selection: &Selection) {
        self.announce(Kind::ModelChange {
            gateway: selection.gateway.clone(),
            model: selection.model.clone(),
        });
    }

    /// `/thinking`.
    pub(crate) fn thinking_changed(&mut self, level: &str) {
        self.announce(Kind::ThinkingChange {
            level: level.to_string(),
        });
    }

    /// Durable child-task lifecycle update attached to this parent session
    /// without altering the active turn's conversation branch.
    pub(crate) fn child_task(&mut self, task: super::ChildTask) {
        if let Some(attached) = self.attached_mut() {
            attached.record_detached(Kind::ChildTask(task));
        }
    }

    /// A change outside a turn: written now when the session exists; before
    /// the first turn the header already carries the active model and thinking
    /// level.
    fn announce(&mut self, kind: Kind) {
        if let Some(attached) = self.attached_mut() {
            attached.record(kind);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directories::Directories;
    use serde_json::Map;

    fn selection(model: &str) -> Selection {
        Selection {
            gateway: "local".into(),
            model: model.into(),
        }
    }

    fn kinds(session: &ReadSession) -> Vec<String> {
        session
            .entries()
            .iter()
            .map(|entry| match &entry.kind {
                Kind::Message(StoredMessage { role, text, .. }) => format!("{role:?} {text}"),
                Kind::Turn(turn) => format!("turn:{}", turn.status.as_str()),
                Kind::ModelChange { model, .. } => format!("model:{model}"),
                Kind::ThinkingChange { level } => format!("thinking:{level}"),
                Kind::SkillLoad { name, .. } => format!("skill:{name}"),
                Kind::ChildTask(task) => {
                    format!("child_task:{}:{}", task.task_id, task.status.as_str())
                }
                Kind::TextCheckpoint { delta } => format!("checkpoint:{delta}"),
                Kind::ProviderAttempt { attempt, .. } => format!("provider:{attempt}"),
                Kind::CommandStarted { call_id } => format!("started:{call_id}"),
                Kind::Unknown(value) => format!("unknown:{}", value["type"]),
            })
            .collect()
    }

    #[test]
    fn checkpoint_bytes_cross_unicode_without_duplicating_the_final_message() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("checkpoint");
        let state = Directories::single_root(dir.join("state"));
        let store = crate::session::open_store(&state);
        let mut recorder = Recorder::new(true, Origin::Tui);
        recorder.begin_turn(
            &store,
            &dir,
            &selection("m"),
            "off",
            "write",
            serde_json::json!({}),
        );
        let prefix = "x".repeat(CHECKPOINT_BYTES - 1);
        recorder.text(&format!("{prefix}界"));
        let id = recorder.session_id().unwrap().to_string();
        let pending = store.open(&id).unwrap();
        assert!(pending.partial_notice().unwrap().ends_with(&prefix));
        assert!(crate::session::active_messages(&pending, None).is_empty());
        recorder.text(" final-marker");
        recorder.end_turn();
        let session = store.open(&id).unwrap();
        let messages = crate::session::active_messages(&session, None);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].text, format!("{prefix}界 final-marker"));
        assert!(session.partial_notice().is_none());
        let shown = crate::session::commands::show(&state, &id, false, None).unwrap();
        assert_eq!(shown.matches(&prefix).count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn child_task_records_detached_without_splicing_active_turn_and_renders_in_session_cli() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("child-lineage-cli");
        let state = Directories::single_root(dir.join("state"));
        let store = crate::session::open_store(&state);

        // Parent session completes Turn 1, starts Turn 2, records a detached
        // ChildTask mid-turn, then completes Turn 2 cleanly.
        let mut recorder = Recorder::new(true, Origin::Serve);
        recorder.begin_turn(
            &store,
            &dir,
            &selection("m"),
            "off",
            "parent 1",
            serde_json::json!({}),
        );
        recorder.text("parent reply 1");
        recorder.end_turn();
        let parent_id = recorder.session_id().unwrap().to_string();

        // Create a real child session linked back to parent_id.
        let child_header = crate::session::new_child_header(
            &dir.display().to_string(),
            "local",
            "m",
            "off",
            crate::session::ChildLineage {
                parent_session: parent_id.clone(),
                parent_run: Some("pr2".into()),
                label: Some("reviewer".into()),
            },
        );
        let child_id = child_header.id.clone();
        let _child_held = store.create(child_header).unwrap();
        drop(_child_held);

        recorder.begin_turn_as("pr2".into(), "parent 2", serde_json::json!({}));
        recorder.child_task(crate::session::ChildTask {
            task_id: "t1".into(),
            label: "reviewer".into(),
            summary: "audit diff".into(),
            child_session: child_id.clone(),
            child_run: Some("cr1".into()),
            connector: None,
            status: crate::session::ChildTaskStatus::Running,
            effects: None,
            detail: None,
        });
        recorder.text("parent reply 2");
        recorder.end_turn();
        recorder.child_task(crate::session::ChildTask {
            task_id: "t1".into(),
            label: "reviewer".into(),
            summary: "audit diff".into(),
            child_session: child_id.clone(),
            child_run: Some("cr1".into()),
            connector: None,
            status: crate::session::ChildTaskStatus::Ok,
            effects: Some("none".into()),
            detail: None,
        });

        let parent = store.open(&parent_id).unwrap();
        // Inference replay contains only the 4 conversation messages (never ChildTask).
        assert_eq!(crate::session::active_messages(&parent, None).len(), 4);
        // Display messages include the folded Ok task card once.
        let display = crate::session::display_messages(&parent);
        let task_lines: Vec<&str> = display
            .iter()
            .filter(|m| m.text.contains("worker [reviewer]"))
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(task_lines.len(), 1);
        assert!(task_lines[0].contains("ok"));
        assert!(task_lines[0].contains(&child_id));

        // `ahi session list` shows child lineage; `ahi session show` renders both.
        let (listed, skipped) = crate::session::commands::list(&state, false).unwrap();
        assert!(skipped.is_empty());
        assert!(listed.contains(&format!("[child of {} (reviewer)]", &parent_id[..8])));
        let shown_child = crate::session::commands::show(&state, &child_id, false, None).unwrap();
        assert!(shown_child.contains(&format!("parent {parent_id} (run pr2, reviewer)")));
        let shown_parent = crate::session::commands::show(&state, &parent_id, false, None).unwrap();
        assert!(shown_parent.contains(&format!("worker [reviewer] ok — session {child_id}")));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_chat_turn_is_recorded_step_by_step_and_a_clear_starts_a_new_session() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("recorder");
        let store = crate::session::open_store(&Directories::single_root(dir.join("state")));
        let mut recorder = Recorder::new(true, Origin::Tui);
        // Announcements before the first turn add nothing: the header says so.
        recorder.thinking_changed("low");
        assert!(recorder.session_id().is_none());
        recorder.begin_turn(
            &store,
            &dir,
            &selection("m"),
            "low",
            "q1",
            serde_json::json!({}),
        );
        recorder.text("read");
        recorder.text("ing");
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: Map::new(),
        };
        recorder.calls(&[call], None);
        recorder.tool_result(
            "c1",
            "read_file",
            "read_file a.rs\nfn a",
            "fn a",
            0,
            ahi_durable::ToolPresentation::new(None, std::time::Duration::ZERO),
        );
        recorder.text("done");
        recorder.end_turn();
        recorder.model_changed(&selection("m2"));
        recorder.begin_turn(
            &store,
            &dir,
            &selection("m2"),
            "low",
            "q2",
            serde_json::json!({}),
        );
        recorder.fail_turn("transport", "down");
        recorder.begin_turn(
            &store,
            &dir,
            &selection("m2"),
            "low",
            "q3",
            serde_json::json!({}),
        );
        recorder.text("half");
        recorder.cancel_turn();
        assert!(recorder.take_failure().is_none());

        let id = recorder.session_id().unwrap().to_string();
        let session = store.open(&id).unwrap();
        assert_eq!(
            kinds(&session),
            [
                "Operator q1",
                "Assistant reading",
                "Tool { exit_code: 0 } read_file a.rs\nfn a",
                "Assistant done",
                "turn:ok",
                "model:m2",
                "Operator q2",
                "turn:failed",
                "Operator q3",
                "Assistant half",
                "turn:cancelled",
            ]
        );
        assert_eq!(session.header().thinking, "low");
        let Kind::Turn(failed) = &session.entries()[7].kind else {
            panic!()
        };
        assert_eq!(failed.result["error"]["kind"], "transport");
        assert_eq!(failed.result["origin"], "tui");
        // Both later branches hang off the success and neither is active.
        assert_eq!(session.entries()[5].parent, Some(5));
        assert_eq!(
            session.entries()[8].parent,
            Some(5),
            "the next turn skips the failed branch"
        );
        assert_eq!(session.active_parent(), Some(5));
        assert_eq!(
            session.settings().model,
            "m2",
            "the model change is on the active path"
        );

        recorder.reset();
        recorder.begin_turn(
            &store,
            &dir,
            &selection("m2"),
            "off",
            "fresh",
            serde_json::json!({}),
        );
        recorder.end_turn();
        assert_ne!(recorder.session_id(), Some(id.as_str()), "a new session");
        assert_eq!(store.list().unwrap().0.len(), 2);

        let mut off = Recorder::new(false, Origin::Tui);
        off.begin_turn(&store, &dir, &selection("m"), "off", "never", json!({}));
        off.end_turn();
        assert_eq!(store.list().unwrap().0.len(), 2);

        let mut resumed = Recorder::resumed(store.hold(&id).unwrap(), Origin::Tui);
        resumed.begin_turn(&store, &dir, &selection("m2"), "low", "q4", json!({}));
        resumed.end_turn();
        let session = store.open(&id).unwrap();
        assert_eq!(
            session.entries()[11].parent,
            Some(5),
            "resumed under the last success"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
