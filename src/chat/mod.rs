//! Conversation screen shown after the model picker.
//!
//! Registered gateways stream real model responses through `HttpBackend`.
//!
//! Terminal drawing stays in this module. Key codes are translated by
//! `key_binding` before the screen applies them.

pub(crate) mod appearance;
mod approval;
pub(crate) use crate::agent::backend;
mod command;
mod header;
pub(crate) mod input;
mod input_history;
mod key_binding;
mod location;
mod mode;
mod open;
mod preferences;
mod program_resume;
mod queue;
mod scroll_navigation;
mod selection;
mod skill_menu;
mod status;
pub(crate) mod thinking;
pub(crate) mod transcript;
mod usage;
mod worker_view;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::directories::Directories;
use crate::error::{Error, Result};
use crate::session;
use crate::tui::commands::{CommandContext, CommandMenu, PickerOutcome};

use ahi_widgets::Paragraph;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    MouseButton, MouseEventKind,
};
use ratatui_core::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::{Line, Text};

use backend::{
    parse_selection, ChatRequest, CompletionBackend, HttpBackend, ResponseEvent, Selection,
};
use command::ParsedCommand;
use input::InputEditor;
use key_binding::KeyAction;
use thinking::ThinkingLevel;
use transcript::{ChatMessage, ToolPayload, TranscriptRole};
use usage::SessionMeters;

const FRAME_INTERVAL: Duration = Duration::from_millis(50);
/// Rows per step while a drag holds a viewport edge: one row per frame.
const AUTO_SCROLL_INTERVAL: Duration = Duration::from_millis(50);
const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// How a key changed the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenAction {
    Continue,
    Exit,
    ReopenModelPicker,
    OpenCatalog,
    Login,
    Gateway,
}

#[derive(Clone, Copy)]
pub(crate) enum PickerView {
    Models,
    Catalog,
}

/// Why the chat terminal loop returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    Exit,
    ReopenModelPicker,
    OpenCatalog,
    Login,
    Gateway,
}

/// Screen state, independent of the terminal.
struct ChatScreen {
    modes: mode::Modes,
    state_dir: Directories,
    selection: Selection,
    thinking: ThinkingLevel,
    messages: Vec<ChatMessage>,
    input: InputEditor,
    input_history: input_history::InputHistory,
    location_os_icon: &'static str,
    location_directory: String,
    location_git: Option<location::GitStatus>,
    meters: SessionMeters,
    turn: TurnState,
    scroll_navigation: scroll_navigation::ScrollNavigation,
    mouse_capture: bool,
    settings_menu: CommandMenu,
    skill_menu: skill_menu::SkillMenu,
    text_selection: selection::Selection,
    copy: CopyState,
    scroll_from_bottom: usize,
    /// Last auto-scroll step while a drag sits on a viewport edge.
    auto_scroll_at: Option<Instant>,
    transcript_area: Rect,
    transcript_width: usize,
    transcript_height: usize,
    spinner_frame: usize,
    /// Wrapped rows, re-laid from `dirty_from` on demand, never per frame.
    layout: transcript::render::TranscriptLayout,
    dirty: transcript::render::Dirty,
    /// Background Git status probe statechart (one probe at a time, never on UI thread).
    location_probe: LocationProbe,
    expanded_tools: bool,
    /// The last turn failed before the gateway was reached, so Enter on a
    /// blank input sends the same transcript again.
    resend_available: bool,
    turn_skills: Vec<String>,
    preferences: preferences::Preferences,
    appearance: appearance::Appearance,
    /// Prompts submitted while a turn was streaming, oldest first. Each
    /// becomes its own turn when the current one ends cleanly.
    prompt_queue: VecDeque<QueuedPrompt>,
    /// Explicit pause, or a failed/cancelled turn, requires operator resume.
    prompt_queue_held: bool,
    queue_view: Option<QueueView>,
    next_queue_id: u64,
    workspace_root: std::path::PathBuf,
    /// Where the left button went down, to tell a click from a drag.
    click_origin: Option<(u16, u16)>,
    /// OSC 7501 reports for the multiplexer that holds this terminal.
    status: crate::osc7501::Reporter,
    /// The session this chat is recorded into.
    recorder: session::recorder::Recorder,
    /// `--tools <file>`, when given, for showing skill policy; otherwise the
    /// working directory's `ahi.tools.yaml`.
    actions_file: Option<std::path::PathBuf>,
    /// Handle into `ServiceBackend` for live child-task updates and `/worker` commands.
    service_hooks: Option<backend::service::ServiceHooks>,
    /// Row index of each durable `ChildTask` card currently shown in `messages`, by `task_id`.
    task_rows: std::collections::HashMap<String, usize>,
    /// Optional Rex server/session target for `/worker open` and opt-in auto-open.
    rex_target: Option<crate::terminal_host::Target>,
    /// Whether newly running workers auto-open an unfocused Rex TUI block.
    rex_auto_open: bool,
    /// Task IDs already auto-opened (or loaded on resume) so each auto-opens at most once.
    auto_opened_tasks: std::collections::HashSet<String>,
    /// In-flight background Rex open operations drained non-blockingly in `poll_backend`.
    worker_open_notices: Vec<Receiver<std::result::Result<String, String>>>,
}

/// Clipboard write statechart: replaces 4 flat fields (`copy_receiver`,
/// `pending_copy`, `copy_status`, `copy_label`) so at most one write runs off
/// the UI thread and queued writes keep their intended confirmation label.
enum CopyState {
    Idle,
    Flash {
        message: &'static str,
        since: Instant,
    },
    InFlight {
        receiver: Receiver<bool>,
        label: &'static str,
        since: Option<Instant>,
        queued: Option<(String, &'static str)>,
    },
}

impl CopyState {
    fn queue(&mut self, text: String, label: &'static str) {
        match self {
            Self::InFlight { queued, .. } => {
                *queued = Some((text, label));
            }
            Self::Idle | Self::Flash { .. } => {
                *self = Self::spawn(text, label);
            }
        }
    }

    fn spawn(text: String, label: &'static str) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(crate::clipboard::copy(&text));
        });
        Self::InFlight {
            receiver,
            label,
            since: Some(Instant::now()),
            queued: None,
        }
    }

    fn poll(&mut self) -> bool {
        let outcome = match self {
            Self::InFlight { receiver, .. } => match receiver.try_recv() {
                Ok(ok) => Some(ok),
                Err(TryRecvError::Disconnected) => Some(false),
                Err(TryRecvError::Empty) => return false,
            },
            Self::Idle => return false,
            Self::Flash { .. } => return true,
        };
        if let Self::InFlight { label, queued, .. } = std::mem::replace(self, Self::Idle) {
            if let Some((next_text, next_label)) = queued {
                *self = Self::spawn(next_text, next_label);
            } else {
                let message = if outcome == Some(true) {
                    label
                } else {
                    "Clipboard unavailable; Ctrl+Y retries"
                };
                *self = Self::Flash {
                    message,
                    since: Instant::now(),
                };
            }
        }
        true
    }

    fn clear_status(&mut self) {
        match self {
            Self::Flash { .. } => *self = Self::Idle,
            Self::InFlight { since, .. } => *since = None,
            Self::Idle => {}
        }
    }

    fn status(&self) -> Option<(&'static str, Instant)> {
        match self {
            Self::Idle => None,
            Self::Flash { message, since } => Some((*message, *since)),
            Self::InFlight { since, .. } => since.map(|when| ("Copying selection…", when)),
        }
    }

    #[cfg(test)]
    fn active_label(&self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Flash { message, .. } => Some(*message),
            Self::InFlight { label, queued, .. } => {
                Some(queued.as_ref().map_or(*label, |(_, next)| *next))
            }
        }
    }

    #[cfg(test)]
    fn is_in_flight(&self) -> bool {
        matches!(self, Self::InFlight { .. })
    }
}

/// Off-thread Git location probe statechart: guarantees at most one probe in
/// flight while coalescing any refresh requested before it lands.
enum LocationProbe {
    Fresh,
    Dirty,
    InFlight {
        receiver: Receiver<(String, Option<location::GitStatus>)>,
        dirty_again: bool,
    },
}

impl LocationProbe {
    fn mark_dirty(&mut self) {
        match self {
            Self::Fresh => *self = Self::Dirty,
            Self::Dirty => {}
            Self::InFlight { dirty_again, .. } => *dirty_again = true,
        }
    }

    fn start(&mut self) {
        match self {
            Self::InFlight { dirty_again, .. } => *dirty_again = true,
            Self::Fresh | Self::Dirty => {
                let (sender, receiver) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = sender.send(location::current());
                });
                *self = Self::InFlight {
                    receiver,
                    dirty_again: false,
                };
            }
        }
    }

    fn poll(&mut self) -> Option<(String, Option<location::GitStatus>)> {
        let mut landed = None;
        if let Self::InFlight {
            receiver,
            dirty_again,
        } = self
        {
            match receiver.try_recv() {
                Ok(snapshot) => {
                    landed = Some(snapshot);
                    *self = if *dirty_again {
                        Self::Dirty
                    } else {
                        Self::Fresh
                    };
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    *self = if *dirty_again {
                        Self::Dirty
                    } else {
                        Self::Fresh
                    };
                }
            }
        }
        if matches!(self, Self::Dirty) {
            self.start();
        }
        landed
    }

    #[cfg(test)]
    fn wait(&mut self) -> Option<(String, Option<location::GitStatus>)> {
        let Self::InFlight {
            receiver,
            dirty_again,
        } = std::mem::replace(self, Self::Fresh)
        else {
            return None;
        };
        let landed = receiver.recv().ok();
        if dirty_again {
            *self = Self::Dirty;
        }
        landed
    }

    #[cfg(test)]
    fn is_in_flight(&self) -> bool {
        matches!(self, Self::InFlight { .. })
    }

    #[cfg(test)]
    fn is_dirty(&self) -> bool {
        matches!(
            self,
            Self::Dirty
                | Self::InFlight {
                    dirty_again: true,
                    ..
                }
        )
    }
}

/// Active turn lifecycle on the chat screen. All in-flight turn resources live
/// inside `Active` so an idle screen can never retain stale turn state, and
/// mutually exclusive sub-states live in [`TurnPhase`].
enum TurnState {
    Idle,
    Active(Box<ActiveTurn>),
}

/// Mutually exclusive sub-states of an active turn.
enum TurnPhase {
    Waiting,
    Streaming {
        reply_index: usize,
    },
    /// The backend is between connection attempts: `(next attempt, of)`.
    Reconnecting {
        attempt: u8,
        attempts: u8,
    },
    AwaitingApproval(Box<approval::PendingApproval>),
    /// Call id, transient transcript row, and raw prefix (UTF-8 may split between reads).
    RunningCommand {
        call_id: String,
        row: usize,
        prefix: Vec<u8>,
    },
}

struct ActiveTurn {
    receiver: Option<Receiver<ResponseEvent>>,
    /// Set for real submitted turns; `None` only when tests drive `apply_event`
    /// directly without submitting a turn.
    started: Option<Instant>,
    phase: TurnPhase,
}

impl ActiveTurn {
    fn clear_phase(&mut self) {
        self.phase = TurnPhase::Waiting;
    }

    fn take_approval(&mut self) -> Option<Box<approval::PendingApproval>> {
        if matches!(self.phase, TurnPhase::AwaitingApproval(_)) {
            if let TurnPhase::AwaitingApproval(pending) =
                std::mem::replace(&mut self.phase, TurnPhase::Waiting)
            {
                return Some(pending);
            }
        }
        None
    }

    fn take_live_command(&mut self) -> Option<(String, usize, Vec<u8>)> {
        if matches!(self.phase, TurnPhase::RunningCommand { .. }) {
            if let TurnPhase::RunningCommand {
                call_id,
                row,
                prefix,
            } = std::mem::replace(&mut self.phase, TurnPhase::Waiting)
            {
                return Some((call_id, row, prefix));
            }
        }
        None
    }

    fn streaming_reply(&self) -> Option<usize> {
        match self.phase {
            TurnPhase::Streaming { reply_index } => Some(reply_index),
            _ => None,
        }
    }

    fn approval(&self) -> Option<&approval::PendingApproval> {
        match &self.phase {
            TurnPhase::AwaitingApproval(pending) => Some(pending),
            _ => None,
        }
    }

    fn approval_mut(&mut self) -> Option<&mut approval::PendingApproval> {
        match &mut self.phase {
            TurnPhase::AwaitingApproval(pending) => Some(pending),
            _ => None,
        }
    }

    #[cfg(test)]
    fn reconnecting(&self) -> Option<(u8, u8)> {
        match self.phase {
            TurnPhase::Reconnecting { attempt, attempts } => Some((attempt, attempts)),
            _ => None,
        }
    }
}

impl TurnState {
    fn start(receiver: Receiver<ResponseEvent>) -> Self {
        Self::Active(Box::new(ActiveTurn {
            receiver: Some(receiver),
            started: Some(Instant::now()),
            phase: TurnPhase::Waiting,
        }))
    }

    fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    fn active(&self) -> Option<&ActiveTurn> {
        match self {
            Self::Idle => None,
            Self::Active(turn) => Some(turn),
        }
    }

    fn active_mut(&mut self) -> Option<&mut ActiveTurn> {
        match self {
            Self::Idle => None,
            Self::Active(turn) => Some(turn),
        }
    }

    fn ensure_active(&mut self) -> &mut ActiveTurn {
        if matches!(self, Self::Idle) {
            *self = Self::Active(Box::new(ActiveTurn {
                receiver: None,
                started: None,
                phase: TurnPhase::Waiting,
            }));
        }
        match self {
            Self::Active(turn) => turn,
            Self::Idle => unreachable!("just initialized Active"),
        }
    }

    fn finish(&mut self) -> Option<Box<ActiveTurn>> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Active(turn) => Some(turn),
        }
    }

    fn has_approval(&self) -> bool {
        self.approval().is_some()
    }

    fn approval(&self) -> Option<&approval::PendingApproval> {
        self.active().and_then(ActiveTurn::approval)
    }

    fn streaming_reply(&self) -> Option<usize> {
        self.active().and_then(ActiveTurn::streaming_reply)
    }

    #[cfg(test)]
    fn set_active_for_test(&mut self, active: bool) {
        if active {
            let _ = self.ensure_active();
        } else {
            *self = Self::Idle;
        }
    }
}

const TOOL_MARKUP_NOTICE: &str =
    "Tool-call markup was returned as text. No tool ran. Resubmit the question to retry.";

/// Queue management owns input while open, without replacing the composer.
struct QueueView {
    selected: usize,
    mode: QueueMode,
    visible_rows: usize,
    editor_width: usize,
}

/// Mutually exclusive modal sub-states of the pending-prompt queue manager.
enum QueueMode {
    Browse,
    Edit {
        id: u64,
        editor: InputEditor,
        error: Option<&'static str>,
    },
    ConfirmClear,
    Help {
        offset: usize,
    },
}

/// Pending input; skills remain paired with the prompt during queue edits.
struct QueuedPrompt {
    id: u64,
    text: String,
    skills: Vec<String>,
}

pub(crate) struct ChatExit {
    pub(crate) session: Option<String>,
    pub(crate) conversation: String,
}

impl ChatScreen {
    fn exit_output(&mut self, backend: &dyn CompletionBackend) -> ChatExit {
        // Write conversation text after leaving raw mode, not terminal draws or
        // raw tool payloads. Do not replay control sequences into the shell.
        let conversation = self
            .messages
            .iter()
            .filter_map(|message| {
                let speaker = match message.role {
                    TranscriptRole::Notice if message.text.starts_with("Switched model to ") => {
                        "Session"
                    }
                    TranscriptRole::Notice if message.text == TOOL_MARKUP_NOTICE => "Session",
                    TranscriptRole::Operator => "You",
                    TranscriptRole::Assistant if !message.text.is_empty() => "Assistant",
                    _ => return None,
                };
                let text: String = message
                    .text
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .collect();
                Some(format!("{speaker}: {text}"))
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        ChatExit {
            session: self.finish_session(backend),
            conversation,
        }
    }

    fn finish_session(&mut self, backend: &dyn CompletionBackend) -> Option<String> {
        self.status.clear();
        backend
            .session_id()
            .or_else(|| self.recorder.session_id())
            .map(str::to_owned)
    }

    #[cfg(test)]
    fn load(state_dir: &Directories, selection: &str) -> Self {
        Self::load_recording(
            state_dir,
            selection,
            session::recorder::Recorder::new(true, crate::agent::Origin::Tui),
        )
    }

    /// A screen over an existing session: its model and thinking level, its
    /// conversation on the active path, and new turns appended under its
    /// last success.
    fn load_resumed(state_dir: &Directories, stored: session::HeldSession) -> Self {
        let settings = stored.settings();
        let mut messages = session::display_messages(&stored);
        if let Some(partial) = stored.partial_notice() {
            messages.push(ChatMessage::new(TranscriptRole::Notice, partial));
        }
        let id = stored.id().to_string();
        let screen = Self::load_recording(
            state_dir,
            &format!("{}/{}", settings.gateway, settings.model),
            session::recorder::Recorder::resumed(stored, crate::agent::Origin::Tui),
        );
        Self::resumed_from(screen, &settings, messages, &id)
    }

    /// The same screen when the service records: the session is read for
    /// its settings and messages and not written by this process.
    fn load_resumed_reading(state_dir: &Directories, stored: &session::ReadSession) -> Self {
        let settings = stored.settings();
        let screen = Self::load_recording(
            state_dir,
            &format!("{}/{}", settings.gateway, settings.model),
            session::recorder::Recorder::new(false, crate::agent::Origin::Tui),
        );
        let mut messages = session::display_messages(stored);
        if let Some(partial) = stored.partial_notice() {
            messages.push(ChatMessage::new(TranscriptRole::Notice, partial));
        }
        let mut screen = Self::resumed_from(screen, &settings, messages, stored.id());
        screen.index_resumed_tasks(stored, u64::MAX);
        screen
    }

    /// `ahi tui --session <id>` attaching to an active turn on `ahi serve`.
    /// Slices `stored` strictly at `(active_parent, snapshot_tip)` so entries
    /// written after `subscribe_attach` arrive exclusively over the live event
    /// stream with zero duplication.
    fn load_resumed_attaching(
        state_dir: &Directories,
        stored: &session::ReadSession,
        run_id: &str,
        snapshot_tip: u64,
        active_parent: Option<u64>,
    ) -> (Self, Vec<session::Entry>) {
        let settings = stored.settings();
        let mut screen = Self::load_recording(
            state_dir,
            &format!("{}/{}", settings.gateway, settings.model),
            session::recorder::Recorder::new(false, crate::agent::Origin::Tui),
        );
        let path = stored.path_to_root(active_parent);
        let mut active = path.iter().map(|entry| entry.seq).peekable();
        let mut latest_task_seq: std::collections::HashMap<&str, u64> =
            std::collections::HashMap::new();
        for entry in stored.entries().iter().filter(|e| e.seq <= snapshot_tip) {
            if let session::Kind::ChildTask(task) = &entry.kind {
                latest_task_seq.insert(task.task_id.as_str(), entry.seq);
            }
        }
        let completed_messages: Vec<ChatMessage> = stored
            .entries()
            .iter()
            .filter(|entry| entry.seq <= snapshot_tip)
            .filter_map(|entry| {
                if active.next_if_eq(&entry.seq).is_some() {
                    match &entry.kind {
                        session::Kind::Message(m) => Some(session::stored_to_chat(m, None)),
                        session::Kind::ModelChange { gateway, model } => {
                            Some(ChatMessage::model_change(gateway, model))
                        }
                        session::Kind::ChildTask(task)
                            if latest_task_seq.get(task.task_id.as_str()) == Some(&entry.seq) =>
                        {
                            Some(ChatMessage::new(
                                TranscriptRole::Notice,
                                session::format_child_task(task),
                            ))
                        }
                        _ => None,
                    }
                } else {
                    match &entry.kind {
                        session::Kind::ModelChange { gateway, model } => {
                            Some(ChatMessage::model_change(gateway, model))
                        }
                        session::Kind::ChildTask(task)
                            if latest_task_seq.get(task.task_id.as_str()) == Some(&entry.seq) =>
                        {
                            Some(ChatMessage::new(
                                TranscriptRole::Notice,
                                session::format_child_task(task),
                            ))
                        }
                        _ => None,
                    }
                }
            })
            .collect();
        let branch_tip = stored
            .entries()
            .iter()
            .rev()
            .find(|entry| {
                entry.seq <= snapshot_tip && !matches!(entry.kind, session::Kind::ChildTask(_))
            })
            .map(|entry| entry.seq);
        let in_flight: Vec<session::Entry> =
            if branch_tip.is_some_and(|tip| tip > active_parent.unwrap_or(0)) {
                stored
                    .path_to_root(branch_tip)
                    .into_iter()
                    .filter(|entry| entry.seq > active_parent.unwrap_or(0))
                    .filter(|entry| {
                        !matches!(
                            entry.kind,
                            session::Kind::TextCheckpoint { .. }
                                | session::Kind::Turn(_)
                                | session::Kind::ChildTask(_)
                        )
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
        if let Some(level) = thinking::ThinkingLevel::parse(&settings.thinking) {
            screen.thinking = level;
        }
        let count = completed_messages
            .iter()
            .filter(|m| !m.role.is_notice())
            .count();
        screen.messages.extend(completed_messages);
        screen.index_resumed_tasks(stored, snapshot_tip);
        screen.dirty = transcript::render::Dirty::From(0);
        screen.push_notice(format!(
            "resumed session {}: {count} message{} on its active path; attached to running turn {run_id}",
            stored.id(),
            if count == 1 { "" } else { "s" }
        ));
        (screen, in_flight)
    }

    /// Populate an attached turn's already-persisted entries (`<= snapshot_tip`)
    /// after the startup header and begin following `receiver`.
    fn apply_attached_turn(
        &mut self,
        entries: Vec<session::Entry>,
        receiver: Receiver<ResponseEvent>,
    ) {
        let mut phase = TurnPhase::Waiting;
        for entry in entries {
            match entry.kind {
                session::Kind::CommandStarted { call_id } => {
                    let row = self.messages.len();
                    self.push_notice("Running command …".into());
                    phase = TurnPhase::RunningCommand {
                        call_id,
                        row,
                        prefix: Vec::new(),
                    };
                }
                session::Kind::Message(stored) => {
                    let replace = match (&phase, &stored.tool) {
                        (
                            TurnPhase::RunningCommand { call_id, row, .. },
                            Some(session::StoredToolPayload::Result {
                                call_id: result_id, ..
                            }),
                        ) if call_id == result_id => Some(*row),
                        _ => None,
                    };
                    let message = session::stored_to_chat(&stored, None);
                    if let Some(row) = replace.filter(|row| self.is_live_command_row(*row)) {
                        self.messages[row] = message;
                        self.mark_dirty(row);
                        phase = TurnPhase::Waiting;
                    } else {
                        self.push_message(message);
                    }
                }
                _ => {}
            }
        }
        self.turn = TurnState::Active(Box::new(ActiveTurn {
            receiver: Some(receiver),
            started: Some(Instant::now()),
            phase,
        }));
        self.report_status(crate::osc7501::State::Working, "attached");
    }

    /// Record row positions of folded `ChildTask` notices loaded on resume so
    /// subsequent live updates replace the same row in place.
    fn index_resumed_tasks(&mut self, stored: &session::ReadSession, max_seq: u64) {
        let mut latest_seq: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
        for entry in stored.entries().iter().filter(|e| e.seq <= max_seq) {
            if let session::Kind::ChildTask(task) = &entry.kind {
                latest_seq.insert(task.task_id.as_str(), entry.seq);
            }
        }
        for entry in stored.entries().iter().filter(|e| e.seq <= max_seq) {
            if let session::Kind::ChildTask(task) = &entry.kind {
                if latest_seq.get(task.task_id.as_str()) == Some(&entry.seq) {
                    let expected = session::format_child_task(task);
                    if let Some(idx) = self
                        .messages
                        .iter()
                        .rposition(|m| m.role == TranscriptRole::Notice && m.text == expected)
                    {
                        self.task_rows.insert(task.task_id.clone(), idx);
                        self.auto_opened_tasks.insert(task.task_id.clone());
                    }
                }
            }
        }
    }

    /// Upsert one compact durable worker-task notice row in place.
    fn upsert_child_task(&mut self, task: &session::ChildTask) {
        let mut text = session::format_child_task(task);
        if !task.status.is_terminal() {
            if self.rex_target.is_some() {
                text.push_str(&format!(
                    " · open: /worker open {} · cancel: /worker cancel {}",
                    task.task_id, task.task_id
                ));
            } else {
                text.push_str(&format!(
                    " · open: ahi tui --session {} · cancel: /worker cancel {}",
                    task.child_session, task.task_id
                ));
            }
        }
        let updated_existing = if let Some(&row) = self.task_rows.get(&task.task_id) {
            if self
                .messages
                .get(row)
                .is_some_and(|m| m.role == TranscriptRole::Notice)
            {
                self.messages[row].text = text.clone();
                self.mark_dirty(row);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !updated_existing {
            let row = self.messages.len();
            self.push_notice(text);
            self.task_rows.insert(task.task_id.clone(), row);
        }
        if self.rex_auto_open
            && self.rex_target.is_some()
            && task.status == session::ChildTaskStatus::Running
            && self.auto_opened_tasks.insert(task.task_id.clone())
        {
            self.launch_worker_in_rex(&task.label, &task.child_session);
        }
    }

    /// Spawn a background thread to open `child_session` in an unfocused Rex
    /// TUI block so Rex CLI calls never stall the screen thread.
    fn launch_worker_in_rex(&mut self, label: &str, child_session: &str) {
        let Some(target) = self.rex_target.clone() else {
            self.push_notice(format!(
                "no Rex target configured (set AHI_REX_SERVER / AHI_REX_SESSION or run inside Rex); open manually: ahi tui --session {child_session}"
            ));
            return;
        };
        let ahi_exe = match worker_view::current_ahi_exe() {
            Ok(exe) => exe,
            Err(err) => {
                self.push_alert(err);
                return;
            }
        };
        let cwd = self.workspace_root.clone();
        let socket = self.service_hooks.as_ref().and_then(|h| h.socket());
        let label = label.to_string();
        let child_session = child_session.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = worker_view::open_in_rex(
                target,
                &ahi_exe,
                &cwd,
                &child_session,
                socket.as_deref(),
            )
            .map(|handle| worker_view::format_opened(&label, &handle))
            .map_err(|err| {
                format!(
                    "could not open worker [{label}] in Rex: {err}; open manually: ahi tui --session {child_session}"
                )
            });
            let _ = tx.send(outcome);
        });
        self.worker_open_notices.push(rx);
    }

    fn resumed_from(
        mut screen: Self,
        settings: &session::Settings,
        messages: Vec<ChatMessage>,
        id: &str,
    ) -> Self {
        if let Some(level) = thinking::ThinkingLevel::parse(&settings.thinking) {
            screen.thinking = level;
        }
        let count = messages.iter().filter(|m| !m.role.is_notice()).count();
        screen.messages.extend(messages);
        screen.dirty = transcript::render::Dirty::From(0);
        screen.push_notice(format!(
            "resumed session {id}: {count} message{} on its active path",
            if count == 1 { "" } else { "s" }
        ));
        screen
    }

    fn load_recording(
        state_dir: &Directories,
        selection: &str,
        recorder: session::recorder::Recorder,
    ) -> Self {
        let (thinking, notice) = thinking::read(state_dir);
        let mut screen = Self {
            modes: mode::Modes::default(),
            recorder,
            actions_file: None,
            preferences: preferences::read(state_dir),
            appearance: appearance::Appearance::DEFAULT,
            workspace_root: std::env::current_dir().unwrap_or_default(),
            click_origin: None,
            status: crate::osc7501::Reporter::for_stdout(),
            state_dir: state_dir.clone(),
            selection: parse_selection(selection),
            thinking,
            messages: Vec::new(),
            input: InputEditor::new(),
            input_history: Default::default(),
            location_os_icon: location::os_icon(),
            location_directory: String::new(),
            location_git: None,
            meters: SessionMeters::default(),
            turn: TurnState::Idle,
            scroll_navigation: scroll_navigation::ScrollNavigation::default(),
            mouse_capture: true,
            settings_menu: CommandMenu::default(),
            skill_menu: skill_menu::SkillMenu::default(),
            text_selection: selection::Selection::default(),
            copy: CopyState::Idle,
            scroll_from_bottom: 0,
            auto_scroll_at: None,
            transcript_area: Rect::default(),
            transcript_width: 80,
            transcript_height: 1,
            spinner_frame: 0,
            layout: transcript::render::TranscriptLayout::new(),
            dirty: transcript::render::Dirty::From(0),
            location_probe: LocationProbe::Fresh,
            expanded_tools: false,
            resend_available: false,
            turn_skills: Vec::new(),
            prompt_queue: VecDeque::new(),
            prompt_queue_held: false,
            queue_view: None,
            next_queue_id: 0,
            service_hooks: None,
            task_rows: std::collections::HashMap::new(),
            rex_target: worker_view::rex_target_from_env(),
            rex_auto_open: worker_view::auto_open_from_env(),
            auto_opened_tasks: std::collections::HashSet::new(),
            worker_open_notices: Vec::new(),
        };
        screen.refresh_location();
        if let Some(notice) = notice {
            screen.push_notice(notice);
        }
        screen
    }

    /// The startup header, built once for a fresh transcript. Width is not
    /// known before the first frame, so the wide form is used; the layout
    /// wraps it on a narrow terminal.
    fn push_header(&mut self) {
        let directory = self
            .workspace_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string());
        let tools = self.modes.selected != crate::tool_policy::ExecutionMode::Policy
            || crate::tool_policy::workspace_file(&self.workspace_root).is_file()
            || self.actions_file.is_some();
        let policy = match &self.actions_file {
            Some(file) => crate::tool_policy::load_file(file, &crate::tools::BUILTIN).map(Some),
            None => crate::tool_policy::load(&self.workspace_root, &crate::tools::BUILTIN),
        };
        let policy = policy.ok().flatten();
        let policy = match self.modes.selected {
            crate::tool_policy::ExecutionMode::ReadWrite
            | crate::tool_policy::ExecutionMode::ReadOnly
            | crate::tool_policy::ExecutionMode::FullAccess => {
                Some(crate::tool_policy::ActionPolicy::trusted())
            }
            crate::tool_policy::ExecutionMode::Named(_) => {
                policy.and_then(|p| p.select_named(&self.modes.selected).ok())
            }
            crate::tool_policy::ExecutionMode::Policy => policy,
        };
        let home = std::env::home_dir();
        let (catalog, skills) = match crate::system_prompt::DiscoveryPaths::discover(
            &self.workspace_root,
            home.as_deref(),
        ) {
            Ok(paths) => {
                let catalog = crate::skills::enumerate(paths.repository, paths.operator_home);
                let summary = header::skills_text(&catalog, policy.as_ref());
                (catalog, summary)
            }
            Err(error) => (
                crate::skills::Catalog::default(),
                format!("Skills: {error}"),
            ),
        };
        self.skill_menu.names = catalog.skills.iter().map(|skill| skill.id()).collect();
        self.skill_menu.descriptions = catalog
            .skills
            .iter()
            .map(|skill| {
                (
                    skill.id(),
                    skill
                        .description
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            })
            .collect();
        let text = header::text(
            120,
            &self.selection.model,
            &self.selection.gateway,
            self.thinking.as_str(),
            &directory,
            tools,
        );
        let text = header::with_skills(text, &skills);
        self.push_notice(text);
    }

    #[cfg(test)]
    fn thinking(&self) -> ThinkingLevel {
        self.thinking
    }

    /// Mark the message at `index` (and everything after it) for re-layout.
    fn mark_dirty(&mut self, index: usize) {
        use transcript::render::Dirty;
        self.dirty = match self.dirty {
            Dirty::From(from) => Dirty::From(from.min(index)),
            // An earlier full mark outranks an append of the last message.
            Dirty::AppendedLast => Dirty::From(index.min(self.messages.len().saturating_sub(1))),
        };
    }

    /// Text was appended to the last message and nothing else changed.
    fn mark_appended_last(&mut self) {
        use transcript::render::Dirty;
        let last = self.messages.len().saturating_sub(1);
        if let Dirty::From(from) = self.dirty {
            if from >= last {
                // Clean, or only the last message dirty: resume from its tail
                // unless it was already marked for a full re-layout.
                self.dirty = if from == last {
                    Dirty::From(last)
                } else {
                    Dirty::AppendedLast
                };
            }
        }
    }

    fn push_message(&mut self, message: ChatMessage) {
        self.mark_dirty(self.messages.len());
        self.messages.push(message);
    }

    /// Bring the row layout up to date with the transcript and width.
    fn sync_layout(&mut self) {
        let root = &self.workspace_root;
        let exists_cache: std::cell::RefCell<std::collections::HashMap<String, bool>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
        let exists = |path: &str| {
            if let Some(&cached) = exists_cache.borrow().get(path) {
                return cached;
            }
            let found = file_exists(root, path);
            exists_cache.borrow_mut().insert(path.to_owned(), found);
            found
        };
        let options = transcript::format::Options {
            markdown: self.preferences.markdown,
            expanded_tools: self.expanded_tools,
            exists: &exists,
            appearance: &self.appearance,
        };
        let hidden = self.turn.streaming_reply().filter(|_| !self.expanded_tools);
        self.layout.set_hidden(hidden, &mut self.dirty);
        self.layout.sync(
            &self.messages,
            self.transcript_width,
            &mut self.dirty,
            &options,
        );
    }

    fn row_count(&mut self) -> usize {
        self.sync_layout();
        self.layout.len()
    }

    fn choose_model(&mut self, chosen: &str, backend: &mut dyn CompletionBackend) {
        let next = parse_selection(chosen);
        if next == self.selection {
            return;
        }
        if let Err(problem) = backend.switch_model(&self.selection, &next, self.thinking.as_str()) {
            self.push_alert(format!("Model switch not confirmed: {problem}"));
            return;
        }
        self.recorder.ensure_session(
            &session::open_store(&self.state_dir),
            &self.workspace_root,
            &self.selection,
            self.thinking.as_str(),
        );
        self.set_selection(chosen);
        self.surface_recording_failure();
    }

    fn set_selection(&mut self, selection: &str) {
        let selection = parse_selection(selection);
        if selection != self.selection {
            self.meters.context_tokens = None;
            self.meters.context_window = None;
            self.recorder.model_changed(&selection);
            self.push_message(ChatMessage::model_change(
                &selection.gateway,
                &selection.model,
            ));
        }
        if selection.gateway != self.selection.gateway {
            // The transcript follows the operator to the new provider; say so
            // before the next message carries it there.
            let carried = self
                .messages
                .iter()
                .filter(|message| !message.role.is_notice())
                .count();
            if carried > 0 {
                self.push_notice(format!(
                    "switched provider from {} to {}: the {carried} messages above \
                     will be sent to {} with your next message",
                    self.selection.gateway, selection.gateway, selection.gateway
                ));
                self.scroll_from_bottom = 0;
            }
        }
        self.selection = selection;
    }

    /// Show the recorder's first failure, once, where the operator sees it.
    fn surface_recording_failure(&mut self) {
        if let Some(problem) = self.recorder.take_failure() {
            self.push_alert(format!("Session recording failed: {problem}. Check any tool effects before starting a new session with /clear."));
        }
    }

    #[cfg(test)]
    fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    #[cfg(test)]
    fn input_text(&self) -> String {
        self.input.contents()
    }

    #[cfg(test)]
    fn meters(&self) -> &SessionMeters {
        &self.meters
    }

    #[cfg(test)]
    fn set_meters(&mut self, meters: SessionMeters) {
        self.meters = meters;
    }

    #[cfg(test)]
    fn response_in_progress(&self) -> bool {
        self.turn.is_active()
    }

    #[cfg(test)]
    fn set_input_text(&mut self, text: &str) {
        self.input = InputEditor::from_text(text);
    }

    fn apply_terminal_event(
        &mut self,
        event: Event,
        backend: &mut dyn CompletionBackend,
    ) -> Result<ScreenAction> {
        use crossterm::event::{KeyCode, KeyEventKind};
        if self.queue_view.is_some() {
            self.queue_event(event);
            return Ok(ScreenAction::Continue);
        }
        if self.modes.dialog.is_none()
            && matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Char('q') && key.modifiers == crossterm::event::KeyModifiers::ALT)
        {
            self.queue_view = Some(QueueView {
                selected: 0,
                mode: QueueMode::Browse,
                visible_rows: 1,
                editor_width: self.transcript_width.max(1),
            });
            return Ok(ScreenAction::Continue);
        }
        if let Some(dialog) = self.modes.dialog {
            if let Event::Key(key) = event {
                if key.kind != KeyEventKind::Press {
                    return Ok(ScreenAction::Continue);
                }
                match (dialog, key.code) {
                    (_, KeyCode::Char('c'))
                        if key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL) =>
                    {
                        return Ok(ScreenAction::Exit)
                    }
                    (_, KeyCode::Esc) => self.modes.dialog = None,
                    (mode::Dialog::Trust, KeyCode::Char('t')) => {
                        mode::remember(&self.state_dir.state, &self.workspace_root, true)?;
                        self.modes.trusted = true;
                        self.modes.selected = crate::tool_policy::ExecutionMode::ReadWrite;
                        self.modes.dialog = None;
                    }
                    (mode::Dialog::Trust, KeyCode::Char('r')) => {
                        self.modes.selected = crate::tool_policy::ExecutionMode::ReadOnly;
                        self.modes.dialog = None;
                    }
                    // Full Access is confirmed for this process only: nothing
                    // is written to the trust store, so nothing to revoke.
                    (mode::Dialog::FullAccess, KeyCode::Char('f')) => {
                        self.modes.confirm_full_access();
                    }
                    (mode::Dialog::Choose, code) => self.modes.picker_key(code),
                    _ => {}
                }
            }
            return Ok(ScreenAction::Continue);
        }
        if self.input_history.searching() {
            if self.input_history.search_event(event, &mut self.input) {
                self.dismiss_input_menus();
            }
            return Ok(ScreenAction::Continue);
        }
        // In mouse-off mode, native selection belongs to the terminal.
        // Ignore stale queued mouse reports after switching modes.
        if !self.mouse_capture && matches!(event, Event::Mouse(_)) {
            return Ok(ScreenAction::Continue);
        }
        if let Event::Mouse(mouse) = event {
            if matches!(mouse.kind, MouseEventKind::Moved) {
                let _ = self.scroll_navigation.mouse(mouse);
                return Ok(ScreenAction::Continue);
            }
            if !self.skill_menu.dismissed && self.input.skill_query().is_some() {
                return Ok(ScreenAction::Continue);
            }
            if !self.settings_menu.dismissed
                && !CommandMenu::matching(&self.input.contents(), CommandContext::Chat).is_empty()
            {
                return Ok(ScreenAction::Continue);
            }
            if let Some(action) = self.scroll_navigation.mouse(mouse) {
                self.text_selection.clear();
                return self.apply_action(action, backend);
            }
            let count = self.row_count();
            let start = count
                .saturating_sub(self.scroll_from_bottom)
                .saturating_sub(self.transcript_height);
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.text_selection.begin(
                        mouse.column,
                        mouse.row,
                        self.transcript_area,
                        start,
                        count,
                    );
                    self.click_origin = Some((mouse.column, mouse.row));
                    self.copy.clear_status();
                }
                MouseEventKind::Drag(MouseButton::Left) => self.text_selection.drag(
                    mouse.column,
                    mouse.row,
                    self.transcript_area,
                    start,
                    count,
                ),
                MouseEventKind::Up(MouseButton::Left) if self.text_selection.release() => {
                    self.click_origin = None;
                    self.copy_selection(self.preferences.copy);
                }
                // No drag: a click. Anything under it that reacts, reacts.
                MouseEventKind::Up(MouseButton::Left)
                    if self.click_origin.take() == Some((mouse.column, mouse.row))
                        && self
                            .transcript_area
                            .contains(Position::new(mouse.column, mouse.row)) =>
                {
                    let row = start + (mouse.row - self.transcript_area.y) as usize;
                    let column = (mouse.column - self.transcript_area.x) as usize;
                    self.activate_target_at(row, column);
                }
                _ => {}
            }
        }
        match event {
            // Selection mode owns every key, so nothing reaches the draft or
            // a pending approval until Esc leaves it.
            Event::Key(key) if self.text_selection.keyboard_active() => {
                self.apply_selection_key(key_binding::translate_selection(key));
                Ok(ScreenAction::Continue)
            }
            // Approval keys apply only while the input is blank, so a draft or
            // `/quit` can still be typed; submission waits for the turn anyway.
            Event::Key(key) if self.turn.has_approval() && self.input.is_blank() => {
                match key_binding::translate_approval(key) {
                    Some(answer) => {
                        self.answer_approval(answer);
                        Ok(ScreenAction::Continue)
                    }
                    None => self.apply_action(key_binding::translate(key), backend),
                }
            }
            Event::Key(key) => self.apply_action(key_binding::translate(key), backend),
            Event::Mouse(mouse)
                if self
                    .transcript_area
                    .contains(Position::new(mouse.column, mouse.row)) =>
            {
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(3);
                    }
                    MouseEventKind::ScrollDown => {
                        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(3);
                    }
                    _ => return Ok(ScreenAction::Continue),
                }
                self.clamp_scroll();
                Ok(ScreenAction::Continue)
            }
            Event::Paste(text) => {
                self.skill_menu.dismissed = true;
                self.settings_menu.reset();
                self.input.insert_paste(&text);
                Ok(ScreenAction::Continue)
            }
            _ => Ok(ScreenAction::Continue),
        }
    }

    fn apply_action(
        &mut self,
        action: KeyAction,
        backend: &mut dyn CompletionBackend,
    ) -> Result<ScreenAction> {
        if !self.skill_menu.dismissed {
            if let Some(query) = self.input.skill_query() {
                let names = self.skill_menu.matching(&query);
                let count = names.len();
                match action {
                    KeyAction::CycleSkillScope => {
                        self.skill_menu.cycle_scope();
                        return Ok(ScreenAction::Continue);
                    }
                    KeyAction::Cancel => {
                        self.skill_menu.dismissed = true;
                        return Ok(ScreenAction::Continue);
                    }
                    KeyAction::Edit(input::EditorKey::Up | input::EditorKey::Down) if count > 0 => {
                        let delta = if action == KeyAction::Edit(input::EditorKey::Up) {
                            count - 1
                        } else {
                            1
                        };
                        self.skill_menu.selected = (self.skill_menu.selected + delta) % count;
                        return Ok(ScreenAction::Continue);
                    }
                    KeyAction::Submit if count > 0 => {
                        let name = names[self.skill_menu.selected.min(count - 1)].to_string();
                        self.input.complete_skill(&name);
                        self.skill_menu.dismissed = true;
                        return Ok(ScreenAction::Continue);
                    }
                    _ => {}
                }
            }
        }
        let text = self.input.contents();
        if action == KeyAction::Submit
            && !text.contains('\n')
            && matches!(command::parse(&text), ParsedCommand::Exit)
        {
            self.input.clear();
            self.settings_menu.reset();
            return Ok(ScreenAction::Exit);
        }
        if !self.settings_menu.dismissed
            && !CommandMenu::matching(&text, CommandContext::Chat).is_empty()
        {
            match action {
                KeyAction::Edit(input::EditorKey::Up) => {
                    self.settings_menu.navigate(&text, CommandContext::Chat, -1);
                    return Ok(ScreenAction::Continue);
                }
                KeyAction::Edit(input::EditorKey::Down) => {
                    self.settings_menu.navigate(&text, CommandContext::Chat, 1);
                    return Ok(ScreenAction::Continue);
                }
                KeyAction::Cancel => {
                    self.settings_menu.dismissed = true;
                    return Ok(ScreenAction::Continue);
                }
                KeyAction::Submit
                    if self
                        .settings_menu
                        .chosen(&text, CommandContext::Chat)
                        .is_some()
                        && (self.settings_menu.navigated
                            || text == "/"
                            || matches!(command::parse(&text), ParsedCommand::Unknown { .. })) =>
                {
                    // Preserve the draft and active turn, just like typed
                    // slash commands, until the current response finishes.
                    let command = self
                        .settings_menu
                        .chosen(&text, CommandContext::Chat)
                        .expect("matched command");
                    if self.turn.is_active()
                        && !matches!(
                            command::parse(command),
                            ParsedCommand::Exit | ParsedCommand::Mode | ParsedCommand::RevokeTrust
                        )
                    {
                        return Ok(ScreenAction::Continue);
                    }
                    self.input_history.take(&mut self.input);
                    self.input_history.remember(InputEditor::from_text(command));
                    self.dismiss_input_menus();
                    return self.dispatch_command(command, backend);
                }
                _ => {}
            }
        }
        match action {
            KeyAction::Ignore | KeyAction::CycleSkillScope => Ok(ScreenAction::Continue),
            KeyAction::SearchHistory => {
                self.input_history.start_search();
                self.dismiss_input_menus();
                Ok(ScreenAction::Continue)
            }
            KeyAction::CycleMode => {
                self.modes.cycle();
                Ok(ScreenAction::Continue)
            }
            KeyAction::Cancel => {
                // A selection or a pending approval owns Esc first; with
                // neither, Esc stops the streaming response.
                if self.turn.is_active()
                    && !self.turn.has_approval()
                    && self.text_selection.is_empty()
                {
                    self.cancel_response(backend);
                } else {
                    self.text_selection.clear();
                    self.copy.clear_status();
                }
                Ok(ScreenAction::Continue)
            }
            KeyAction::CopySelection => {
                self.copy_selection(self.preferences.copy);
                Ok(ScreenAction::Continue)
            }
            KeyAction::EnterSelectionMode => {
                self.enter_selection_mode();
                Ok(ScreenAction::Continue)
            }
            KeyAction::Submit => self.submit_input(backend),
            KeyAction::StashInput => {
                if !text.trim().is_empty() {
                    if text.len() > input_history::InputHistory::MAX_BYTES {
                        self.push_notice(
                            "Draft exceeds the 64 KiB recall limit; input kept.".into(),
                        );
                    } else {
                        self.remember_input();
                    }
                }
                Ok(ScreenAction::Continue)
            }
            KeyAction::ClearInputOrExit => {
                if self.input.is_blank() {
                    Ok(ScreenAction::Exit)
                } else {
                    self.input_history.take(&mut self.input);
                    self.dismiss_input_menus();
                    Ok(ScreenAction::Continue)
                }
            }
            KeyAction::ExitIfInputEmpty => {
                if self.input.is_blank() {
                    Ok(ScreenAction::Exit)
                } else {
                    Ok(ScreenAction::Continue)
                }
            }
            KeyAction::ToggleToolOutput => {
                self.expanded_tools = !self.expanded_tools;
                self.text_selection.clear();
                self.mark_dirty(0);
                Ok(ScreenAction::Continue)
            }
            KeyAction::CycleThinkingLevel => {
                self.thinking = self.thinking.next();
                thinking::write(&self.state_dir, self.thinking)?;
                self.recorder.thinking_changed(self.thinking.as_str());
                Ok(ScreenAction::Continue)
            }
            KeyAction::JumpToTop => {
                self.scroll_from_bottom = usize::MAX;
                self.clamp_scroll();
                Ok(ScreenAction::Continue)
            }
            KeyAction::JumpToBottom => {
                self.scroll_from_bottom = 0;
                Ok(ScreenAction::Continue)
            }
            KeyAction::ScrollTowardOlder => {
                let page = self.transcript_height.max(1);
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(page);
                self.clamp_scroll();
                Ok(ScreenAction::Continue)
            }
            KeyAction::ScrollTowardNewer => {
                let page = self.transcript_height.max(1);
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(page);
                Ok(ScreenAction::Continue)
            }
            KeyAction::Edit(key @ (input::EditorKey::Up | input::EditorKey::Down)) => {
                let older = key == input::EditorKey::Up;
                if !self
                    .input
                    .move_vertical(self.transcript_width, if older { -1 } else { 1 })
                {
                    self.input_history.navigate(&mut self.input, older);
                    self.dismiss_input_menus();
                }
                Ok(ScreenAction::Continue)
            }
            KeyAction::Edit(key) => {
                self.settings_menu.reset();
                let shrinking_query = key == input::EditorKey::Backspace
                    && !self.skill_menu.dismissed
                    && self
                        .input
                        .skill_query()
                        .is_some_and(|query| !query.is_empty());
                self.input.apply(key, self.transcript_width);
                match key {
                    input::EditorKey::Character('$') if self.input.skill_query().is_some() => {
                        self.skill_menu.reset();
                    }
                    input::EditorKey::Character(c) if crate::skills::query_char(c) => {
                        self.skill_menu.selected = 0;
                    }
                    input::EditorKey::Backspace if shrinking_query => {
                        self.skill_menu.selected = 0;
                    }
                    _ => self.skill_menu.dismissed = true,
                }
                Ok(ScreenAction::Continue)
            }
        }
    }

    /// Transcript row shown at the top of the viewport.
    fn visible_start(&mut self) -> usize {
        self.row_count()
            .saturating_sub(self.scroll_from_bottom)
            .saturating_sub(self.transcript_height)
    }

    /// One auto-scroll step for a drag held on a viewport edge. Returns
    /// whether the viewport moved; the selection focus follows the pointer.
    fn auto_scroll(&mut self) -> bool {
        let Some(direction) = self.text_selection.edge(self.transcript_area) else {
            return false;
        };
        let before = self.scroll_from_bottom;
        match direction {
            selection::AutoScroll::Older => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(1);
                self.clamp_scroll();
            }
            selection::AutoScroll::Newer => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(1);
            }
        }
        if self.scroll_from_bottom == before {
            return false;
        }
        let count = self.row_count();
        let start = self.visible_start();
        self.text_selection
            .follow(self.transcript_area, start, count);
        true
    }

    /// Per-frame work that is not driven by an event.
    fn tick(&mut self) -> bool {
        self.recorder.checkpoint();
        if self.text_selection.edge(self.transcript_area).is_none() {
            self.auto_scroll_at = None;
            return false;
        }
        let due = self
            .auto_scroll_at
            .is_none_or(|last| last.elapsed() >= AUTO_SCROLL_INTERVAL);
        if due && self.auto_scroll() {
            self.auto_scroll_at = Some(Instant::now());
            return true;
        }
        false
    }

    fn enter_selection_mode(&mut self) {
        let count = self.row_count();
        if count == 0 {
            self.push_notice("nothing to select: the transcript is empty".to_string());
            return;
        }
        self.settings_menu.reset();
        self.copy.clear_status();
        // Start on the newest visible row; the draft is left untouched.
        let last_visible = count
            .saturating_sub(self.scroll_from_bottom)
            .saturating_sub(1);
        self.text_selection.enter_keyboard(last_visible);
    }

    fn apply_selection_key(&mut self, key: key_binding::SelectionKey) {
        use key_binding::SelectionKey;
        match key {
            SelectionKey::Move(movement) => {
                self.sync_layout();
                let page = self.transcript_height.max(1);
                self.text_selection
                    .move_cursor(movement, self.layout.rows(), page);
                self.scroll_to_cursor();
            }
            SelectionKey::Visual(mode) => {
                self.sync_layout();
                self.text_selection.toggle_visual(mode, self.layout.rows());
            }
            SelectionKey::Yank | SelectionKey::YankRaw => {
                if self.text_selection.visual_active() {
                    // The highlight stays, as after a mouse copy, so a failed
                    // clipboard write can be retried with Ctrl+Y.
                    let form = if matches!(key, SelectionKey::YankRaw) {
                        preferences::CopyForm::Raw
                    } else {
                        self.preferences.copy
                    };
                    self.copy_selection(form);
                    self.text_selection.leave_keyboard();
                }
            }
            SelectionKey::Open => {
                if let Some(cursor) = self.text_selection.cursor() {
                    self.activate_target_at(cursor.row, cursor.column);
                }
            }
            SelectionKey::Exit => {
                self.text_selection.clear();
                self.copy.clear_status();
            }
            SelectionKey::Ignore => {}
        }
    }

    /// Scrolls just enough to keep the keyboard cursor inside the viewport.
    fn scroll_to_cursor(&mut self) {
        let Some(cursor) = self.text_selection.cursor() else {
            return;
        };
        let count = self.row_count();
        let height = self.transcript_height.max(1);
        let start = self.visible_start();
        if cursor.row < start {
            self.scroll_from_bottom = count.saturating_sub(height).saturating_sub(cursor.row);
        } else if cursor.row >= start + height {
            self.scroll_from_bottom = count.saturating_sub(cursor.row + 1);
        }
        self.clamp_scroll();
    }

    fn copy_selection(&mut self, form: preferences::CopyForm) {
        self.sync_layout();
        let rows = self.layout.rows();
        let text = match form {
            preferences::CopyForm::Rendered => self.text_selection.text(rows),
            preferences::CopyForm::Raw => self.text_selection.raw_text(rows),
        };
        if let Some(text) = text {
            let label = match form {
                preferences::CopyForm::Rendered => "Selection copied",
                preferences::CopyForm::Raw => "Selection copied (raw markdown)",
            };
            self.copy.queue(text, label);
        }
    }

    /// Act on the target under a transcript cell: open a URL, open a file in
    /// the editor, or copy a code block. Nothing happens on plain text.
    fn activate_target_at(&mut self, row: usize, column: usize) {
        self.sync_layout();
        let Some(target) = self
            .layout
            .rows()
            .get(row)
            .and_then(|row| row.target_at(column))
            .cloned()
        else {
            return;
        };
        match target {
            transcript::render::Target::Url(url) => {
                let env = crate::clipboard::Environment::detect();
                match open::url_argv(&env, &url) {
                    Some(argv) => match open::spawn(&argv) {
                        Ok(()) => self.push_notice(format!("opened {url}")),
                        Err(reason) => self.push_alert(format!("{reason} for {url}")),
                    },
                    None => self.push_alert(format!("not opened: {url}")),
                }
            }
            transcript::render::Target::File { path, line, column } => {
                let editor = open::editor_argv(
                    self.preferences.editor.as_deref(),
                    |name| std::env::var(name).ok().filter(|v| !v.is_empty()),
                    on_path,
                    &path,
                    line,
                    column,
                );
                let place = match line {
                    Some(line) => format!("{path}:{line}"),
                    None => path.clone(),
                };
                match editor {
                    open::Editor::Argv(argv) => match open::spawn(&argv) {
                        Ok(()) => self.push_notice(format!("opened {place} in {}", argv[0])),
                        Err(reason) => self.push_alert(format!("{reason} for {place}")),
                    },
                    open::Editor::Terminal(name) => self.push_alert(format!(
                        "{name} runs in the terminal and cannot open over chat; /editor code|cursor|zed|subl or an argv template"
                    )),
                    open::Editor::None => self.push_alert(
                        "no editor: set /editor code|cursor|zed|subl or an argv template with {path} {line} {column}".to_string(),
                    ),
                }
            }
            transcript::render::Target::Copy(text) => {
                self.copy.queue(text.to_string(), "Code block copied");
            }
        }
    }

    fn poll_clipboard(&mut self) -> bool {
        self.copy.poll()
    }

    fn poll_backend(&mut self) -> bool {
        let mut changed = false;
        if let Some(receiver) = self.turn.active_mut().and_then(|turn| turn.receiver.take()) {
            // Compute wrapped row count at most once per drained batch when
            // scrolled up, avoiding O(tokens^2) re-layout per streaming event.
            let mut previous_rows: Option<usize> = None;
            loop {
                match receiver.try_recv() {
                    Ok(event) => {
                        if previous_rows.is_none() && self.scroll_from_bottom > 0 {
                            previous_rows = Some(self.row_count());
                        }
                        changed = true;
                        let finished = self.apply_event_inner(event);
                        if finished {
                            self.turn = TurnState::Idle;
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => {
                        if let Some(turn) = self.turn.active_mut() {
                            turn.receiver = Some(receiver);
                        }
                        break;
                    }
                    Err(TryRecvError::Disconnected) => {
                        changed = true;
                        self.prompt_queue_held = true;
                        self.turn = TurnState::Idle;
                        break;
                    }
                }
            }
            if let Some(previous_rows) = previous_rows {
                if self.scroll_from_bottom > 0 {
                    let current_rows = self.row_count();
                    self.scroll_from_bottom = self
                        .scroll_from_bottom
                        .saturating_add(current_rows.saturating_sub(previous_rows));
                }
            }
        }
        if let Some(hooks) = self.service_hooks.clone() {
            for task in hooks.drain_task_updates() {
                self.upsert_child_task(&task);
                changed = true;
            }
        }
        let mut still_pending = Vec::new();
        for rx in std::mem::take(&mut self.worker_open_notices) {
            match rx.try_recv() {
                Ok(Ok(notice)) => {
                    self.push_notice(notice);
                    changed = true;
                }
                Ok(Err(error)) => {
                    self.push_alert(error);
                    changed = true;
                }
                Err(TryRecvError::Empty) => still_pending.push(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        self.worker_open_notices = still_pending;
        changed | self.poll_location()
    }

    /// Start the next queued prompt after a turn ended cleanly. One prompt
    /// per turn: the dequeued prompt goes through `send_transcript`, so it
    /// records, admits under the current mode, and reports like a typed one.
    /// Failure or cancellation holds pending work until explicit resume.
    fn drain_prompt_queue(&mut self, backend: &mut dyn CompletionBackend) {
        if self.turn.is_active() || self.queue_view.is_some() || self.modes.dialog.is_some() {
            return;
        }
        if self.prompt_queue.is_empty() {
            return;
        }
        if self.prompt_queue_held || self.resend_available {
            return;
        }
        match self.admit_prompt() {
            Ok(true) => {}
            result => {
                self.prompt_queue_held = true;
                if let Err(error) = result {
                    self.push_alert(error.to_string());
                }
                return;
            }
        }
        let Some(queued) = self.prompt_queue.pop_front() else {
            return;
        };
        self.turn_skills = queued.skills;
        self.push_message(ChatMessage::new(TranscriptRole::Operator, queued.text));
        self.scroll_from_bottom = 0;
        self.send_transcript(backend);
    }

    /// Land a finished Git status probe, then start the one a drained batch
    /// of tool returns asked for. One probe at a time, never on this thread.
    fn poll_location(&mut self) -> bool {
        if let Some((directory, git_status)) = self.location_probe.poll() {
            self.location_directory = directory;
            self.location_git = git_status;
            return true;
        }
        false
    }

    fn draw(&mut self, frame: &mut ratatui_core::terminal::Frame) {
        self.spinner_frame = self.spinner_frame.wrapping_add(1);
        let preview = self.input_history.search_preview();
        let input = preview.as_ref().unwrap_or(&self.input).viewport(
            frame.area().width as usize,
            frame.area().height.saturating_sub(3) as usize,
        );
        let input_rows = input.lines.len() as u16;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(1),
                Constraint::Length(input_rows),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(frame.area());
        let pending_height = if self.prompt_queue.is_empty() {
            0
        } else {
            (self.prompt_queue.len().min(3) + 2 + usize::from(self.prompt_queue.len() > 3)) as u16
        };
        let pending = Layout::vertical([Constraint::Min(0), Constraint::Length(pending_height)])
            .split(chunks[0]);
        let mut chunks = chunks.to_vec();
        chunks[0] = pending[0];
        self.draw_pending_queue(frame, pending[1]);
        self.transcript_area = chunks[0];
        if self.transcript_width != chunks[0].width as usize {
            self.text_selection.clear();
        }
        self.transcript_width = chunks[0].width as usize;
        self.transcript_height = chunks[0].height as usize;
        self.clamp_scroll();
        self.text_selection.clamp_cursor(self.layout.rows());
        let row_count = self.layout.len();
        let (mut visible, visible_start) = transcript::render::visible_lines(
            self.layout.rows(),
            self.transcript_width,
            self.transcript_height,
            self.scroll_from_bottom,
        );
        self.text_selection.highlight(&mut visible, visible_start);
        frame.render_widget(Paragraph::new(Text::from(visible)), chunks[0]);
        let max_scroll = row_count.saturating_sub(self.transcript_height);
        if self.mouse_capture {
            self.scroll_navigation.draw(
                frame,
                chunks[0],
                self.scroll_from_bottom < max_scroll,
                self.scroll_from_bottom > 0,
            );
        }

        let accent = Style::default().fg(self.modes.color());
        let mut activity_style = accent;
        let activity = if let Some((status, _)) = self
            .copy
            .status()
            .filter(|(_, when)| when.elapsed() < Duration::from_secs(4))
        {
            format!("{status} ")
        } else if self.text_selection.keyboard_active() {
            let mode = match self.text_selection.visual_mode() {
                Some(selection::VisualMode::Char) => "VISUAL",
                Some(selection::VisualMode::Line) => "VISUAL LINE",
                None => "SELECT",
            };
            if chunks[1].width < 48 {
                format!("{mode} · Esc exits ")
            } else {
                format!("{mode} · h/j/k/l w/b move · v/V select · y yank · Esc exits ")
            }
        } else if let Some(pending) = self.turn.approval() {
            // Approval keys apply only to a blank input; say so instead of
            // advertising keys that would edit the draft.
            if self.input.is_blank() {
                pending.hint()
            } else {
                "Tool approval waiting: clear the draft (Ctrl+C) to answer ".to_string()
            }
        } else if let Some(active) = self.turn.active() {
            activity_style = transcript::theme::dim();
            let spinner = SPINNER[self.spinner_frame % SPINNER.len()];
            let verb = match &active.phase {
                TurnPhase::Reconnecting { attempt, attempts } => {
                    format!("Reconnecting {attempt}/{attempts}")
                }
                TurnPhase::RunningCommand { .. } => "Running command".to_string(),
                TurnPhase::Waiting
                | TurnPhase::Streaming { .. }
                | TurnPhase::AwaitingApproval(_) => "Thinking...".to_string(),
            };
            let clock = active
                .started
                .map(|started| format!(" · {}", transcript::theme::duration(started.elapsed())))
                .unwrap_or_default();
            if chunks[1].width < 12 {
                format!("{spinner} ")
            } else if chunks[1].width < 48 {
                format!("{spinner} {verb}{clock} ")
            } else {
                format!("{spinner} {verb}{clock} · Esc cancels ")
            }
        } else if self.resend_available && self.input.is_blank() {
            "Enter resends the last message ".to_string()
        } else {
            let skills = self.input.selected_skills();
            if skills.is_empty() {
                String::new()
            } else {
                format!("Skills: {} ", skills.join(", "))
            }
        };
        let activity_width = activity.chars().count().min(usize::from(chunks[1].width)) as u16;
        let header = Layout::horizontal([Constraint::Length(activity_width), Constraint::Min(0)])
            .split(chunks[1]);
        frame.render_widget(Paragraph::new(activity).style(activity_style), header[0]);
        let context_rule = status::render_context_rule(header[1].width as usize, &self.meters);
        frame.render_widget(Paragraph::new(context_rule).style(accent), header[1]);
        frame.render_widget(Paragraph::new(input.lines.join("\n")), chunks[2]);
        let selection_cursor = self
            .text_selection
            .cursor()
            .filter(|cursor| {
                cursor.row >= visible_start && cursor.row < visible_start + self.transcript_height
            })
            .map(|cursor| {
                (
                    chunks[0].x
                        + (cursor
                            .column
                            .min(chunks[0].width.saturating_sub(1) as usize))
                            as u16,
                    chunks[0].y + (cursor.row - visible_start) as u16,
                )
            });
        if let Some(position) = selection_cursor {
            frame.set_cursor_position(position);
        } else if chunks[2].width > 0 && chunks[2].height > 0 {
            frame.set_cursor_position((
                chunks[2].x + input.cursor_column.min(chunks[2].width as usize - 1) as u16,
                chunks[2].y + input.cursor_row.min(chunks[2].height as usize - 1) as u16,
            ));
        }
        let footer = format!(
            "─ / commands · {} · {} · /mode{} · Ctrl+O tools",
            self.modes.status(),
            self.modes.cycle_hint(),
            if self.modes.has_policy {
                format!(
                    " · {}",
                    self.actions_file
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| crate::tool_policy::FILE_NAME.into())
                )
            } else {
                String::new()
            }
        );
        let remaining = usize::from(chunks[3].width)
            .saturating_sub(unicode_width::UnicodeWidthStr::width(footer.as_str()) + 1);
        frame.render_widget(
            Paragraph::new(format!("{footer} {}", "─".repeat(remaining))).style(accent),
            chunks[3],
        );

        let model = Line::styled(
            status::session_model_segment(&self.selection, self.thinking),
            Style::default()
                .fg(Color::Indexed(103))
                .add_modifier(Modifier::DIM),
        );
        // Reserve the model first, including a gap from the workspace.
        // Context lives in the input rule and cannot move the model sideways.
        let model_width = model
            .width()
            .saturating_add(1)
            .min(chunks[4].width as usize) as u16;
        let top = Layout::horizontal([Constraint::Min(0), Constraint::Length(model_width)])
            .split(chunks[4]);
        let location = status::render_location_row(
            top[0].width as usize,
            self.location_os_icon,
            &self.location_directory,
            self.location_git.as_ref(),
        );
        frame.render_widget(Paragraph::new(location), top[0]);
        frame.render_widget(Paragraph::new(model).alignment(Alignment::Right), top[1]);
        let usage_cost = self
            .meters
            .cost_usd
            .map(|cost| format!("reported usage ${cost:.6} · "))
            .unwrap_or_default();
        let settings_status = format!(
            " {usage_cost}{}/{} · thinking {} · mouse {} ",
            self.selection.gateway,
            self.selection.model,
            self.thinking.as_str(),
            if self.mouse_capture { "on" } else { "off" },
        );
        self.settings_menu.draw(
            frame,
            chunks[0],
            &self.input.contents(),
            CommandContext::Chat,
            &settings_status,
        );
        if let Some(query) = self.input.skill_query() {
            self.skill_menu.draw(frame, chunks[0], &query);
        }
        self.modes.draw(frame, &self.workspace_root);
        self.draw_queue_manager(frame, chunks[1].y);
    }

    fn dismiss_input_menus(&mut self) {
        self.settings_menu.dismissed = true;
        self.skill_menu.dismissed = true;
    }

    fn remember_input(&mut self) {
        let entry = self.input_history.take(&mut self.input);
        self.input_history.remember(entry);
        self.dismiss_input_menus();
    }

    fn admit_prompt(&mut self) -> Result<bool> {
        if self.recorder.failure().is_some() {
            self.push_alert("Session recording stopped. Use /clear to start a new session.".into());
            return Ok(false);
        }
        if !self.turn.is_active()
            && self
                .recorder
                .session()
                .is_some_and(|session| session.pending_submission().is_some())
        {
            self.push_alert("The previous run is unresolved. Inspect its effects before using /clear. Draft kept.".into());
            return Ok(false);
        }
        if !self.modes.has_policy
            && self.modes.selected != crate::tool_policy::ExecutionMode::Policy
            && crate::tool_policy::workspace_file(&self.workspace_root)
                .symlink_metadata()
                .is_ok()
        {
            self.modes
                .refresh_policy(&self.workspace_root, self.actions_file.as_deref())?;
            self.push_notice("New workspace policy detected; custom rules now apply.".into());
        }
        if self.modes.has_policy
            && self.actions_file.is_none()
            && !crate::tool_policy::workspace_file(&self.workspace_root).is_file()
        {
            self.push_alert("Workspace policy is missing; restore it or reopen chat to review workspace trust. Draft kept.".into());
            return Ok(false);
        }
        if self.recorder.over_budget() {
            self.push_alert(
                "Session budget reached; queue paused. /clear starts a new session.".into(),
            );
            return Ok(false);
        }
        Ok(true)
    }

    fn submit_input(&mut self, backend: &mut dyn CompletionBackend) -> Result<ScreenAction> {
        let trimmed = self.input.contents();
        let trimmed = trimmed.trim();
        if matches!(trimmed, "/mode" | "/mode revoke" | "/workers" | "/tasks")
            || trimmed.starts_with("/worker ")
        {
            let text = self.input.contents();
            self.remember_input();
            return self.dispatch_command(text.trim(), backend);
        }
        if !self.input.contents().trim_start().starts_with('/') && !self.admit_prompt()? {
            return Ok(ScreenAction::Continue);
        }
        // While a turn is active, a plain prompt joins the FIFO queue and runs
        // when the current turn ends; no second billed request is launched.
        // Slash commands keep their local behavior below.
        let text = self.input.contents();
        if text.trim().is_empty() {
            if !self.turn.is_active() && self.resend_available {
                self.send_transcript(backend);
            }
            return Ok(ScreenAction::Continue);
        }
        if self.turn.is_active()
            || (!self.prompt_queue.is_empty() && !text.trim_start().starts_with('/'))
        {
            if text.trim_start().starts_with('/') {
                return Ok(ScreenAction::Continue);
            }
            if self.prompt_queue.len() >= 64 || text.len() > 64 * 1024 {
                self.push_alert("Queue limit: 64 prompts, 64 KiB per prompt. Draft kept.".into());
                return Ok(ScreenAction::Continue);
            }
            let skills = self.input.selected_skills();
            self.remember_input();
            let queued_text = text;
            self.next_queue_id += 1;
            self.prompt_queue.push_back(QueuedPrompt {
                id: self.next_queue_id,
                text: queued_text,
                skills,
            });
            self.scroll_from_bottom = 0;
            return Ok(ScreenAction::Continue);
        }
        let skills = self.input.selected_skills();
        self.remember_input();
        if text.trim_start().starts_with('/') {
            return self.dispatch_command(text.trim(), backend);
        }
        self.turn_skills = skills;
        self.push_message(ChatMessage::new(TranscriptRole::Operator, text));
        self.scroll_from_bottom = 0;
        self.send_transcript(backend);
        Ok(ScreenAction::Continue)
    }

    /// Start a turn from the transcript as it stands. Screen-only rows stay
    /// behind.
    fn send_transcript(&mut self, backend: &mut dyn CompletionBackend) {
        self.resend_available = false;
        self.refresh_location();
        // The operator's line is on disk before the request goes out. A
        // resend after a transport failure is the same turn again.
        let prompt = self
            .messages
            .iter()
            .rev()
            .find(|message| !message.role.is_notice())
            .filter(|message| message.role == TranscriptRole::Operator)
            .map(|message| message.text.clone());
        if let Some(prompt) = &prompt {
            self.recorder.begin_turn(
                &session::open_store(&self.state_dir),
                &self.workspace_root,
                &self.selection,
                self.thinking.as_str(),
                prompt,
                serde_json::json!({
                    "mode": self.modes.selected,
                    "skills": self.turn_skills,
                    "tools": self.actions_file.as_ref().map(|path| path.display().to_string()),
                }),
            );
            if self.recorder.enabled() && self.recorder.confirm().is_err() {
                self.prompt_queue_held = true;
                self.surface_recording_failure();
                return;
            }
        }
        self.modes.active = Some(self.modes.selected.clone());
        let request = ChatRequest {
            mode: self.modes.selected.clone(),
            // A retry whose history already contains tool results replays that
            // exchange, rather than recording the explicit loads a second time.
            skills: if prompt.is_some() {
                self.turn_skills.clone()
            } else {
                Vec::new()
            },
            selection: self.selection.clone(),
            thinking: self.thinking,
            messages: self
                .messages
                .iter()
                .filter(|message| !message.role.is_notice())
                .cloned()
                .collect(),
        };
        self.meters.context_tokens = None;
        self.meters.context_window = None;
        self.turn = TurnState::start(backend.submit(request));
        self.report_status(crate::osc7501::State::Working, "");
    }

    /// The footer row that closes a turn: `done in 12s · 14:02`. A notice
    /// with `elapsed` set is what the formatter right-aligns and dims.
    fn push_turn_footer(&mut self, verb: &str) {
        let Some(started) = self.turn.active_mut().and_then(|turn| turn.started.take()) else {
            return;
        };
        let elapsed = started.elapsed();
        let now = crate::util::rfc3339::unix_now();
        let stamp = match self.preferences.clock {
            preferences::Clock::Utc => format!("{}Z", crate::util::localtime::hhmm(now, 0)),
            preferences::Clock::Local => match crate::util::localtime::utc_offset(now) {
                Some(offset) => crate::util::localtime::hhmm(now, offset),
                None => format!("{}Z", crate::util::localtime::hhmm(now, 0)),
            },
        };
        let mut footer = ChatMessage::new(
            TranscriptRole::Notice,
            format!("{verb} {} · {stamp}", transcript::theme::duration(elapsed)),
        );
        footer.elapsed = Some(elapsed);
        self.push_message(footer);
    }

    /// The sidebar row for this chat: directory and model.
    fn status_title(&self) -> String {
        let directory = self
            .workspace_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string());
        format!("{directory} · {}", self.selection.model)
    }

    fn report_status(&self, state: crate::osc7501::State, msg: &str) {
        self.status.state(state, &self.status_title(), msg);
    }

    fn dispatch_command(
        &mut self,
        text: &str,
        backend: &mut dyn CompletionBackend,
    ) -> Result<ScreenAction> {
        match command::parse(text) {
            ParsedCommand::Mode => {
                if let Err(err) = self
                    .modes
                    .refresh_policy(&self.workspace_root, self.actions_file.as_deref())
                {
                    self.push_alert(err.to_string());
                    return Ok(ScreenAction::Continue);
                }
                self.modes.open_picker();
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::RevokeTrust => {
                mode::remember(&self.state_dir.state, &self.workspace_root, false)?;
                self.modes.trusted = false;
                self.modes.selected = crate::tool_policy::ExecutionMode::ReadOnly;
                self.push_notice(
                    "Workspace trust revoked; Plan selected for the next turn.".into(),
                );
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::ReopenModelPicker => Ok(ScreenAction::ReopenModelPicker),
            ParsedCommand::OpenCatalog => Ok(ScreenAction::OpenCatalog),
            ParsedCommand::Login => Ok(ScreenAction::Login),
            ParsedCommand::Gateway => Ok(ScreenAction::Gateway),
            ParsedCommand::Exit => Ok(ScreenAction::Exit),
            ParsedCommand::Clear => {
                // Enter waits for the turn, so this is defensive: a cleared
                // transcript must never leave a worker streaming into it.
                if self.turn.is_active() {
                    backend.cancel();
                    self.recorder.cancel_turn();
                }
                self.recorder.reset();
                self.input_history = Default::default();
                self.input.clear();
                backend.reset();
                self.messages.clear();
                self.task_rows.clear();
                self.auto_opened_tasks.clear();
                self.dirty = transcript::render::Dirty::From(0);
                self.text_selection.clear();
                self.meters.clear_counts();
                self.scroll_from_bottom = 0;
                self.turn = TurnState::Idle;
                self.resend_available = false;
                self.prompt_queue.clear();
                self.prompt_queue_held = false;
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::SetMouse(enabled) => {
                self.mouse_capture = enabled;
                self.text_selection.clear();
                // Clear old pointer coordinates and hit targets across modes.
                self.scroll_navigation = scroll_navigation::ScrollNavigation::default();
                self.show_mouse_mode();
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::ShowMouse => {
                self.show_mouse_mode();
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::Copy(form) => {
                if let Some(form) = form {
                    self.preferences.copy = form;
                    preferences::write(&self.state_dir, &self.preferences)?;
                }
                self.push_notice(match self.preferences.copy {
                    preferences::CopyForm::Rendered => {
                        "copy rendered: selections copy text as drawn; Y yanks raw markdown"
                            .to_string()
                    }
                    preferences::CopyForm::Raw => {
                        "copy raw: selections copy the model's markdown source".to_string()
                    }
                });
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::Clock(clock) => {
                if let Some(clock) = clock {
                    self.preferences.clock = clock;
                    preferences::write(&self.state_dir, &self.preferences)?;
                }
                self.push_notice(match self.preferences.clock {
                    preferences::Clock::Local => "clock local".to_string(),
                    preferences::Clock::Utc => "clock utc".to_string(),
                });
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::Editor(editor) => {
                if let Some(editor) = editor {
                    self.preferences.editor = Some(editor).filter(|e| !e.is_empty());
                    preferences::write(&self.state_dir, &self.preferences)?;
                }
                self.push_notice(match &self.preferences.editor {
                    Some(editor) => format!("editor {editor}"),
                    None => format!(
                        "editor unset: {}; /editor code|cursor|zed|subl|idea|hx or an argv template with {{path}} {{line}} {{column}}",
                        if on_path("code") { "code found on PATH" } else { "$AHI_EDITOR, $VISUAL, $EDITOR, then code on PATH" }
                    ),
                });
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::Markdown(enabled) => {
                self.preferences.markdown = enabled;
                preferences::write(&self.state_dir, &self.preferences)?;
                self.dirty = transcript::render::Dirty::From(0);
                self.push_notice(if enabled {
                    "markdown on".to_string()
                } else {
                    "plain text: markdown is shown as written; /markdown renders again".to_string()
                });
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::Select => {
                self.enter_selection_mode();
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::ShowThinking => {
                let level = self.thinking.as_str();
                self.push_notice(format!("thinking {level}"));
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::SetThinking(level) => {
                self.thinking = level;
                thinking::write(&self.state_dir, level)?;
                self.recorder.thinking_changed(level.as_str());
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::UnknownThinkingLevel { level } => {
                self.push_notice(format!("unknown thinking level {level}"));
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::ListWorkers => {
                let Some(hooks) = &self.service_hooks else {
                    self.push_notice(
                        "worker tasks require the session service (`ahi serve`)".into(),
                    );
                    return Ok(ScreenAction::Continue);
                };
                match hooks.list_tasks() {
                    Ok(tasks) if tasks.is_empty() => {
                        self.push_notice("no worker tasks in this session".into());
                    }
                    Ok(tasks) => {
                        let lines: Vec<String> = tasks
                            .iter()
                            .map(|t| {
                                format!(
                                    "• {} ({}) — ahi tui --session {}",
                                    session::format_child_task(t),
                                    t.task_id,
                                    t.child_session
                                )
                            })
                            .collect();
                        self.push_notice(format!("Worker tasks:\n{}", lines.join("\n")));
                    }
                    Err(err) => self.push_alert(err),
                }
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::CancelWorker(selector) => {
                let Some(hooks) = &self.service_hooks else {
                    self.push_notice(
                        "worker tasks require the session service (`ahi serve`)".into(),
                    );
                    return Ok(ScreenAction::Continue);
                };
                match hooks.cancel_task(&selector) {
                    Ok(reply) => {
                        let status = reply["status"].as_str().unwrap_or("cancel_requested");
                        let task_id = reply["task_id"].as_str().unwrap_or(&selector);
                        if reply["already_terminal"] == true {
                            self.push_notice(format!("worker task {task_id} is already {status}"));
                        } else {
                            self.push_notice(format!(
                                "cancel requested for worker task {task_id}; waiting for terminal status"
                            ));
                        }
                    }
                    Err(err) => self.push_alert(err),
                }
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::OpenWorker(selector) => {
                let Some(hooks) = &self.service_hooks else {
                    self.push_notice(
                        "worker tasks require the session service (`ahi serve`)".into(),
                    );
                    return Ok(ScreenAction::Continue);
                };
                match hooks.list_tasks() {
                    Ok(tasks) => match worker_view::select_task(&tasks, &selector) {
                        Some(task) => {
                            let label = task.label.clone();
                            let child_session = task.child_session.clone();
                            self.launch_worker_in_rex(&label, &child_session);
                        }
                        None => {
                            self.push_alert(format!("no worker task `{selector}` in this session"));
                        }
                    },
                    Err(err) => self.push_alert(err),
                }
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::WorkerAutoOpen(choice) => {
                if let Some(enabled) = choice {
                    self.rex_auto_open = enabled;
                }
                let state_label = if self.rex_auto_open { "on" } else { "off" };
                let target_note = if self.rex_target.is_some() {
                    "Rex target configured"
                } else {
                    "no Rex target configured; set AHI_REX_SERVER / AHI_REX_SESSION or run inside Rex"
                };
                self.push_notice(format!(
                    "worker Rex auto-open: {state_label} ({target_note})"
                ));
                Ok(ScreenAction::Continue)
            }
            ParsedCommand::Unknown { name } => {
                self.push_notice(format!("unknown command {name}"));
                Ok(ScreenAction::Continue)
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_event(&mut self, event: ResponseEvent) -> bool {
        // A nonzero offset means the reader has left live-follow mode. Grow
        // that offset with the transcript so the same rows remain visible.
        // Count wrapped rows, not newlines: streamed text can soft-wrap too.
        let previous_rows = (self.scroll_from_bottom > 0).then(|| self.row_count());
        let finished = self.apply_event_inner(event);
        if let Some(previous_rows) = previous_rows {
            let current_rows = self.row_count();
            self.scroll_from_bottom = self
                .scroll_from_bottom
                .saturating_add(current_rows.saturating_sub(previous_rows));
        }
        finished
    }

    fn apply_event_inner(&mut self, event: ResponseEvent) -> bool {
        if !matches!(event, ResponseEvent::Reconnecting { .. }) {
            if let Some(active) = self.turn.active_mut() {
                if matches!(active.phase, TurnPhase::Reconnecting { .. }) {
                    active.clear_phase();
                }
            }
        }
        let finished = match event {
            ResponseEvent::Reconnecting { attempt, attempts } => {
                self.turn.ensure_active().phase = TurnPhase::Reconnecting { attempt, attempts };
                false
            }
            ResponseEvent::TextDelta(text) => {
                self.recorder.text(&text);
                let index = self.streaming_message();
                self.messages[index].text.push_str(&text);
                if self.expanded_tools {
                    if index + 1 == self.messages.len() {
                        self.mark_appended_last();
                    } else {
                        self.mark_dirty(index);
                    }
                }
                false
            }
            ResponseEvent::ToolCallsRequested { calls, native } => {
                // The calls end the assistant message that requested them and
                // are replayed with their results on later requests. They are
                // on disk before any of them runs.
                self.recorder.calls(&calls, native.as_ref());
                let index = self.streaming_message();
                let names: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
                self.report_status(crate::osc7501::State::Working, &names.join(", "));
                self.messages[index].tool = Some(ToolPayload::Calls { calls, native });
                self.mark_dirty(index);
                if let Some(active) = self.turn.active_mut() {
                    if matches!(active.phase, TurnPhase::Streaming { .. }) {
                        active.clear_phase();
                    }
                }
                false
            }
            ResponseEvent::ProviderAttempt(reply) => {
                reply.send(self.recorder.provider_attempt());
                false
            }
            ResponseEvent::ConfirmRecording(reply) => {
                reply.send(self.recorder.confirm());
                false
            }
            ResponseEvent::ToolApprovalRequested(request) => {
                let waiting = request
                    .calls
                    .first()
                    .map(|call| format!("{} {}", call.tool, call.target))
                    .unwrap_or_default();
                self.status.blocked(
                    crate::osc7501::Kind::Permission,
                    &self.status_title(),
                    &waiting,
                );
                self.push_notice(String::new());
                let pending = approval::PendingApproval::new(request, self.messages.len() - 1);
                self.messages[pending.notice_index].text = pending.prompt();
                self.mark_dirty(pending.notice_index);
                // Replacing an unanswered approval drops its reply: a denial.
                self.turn.ensure_active().phase = TurnPhase::AwaitingApproval(Box::new(pending));
                false
            }
            ResponseEvent::Usage {
                input_tokens,
                cost_usd,
                ..
            } => {
                self.meters.record_usage(input_tokens, cost_usd);
                false
            }
            ResponseEvent::ContextWindow(window) => {
                self.meters.set_context_window(window);
                false
            }
            ResponseEvent::CommandStarted { call_id } => {
                let index = self.messages.len();
                self.push_notice("Running command …".into());
                self.turn.ensure_active().phase = TurnPhase::RunningCommand {
                    call_id: call_id.clone(),
                    row: index,
                    prefix: Vec::new(),
                };
                self.recorder.command_started(call_id);
                self.report_status(crate::osc7501::State::Working, "running command");
                false
            }
            ResponseEvent::CommandStdout { call_id, bytes } => {
                let update = self
                    .turn
                    .active_mut()
                    .and_then(|active| match &mut active.phase {
                        TurnPhase::RunningCommand {
                            call_id: id,
                            row,
                            prefix,
                        } if id == &call_id => {
                            let room = (32usize * 1024).saturating_sub(prefix.len());
                            prefix.extend_from_slice(&bytes[..room.min(bytes.len())]);
                            let text: String = String::from_utf8_lossy(prefix)
                                .chars()
                                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                                .collect();
                            Some((*row, text))
                        }
                        _ => None,
                    });
                if let Some((index, text)) = update {
                    if !self.is_live_command_row(index) {
                        return false;
                    }
                    self.messages[index].text = format!("Running command · stdout\n{text}");
                    self.mark_dirty(index);
                }
                false
            }
            ResponseEvent::ToolCallReturned => {
                // A tool may change HEAD even when it reports an error.
                // Refresh once per drained batch, never on the rendering timer.
                self.location_probe.mark_dirty();
                false
            }
            ResponseEvent::ToolResult {
                call_id,
                tool,
                output,
                content,
                exit_code,
                detail,
                elapsed,
                record,
            } => {
                let replace = self
                    .turn
                    .active_mut()
                    .and_then(ActiveTurn::take_live_command)
                    .filter(|(id, _, _)| id == &call_id)
                    .map(|(_, row, _)| row);
                let presentation = ahi_durable::ToolPresentation::new(detail, elapsed);
                self.recorder.tool_result(
                    &call_id,
                    &tool,
                    &output,
                    &content,
                    exit_code,
                    presentation.clone(),
                );
                if let Some(record) = record.as_deref() {
                    self.recorder.skill_load(record);
                }
                let mut message = ChatMessage::new(TranscriptRole::Tool { exit_code }, output);
                message.tool = Some(ToolPayload::Result {
                    call_id,
                    name: tool,
                    content,
                });
                message.detail = presentation.detail;
                message.elapsed = Some(presentation.elapsed);
                if let Some(row) = replace.filter(|row| self.is_live_command_row(*row)) {
                    self.messages[row] = message;
                    self.mark_dirty(row);
                } else {
                    self.push_message(message);
                }
                if let Some(active) = self.turn.active_mut() {
                    if matches!(active.phase, TurnPhase::Streaming { .. }) {
                        active.clear_phase();
                    }
                }
                false
            }
            ResponseEvent::Completed => {
                let answer = self
                    .turn
                    .streaming_reply()
                    .map_or("", |i| self.messages[i].text.as_str());
                let answer_owned = answer.to_string();
                if let Some(active) = self.turn.active_mut() {
                    let _ = active.take_approval();
                }
                self.recorder.end_turn();
                if self.recorder.failure().is_some() {
                    self.prompt_queue_held = true;
                    self.report_status(crate::osc7501::State::Error, "session recording failed");
                    self.push_turn_footer("failed in");
                } else {
                    self.report_status(crate::osc7501::State::Done, &answer_owned);
                    if answer_owned.trim_start().starts_with("<tool_call>")
                        && !self
                            .messages
                            .iter()
                            .rev()
                            .take_while(|m| m.role != TranscriptRole::Operator)
                            .any(|m| m.tool.is_some())
                    {
                        self.push_notice(TOOL_MARKUP_NOTICE.into());
                    }
                    self.push_turn_footer("done in");
                }
                true
            }
            ResponseEvent::Failed { message, kind } => {
                self.interrupt_command();
                if let Some(active) = self.turn.active_mut() {
                    let _ = active.take_approval();
                }
                // A failed turn must not fire the next queued prompt: the
                // failure may be ambiguous and the effects unverified.
                self.prompt_queue_held = true;
                self.recorder
                    .fail_turn(&format!("{kind:?}").to_ascii_lowercase(), &message);
                // A service turn takes a new operator prompt, not an in-flight
                // tool continuation. Never turn a failed continuation into a
                // fresh prompt that could repeat the preceding side effects.
                let tail = self
                    .messages
                    .iter()
                    .rev()
                    .find(|m| !m.role.is_notice())
                    .map(|m| m.role);
                self.resend_available = kind == crate::error::ErrorKind::Transport
                    && tail == Some(TranscriptRole::Operator);
                let tools_returned = self
                    .messages
                    .iter()
                    .rev()
                    .take_while(|m| m.role != TranscriptRole::Operator)
                    .any(|m| matches!(m.tool, Some(ToolPayload::Result { .. })));
                let message = if kind == crate::error::ErrorKind::Transport && tools_returned {
                    format!("{message}. Tools already returned; check their effects before sending a new prompt.")
                } else {
                    message
                };
                self.report_status(
                    crate::osc7501::State::Error,
                    &format!("{kind:?}").to_ascii_lowercase(),
                );
                self.push_alert(message);
                true
            }
        };
        if finished {
            self.turn = TurnState::Idle;
        }
        self.surface_recording_failure();
        if finished {
            self.modes.active = None;
        }
        finished
    }

    fn show_mouse_mode(&mut self) {
        self.push_notice(if self.mouse_capture {
            "mouse on: wheel and jump controls enabled; drag to select/copy, Ctrl+Y copies again, Ctrl+S selects by keyboard".to_string()
        } else {
            "mouse off: select/copy text with your terminal or Ctrl+S; use Page Up/Page Down to scroll, /mouse on for mouse controls".to_string()
        });
    }

    fn streaming_message(&mut self) -> usize {
        if let Some(index) = self.turn.streaming_reply() {
            return index;
        }
        let index = self.messages.len();
        self.push_message(ChatMessage::new(TranscriptRole::Assistant, ""));
        self.turn.ensure_active().phase = TurnPhase::Streaming { reply_index: index };
        index
    }

    fn push_notice(&mut self, text: String) {
        self.push_message(ChatMessage::new(TranscriptRole::Notice, text));
    }

    fn push_alert(&mut self, text: String) {
        self.push_message(ChatMessage::new(TranscriptRole::Alert, text));
    }

    fn close_active_turn(&mut self, backend: &mut dyn CompletionBackend) -> Result<()> {
        if !self.turn.is_active() {
            return Ok(());
        }
        backend.cancel_on_exit().map_err(Error::new)?;
        let receiver = self.turn.active_mut().and_then(|active| {
            let _ = active.take_approval();
            active.receiver.take()
        });
        if backend.session_id().is_none() {
            // The standalone recorder owns this turn. Give a running command
            // time to stop and record its result; never hang on a silent SSE read.
            let deadline = Instant::now() + crate::service::CANCEL_GRACE;
            if let Some(receiver) = receiver {
                while Instant::now() < deadline {
                    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(ResponseEvent::Completed) => {
                            self.recorder.end_turn();
                            break;
                        }
                        Ok(ResponseEvent::Failed { .. }) | Err(_) => break,
                        Ok(ResponseEvent::ToolApprovalRequested(_)) => {}
                        Ok(event) => {
                            self.apply_event(event);
                        }
                    }
                }
            }
            self.recorder.cancel_turn();
            if let Some(err) = self.recorder.failure() {
                return Err(Error::new(err));
            }
        }
        self.turn = TurnState::Idle;
        Ok(())
    }

    /// Esc during a response. The partial reply stays in the transcript and
    /// is sent with the next message, as other harnesses do; an assistant
    /// message that never received text is removed so no provider sees an
    /// empty turn. The receiver is dropped at once: the worker stops at its
    /// next read, request, or tool round and closes the connection.
    fn is_live_command_row(&self, index: usize) -> bool {
        self.messages.get(index).is_some_and(|row| {
            row.role == TranscriptRole::Notice
                && (row.text == "Running command …"
                    || row.text.starts_with("Running command · stdout\n"))
        })
    }

    fn interrupt_command(&mut self) {
        if let Some((_, row, _)) = self
            .turn
            .active_mut()
            .and_then(ActiveTurn::take_live_command)
            .filter(|(_, row, _)| self.is_live_command_row(*row))
        {
            self.messages[row].text =
                self.messages[row]
                    .text
                    .replacen("Running command", "Command interrupted", 1);
            self.mark_dirty(row);
        }
    }

    fn cancel_response(&mut self, backend: &mut dyn CompletionBackend) {
        self.prompt_queue_held = true;
        self.interrupt_command();
        backend.cancel();
        self.recorder.cancel_turn();
        self.modes.active = None;
        // Drops receiver, active phase, and start time atomically.
        let streaming_reply = self
            .turn
            .finish()
            .and_then(|active| active.streaming_reply());
        let kept = streaming_reply.is_some_and(|index| {
            if self.messages[index].text.is_empty() {
                self.messages.remove(index);
                self.mark_dirty(index);
                false
            } else {
                true
            }
        });
        self.push_alert(if kept {
            "response cancelled; the partial reply above stays in the transcript".to_string()
        } else {
            "response cancelled".to_string()
        });
        if !self.prompt_queue.is_empty() {
            let count = self.prompt_queue.len();
            self.push_notice(format!(
                "{count} queued prompt{} paused; Alt+Q to manage or resume",
                if count == 1 { "" } else { "s" }
            ));
        }
        self.scroll_from_bottom = 0;
    }

    fn answer_approval(&mut self, answer: approval::ApprovalKey) {
        let Some(pending) = self.turn.active_mut().and_then(ActiveTurn::approval_mut) else {
            return;
        };
        let complete = pending.apply(answer);
        let prompt = pending.prompt();
        let notice_index = pending.notice_index;
        if let Some(message) = self.messages.get_mut(notice_index) {
            message.text = prompt;
        }
        self.mark_dirty(notice_index);
        if complete {
            if let Some(pending) = self.turn.active_mut().and_then(ActiveTurn::take_approval) {
                pending.finish();
            }
            self.report_status(crate::osc7501::State::Working, "");
        }
        self.scroll_from_bottom = 0;
    }

    /// Probe the working directory and Git status on a worker thread. The
    /// footer keeps its last snapshot until the probe lands, so `git status`
    /// on a large tree never stalls a keystroke or a frame.
    fn refresh_location(&mut self) {
        self.location_probe.start();
    }

    /// Block until the in-flight Git status probe lands. Tests only.
    #[cfg(test)]
    fn wait_for_location(&mut self) {
        if let Some((directory, git_status)) = self.location_probe.wait() {
            self.location_directory = directory;
            self.location_git = git_status;
        }
    }

    fn clamp_scroll(&mut self) {
        let count = self.row_count();
        transcript::render::clamp_scroll(
            &mut self.scroll_from_bottom,
            count,
            self.transcript_height,
        );
    }
}

/// Run the chat screen until the operator exits or asks for the model picker.
/// `actions` is the operator's explicit policy file, used for every turn in
/// place of the working directory's `ahi.tools.yaml`.
/// How the screen runs its turns.
pub(crate) enum Engine {
    /// The engine in this process, recording the session itself (unless
    /// `record` is false for `--no-history`).
    Standalone { record: bool },
    /// The session service, which records; the screen is a client.
    Service(crate::service::client::Client),
}

/// Run the chat screen until the operator exits or asks for the model picker.
/// `actions` is the operator's explicit policy file, used for every turn in
/// place of the working directory's `ahi.tools.yaml`.
pub(crate) fn interact(
    state_dir: &Directories,
    selection: &str,
    actions: Option<&Path>,
    engine: Engine,
    appearance: appearance::Appearance,
    reopen_picker: impl FnMut(
        PickerView,
        &str,
        Option<crate::harness::GatewayRegistration>,
    ) -> Result<PickerOutcome>,
) -> Result<ChatExit> {
    let record = matches!(engine, Engine::Standalone { record: true });
    let mut screen = ChatScreen::load_recording(
        state_dir,
        selection,
        session::recorder::Recorder::new(record, crate::agent::Origin::Tui),
    );
    screen.actions_file = actions.map(Path::to_path_buf);
    let resume = program_resume::Reporter::new(state_dir, &engine, actions);
    let (backend, hooks) = backend_for(state_dir, engine, &screen, None, actions);
    screen.service_hooks = hooks;
    interact_screen(
        state_dir,
        screen,
        backend,
        None,
        appearance,
        resume,
        reopen_picker,
    )
}

struct PendingAttach {
    entries: Vec<session::Entry>,
    receiver: Receiver<ResponseEvent>,
}

/// `ahi tui --resume <id>`: the chat over a stored session, continuing it
/// with its own model and thinking level. When `ahi serve` already has an
/// active turn on `session_id`, attaches live so the screen streams it and
/// transitions seamlessly to interactive mode when it finishes.
pub(crate) fn interact_resumed(
    state_dir: &Directories,
    session_id: &str,
    actions: Option<&Path>,
    engine: Engine,
    appearance: appearance::Appearance,
    reopen_picker: impl FnMut(
        PickerView,
        &str,
        Option<crate::harness::GatewayRegistration>,
    ) -> Result<PickerOutcome>,
) -> Result<ChatExit> {
    let store = session::open_store(state_dir);
    let resume = program_resume::Reporter::new(state_dir, &engine, actions);
    let (mut screen, backend, attached): (
        ChatScreen,
        Box<dyn CompletionBackend>,
        Option<PendingAttach>,
    ) = match engine {
        // The server records; the screen reads the session and attaches live
        // when a turn is already running on the service.
        Engine::Service(mut client) => {
            let open_run = backend::service::open_run(&mut client, session_id);
            let socket = client.socket().map(Path::to_path_buf);
            let workdir = std::env::current_dir().unwrap_or_default();
            let mut service_backend = backend::service::ServiceBackend::new(
                client,
                Some(session_id.to_string()),
                workdir,
                actions.map(Path::to_path_buf),
            );
            if let Some(socket) = socket {
                service_backend = service_backend.with_local_reconnect(state_dir.clone(), socket);
            }
            let hooks = service_backend.hooks();
            if let Some(open) = open_run {
                service_backend.seed_settings(open.settings);
                match service_backend.attach_open_turn(&open.run_id) {
                    Ok(Some(attached)) => {
                        let stored = store
                            .open(session_id)
                            .map_err(|err| Error::new(err.to_string()))?;
                        let (mut screen, in_flight) = ChatScreen::load_resumed_attaching(
                            state_dir,
                            &stored,
                            &open.run_id,
                            attached.snapshot_tip,
                            attached.active_parent,
                        );
                        screen.service_hooks = Some(hooks);
                        (
                            screen,
                            Box::new(service_backend),
                            Some(PendingAttach {
                                entries: in_flight,
                                receiver: attached.receiver,
                            }),
                        )
                    }
                    Ok(None) | Err(_) => {
                        let stored = store
                            .open(session_id)
                            .map_err(|err| Error::new(err.to_string()))?;
                        let mut screen = ChatScreen::load_resumed_reading(state_dir, &stored);
                        screen.service_hooks = Some(hooks);
                        (screen, Box::new(service_backend), None)
                    }
                }
            } else {
                let stored = store
                    .open(session_id)
                    .map_err(|err| Error::new(err.to_string()))?;
                let mut screen = ChatScreen::load_resumed_reading(state_dir, &stored);
                screen.service_hooks = Some(hooks);
                (screen, Box::new(service_backend), None)
            }
        }
        // This chat writes the session, so it holds the file.
        Engine::Standalone { .. } => {
            let stored = store
                .hold(session_id)
                .map_err(|err| Error::new(err.to_string()))?;
            let screen = ChatScreen::load_resumed(state_dir, stored);
            let (backend, _) = backend_for(
                state_dir,
                engine,
                &screen,
                Some(session_id.to_string()),
                actions,
            );
            (screen, backend, None)
        }
    };
    screen.actions_file = actions.map(Path::to_path_buf);
    interact_screen(
        state_dir,
        screen,
        backend,
        attached,
        appearance,
        resume,
        reopen_picker,
    )
}

fn backend_for(
    state_dir: &Directories,
    engine: Engine,
    screen: &ChatScreen,
    session: Option<String>,
    actions: Option<&Path>,
) -> (
    Box<dyn CompletionBackend>,
    Option<backend::service::ServiceHooks>,
) {
    match engine {
        Engine::Standalone { .. } => (
            Box::new(
                HttpBackend::new(state_dir.clone(), screen.recorder.enabled())
                    .with_actions(actions.map(Path::to_path_buf)),
            ),
            None,
        ),
        Engine::Service(client) => {
            // A local socket can be reached again after the server dies; a
            // bridge cannot, its command is the operator's to restart.
            let socket = client.socket().map(Path::to_path_buf);
            let mut backend = backend::service::ServiceBackend::new(
                client,
                session,
                screen.workspace_root.clone(),
                actions.map(Path::to_path_buf),
            );
            if let Some(socket) = socket {
                backend = backend.with_local_reconnect(state_dir.clone(), socket);
            }
            let hooks = backend.hooks();
            (Box::new(backend), Some(hooks))
        }
    }
}

fn interact_screen(
    state_dir: &Directories,
    mut screen: ChatScreen,
    mut backend: Box<dyn CompletionBackend>,
    attached: Option<PendingAttach>,
    appearance: appearance::Appearance,
    mut resume: Option<program_resume::Reporter>,
    mut reopen_picker: impl FnMut(
        PickerView,
        &str,
        Option<crate::harness::GatewayRegistration>,
    ) -> Result<PickerOutcome>,
) -> Result<ChatExit> {
    screen.workspace_root = screen
        .workspace_root
        .canonicalize()
        .map_err(|e| Error::new(e.to_string()))?;
    screen.modes = mode::Modes::startup(
        &screen.workspace_root,
        &state_dir.state,
        screen.actions_file.as_deref(),
    )?;
    screen.appearance = appearance;
    screen.push_header();
    if let Some(attached) = attached {
        screen.apply_attached_turn(attached.entries, attached.receiver);
    } else {
        screen.report_status(crate::osc7501::State::Idle, "");
    }
    let backend = backend.as_mut();
    loop {
        let mut terminal =
            crate::term::try_init().map_err(|err| Error::new(format!("terminal: {err}")))?;
        let outcome =
            crossterm::execute!(std::io::stdout(), EnableBracketedPaste, DisableMouseCapture)
                .map_err(|err| Error::new(format!("enable paste: {err}")))
                .and_then(|()| session_loop(&mut terminal, &mut screen, backend, resume.as_mut()));
        let cleanup = crossterm::execute!(
            std::io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste
        );
        crate::term::restore();
        cleanup.map_err(|err| Error::new(format!("disable paste: {err}")))?;
        let outcome = outcome?;
        match outcome {
            SessionEnd::Exit => {
                screen.close_active_turn(backend)?;
                return Ok(screen.exit_output(backend));
            }
            SessionEnd::Login => {
                let notice = match crate::tui::login::run(state_dir) {
                    Ok(()) => "OpenAI login completed; model selection unchanged".to_string(),
                    Err(error) => error.to_string(),
                };
                screen.push_notice(notice);
            }
            SessionEnd::Gateway => match crate::tui::gateway::run(state_dir) {
                Ok(Some(registration)) => {
                    screen.push_notice(registration.notice.clone());
                    let provider = registration.provider_id.clone();
                    match reopen_picker(PickerView::Catalog, &provider, Some(registration))? {
                        PickerOutcome::Selected(next) => screen.choose_model(&next, backend),
                        PickerOutcome::Back => {}
                        PickerOutcome::Exit => return Ok(screen.exit_output(backend)),
                    }
                }
                Ok(None) => screen.push_notice("Gateway discovery cancelled".to_string()),
                Err(error) => screen.push_notice(error.to_string()),
            },
            SessionEnd::ReopenModelPicker | SessionEnd::OpenCatalog => {
                let view = match outcome {
                    SessionEnd::OpenCatalog => PickerView::Catalog,
                    _ => PickerView::Models,
                };
                match reopen_picker(view, &screen.selection.gateway, None)? {
                    PickerOutcome::Selected(next) => screen.choose_model(&next, backend),
                    PickerOutcome::Back => {}
                    PickerOutcome::Exit => return Ok(screen.exit_output(backend)),
                }
            }
        }
    }
}

fn session_loop(
    terminal: &mut crate::term::DefaultTerminal,
    screen: &mut ChatScreen,
    backend: &mut dyn CompletionBackend,
    mut resume: Option<&mut program_resume::Reporter>,
) -> Result<SessionEnd> {
    // Each terminal entry starts with capture disabled, including picker return.
    let mut mouse_capture = false;
    let mut needs_redraw = true;
    loop {
        if let Some(resume) = resume.as_deref_mut() {
            resume.update(
                backend
                    .session_id()
                    .or_else(|| screen.recorder.session_id()),
            );
        }
        if screen.mouse_capture != mouse_capture {
            if screen.mouse_capture {
                crossterm::execute!(std::io::stdout(), EnableMouseCapture)
            } else {
                crossterm::execute!(std::io::stdout(), DisableMouseCapture)
            }
            .map_err(|err| Error::new(format!("mouse mode: {err}")))?;
            mouse_capture = screen.mouse_capture;
            needs_redraw = true;
        }
        if needs_redraw {
            // Clipboard workers may emit OSC 52. Keep complete render sequences
            // together so a copy cannot split an ANSI command mid-frame.
            let stdout = std::io::stdout();
            let _output = stdout.lock();
            terminal
                .draw(|frame| screen.draw(frame))
                .map_err(|err| Error::new(format!("terminal draw: {err}")))?;
            needs_redraw = false;
        }
        if crossterm::event::poll(FRAME_INTERVAL).map_err(|err| Error::new(err.to_string()))? {
            loop {
                let event = crossterm::event::read().map_err(|err| Error::new(err.to_string()))?;
                needs_redraw = true;
                match screen.apply_terminal_event(event, backend)? {
                    ScreenAction::Continue => {}
                    ScreenAction::Exit => return Ok(SessionEnd::Exit),
                    ScreenAction::ReopenModelPicker => {
                        return Ok(SessionEnd::ReopenModelPicker);
                    }
                    ScreenAction::OpenCatalog => return Ok(SessionEnd::OpenCatalog),
                    ScreenAction::Login => return Ok(SessionEnd::Login),
                    ScreenAction::Gateway => return Ok(SessionEnd::Gateway),
                }
                if !crossterm::event::poll(Duration::ZERO)
                    .map_err(|err| Error::new(err.to_string()))?
                {
                    break;
                }
            }
        }
        if screen.tick() | screen.poll_clipboard() | screen.poll_backend() | screen.turn.is_active()
        {
            needs_redraw = true;
        }
        let was_active = screen.turn.is_active();
        screen.drain_prompt_queue(backend);
        if screen.turn.is_active() != was_active {
            needs_redraw = true;
        }
    }
}

/// Whether `program` is on `PATH`.
fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(program);
        candidate.is_file()
            || (cfg!(windows)
                && ["exe", "cmd", "bat"]
                    .iter()
                    .any(|ext| candidate.with_extension(ext).is_file()))
    })
}

/// Whether a workspace-relative path from the transcript names an existing
/// file or directory. Paths with a parent component never match, so a model
/// cannot make text outside the workspace clickable.
fn file_exists(root: &std::path::Path, path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains("..")
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return false;
    }
    root.join(path).symlink_metadata().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;
    use std::fs;
    use std::sync::mpsc::{self, Receiver};

    struct RecordingBackend {
        requests: Vec<ChatRequest>,
    }

    impl CompletionBackend for RecordingBackend {
        fn submit(&mut self, request: ChatRequest) -> Receiver<ResponseEvent> {
            self.requests.push(request);
            let (sender, receiver) = mpsc::channel();
            let _ = sender.send(ResponseEvent::Completed);
            receiver
        }
    }

    /// A turn that never finishes on its own; the test feeds its events.
    struct HangingBackend {
        requests: Vec<ChatRequest>,
        sender: Option<mpsc::Sender<ResponseEvent>>,
        cancels: usize,
    }

    impl CompletionBackend for HangingBackend {
        fn submit(&mut self, request: ChatRequest) -> Receiver<ResponseEvent> {
            self.requests.push(request);
            let (sender, receiver) = mpsc::channel();
            self.sender = Some(sender);
            receiver
        }

        fn cancel(&mut self) {
            self.cancels += 1;
        }
    }

    #[test]
    fn a_connection_failure_offers_a_resend_on_blank_enter_and_shows_reconnects() {
        use crate::error::ErrorKind;
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-resend");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("explain");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        let sender = backend.sender.clone().unwrap();
        sender
            .send(ResponseEvent::Reconnecting {
                attempt: 2,
                attempts: 3,
            })
            .unwrap();
        screen.poll_backend();
        let rows = draw_lines(&mut screen, 100, 12);
        assert!(rows.iter().any(|row| {
            row.contains("Reconnecting 2/3 · ") && row.contains("ms · Esc cancels")
        }));
        sender
            .send(ResponseEvent::Failed {
                message: "cannot reach the gateway after 3 connection attempts".into(),
                kind: ErrorKind::Transport,
            })
            .unwrap();
        screen.poll_backend();
        assert!(!screen.response_in_progress());
        assert!(screen
            .turn
            .active()
            .and_then(ActiveTurn::reconnecting)
            .is_none());
        assert!(screen.resend_available);
        assert_eq!(
            screen.messages().last().unwrap().role,
            TranscriptRole::Alert
        );
        let rows = draw_lines(&mut screen, 100, 12);
        assert!(rows
            .iter()
            .any(|row| row.contains("Enter resends the last message")));
        assert!(!rows.iter().any(|row| row.contains("Reconnecting")));

        // Blank Enter sends the same transcript again, without a new row.
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 2);
        assert_eq!(backend.requests[1].messages, backend.requests[0].messages);
        assert!(screen.response_in_progress());
        assert!(!screen.resend_available);
        let roles: Vec<_> = screen.messages().iter().map(|m| m.role).collect();
        assert_eq!(roles, [TranscriptRole::Operator, TranscriptRole::Alert]);

        // Other kinds, and a transport failure after a partial reply, offer
        // nothing: the tail is not a request the operator sent.
        let sender = backend.sender.clone().unwrap();
        sender
            .send(ResponseEvent::TextDelta("partial".into()))
            .unwrap();
        sender
            .send(ResponseEvent::Failed {
                message: "model response stream interrupted".into(),
                kind: ErrorKind::Transport,
            })
            .unwrap();
        screen.poll_backend();
        assert!(!screen.resend_available);
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 2);
        screen.set_input_text("again");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Failed {
                message: "model request failed (HTTP 401)".into(),
                kind: ErrorKind::Auth,
            })
            .unwrap();
        screen.poll_backend();
        assert!(!screen.resend_available);
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn interrupted_stream_after_tools_warns_about_effects_without_offering_resend() {
        let state =
            crate::fixture_directory::create_unique_fixture_directory("chat-post-tool-error");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("write the marker");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        let sender = backend.sender.as_ref().unwrap();
        sender
            .send(ResponseEvent::ToolResult {
                call_id: "write-1".into(),
                tool: "write_file".into(),
                content: "marker written".into(),
                output: "marker written".into(),
                exit_code: 0,
                detail: None,
                elapsed: Default::default(),
                record: None,
            })
            .unwrap();
        sender
            .send(ResponseEvent::TextDelta("The marker".into()))
            .unwrap();
        sender
            .send(ResponseEvent::Failed {
                message: "OpenAI response stream interrupted; generation was not retried".into(),
                kind: crate::error::ErrorKind::Transport,
            })
            .unwrap();
        screen.poll_backend();
        assert_eq!(screen.messages().last().unwrap().text, "OpenAI response stream interrupted; generation was not retried. Tools already returned; check their effects before sending a new prompt.");
        assert!(screen.messages().iter().any(|m| m.text == "The marker"));
        assert!(!screen.resend_available);
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 1);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn esc_cancels_a_streaming_response_and_keeps_the_partial_reply() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-cancel");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("explain");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(screen.response_in_progress());
        let hint = draw_lines(&mut screen, 100, 12);
        assert!(hint
            .iter()
            .any(|row| { row.contains("Thinking... · ") && row.contains("ms · Esc cancels") }));
        backend
            .sender
            .as_ref()
            .unwrap()
            .send(ResponseEvent::TextDelta("partial ans".to_string()))
            .unwrap();
        screen.poll_backend();
        assert!(!draw_lines(&mut screen, 100, 12)
            .join("\n")
            .contains("partial ans"));

        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(backend.cancels, 1);
        assert!(!screen.response_in_progress());
        assert!(screen
            .turn
            .active()
            .and_then(|active| active.receiver.as_ref())
            .is_none());
        let roles: Vec<_> = screen.messages().iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                TranscriptRole::Operator,
                TranscriptRole::Assistant,
                TranscriptRole::Alert
            ]
        );
        assert_eq!(
            screen.messages().last().unwrap().text,
            "response cancelled; the partial reply above stays in the transcript"
        );
        // Events from the abandoned turn no longer reach the screen.
        let _ = backend
            .sender
            .as_ref()
            .unwrap()
            .send(ResponseEvent::TextDelta(" more".to_string()));
        screen.poll_backend();
        assert_eq!(screen.messages()[1].text, "partial ans");
        let finished = draw_lines(&mut screen, 100, 12);
        assert!(finished.iter().any(|row| row.contains("partial ans")));
        assert!(!finished.iter().any(|row| row.contains("Thinking...")));

        // The next message carries the partial reply and not the alert.
        screen.set_input_text("continue");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        let texts: Vec<_> = backend.requests[1]
            .messages
            .iter()
            .map(|m| (m.role, m.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            [
                (TranscriptRole::Operator, "explain"),
                (TranscriptRole::Assistant, "partial ans"),
                (TranscriptRole::Operator, "continue"),
            ]
        );
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn esc_before_any_reply_leaves_no_empty_assistant_turn_and_yields_to_selection() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-cancel-early");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("explain");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        // An assistant message opened by an empty delta is removed again.
        backend
            .sender
            .as_ref()
            .unwrap()
            .send(ResponseEvent::TextDelta(String::new()))
            .unwrap();
        screen.poll_backend();
        assert_eq!(screen.messages().len(), 2);
        // A live selection owns the first Esc; the response keeps running.
        screen
            .text_selection
            .begin(0, 0, Rect::new(0, 0, 80, 10), 0, 10);
        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(backend.cancels, 0);
        assert!(screen.response_in_progress());
        assert!(screen.text_selection.is_empty());
        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(backend.cancels, 1);
        let roles: Vec<_> = screen.messages().iter().map(|m| m.role).collect();
        assert_eq!(roles, [TranscriptRole::Operator, TranscriptRole::Alert]);
        assert_eq!(screen.messages().last().unwrap().text, "response cancelled");
        // Enter during a response keeps a command draft and cancels nothing;
        // Esc is the one key that ends the turn.
        screen.set_input_text("again");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("/clear");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.cancels, 1);
        assert_eq!(screen.input_text(), "/clear");
        assert!(screen.response_in_progress());
        let _ = fs::remove_dir_all(state);
    }

    fn screen_in(state: &Path) -> ChatScreen {
        ChatScreen::load(&Directories::single_root(state), "openai/gpt-4.1")
    }

    #[test]
    fn the_screen_records_each_turn_and_a_cancel_closes_its_branch() {
        use crate::session::{Kind, Role, Status, StoredMessage};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-record");
        let dirs = Directories::single_root(&state);
        let store = session::open_store(&dirs);
        let mut screen = screen_in(&state);
        assert!(
            store.list().unwrap().0.is_empty(),
            "nothing before the first turn"
        );

        // A completed turn: operator line, answer, turn ok.
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("hello");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        screen.apply_event(ResponseEvent::TextDelta("hi ".into()));
        screen.apply_event(ResponseEvent::TextDelta("there".into()));
        screen.apply_event(ResponseEvent::Completed);
        // The poll loop clears these when it sees the final event.
        screen.turn.set_active_for_test(false);
        if let Some(active) = screen.turn.active_mut() {
            active.receiver = None;
        }

        // A cancelled turn keeps its partial reply on a closed branch.
        screen.set_input_text("again");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        screen.apply_event(ResponseEvent::TextDelta("half".into()));
        screen.cancel_response(&mut backend);

        let (rows, _) = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        let stored = store.open(&rows[0].header.id).unwrap();
        assert_eq!(
            stored.header().cwd,
            screen.workspace_root.display().to_string()
        );
        assert_eq!(stored.header().model, "gpt-4.1");
        let kinds: Vec<String> = stored
            .entries()
            .iter()
            .map(|entry| match &entry.kind {
                Kind::Message(StoredMessage { role, text, .. }) => format!("{role:?} {text}"),
                Kind::Turn(turn) => format!("turn:{}", turn.status.as_str()),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "Operator hello",
                "Assistant hi there",
                "turn:ok",
                "Operator again",
                "Assistant half",
                "turn:cancelled",
            ]
        );
        assert_eq!(stored.active_parent(), Some(3));
        assert!(matches!(
            &stored.entries()[5].kind,
            Kind::Turn(turn) if turn.status == Status::Cancelled && turn.result["origin"] == "tui"
        ));
        assert!(matches!(
            &stored.entries()[0].kind,
            Kind::Message(StoredMessage {
                role: Role::Operator,
                ..
            })
        ));

        // /clear starts another session at the next turn; /model is recorded.
        screen.set_input_text("/clear");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        screen.set_selection("openai/gpt-5");
        screen.set_input_text("third");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        screen.apply_event(ResponseEvent::Completed);
        screen.turn.set_active_for_test(false);
        if let Some(active) = screen.turn.active_mut() {
            active.receiver = None;
        }
        let (rows, _) = store.list().unwrap();
        assert_eq!(rows.len(), 2);
        // Both sessions started within the same second, so pick by id.
        let newest = rows
            .iter()
            .find(|row| row.header.id != stored.id())
            .map(|row| store.open(&row.header.id).unwrap())
            .unwrap();
        assert_eq!(
            newest.header().model,
            "gpt-5",
            "the header carries the model at the first turn"
        );
        assert_eq!(newest.entries().len(), 2);

        // Without recording nothing is written.
        let mut quiet = ChatScreen::load_recording(
            &dirs,
            "openai/gpt-4.1",
            session::recorder::Recorder::new(false, crate::agent::Origin::Tui),
        );
        quiet.set_input_text("silent");
        press(&mut quiet, &mut backend, crossterm::event::KeyCode::Enter);
        quiet.apply_event(ResponseEvent::Completed);
        assert_eq!(store.list().unwrap().0.len(), 2);
        assert_eq!(quiet.finish_session(&backend), None);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_resumed_screen_takes_the_recorded_settings_and_conversation() {
        use crate::session::{Kind, Role, Status, StoredMessage, Turn};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-resume");
        let dirs = Directories::single_root(&state);
        let store = session::open_store(&dirs);
        let mut stored = store
            .create(session::new_header("/w", "openai", "gpt-4.1", "low"))
            .unwrap();
        let message = |role, text: &str| {
            Kind::Message(StoredMessage {
                role,
                text: text.into(),
                tool: None,
                presentation: None,
            })
        };
        let turn = |run_id: &str, status| {
            Kind::Turn(Turn {
                run_id: run_id.into(),
                status,
                prompt_sha256: String::new(),
                result: serde_json::json!({}),
            })
        };
        session::append_now(
            &mut stored,
            None,
            vec![
                message(Role::Operator, "q1"),
                message(Role::Assistant, "a1"),
                turn("r1", Status::Ok),
            ],
        )
        .unwrap();
        session::append_now(
            &mut stored,
            Some(3),
            vec![
                Kind::ModelChange {
                    gateway: "openai".into(),
                    model: "gpt-5".into(),
                },
                Kind::ThinkingChange {
                    level: "high".into(),
                },
                message(Role::Operator, "q2"),
                message(Role::Assistant, "partial"),
                turn("r2", Status::Cancelled),
            ],
        )
        .unwrap();
        let id = stored.id().to_string();
        drop(stored);

        let mut screen = ChatScreen::load_resumed(&dirs, store.hold(&id).unwrap());
        assert_eq!(
            screen.selection,
            parse_selection("openai/gpt-5"),
            "settings follow the changes"
        );
        assert_eq!(screen.thinking, ThinkingLevel::High);
        let texts: Vec<&str> = screen
            .messages()
            .iter()
            .filter(|m| !m.role.is_notice())
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(texts, ["q1", "a1"], "the cancelled branch is not replayed");
        assert!(screen
            .messages()
            .iter()
            .any(|m| m.role == TranscriptRole::Notice && m.text.contains("resumed session")));

        // The next turn hangs off the last success and sends the active path.
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("q3");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        screen.apply_event(ResponseEvent::Completed);
        let sent: Vec<&str> = backend.requests[0]
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(sent, ["q1", "a1", "q3"]);
        let after = store.open(&id).unwrap();
        assert_eq!(after.entries().len(), 10);
        assert_eq!(after.entries()[8].parent, Some(3));
        assert_eq!(screen.finish_session(&backend), Some(id));
        screen.turn.set_active_for_test(false);
        if let Some(active) = screen.turn.active_mut() {
            active.receiver = None;
        }
        screen.set_input_text("/clear");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        assert_eq!(screen.finish_session(&backend), None);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn the_chat_reports_its_state_to_the_multiplexer_with_osc_7501() {
        use crate::osc7501::Reporter;
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-status");
        let mut screen = screen_in(&state);
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        screen.status = Reporter::buffered(buffer.clone());
        let reports = |buffer: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>| {
            let written = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
            written
                .split("\x1b]7501;")
                .skip(1)
                .map(|report| {
                    report
                        .trim_end_matches("\x1b\\")
                        .split(':')
                        .filter(|field| !field.starts_with("title="))
                        .collect::<Vec<_>>()
                        .join(":")
                })
                .collect::<Vec<String>>()
        };

        // A send is working; an approval is blocked; the answer is working
        // again; a failure is an error named by its kind.
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("hello");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        let (event, _decisions) = approval(&[("src/a.rs", "src")]);
        screen.apply_event(event);
        screen.answer_approval(approval::ApprovalKey::Approve);
        screen.apply_event(ResponseEvent::ToolCallsRequested {
            calls: vec![crate::tools::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: serde_json::Map::new(),
            }],
            native: None,
        });
        screen.apply_event(ResponseEvent::Failed {
            message: "down".into(),
            kind: crate::error::ErrorKind::Transport,
        });
        assert_eq!(
            reports(&buffer),
            [
                "state=working:app=ahi",
                "state=blocked:kind=permission:app=ahi:msg=cmVhZF9maWxlIHNyYy9hLnJz",
                "state=working:app=ahi",
                "state=working:app=ahi:msg=cmVhZF9maWxl",
                "state=error:app=ahi:msg=dHJhbnNwb3J0",
            ]
        );
        // The title names the directory and the model.
        let written = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        let title = screen.status_title();
        assert!(title.ends_with(" · gpt-4.1"), "{title}");
        assert!(written.contains(":title="), "{written}");

        // A completed turn is done, with the answer's first line.
        buffer.lock().unwrap().clear();
        screen.apply_event(ResponseEvent::TextDelta("All good\nmore".into()));
        screen.apply_event(ResponseEvent::Completed);
        assert_eq!(reports(&buffer), ["state=done:app=ahi:msg=QWxsIGdvb2Q="]);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn git_status_is_probed_off_the_ui_thread_and_lands_on_poll() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-location");
        let mut screen = screen_in(&state);
        // Construction starts a probe; the footer keeps its empty snapshot
        // until the probe lands rather than waiting on `git status`.
        assert!(screen.location_probe.is_in_flight());
        screen.wait_for_location();
        assert!(!screen.location_probe.is_in_flight());
        assert!(!screen.location_directory.is_empty());
        // A request while one is in flight is remembered, not stacked.
        screen.refresh_location();
        screen.refresh_location();
        assert!(screen.location_probe.is_dirty());
        screen.wait_for_location();
        screen.poll_location();
        assert!(!screen.location_probe.is_dirty());
        assert!(screen.location_probe.is_in_flight());
        screen.wait_for_location();
    }

    #[test]
    fn switching_provider_with_history_posts_a_disclosure_notice_once() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-switch");
        let mut screen = screen_in(&state);
        // An empty transcript has nothing to disclose, at startup or later.
        screen.set_selection("home/qwen");
        assert_eq!(screen.messages()[0].text, "Switched model to home/qwen");
        screen.push_message(ChatMessage::new(TranscriptRole::Operator, "hi".to_string()));
        screen.push_message(ChatMessage::new(
            TranscriptRole::Assistant,
            "hello".to_string(),
        ));
        screen.set_selection("home/llama");
        assert_eq!(
            screen.messages().last().unwrap().text,
            "Switched model to home/llama"
        );
        screen.set_selection("anthropic/claude-sonnet-4-5");
        let notice = screen.messages().last().unwrap();
        assert_eq!(notice.role, TranscriptRole::Notice);
        assert_eq!(
            notice.text,
            "switched provider from home to anthropic: the 2 messages above will be sent to anthropic with your next message"
        );
        assert_eq!(screen.selection.gateway, "anthropic");
    }

    #[test]
    fn submit_sends_the_input_and_a_newline_edit_does_not() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-keys");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("   ");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(backend.requests.is_empty());
        assert_eq!(screen.input_text(), "   ");

        screen.set_input_text("explain");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 1);
        assert_eq!(backend.requests[0].messages[0].text, "explain");
        assert!(screen.input_text().is_empty());

        screen.set_input_text("one");
        screen
            .apply_action(KeyAction::Edit(input::EditorKey::Newline), &mut backend)
            .unwrap();
        assert_eq!(screen.input_text(), "one\n");
        assert_eq!(backend.requests.len(), 1);
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn pasted_and_dismissed_dollars_submit_as_literal_text() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-skill-literal");
        for paste in [true, false] {
            let mut screen = screen_in(&state);
            screen.skill_menu.names = vec!["operator/review".into()];
            let mut backend = RecordingBackend {
                requests: Vec::new(),
            };
            if paste {
                screen
                    .apply_terminal_event(Event::Paste("$operator/review".into()), &mut backend)
                    .unwrap();
            } else {
                screen
                    .apply_action(
                        KeyAction::Edit(input::EditorKey::Character('$')),
                        &mut backend,
                    )
                    .unwrap();
                assert!(!screen.skill_menu.dismissed);
                screen
                    .apply_action(KeyAction::Cancel, &mut backend)
                    .unwrap();
                for c in "operator/review".chars() {
                    screen
                        .apply_action(
                            KeyAction::Edit(input::EditorKey::Character(c)),
                            &mut backend,
                        )
                        .unwrap();
                }
            }
            assert!(screen.skill_menu.dismissed);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
            assert_eq!(
                backend.requests[0].messages.last().unwrap().text,
                "$operator/review"
            );
            assert!(backend.requests[0].skills.is_empty());
        }
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn skill_picker_inserts_at_cursor_without_sending_and_escape_keeps_draft() {
        let state = crate::fixture_directory::create_unique_fixture_directory("skill-picker");
        let mut screen = screen_in(&state);
        let work = state.join("work");
        for name in ["review-one", "review-two"] {
            let dir = work.join(".agents/skills").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Review code\n---\nReview.\n"),
            )
            .unwrap();
        }
        screen.workspace_root = work;
        screen.push_header();
        // Isolate the picker fixture from operator skills installed on the host.
        screen.skill_menu.names.retain(|id| id.starts_with("repo/"));
        screen.skill_menu.names.push("operator/review-two".into());
        screen.set_input_text("before  after");
        for _ in 0..6 {
            screen.input.apply(input::EditorKey::Left, 80);
        }
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        for c in "$rev".chars() {
            screen
                .apply_action(
                    KeyAction::Edit(input::EditorKey::Character(c)),
                    &mut backend,
                )
                .unwrap();
        }
        screen
            .apply_action(KeyAction::CycleSkillScope, &mut backend)
            .unwrap();
        screen
            .apply_action(KeyAction::CycleSkillScope, &mut backend)
            .unwrap();
        assert_eq!(screen.skill_menu.matching("rev"), ["operator/review-two"]);
        screen
            .apply_action(KeyAction::Edit(input::EditorKey::Down), &mut backend)
            .unwrap();
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(screen.input_text(), "before $operator/review-two after");
        assert!(backend.requests.is_empty());
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests[0].skills, ["operator/review-two"]);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn arrows_recall_submitted_inputs_without_submitting_or_losing_an_unsent_draft() {
        use crossterm::event::KeyCode::*;
        let state = crate::fixture_directory::create_unique_fixture_directory("input-recall");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("先\nsecond");
        press(&mut screen, &mut backend, Enter);
        screen.poll_backend();
        screen.set_input_text("/plain");
        press(&mut screen, &mut backend, Enter);
        screen.set_input_text("later!");
        press(&mut screen, &mut backend, Left);
        press(&mut screen, &mut backend, Up);
        assert_eq!(screen.input_text(), "/plain");
        press(&mut screen, &mut backend, Up); // not trapped in the slash menu
        assert_eq!(screen.input_text(), "先\nsecond");
        press(&mut screen, &mut backend, Up); // cursor moves to the first row
        press(&mut screen, &mut backend, Down);
        assert_eq!(screen.input_text(), "先\nsecond");
        press(&mut screen, &mut backend, Down);
        assert_eq!(screen.input_text(), "/plain");
        assert_eq!(backend.requests.len(), 1);
        press(&mut screen, &mut backend, Enter); // explicit local command, restore draft
        press(&mut screen, &mut backend, Char('?'));
        assert_eq!(screen.input_text(), "later?!");
        screen.set_input_text("/clear");
        press(&mut screen, &mut backend, Enter);
        press(&mut screen, &mut backend, Up);
        assert_eq!(screen.input_text(), "");
        assert_eq!(backend.requests.len(), 1);
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn stashed_slash_command_survives_an_intervening_submission_without_running() {
        use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers};
        let state = crate::fixture_directory::create_unique_fixture_directory("stash-command");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        let stash = Event::Key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL));
        screen.set_input_text("/clear");
        screen
            .apply_terminal_event(stash.clone(), &mut backend)
            .unwrap();
        assert_eq!(screen.input_text(), "");
        screen.set_input_text("real question");
        press(&mut screen, &mut backend, Enter);
        screen.poll_backend();
        press(&mut screen, &mut backend, Up);
        assert_eq!(screen.input_text(), "real question");
        press(&mut screen, &mut backend, Up);
        assert_eq!(screen.input_text(), "/clear");
        assert_eq!(backend.requests.len(), 1);
        assert_eq!(
            backend.requests[0].messages.last().unwrap().text,
            "real question"
        );
        assert!(!screen.messages.is_empty()); // recall didn't execute /clear
        let large = "x".repeat(input_history::InputHistory::MAX_BYTES + 1);
        screen.set_input_text(&large);
        screen.apply_terminal_event(stash, &mut backend).unwrap();
        assert_eq!(screen.input_text(), large); // never clear a draft we couldn't retain
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn multiline_paste_stays_in_draft_until_enter() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let state = crate::fixture_directory::create_unique_fixture_directory("chat-paste");
        for pasted in ["α\nβ\n", "α\r\nβ\r\n", "α\rβ\r"] {
            let mut screen = screen_in(&state);
            let mut backend = RecordingBackend {
                requests: Vec::new(),
            };
            screen.set_input_text("beforeafter");
            for _ in 0..5 {
                screen
                    .apply_action(KeyAction::Edit(input::EditorKey::Left), &mut backend)
                    .unwrap();
            }
            assert_eq!(
                screen
                    .apply_terminal_event(Event::Paste(pasted.into()), &mut backend)
                    .unwrap(),
                ScreenAction::Continue
            );
            assert_eq!(screen.input_text(), "beforeα\nβ\nafter");
            assert!(backend.requests.is_empty());
            assert!(screen.messages().is_empty());
            screen
                .apply_terminal_event(
                    Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                    &mut backend,
                )
                .unwrap();
            assert_eq!(backend.requests.len(), 1);
            assert_eq!(backend.requests[0].messages[0].text, "beforeα\nβ\nafter");
            assert!(screen.input_text().is_empty());
        }
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn clear_exit_scroll_and_thinking_actions_change_the_screen() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-actions");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("draft");
        let action = screen
            .apply_action(KeyAction::ClearInputOrExit, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::Continue);
        assert!(screen.input_text().is_empty());
        let action = screen
            .apply_action(KeyAction::ClearInputOrExit, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::Exit);

        screen.set_input_text("draft");
        let action = screen
            .apply_action(KeyAction::ExitIfInputEmpty, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::Continue);
        assert_eq!(screen.input_text(), "draft");
        screen.input.clear();
        let action = screen
            .apply_action(KeyAction::ExitIfInputEmpty, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::Exit);

        screen.transcript_height = 1;
        for text in ["one", "two", "three"] {
            screen.messages.push(ChatMessage {
                role: TranscriptRole::Notice,
                text: text.to_string(),
                tool: None,
                detail: None,
                elapsed: None,
            });
        }
        screen
            .apply_action(KeyAction::ScrollTowardOlder, &mut backend)
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 1);
        screen
            .apply_action(KeyAction::ScrollTowardNewer, &mut backend)
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 0);

        assert_eq!(screen.thinking(), ThinkingLevel::Medium);
        screen
            .apply_action(KeyAction::CycleThinkingLevel, &mut backend)
            .unwrap();
        assert_eq!(screen.thinking(), ThinkingLevel::High);
        assert_eq!(
            fs::read_to_string(state.join("thinking")).unwrap().trim(),
            "high"
        );
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn picker_aliases_and_quit_are_local_actions() {
        let state =
            crate::fixture_directory::create_unique_fixture_directory("chat-picker-aliases");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        for (command, expected) in [
            ("/models", ScreenAction::ReopenModelPicker),
            ("/model", ScreenAction::ReopenModelPicker),
            ("/catalog", ScreenAction::OpenCatalog),
        ] {
            screen.set_input_text(command);
            assert_eq!(
                screen
                    .apply_action(KeyAction::Submit, &mut backend)
                    .unwrap(),
                expected
            );
        }
        screen.turn.set_active_for_test(true);
        screen.set_input_text("/quit");
        assert_eq!(
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap(),
            ScreenAction::Exit
        );
        assert!(backend.requests.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn commands_run_without_a_terminal() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-commands");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };

        screen.set_input_text("/thinking high");
        let action = screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::Continue);
        assert_eq!(screen.thinking(), ThinkingLevel::High);
        assert_eq!(
            fs::read_to_string(state.join("thinking")).unwrap().trim(),
            "high"
        );

        screen.set_input_text("/thinking");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(screen
            .messages()
            .iter()
            .any(|message| message.text == "thinking high"));

        screen.messages.push(ChatMessage {
            role: TranscriptRole::Operator,
            text: "kept".to_string(),
            tool: None,
            detail: None,
            elapsed: None,
        });
        screen.meters.context_tokens = Some(12);
        screen.set_input_text("/clear");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(screen.messages().is_empty());
        assert_eq!(screen.meters().context_tokens, None);

        screen.set_input_text("/no-such");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(screen
            .messages()
            .iter()
            .any(|message| message.text == "unknown command /no-such"));
        assert!(backend.requests.is_empty());

        screen.set_input_text("/model");
        let action = screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::ReopenModelPicker);

        screen.set_input_text("/exit");
        let action = screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(action, ScreenAction::Exit);
        let _ = fs::remove_dir_all(state);
    }

    fn clean_main() -> location::GitStatus {
        location::GitStatus {
            label: "main".to_string(),
            changes: Some(location::GitChanges::default()),
        }
    }

    #[test]
    fn drawn_screen_has_rules_activity_and_an_unframed_input() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-draw");
        let mut screen = screen_in(&state);
        screen.set_selection("openai/gpt-6.1-sol");
        screen.location_os_icon = "";
        screen.location_directory = "~/Work/gh/ahi".to_string();
        screen.location_git = Some(clean_main());
        screen.set_meters(SessionMeters {
            cost_usd: Some(0.502),
            context_tokens: Some(77_248),
            context_window: Some(272_000),
        });
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Operator,
            text: "explain the hook runner".to_string(),
            tool: None,
            detail: None,
            elapsed: None,
        });
        let idle = draw_lines(&mut screen, 120, 16);
        assert!(idle[idle.len() - 4].ends_with(" 28.4% / 272k ──"));
        assert!(idle[idle.len() - 2].starts_with("─ / commands "));
        let mode_hint = if cfg!(target_os = "macos") {
            "Policy · ⌥ Option+M for Plan · /mode"
        } else {
            "Policy · Alt+M for Plan · /mode"
        };
        assert!(idle[idle.len() - 2].contains(mode_hint));
        assert!(!idle[idle.len() - 3].starts_with('>'));
        assert!(idle
            .iter()
            .all(|line| !line.contains('│') && !line.contains('┌')));
        assert!(idle
            .last()
            .unwrap()
            .starts_with("  ~/Work/gh/ahi on   main"));
        assert!(idle
            .last()
            .unwrap()
            .ends_with("(openai) gpt-6.1-sol • medium"));
        assert!(!idle
            .iter()
            .any(|row| row.contains("↑139k") || row.contains("R1.2M") || row.contains("$0.502")));

        screen.turn.set_active_for_test(true);
        let working = draw_lines(&mut screen, 120, 16);
        assert!(working[working.len() - 4].starts_with("⠹ Thinking... "));
        assert!(working[working.len() - 4].ends_with(" 28.4% / 272k ──"));
        let next = draw_lines(&mut screen, 120, 16);
        assert!(next[next.len() - 4].starts_with("⠸ Thinking... "));
        screen.turn.set_active_for_test(false);
        let finished = draw_lines(&mut screen, 120, 16);
        assert!(finished[finished.len() - 4].starts_with("──"));
        assert!(!finished[finished.len() - 4].contains("Thinking..."));
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn input_bars_follow_the_selected_mode_and_show_queued_changes() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-mode-colors");
        let mut screen = screen_in(&state);
        for (mode, color, label) in [
            (
                crate::tool_policy::ExecutionMode::Policy,
                Color::Cyan,
                "Policy",
            ),
            (
                crate::tool_policy::ExecutionMode::ReadOnly,
                Color::Blue,
                "Plan",
            ),
            (
                crate::tool_policy::ExecutionMode::ReadWrite,
                Color::Yellow,
                "Trusted",
            ),
        ] {
            screen.modes.selected = mode;
            let mut terminal = Terminal::new(TestBackend::new(120, 16)).unwrap();
            terminal.draw(|frame| screen.draw(frame)).unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 12)].fg, color);
            assert_eq!(buffer[(0, 14)].fg, color);
            let text: String = (0..120).map(|x| buffer[(x, 14)].symbol()).collect();
            assert!(text.contains(label), "{text}");
        }
        screen.modes.active = Some(crate::tool_policy::ExecutionMode::ReadWrite);
        screen.modes.selected = crate::tool_policy::ExecutionMode::ReadOnly;
        assert!(draw_lines(&mut screen, 120, 16)[14].contains("Trusted → Plan next turn"));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn status_colors_separate_workspace_model_and_input_context() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-status-style");
        let mut screen = screen_in(&state);
        screen.set_selection("openai/gpt-6.1-sol");
        screen.location_os_icon = "";
        screen.location_directory = "~/Work/gh/ahi".to_string();
        screen.location_git = Some(location::GitStatus {
            label: "main".to_string(),
            changes: Some(location::GitChanges {
                unstaged: 6,
                ..location::GitChanges::default()
            }),
        });
        screen.set_meters(SessionMeters {
            cost_usd: None,
            context_tokens: Some(10),
            context_window: Some(128_000),
        });
        for width in [80, 120] {
            let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
            terminal.draw(|frame| screen.draw(frame)).unwrap();
            let buffer = terminal.backend().buffer();
            let location_text: String = (0..width).map(|x| buffer[(x, 15)].symbol()).collect();
            assert!(location_text.starts_with("  ~/Work/gh/ahi on   main !6"));
            for (prefix, expected_color) in [
                ("", Color::Reset),
                (" ", Color::Indexed(31)),
                ("  ~/Work/gh/", Color::Indexed(39)),
                ("  ~/Work/gh/ahi on ", Color::Indexed(76)),
                ("  ~/Work/gh/ahi on   ", Color::Indexed(76)),
                ("  ~/Work/gh/ahi on   main ", Color::Indexed(178)),
            ] {
                let cell = &buffer[(prefix.chars().count() as u16, 15)];
                assert_eq!(cell.fg, expected_color);
                assert!(!cell.modifier.contains(Modifier::DIM));
            }
            let rule_text: String = (0..width).map(|x| buffer[(x, 12)].symbol()).collect();
            assert!(rule_text.ends_with(" 0% / 128k ──"));
            let context_start = width - "0% / 128k ──".chars().count() as u16;
            assert_eq!(buffer[(context_start, 12)].symbol(), "0");
            assert_eq!(buffer[(context_start, 12)].fg, Color::Indexed(103));
            assert!(buffer[(context_start, 12)].modifier.contains(Modifier::DIM));
            assert_eq!(buffer[(width - 1, 12)].fg, Color::Cyan);
            assert!(!buffer[(width - 1, 12)].modifier.contains(Modifier::DIM));
            let expected = "(openai) gpt-6.1-sol • medium";
            let start = width - expected.chars().count() as u16;
            for (offset, character) in expected.chars().enumerate() {
                let cell = &buffer[(start + offset as u16, 15)];
                assert_eq!(cell.symbol(), character.to_string());
                assert_eq!(
                    cell.fg,
                    Color::Indexed(103),
                    "model character {character:?} has wrong color at width {width}"
                );
                assert!(cell.modifier.contains(Modifier::DIM));
            }
        }
        fs::remove_dir_all(state).unwrap();
    }

    fn draw_lines(screen: &mut ChatScreen, width: u16, height: u16) -> Vec<String> {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn reopening_a_session_preserves_rendered_edits_and_failed_command_details() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-rich-resume");
        let dirs = Directories::single_root(&state);
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("change and test");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        screen.apply_event(ResponseEvent::ToolResult {
            call_id: "edit".into(),
            tool: "edit_file".into(),
            output: "edit_file src/a.rs".into(),
            content: "written".into(),
            exit_code: 0,
            detail: Some(ahi_durable::ToolDetail::Write {
                before: Some("old\n".into()),
                after: "new\n".into(),
            }),
            elapsed: std::time::Duration::from_millis(400),
            record: None,
        });
        screen.apply_event(ResponseEvent::ToolResult {
            call_id: "test".into(),
            tool: "run_command".into(),
            output: "run_command .".into(),
            content: "tests failed".into(),
            exit_code: 1,
            detail: Some(ahi_durable::ToolDetail::Command {
                argv: vec!["cargo".into(), "test".into()],
                exit_code: Some(1),
                stdout: "one test\n".into(),
                stderr: "assertion failed\n".into(),
                stdout_cut: false,
                stderr_cut: false,
            }),
            elapsed: std::time::Duration::from_millis(3800),
            record: None,
        });
        screen.apply_event(ResponseEvent::Completed);
        let id = screen.recorder.session_id().unwrap().to_string();
        let tools = |screen: &ChatScreen| {
            screen
                .messages()
                .iter()
                .filter(|message| matches!(message.role, TranscriptRole::Tool { .. }))
                .cloned()
                .collect::<Vec<_>>()
        };
        let live = tools(&screen);
        assert_eq!(live.len(), 2);
        let expected = transcript::render::wrapped_lines(&live, 80);
        assert!(expected.iter().any(|line| line
            .to_string()
            .contains("edit_file src/a.rs · +1 -1 · 400ms")));
        assert!(expected
            .iter()
            .any(|line| line.to_string().contains("cargo test · exit 1 · 3.8s")));
        drop(screen);
        let stored = session::open_store(&dirs).hold(&id).unwrap();
        let resumed = ChatScreen::load_resumed(&dirs, stored);
        let restored = tools(&resumed);
        assert_eq!(restored.len(), 2);
        assert_eq!(transcript::render::wrapped_lines(&restored, 80), expected);
        assert_eq!(
            restored[0].detail,
            Some(ahi_durable::ToolDetail::Write {
                before: Some("old\n".into()),
                after: "new\n".into(),
            })
        );
        assert_eq!(
            restored[1].elapsed,
            Some(std::time::Duration::from_millis(3800))
        );
        assert!(
            matches!(&restored[1].tool, Some(ToolPayload::Result { content, .. }) if content == "tests failed")
        );
        drop(resumed);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn edit_preview_draws_numbered_red_and_green_lines() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-edit-preview");
        let mut screen = screen_in(&state);
        screen
            .apply_action(
                KeyAction::ToggleToolOutput,
                &mut RecordingBackend { requests: vec![] },
            )
            .unwrap();
        screen.apply_event(ResponseEvent::ToolResult {
            call_id: "edit-1".into(),
            tool: "edit_file".into(),
            content: String::new(),
            output: "edit_file src/main.rs".into(),
            exit_code: 0,
            detail: Some(ahi_durable::ToolDetail::Write {
                before: Some("keep\nold\nend".into()),
                after: "keep\nnew\nend".into(),
            }),
            elapsed: std::time::Duration::from_millis(400),
            record: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| {
            (0..60)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        };
        assert_eq!(line(1), " ✓ edit_file src/main.rs · +1 -1 · 400ms");
        assert_eq!(line(4), " 2   -old");
        assert_eq!(line(5), "   2 +new");
        assert_eq!(buffer[(6, 4)].fg, Color::Rgb(255, 160, 160));
        assert_eq!(buffer[(6, 5)].fg, Color::Rgb(160, 230, 170));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn appearance_files_change_message_insets_and_background_cells() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-appearance");
        fs::write(state.join("padding.toml"), "horizontal = 3\nvertical = 2\n").unwrap();
        fs::write(
            state.join("theme.toml"),
            "[backgrounds]\noperator = '#112233'\n",
        )
        .unwrap();
        let mut screen = screen_in(&state);
        screen.appearance = appearance::Appearance::load(&state).unwrap();
        screen
            .messages
            .push(ChatMessage::new(TranscriptRole::Operator, "hello"));
        let mut terminal = Terminal::new(TestBackend::new(20, 12)).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let content: String = (0..20).map(|x| buffer[(x, 2)].symbol()).collect();
        assert_eq!(content, "   hello            ");
        for y in 0..5 {
            for x in 0..20 {
                assert_eq!(buffer[(x, y)].bg, Color::Rgb(17, 34, 51));
                if y != 2 {
                    assert_eq!(buffer[(x, y)].symbol(), " ");
                }
            }
        }
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn tool_results_render_as_tinted_blocks_between_streamed_text() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-blocks");
        let mut screen = screen_in(&state);
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Operator,
            text: "question".into(),
            tool: None,
            detail: None,
            elapsed: None,
        });
        assert!(!screen.apply_event(ResponseEvent::TextDelta("before".into())));
        assert!(!screen.apply_event(ResponseEvent::ToolResult {
            call_id: "call".into(),
            tool: "read_file".into(),
            content: String::new(),
            output: "ok".into(),
            exit_code: 0,
            detail: None,
            elapsed: std::time::Duration::ZERO,
            record: None,
        }));
        assert!(!screen.apply_event(ResponseEvent::TextDelta("after".into())));
        assert!(!screen.apply_event(ResponseEvent::TextDelta(" more".into())));
        assert!(!screen.apply_event(ResponseEvent::ToolResult {
            call_id: "call".into(),
            tool: "read_file".into(),
            content: String::new(),
            output: "failed (exit 2)".into(),
            exit_code: 2,
            detail: None,
            elapsed: std::time::Duration::ZERO,
            record: None,
        }));
        assert_eq!(screen.messages[3].text, "after more");
        assert_eq!(screen.messages[1].text, "before");
        let mut terminal = Terminal::new(TestBackend::new(60, 32)).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        for (row, text, background) in [
            (1, " question", Color::Rgb(30, 45, 60)),
            (4, "before", Color::Reset),
            (7, " ✓ read_file ok", Color::Rgb(30, 60, 45)),
            (10, "after more", Color::Reset),
            (
                13,
                " × read_file failed (exit 2) · exit 2",
                Color::Rgb(60, 30, 30),
            ),
        ] {
            let rendered: String = (0..text.chars().count() as u16)
                .map(|x| buffer[(x, row)].symbol())
                .collect();
            assert_eq!(rendered, text);
            // The tint covers the entire row, not only its text.
            assert_eq!(buffer[(0, row)].bg, background);
            assert_eq!(buffer[(59, row)].bg, background);
        }
        assert_eq!(buffer[(1, 7)].fg, Color::LightGreen);
        assert_eq!(buffer[(1, 13)].fg, Color::LightRed);
        for (content_row, background) in [
            (1, Color::Rgb(30, 45, 60)),
            (7, Color::Rgb(30, 60, 45)),
            (13, Color::Rgb(60, 30, 30)),
        ] {
            for row in [content_row - 1, content_row + 1] {
                for x in 0..60 {
                    assert_eq!(buffer[(x, row)].symbol(), " ", "cell ({x}, {row})");
                    assert_eq!(buffer[(x, row)].bg, background, "cell ({x}, {row})");
                }
            }
            assert_eq!(buffer[(59, content_row)].symbol(), " ");
        }
        for row in [3, 5, 9, 11] {
            assert_eq!(buffer[(0, row)].symbol(), " ");
            assert_eq!(buffer[(0, row)].bg, Color::Reset);
        }
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn streaming_keeps_scrollback_fixed_and_follows_again_at_the_bottom() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-stream-scroll");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen
            .apply_action(KeyAction::ToggleToolOutput, &mut backend)
            .unwrap();
        screen.set_input_text("draft stays here");
        screen.apply_event(ResponseEvent::TextDelta(
            (0..30).map(|n| format!("line {n:02}\n")).collect(),
        ));
        let bottom = draw_lines(&mut screen, 40, 12);
        screen.apply_event(ResponseEvent::TextDelta("live output\n".into()));
        let following = draw_lines(&mut screen, 40, 12);
        assert_ne!(following[0], bottom[0]);
        assert_eq!(screen.scroll_from_bottom, 0);

        screen
            .apply_action(KeyAction::ScrollTowardOlder, &mut backend)
            .unwrap();
        let anchored = draw_lines(&mut screen, 40, 12);
        let height = screen.transcript_height;
        for event in [
            ResponseEvent::TextDelta("new line\n".into()),
            ResponseEvent::TextDelta("x".repeat(125)),
            ResponseEvent::ToolResult {
                call_id: "call".into(),
                tool: "read_file".into(),
                content: String::new(),
                output: "tool output\nmore output".into(),
                exit_code: 0,
                detail: None,
                elapsed: std::time::Duration::ZERO,
                record: None,
            },
            ResponseEvent::TextDelta("continuing after tool\n".into()),
            ResponseEvent::Completed,
        ] {
            screen.apply_event(event);
            let rendered = draw_lines(&mut screen, 40, 12);
            assert_eq!(&rendered[..height], &anchored[..height]);
        }
        assert_eq!(screen.input_text(), "draft stays here");

        while screen.scroll_from_bottom > 0 {
            screen
                .apply_action(KeyAction::ScrollTowardNewer, &mut backend)
                .unwrap();
        }
        let bottom = draw_lines(&mut screen, 40, 12);
        screen.apply_event(ResponseEvent::TextDelta("latest line\n".into()));
        let following = draw_lines(&mut screen, 40, 12);
        assert_ne!(&following[..height], &bottom[..height]);
        assert_eq!(screen.scroll_from_bottom, 0);
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn slash_settings_filter_navigate_and_apply_without_a_model_call() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-settings");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen
            .apply_action(
                KeyAction::Edit(input::EditorKey::Character('/')),
                &mut backend,
            )
            .unwrap();
        let menu = draw_lines(&mut screen, 80, 16).join("\n");
        assert!(menu.contains("Commands · ↑/↓ select · Enter apply · Esc dismiss"));
        assert!(menu.contains("Choose model"));
        assert!(menu.contains("thinking medium · mouse on"));
        screen.set_input_text("/mouse ");
        let menu = draw_lines(&mut screen, 80, 16).join("\n");
        assert!(menu.contains("Native text selection"));
        assert!(!menu.contains("Choose model"));
        screen
            .apply_action(KeyAction::Edit(input::EditorKey::Down), &mut backend)
            .unwrap();
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(screen.input_text(), "");
        assert!(!screen.mouse_capture);
        assert_eq!(screen.messages.last().unwrap().text,
            "mouse off: select/copy text with your terminal or Ctrl+S; use Page Up/Page Down to scroll, /mouse on for mouse controls");
        assert!(backend.requests.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn settings_escape_preserves_input_and_dollar_does_not_open_settings() {
        let state =
            crate::fixture_directory::create_unique_fixture_directory("chat-settings-dismiss");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("/");
        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(screen.input_text(), "/");
        assert!(!draw_lines(&mut screen, 80, 16)
            .join("\n")
            .contains("Commands ·"));
        screen
            .apply_action(
                KeyAction::Edit(input::EditorKey::Character('m')),
                &mut backend,
            )
            .unwrap();
        assert!(draw_lines(&mut screen, 80, 16)
            .join("\n")
            .contains("Commands ·"));
        screen.set_input_text("$skill");
        assert!(!draw_lines(&mut screen, 80, 16)
            .join("\n")
            .contains("Commands ·"));
        assert_eq!(screen.input_text(), "$skill");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn transcript_drag_highlights_text_and_wheel_keeps_the_selection() {
        use crossterm::event::{KeyModifiers, MouseEvent};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-drag");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Assistant,
            text: (0..30)
                .map(|n| format!("line{n:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
            tool: None,
            detail: None,
            elapsed: None,
        });
        screen.set_input_text("keep draft");
        draw_lines(&mut screen, 40, 12);
        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
                &mut backend,
            )
            .unwrap();
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Drag(MouseButton::Left), 5, 0),
                &mut backend,
            )
            .unwrap();
        let rows = transcript::render::rows(&screen.messages, 40);
        assert_eq!(screen.text_selection.text(&rows).as_deref(), Some("line22"));
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        assert_eq!(
            terminal.backend().buffer()[(0, 0)].bg,
            Color::Rgb(55, 85, 120)
        );
        screen
            .apply_terminal_event(mouse(MouseEventKind::ScrollUp, 0, 0), &mut backend)
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 3);
        assert_eq!(screen.text_selection.text(&rows).as_deref(), Some("line22"));
        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(screen.text_selection.text(&rows), None);
        assert_eq!(screen.input_text(), "keep draft");
        assert!(backend.requests.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn dragging_past_the_bottom_edge_auto_scrolls_and_extends_the_selection() {
        use crossterm::event::{KeyModifiers, MouseEvent};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-autoscroll");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Assistant,
            text: (0..30)
                .map(|n| format!("line{n:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
            tool: None,
            detail: None,
            elapsed: None,
        });
        screen.set_input_text("keep draft");
        draw_lines(&mut screen, 40, 12);
        let height = screen.transcript_height;
        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        // Scroll up first so the viewport can move in both directions.
        screen
            .apply_action(KeyAction::ScrollTowardOlder, &mut backend)
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, height);
        let top_row = 30 - 2 * height; // first visible transcript row
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), 0, 1),
                &mut backend,
            )
            .unwrap();
        // Dragging into the input area holds the bottom edge.
        screen
            .apply_terminal_event(
                mouse(
                    MouseEventKind::Drag(MouseButton::Left),
                    5,
                    height as u16 + 2,
                ),
                &mut backend,
            )
            .unwrap();
        assert_eq!(
            screen.text_selection.edge(screen.transcript_area),
            Some(selection::AutoScroll::Newer)
        );
        let rows = transcript::render::rows(&screen.messages, 40);
        let text_before = screen.text_selection.text(&rows).unwrap();
        assert!(text_before.starts_with(&format!("line{:02}", top_row + 1)));
        assert!(text_before.ends_with(&format!("line{:02}", top_row + height - 1)));
        for step in 1..=3 {
            assert!(screen.auto_scroll());
            assert_eq!(screen.scroll_from_bottom, height - step);
        }
        // The anchor stayed on its original row; the focus followed the pointer.
        let text_after = screen.text_selection.text(&rows).unwrap();
        assert!(text_after.starts_with(&format!("line{:02}", top_row + 1)));
        assert!(text_after.ends_with(&format!("line{:02}", top_row + height + 2)));
        // Returning inside the viewport stops the scroll; so does releasing.
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Drag(MouseButton::Left), 5, 3),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.text_selection.edge(screen.transcript_area), None);
        assert!(!screen.auto_scroll());
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Drag(MouseButton::Left), 5, 0),
                &mut backend,
            )
            .unwrap();
        assert_eq!(
            screen.text_selection.edge(screen.transcript_area),
            Some(selection::AutoScroll::Older)
        );
        assert!(screen.auto_scroll());
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Up(MouseButton::Left), 5, 0),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.text_selection.edge(screen.transcript_area), None);
        assert!(!screen.auto_scroll());
        assert!(screen.copy.is_in_flight());
        assert_eq!(screen.input_text(), "keep draft");
        assert!(backend.requests.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn keyboard_selection_mode_moves_selects_yanks_and_preserves_the_draft() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-vi-select");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Assistant,
            text: (0..30)
                .map(|n| format!("line{n:02} 界🙂"))
                .collect::<Vec<_>>()
                .join("\n"),
            tool: None,
            detail: None,
            elapsed: None,
        });
        screen.set_input_text("keep draft");
        draw_lines(&mut screen, 40, 12);
        let height = screen.transcript_height;
        let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        screen
            .apply_terminal_event(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut backend)
            .unwrap();
        assert!(screen.text_selection.keyboard_active());
        assert_eq!(screen.text_selection.cursor().unwrap().row, 29);
        assert!(draw_lines(&mut screen, 40, 12)[height].contains("SELECT"));
        // Plain letters move the cursor instead of editing the draft.
        for _ in 0..height {
            screen
                .apply_terminal_event(key(KeyCode::Char('k'), KeyModifiers::NONE), &mut backend)
                .unwrap();
        }
        assert_eq!(screen.text_selection.cursor().unwrap().row, 29 - height);
        assert_eq!(
            screen.scroll_from_bottom, 1,
            "scrolled to keep the cursor visible"
        );
        screen
            .apply_terminal_event(key(KeyCode::Char('$'), KeyModifiers::SHIFT), &mut backend)
            .unwrap();
        // "lineNN 界🙂": the last grapheme starts after 7 narrow + 1 wide cells.
        assert_eq!(screen.text_selection.cursor().unwrap().column, 9);
        // `v` anchors on the emoji; `h` then `j` move only the focus.
        screen
            .apply_terminal_event(key(KeyCode::Char('v'), KeyModifiers::NONE), &mut backend)
            .unwrap();
        screen
            .apply_terminal_event(key(KeyCode::Char('h'), KeyModifiers::NONE), &mut backend)
            .unwrap();
        screen
            .apply_terminal_event(key(KeyCode::Char('j'), KeyModifiers::NONE), &mut backend)
            .unwrap();
        assert!(screen.text_selection.visual_active());
        assert!(draw_lines(&mut screen, 40, 12)[height].contains("VISUAL"));
        let rows = transcript::render::rows(&screen.messages, 40);
        assert_eq!(
            screen.text_selection.text(&rows).as_deref(),
            Some("🙂\nline22 界")
        );
        screen
            .apply_terminal_event(key(KeyCode::Char('y'), KeyModifiers::NONE), &mut backend)
            .unwrap();
        assert!(!screen.text_selection.keyboard_active());
        assert!(screen.copy.is_in_flight());
        // The highlight stays for a retry; Esc clears it.
        assert_eq!(
            screen.text_selection.text(&rows).as_deref(),
            Some("🙂\nline22 界")
        );
        screen
            .apply_terminal_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut backend)
            .unwrap();
        assert!(screen.text_selection.is_empty());
        assert_eq!(screen.input_text(), "keep draft");
        // Esc inside the mode leaves it without touching the draft either.
        screen.set_input_text("/select");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(screen.text_selection.keyboard_active());
        screen
            .apply_terminal_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut backend)
            .unwrap();
        assert!(!screen.text_selection.keyboard_active());
        assert!(backend.requests.is_empty());
        screen.messages.clear();
        screen.dirty = transcript::render::Dirty::From(0);
        screen
            .apply_action(KeyAction::EnterSelectionMode, &mut backend)
            .unwrap();
        assert!(!screen.text_selection.keyboard_active());
        assert!(screen
            .messages
            .last()
            .unwrap()
            .text
            .starts_with("nothing to select"));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn mouse_commands_restore_native_selection_and_reenable_controls() {
        use crossterm::event::{KeyModifiers, MouseEvent};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-mouse-mode");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Operator,
            text: (0..40).map(|n| format!("line {n:02}\n")).collect(),
            tool: None,
            detail: None,
            elapsed: None,
        });
        assert!(draw_lines(&mut screen, 80, 12)[0].contains("Top (Ctrl+K)"));
        screen.set_input_text("/mouse off");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(!draw_lines(&mut screen, 80, 12)[0].contains("Top (Ctrl+K)"));
        screen.set_input_text("/mouse on");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(draw_lines(&mut screen, 80, 12)[0].contains("Top (Ctrl+K)"));
        assert_eq!(
            screen.messages.last().unwrap().text,
            "mouse on: wheel and jump controls enabled; drag to select/copy, Ctrl+Y copies again, Ctrl+S selects by keyboard"
        );
        screen.set_input_text("/mouse off");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert!(!draw_lines(&mut screen, 80, 12)[0].contains("Top (Ctrl+K)"));
        assert_eq!(screen.messages.last().unwrap().text,
            "mouse off: select/copy text with your terminal or Ctrl+S; use Page Up/Page Down to scroll, /mouse on for mouse controls");
        screen.set_input_text("keep draft");
        screen
            .apply_terminal_event(
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: 1,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 0);
        screen
            .apply_action(KeyAction::JumpToTop, &mut backend)
            .unwrap();
        assert!(draw_lines(&mut screen, 80, 12)[1].starts_with(" line 00"));
        assert_eq!(screen.input_text(), "keep draft");
        assert!(backend.requests.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn jump_controls_hover_click_and_keep_the_draft() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-jumps");
        let mut screen = screen_in(&state);
        screen.mouse_capture = true;
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("keep draft");
        screen.apply_event(ResponseEvent::TextDelta(
            (0..40).map(|n| format!("line {n:02}\n")).collect(),
        ));
        screen.apply_event(ResponseEvent::Completed);
        let bottom = draw_lines(&mut screen, 60, 12);
        assert!(bottom[0].contains("Top (Ctrl+K)"));
        let mouse = |kind, row| {
            Event::Mouse(MouseEvent {
                kind,
                column: 59,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        screen
            .apply_terminal_event(mouse(MouseEventKind::Moved, 0), &mut backend)
            .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        assert_eq!(terminal.backend().buffer()[(59, 0)].bg, Color::Cyan);
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), 0),
                &mut backend,
            )
            .unwrap();
        let top = draw_lines(&mut screen, 60, 12);
        assert!(top[0].starts_with("line 00"));
        assert!(!top[0].contains("Ctrl+K"));
        let last_row = screen.transcript_height as u16 - 1;
        assert!(top[last_row as usize].contains("Bottom (Ctrl+L)"));
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), last_row),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 0);
        screen
            .apply_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL)),
                &mut backend,
            )
            .unwrap();
        assert!(screen.scroll_from_bottom > 0);
        screen
            .apply_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL)),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 0);
        assert_eq!(screen.input_text(), "keep draft");
        assert!(backend.requests.is_empty());
        // Tiny terminals must not create out-of-bounds floating controls.
        draw_lines(&mut screen, 4, 3);
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn mouse_wheel_scrolls_output_without_changing_the_draft() {
        use crossterm::event::{KeyModifiers, MouseEvent};

        let state = crate::fixture_directory::create_unique_fixture_directory("chat-wheel");
        let mut screen = screen_in(&state);
        screen.mouse_capture = true;
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage {
            role: TranscriptRole::Operator,
            text: (0..40).map(|n| format!("line {n:02}\n")).collect(),
            tool: None,
            detail: None,
            elapsed: None,
        });
        screen.set_input_text("my draft");
        let bottom = draw_lines(&mut screen, 60, 12);
        let wheel = |kind, row| {
            Event::Mouse(MouseEvent {
                kind,
                column: 1,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        screen
            .apply_terminal_event(wheel(MouseEventKind::ScrollUp, 0), &mut backend)
            .unwrap();
        let older = draw_lines(&mut screen, 60, 12);
        assert_ne!(older[0], bottom[0]);
        assert_eq!(screen.scroll_from_bottom, 3);
        assert_eq!(
            &older[screen.transcript_height..],
            &bottom[screen.transcript_height..]
        );
        screen
            .apply_terminal_event(wheel(MouseEventKind::ScrollUp, 10), &mut backend)
            .unwrap();
        assert_eq!(screen.scroll_from_bottom, 3);
        screen
            .apply_terminal_event(wheel(MouseEventKind::ScrollDown, 0), &mut backend)
            .unwrap();
        assert_eq!(draw_lines(&mut screen, 60, 12), bottom);
        assert_eq!(screen.input_text(), "my draft");
        assert!(backend.requests.is_empty());
        let _ = fs::remove_dir_all(state);
    }

    #[test]
    fn typing_a_long_draft_moves_the_rule_up_without_submitting_or_inserting_newlines() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-wrap-draft");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        let draft = format!("{}abc", "0123456789".repeat(9));
        for character in draft.chars() {
            screen
                .apply_action(
                    KeyAction::Edit(input::EditorKey::Character(character)),
                    &mut backend,
                )
                .unwrap();
        }
        terminal.draw(|frame| screen.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert_eq!(row(10), "────────────────────────────────────────");
        assert_eq!(row(11), "0123456789012345678901234567890123456789");
        assert_eq!(row(12), "0123456789012345678901234567890123456789");
        assert_eq!(row(13).trim_end(), "0123456789abc");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            ratatui_core::layout::Position::new(13, 13)
        );
        assert!(backend.requests.is_empty());
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests[0].messages.last().unwrap().text, draft);
        assert_eq!(screen.input_text(), "");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn narrow_footer_reserves_model_with_context_in_the_input_rule() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-narrow-footer");
        let mut screen = screen_in(&state);
        screen.set_selection("openai/gpt-6.1-sol");
        screen.location_os_icon = "";
        screen.location_directory = "~/Work/gh/ahi".to_string();
        screen.location_git = Some(clean_main());
        screen.set_meters(SessionMeters {
            cost_usd: None,
            context_tokens: Some(10),
            context_window: Some(128_000),
        });
        let rows = draw_lines(&mut screen, 40, 16);
        assert_eq!(rows[15], "…   main (openai) gpt-6.1-sol • medium");
        assert!(rows[12].ends_with(" 0% / 128k ──"));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn tool_return_does_not_end_or_split_the_assistant_response() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-tool-return");
        let mut screen = screen_in(&state);
        assert!(!screen.apply_event(ResponseEvent::TextDelta("before".to_string())));
        assert!(!screen.apply_event(ResponseEvent::ToolCallReturned));
        assert!(!screen.apply_event(ResponseEvent::TextDelta(" after".to_string())));
        assert_eq!(
            screen
                .messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["before after"]
        );
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn tool_requests_attach_to_the_assistant_turn_without_argument_disclosure() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-tool-request");
        let mut screen = screen_in(&state);
        let call = crate::tools::ToolCall {
            id: "call_a".into(),
            name: "read_file".into(),
            arguments: serde_json::from_value(serde_json::json!({"path": "private-path"})).unwrap(),
        };
        assert!(!screen.apply_event(ResponseEvent::TextDelta("looking".into())));
        assert!(!screen.apply_event(ResponseEvent::ToolCallsRequested {
            calls: vec![call.clone()],
            native: None
        }));
        assert_eq!(
            screen.messages,
            vec![ChatMessage {
                role: TranscriptRole::Assistant,
                text: "looking".into(),
                tool: Some(ToolPayload::Calls {
                    calls: vec![call.clone()],
                    native: None
                }),
                detail: None,
                elapsed: None,
            }]
        );
        // A tool-only assistant turn renders nothing; raw arguments never render.
        assert!(!screen.apply_event(ResponseEvent::ToolCallsRequested {
            calls: vec![call],
            native: None
        }));
        assert_eq!(screen.messages.len(), 2);
        let rendered = draw_lines(&mut screen, 40, 12).join("\n");
        assert!(rendered.contains("looking"));
        assert!(!rendered.contains("private-path"), "{rendered}");
        fs::remove_dir_all(state).unwrap();
    }

    fn approval(
        calls: &[(&str, &str)],
    ) -> (
        ResponseEvent,
        std::sync::mpsc::Receiver<Vec<backend::ToolDecision>>,
    ) {
        let (sender, receiver) = mpsc::channel();
        let calls = calls
            .iter()
            .enumerate()
            .map(|(index, (target, prefix))| backend::ProposedAction {
                call_id: format!("c{index}"),
                tool: "read_file".into(),
                target: target.to_string(),
                grant_prefix: prefix.to_string(),
                detail: String::new(),
            })
            .collect();
        let event = ResponseEvent::ToolApprovalRequested(backend::ApprovalRequest {
            batch: 7,
            calls,
            reply: backend::ApprovalReply::new(7, sender),
        });
        (event, receiver)
    }

    #[test]
    fn clicking_a_code_block_header_copies_its_body_and_a_drag_still_selects() {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-click-copy");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage::new(
            TranscriptRole::Assistant,
            "Run this:\n\n```sh\necho hi\n```\n",
        ));
        let lines = draw_lines(&mut screen, 40, 12);
        assert_eq!(lines[0].trim_end(), "Run this:");
        assert_eq!(lines[2].trim_end(), "sh  copy");
        assert_eq!(lines[3].trim_end(), "echo hi");
        let area = screen.transcript_area;
        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        // Press and release on the `copy` word without moving: a click.
        let copy_x = area.x + 4;
        let copy_y = area.y + 2;
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), copy_x, copy_y),
                &mut backend,
            )
            .unwrap();
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Up(MouseButton::Left), copy_x, copy_y),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.copy.active_label(), Some("Code block copied"));
        assert!(screen.copy.is_in_flight());
        // A click on plain text does nothing.
        screen.copy = CopyState::Idle;
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), area.x, area.y),
                &mut backend,
            )
            .unwrap();
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Up(MouseButton::Left), area.x, area.y),
                &mut backend,
            )
            .unwrap();
        assert_eq!(screen.copy.active_label(), None);
        // A drag over the same header selects text instead of activating it.
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Down(MouseButton::Left), copy_x, copy_y),
                &mut backend,
            )
            .unwrap();
        screen
            .apply_terminal_event(
                mouse(MouseEventKind::Drag(MouseButton::Left), copy_x + 3, copy_y),
                &mut backend,
            )
            .unwrap();
        let rows = transcript::render::rows(&screen.messages, 40);
        assert!(screen.text_selection.text(&rows).is_some());
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn yank_copies_rendered_text_and_shift_yank_copies_raw_markdown() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-raw-copy");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.messages.push(ChatMessage::new(
            TranscriptRole::Assistant,
            "# Title\n\nSome **bold** words.",
        ));
        draw_lines(&mut screen, 40, 12);
        let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        screen
            .apply_terminal_event(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut backend)
            .unwrap();
        screen
            .apply_terminal_event(key(KeyCode::Char('V'), KeyModifiers::SHIFT), &mut backend)
            .unwrap();
        screen
            .apply_terminal_event(key(KeyCode::Char('g'), KeyModifiers::NONE), &mut backend)
            .unwrap();
        screen.sync_layout();
        assert_eq!(
            screen.text_selection.text(screen.layout.rows()).as_deref(),
            Some("Title\n\nSome bold words.\n")
        );
        assert_eq!(
            screen
                .text_selection
                .raw_text(screen.layout.rows())
                .as_deref(),
            Some("# Title\n\nSome **bold** words.")
        );
        screen
            .apply_terminal_event(key(KeyCode::Char('Y'), KeyModifiers::SHIFT), &mut backend)
            .unwrap();
        assert_eq!(
            screen.copy.active_label(),
            Some("Selection copied (raw markdown)")
        );
        // `/copy raw` makes `y` yank the source too, and the choice persists.
        screen
            .apply_terminal_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut backend)
            .unwrap();
        screen.set_input_text("/copy raw");
        press(&mut screen, &mut backend, KeyCode::Enter);
        assert_eq!(screen.preferences.copy, preferences::CopyForm::Raw);
        assert_eq!(
            preferences::read(&Directories::single_root(&state)).copy,
            preferences::CopyForm::Raw
        );
        screen.set_input_text("/plain");
        press(&mut screen, &mut backend, KeyCode::Enter);
        assert!(!screen.preferences.markdown);
        let lines = draw_lines(&mut screen, 40, 14);
        assert!(lines.iter().any(|row| row.starts_with("# Title")));
        screen.set_input_text("/clock utc");
        press(&mut screen, &mut backend, KeyCode::Enter);
        screen.set_input_text("/editor zed");
        press(&mut screen, &mut backend, KeyCode::Enter);
        let stored = preferences::read(&Directories::single_root(&state));
        assert_eq!(stored.clock, preferences::Clock::Utc);
        assert_eq!(stored.editor.as_deref(), Some("zed"));
        assert!(!stored.markdown);
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn markup_only_answer_stays_visible_without_dispatch_or_retry() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("markup-notice");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("what were the last two git merges about?");
        press_hanging(&mut screen, &mut backend, KeyCode::Enter);
        let sender = backend.sender.as_ref().unwrap();
        for part in ["<tool_", "call>git_inspect"] {
            sender.send(ResponseEvent::TextDelta(part.into())).unwrap();
        }
        screen.poll_backend();
        let streaming = draw_lines(&mut screen, 110, 20).join("\n");
        assert!(streaming.contains("Thinking...") && !streaming.contains("<tool_call>"));
        sender.send(ResponseEvent::Completed).unwrap();
        screen.poll_backend();
        let completed = draw_lines(&mut screen, 110, 20).join("\n");
        assert!(completed.contains("<tool_call>git_inspect"));
        assert_eq!(completed.matches("No tool ran.").count(), 1);
        assert_eq!(backend.requests.len(), 1);
        let exit = screen.exit_output(&backend);
        assert!(exit
            .conversation
            .contains("Assistant: <tool_call>git_inspect"));
        assert!(exit
            .conversation
            .contains("Session: Tool-call markup was returned as text. No tool ran."));
        let _ = std::fs::remove_dir_all(state);
    }

    #[test]
    fn a_completed_turn_gets_a_timed_footer_and_the_activity_line_counts() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-footer");
        let mut screen = screen_in(&state);
        screen.preferences.clock = preferences::Clock::Utc;
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("hello");
        press_hanging(&mut screen, &mut backend, KeyCode::Enter);
        assert!(screen
            .turn
            .active()
            .and_then(|active| active.started)
            .is_some());
        let rows = draw_lines(&mut screen, 100, 12);
        assert!(rows
            .iter()
            .any(|row| { row.contains("Thinking... · ") && row.contains("ms · Esc cancels") }));
        let sender = backend.sender.as_ref().unwrap();
        sender.send(ResponseEvent::TextDelta("hi".into())).unwrap();
        sender.send(ResponseEvent::Completed).unwrap();
        screen.poll_backend();
        assert!(screen
            .turn
            .active()
            .and_then(|active| active.started)
            .is_none());
        let footer = screen.messages.last().unwrap();
        assert_eq!(footer.role, TranscriptRole::Notice);
        assert!(footer.elapsed.is_some());
        assert!(footer.text.starts_with("done in "), "{}", footer.text);
        assert!(footer.text.ends_with('Z'), "utc clock: {}", footer.text);
        // Right-aligned and dim; never sent to a model.
        let rows = draw_lines(&mut screen, 60, 12);
        let row = rows.iter().find(|row| row.contains("done in")).unwrap();
        assert!(row.trim_end().ends_with('Z'));
        assert!(row.starts_with(' '));
        let _ = std::fs::remove_dir_all(state);
    }

    fn press_hanging(
        screen: &mut ChatScreen,
        backend: &mut HangingBackend,
        code: crossterm::event::KeyCode,
    ) {
        screen
            .apply_terminal_event(
                Event::Key(crossterm::event::KeyEvent::new(
                    code,
                    crossterm::event::KeyModifiers::NONE,
                )),
                backend,
            )
            .unwrap();
    }

    #[test]
    fn the_startup_header_is_a_notice_that_clear_removes() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-header");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.push_header();
        assert_eq!(screen.messages.len(), 1);
        assert_eq!(screen.messages[0].role, TranscriptRole::Notice);
        // Small catalogs list each skill; larger ones collapse to a summary.
        // Keep the entire notice visible regardless of the installed catalog.
        let lines = draw_lines(&mut screen, 100, 30);
        assert!(lines[0].starts_with(header::WORDMARK[0]));
        assert!(lines[0].contains(&format!("ahi {}", crate::VERSION)));
        assert!(lines[1].contains("gpt-4.1 via openai · thinking medium"));
        screen.set_input_text("/clear");
        press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter);
        assert!(screen.messages.is_empty());
        let _ = std::fs::remove_dir_all(state);
    }

    fn press(
        screen: &mut ChatScreen,
        backend: &mut RecordingBackend,
        code: crossterm::event::KeyCode,
    ) -> ScreenAction {
        screen
            .apply_terminal_event(
                Event::Key(crossterm::event::KeyEvent::new(
                    code,
                    crossterm::event::KeyModifiers::NONE,
                )),
                backend,
            )
            .unwrap()
    }

    #[test]
    fn approval_keys_decide_each_call_then_send_once() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-approval");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.turn.set_active_for_test(true);
        let (event, decisions) = approval(&[("src/a.rs", "src"), ("top.rs", ""), ("b", "")]);
        assert!(!screen.apply_event(event));
        assert_eq!(
            screen.messages.last().unwrap().text,
            "Tool approval · 3 calls\n› 1. read_file src/a.rs\n  2. read_file top.rs\n  3. read_file b\n  ▸ Approve once · y\n    Approve for session under src/ · s\n    Deny · n\n    Approve all 3 remaining · a\n    Deny all 3 remaining · Esc"
        );
        let hint = draw_lines(&mut screen, 100, 16).join("\n");
        assert!(
            hint.contains(
                "Approve read_file? ↑/↓ choose · Enter apply · Shift+↑/↓ call · y once · s session under src/"
            ),
            "{hint}"
        );
        press(
            &mut screen,
            &mut backend,
            crossterm::event::KeyCode::Char('s'),
        );
        // No whole-workspace session grant: `s` is ignored at the root.
        press(
            &mut screen,
            &mut backend,
            crossterm::event::KeyCode::Char('s'),
        );
        assert!(decisions.try_recv().is_err());
        let hint = draw_lines(&mut screen, 100, 16).join("\n");
        assert!(!hint.contains("s session"), "{hint}");
        press(
            &mut screen,
            &mut backend,
            crossterm::event::KeyCode::Char('n'),
        );
        assert!(decisions.try_recv().is_err());
        press(
            &mut screen,
            &mut backend,
            crossterm::event::KeyCode::Char('a'),
        );
        assert_eq!(
            decisions.try_recv().unwrap(),
            vec![
                backend::ToolDecision::ApproveForSession,
                backend::ToolDecision::Deny,
                backend::ToolDecision::Approve,
            ]
        );
        assert!(!screen.turn.has_approval());
        assert_eq!(
            screen.messages.last().unwrap().text,
            "Tool approval · 3 calls\n✓ 1. read_file src/a.rs · approved for session under src/\n✗ 2. read_file top.rs · denied\n✓ 3. read_file b · approved once"
        );
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn arrow_keys_highlight_an_option_and_enter_applies_it() {
        let state =
            crate::fixture_directory::create_unique_fixture_directory("chat-approval-arrows");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.turn.set_active_for_test(true);
        let (event, decisions) = approval(&[("src/a.rs", "src"), ("b", "")]);
        assert!(!screen.apply_event(event));
        use crossterm::event::KeyCode;
        // Up at the first option stays there; Down moves to the session grant.
        press(&mut screen, &mut backend, KeyCode::Up);
        press(&mut screen, &mut backend, KeyCode::Down);
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.contains(
                "    Approve once · y\n  ▸ Approve for session under src/ · s\n    Deny · n"
            ),
            "{text}"
        );
        press(&mut screen, &mut backend, KeyCode::Enter);
        assert!(decisions.try_recv().is_err());
        // The last call offers no session grant and no "all remaining"; the
        // highlight starts over and Down clamps at the final option.
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.ends_with("› 2. read_file b\n  ▸ Approve once · y\n    Deny · n"),
            "{text}"
        );
        press(&mut screen, &mut backend, KeyCode::Down);
        press(&mut screen, &mut backend, KeyCode::Down);
        press(&mut screen, &mut backend, KeyCode::Down);
        assert!(screen
            .messages
            .last()
            .unwrap()
            .text
            .ends_with("    Approve once · y\n  ▸ Deny · n"));
        press(&mut screen, &mut backend, KeyCode::Enter);
        assert_eq!(
            decisions.try_recv().unwrap(),
            vec![
                backend::ToolDecision::ApproveForSession,
                backend::ToolDecision::Deny,
            ]
        );
        assert!(!screen.turn.has_approval());
        // Decided: the option list is gone and nothing was submitted.
        assert_eq!(
            screen.messages.last().unwrap().text,
            "Tool approval · 2 calls\n✓ 1. read_file src/a.rs · approved for session under src/\n✗ 2. read_file b · denied"
        );
        assert!(backend.requests.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn shift_arrows_move_between_calls_and_answers_can_be_revised() {
        let state =
            crate::fixture_directory::create_unique_fixture_directory("chat-approval-calls");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.turn.set_active_for_test(true);
        let (event, decisions) = approval(&[("src/a.rs", "src"), ("b", ""), ("c", "")]);
        assert!(!screen.apply_event(event));
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let shift = |screen: &mut ChatScreen, backend: &mut RecordingBackend, code| {
            screen
                .apply_terminal_event(
                    Event::Key(KeyEvent::new(code, KeyModifiers::SHIFT)),
                    backend,
                )
                .unwrap();
        };
        // Shift+Down moves the cursor to call 2; Shift+Up from call 1 wraps to 3.
        shift(&mut screen, &mut backend, KeyCode::Down);
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.contains("  1. read_file src/a.rs\n› 2. read_file b\n  3. read_file c"),
            "{text}"
        );
        shift(&mut screen, &mut backend, KeyCode::Up);
        shift(&mut screen, &mut backend, KeyCode::Up);
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.contains("  2. read_file b\n› 3. read_file c\n"),
            "{text}"
        );
        // Deny call 3; the cursor continues at the next undecided call, 1.
        press(&mut screen, &mut backend, KeyCode::Char('n'));
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.contains("› 1. read_file src/a.rs\n  2. read_file b\n✗ 3. read_file c · denied"),
            "{text}"
        );
        // Approve call 1 (cursor → 2), go back and revise it to a session grant.
        press(&mut screen, &mut backend, KeyCode::Char('y'));
        shift(&mut screen, &mut backend, KeyCode::Up);
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.contains("› 1. read_file src/a.rs · approved once\n"),
            "{text}"
        );
        press(&mut screen, &mut backend, KeyCode::Char('s'));
        assert!(decisions.try_recv().is_err());
        // Only call 2 is undecided: the cursor is there, with no "all" options.
        let text = screen.messages.last().unwrap().text.clone();
        assert!(
            text.ends_with(
                "› 2. read_file b\n✗ 3. read_file c · denied\n  ▸ Approve once · y\n    Deny · n"
            ),
            "{text}"
        );
        press(&mut screen, &mut backend, KeyCode::Enter);
        assert_eq!(
            decisions.try_recv().unwrap(),
            vec![
                backend::ToolDecision::ApproveForSession,
                backend::ToolDecision::Approve,
                backend::ToolDecision::Deny,
            ]
        );
        assert!(!screen.turn.has_approval());
        assert_eq!(
            screen.messages.last().unwrap().text,
            "Tool approval · 3 calls\n✓ 1. read_file src/a.rs · approved for session under src/\n✓ 2. read_file b · approved once\n✗ 3. read_file c · denied"
        );
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_draft_bypasses_approval_keys_and_quit_drops_the_reply() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-approval-quit");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.turn.set_active_for_test(true);
        let (event, decisions) = approval(&[("src/a.rs", "src")]);
        screen.apply_event(event);
        press(
            &mut screen,
            &mut backend,
            crossterm::event::KeyCode::Char('/'),
        );
        for key in "quit".chars() {
            press(
                &mut screen,
                &mut backend,
                crossterm::event::KeyCode::Char(key),
            );
        }
        assert_eq!(screen.input.contents(), "/quit");
        assert!(decisions.try_recv().is_err());
        let hint = draw_lines(&mut screen, 100, 12).join("\n");
        assert!(
            hint.contains("clear the draft (Ctrl+C) to answer"),
            "{hint}"
        );
        assert_eq!(
            press(&mut screen, &mut backend, crossterm::event::KeyCode::Enter),
            ScreenAction::Exit
        );
        drop(screen);
        // The reply was never sent; dropping the screen closes the channel.
        assert!(matches!(
            decisions.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_finished_turn_discards_an_unanswered_approval() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-approval-end");
        let mut screen = screen_in(&state);
        let (event, decisions) = approval(&[("src/a.rs", "src")]);
        screen.apply_event(event);
        assert!(screen.apply_event(ResponseEvent::Failed {
            message: "ended".into(),
            kind: crate::error::ErrorKind::Other,
        }));
        assert!(!screen.turn.has_approval());
        assert!(matches!(
            decisions.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn submitting_during_a_turn_queues_the_prompt_and_keeps_the_active_request() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-busy");
        let mut screen = screen_in(&state);
        let mut backend = RecordingBackend {
            requests: Vec::new(),
        };
        screen.set_input_text("first");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("next");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 1);
        assert_eq!(backend.requests[0].messages[0].text, "first");
        // Pending input is separate from both the composer and model history.
        assert_eq!(screen.input.contents(), "");
        assert_eq!(screen.prompt_queue.front().unwrap().text, "next");
        assert!(screen.response_in_progress());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_completed_turn_drains_one_queued_prompt_per_turn() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-queue-drain");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("first");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("second");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("third");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 1);
        assert_eq!(screen.input.contents(), "");

        // Finish turn 1: one queued prompt becomes exactly one new request.
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        let last = backend.requests[1].messages.last().unwrap();
        assert_eq!(last.text, "second");
        assert_eq!(last.role, TranscriptRole::Operator);
        assert!(screen.response_in_progress());

        // Finish turn 2: the next queued prompt follows, one per turn.
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 3);
        let last = backend.requests[2].messages.last().unwrap();
        assert_eq!(last.text, "third");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_failed_turn_holds_the_queue_until_explicit_resume() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-queue-hold");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("first");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("second");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 1);

        // A failed turn does not fire the queued prompt.
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Failed {
                message: "gateway unreachable".into(),
                kind: crate::error::ErrorKind::Transport,
            })
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 1);
        assert!(!screen.response_in_progress());

        // Explicitly resume after inspecting the failure.
        open_queue(&mut screen, &mut backend);
        queue_key(
            &mut screen,
            &mut backend,
            crossterm::event::KeyCode::Char('r'),
        );
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        assert_eq!(backend.requests[1].messages.last().unwrap().text, "second");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_cancel_keeps_the_queue_until_explicit_resume() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-queue-cancel");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("first");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("second");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 1);

        // Esc cancels the stream; the queued prompt survives with a notice.
        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(backend.cancels, 1);
        assert!(!screen.response_in_progress());
        assert!(screen
            .messages()
            .iter()
            .any(|m| m.text.contains("1 queued prompt")));

        // Explicitly resume the paused queue before running the next turn.
        screen.prompt_queue_held = false;
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        assert_eq!(backend.requests[1].messages.last().unwrap().text, "second");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn clear_drops_queued_prompts_and_a_blank_enter_does_not_queue() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-queue-clear");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("first");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("second");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        // Blank Enter during a turn queues nothing.
        screen.set_input_text("");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        // Slash commands stay blocked mid-turn, so cancel first; the queued
        // prompt survives the cancel.
        screen
            .apply_action(KeyAction::Cancel, &mut backend)
            .unwrap();
        assert_eq!(backend.cancels, 1);
        assert!(!screen.response_in_progress());
        // /clear while idle drops the queued prompt with the transcript.
        screen.set_input_text("/clear");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        screen.set_input_text("third");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(backend.requests.len(), 2);
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2, "queue was cleared");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn slash_commands_are_not_queued() {
        let state = crate::fixture_directory::create_unique_fixture_directory("chat-queue-mode");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: Vec::new(),
            sender: None,
            cancels: 0,
        };
        screen.set_input_text("first");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        // A slash command mid-turn is left in the composer, not queued.
        screen.set_input_text("/thinking high");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        assert_eq!(screen.input_text(), "/thinking high");
        assert_eq!(screen.thinking(), ThinkingLevel::Medium);
        // The queued prompt still drains after the turn.
        screen.set_input_text("second");
        screen
            .apply_action(KeyAction::Submit, &mut backend)
            .unwrap();
        backend
            .sender
            .clone()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        fs::remove_dir_all(state).unwrap();
    }
    fn queue_key(
        screen: &mut ChatScreen,
        backend: &mut HangingBackend,
        code: crossterm::event::KeyCode,
    ) {
        screen
            .apply_terminal_event(
                Event::Key(crossterm::event::KeyEvent::new(
                    code,
                    crossterm::event::KeyModifiers::NONE,
                )),
                backend,
            )
            .unwrap();
    }

    fn open_queue(screen: &mut ChatScreen, backend: &mut HangingBackend) {
        screen
            .apply_terminal_event(
                Event::Key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('q'),
                    crossterm::event::KeyModifiers::ALT,
                )),
                backend,
            )
            .unwrap();
    }

    #[test]
    fn queue_manager_edits_deletes_and_suspends_dispatch_without_touching_draft() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("queue-manager");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: vec![],
            sender: None,
            cancels: 0,
        };
        for text in ["first", "second", "third"] {
            screen.set_input_text(text);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        screen.prompt_queue[0].skills = vec!["repo/review".into()];
        let id = screen.prompt_queue[0].id;
        screen.set_input_text("unsent draft");
        let visible = draw_lines(&mut screen, 100, 20).join("\n");
        assert!(visible.contains("2 pending"));
        assert!(visible.contains("second"));
        assert!(visible.contains("third"));
        open_queue(&mut screen, &mut backend);
        backend
            .sender
            .as_ref()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 1);
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        screen
            .apply_terminal_event(Event::Paste(" edited".into()), &mut backend)
            .unwrap();
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        assert_eq!(screen.prompt_queue[0].text, "second edited");
        assert_eq!(screen.prompt_queue[0].id, id);
        assert_eq!(screen.prompt_queue[0].skills, ["repo/review"]);
        assert_eq!(screen.prompt_queue[1].text, "third");
        queue_key(&mut screen, &mut backend, KeyCode::Delete);
        assert_eq!(screen.input_text(), "unsent draft");
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        screen.drain_prompt_queue(&mut backend);
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        assert_eq!(backend.requests[1].messages.last().unwrap().text, "third");
        assert_eq!(screen.input_text(), "unsent draft");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn cancel_pauses_across_ticks_and_resume_dispatches_exactly_one() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("queue-resume");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: vec![],
            sender: None,
            cancels: 0,
        };
        for text in ["first", "second", "third"] {
            screen.set_input_text(text);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        for _ in 0..3 {
            screen.poll_backend();
            screen.drain_prompt_queue(&mut backend);
        }
        assert_eq!(backend.requests.len(), 1);
        assert!(draw_lines(&mut screen, 100, 20)
            .join("\n")
            .contains("Queue paused"));
        open_queue(&mut screen, &mut backend);
        queue_key(&mut screen, &mut backend, KeyCode::Char('r'));
        for _ in 0..3 {
            screen.poll_backend();
            screen.drain_prompt_queue(&mut backend);
        }
        assert_eq!(backend.requests.len(), 2);
        assert_eq!(backend.requests[1].messages.last().unwrap().text, "second");
        assert_eq!(screen.prompt_queue.front().unwrap().text, "third");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn queued_admission_failure_retains_item_and_clear_requires_confirmation() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("queue-admission");
        let mut screen = screen_in(&state);
        screen.workspace_root = state.clone();
        let mut backend = HangingBackend {
            requests: vec![],
            sender: None,
            cancels: 0,
        };
        for text in ["first", "second"] {
            screen.set_input_text(text);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        screen.modes.has_policy = true; // Simulate deletion after admission.
        backend
            .sender
            .as_ref()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 1);
        assert_eq!(screen.prompt_queue.front().unwrap().text, "second");
        assert!(screen.prompt_queue_held);
        assert!(screen
            .messages
            .iter()
            .any(|m| m.text.contains("Workspace policy is missing")));
        open_queue(&mut screen, &mut backend);
        queue_key(&mut screen, &mut backend, KeyCode::Char('c'));
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        assert_eq!(screen.prompt_queue.len(), 1);
        queue_key(&mut screen, &mut backend, KeyCode::Char('c'));
        queue_key(&mut screen, &mut backend, KeyCode::Char('y'));
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        screen.drain_prompt_queue(&mut backend);
        assert!(screen.prompt_queue.is_empty());
        assert_eq!(backend.requests.len(), 1);
        fs::remove_dir_all(state).unwrap();
    }
    #[test]
    fn edited_queue_item_dispatches_with_skills_and_current_mode() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("queue-edit-send");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: vec![],
            sender: None,
            cancels: 0,
        };
        for text in ["first", "second", "third"] {
            screen.set_input_text(text);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        screen.prompt_queue[0].skills = vec!["repo/review".into()];
        open_queue(&mut screen, &mut backend);
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        screen
            .apply_terminal_event(Event::Paste(" edited".into()), &mut backend)
            .unwrap();
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        screen.modes.selected = crate::tool_policy::ExecutionMode::ReadOnly;
        backend
            .sender
            .as_ref()
            .unwrap()
            .send(ResponseEvent::Completed)
            .unwrap();
        screen.poll_backend();
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        screen.drain_prompt_queue(&mut backend);
        assert_eq!(backend.requests.len(), 2);
        assert_eq!(
            backend.requests[1].messages.last().unwrap().text,
            "second edited"
        );
        assert_eq!(backend.requests[1].skills, ["repo/review"]);
        assert_eq!(
            backend.requests[1].mode,
            crate::tool_policy::ExecutionMode::ReadOnly
        );
        assert_eq!(screen.prompt_queue.front().unwrap().text, "third");
        fs::remove_dir_all(state).unwrap();
    }
    #[test]
    fn queue_overlay_keeps_transcript_and_composer_visible_and_scrolls_selection() {
        use crossterm::event::KeyCode;
        let state = crate::fixture_directory::create_unique_fixture_directory("queue-overlay");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: vec![],
            sender: None,
            cancels: 0,
        };
        for text in ["first", "queued-one", "queued-two"] {
            screen.set_input_text(text);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        screen.push_message(ChatMessage::new(
            TranscriptRole::Assistant,
            (0..20)
                .map(|i| format!("visible response line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
        screen.set_input_text("composer draft remains visible");
        open_queue(&mut screen, &mut backend);
        let rows = draw_lines(&mut screen, 100, 30);
        let top = rows.iter().position(|row| row.contains('┌')).unwrap();
        let bottom = rows.iter().position(|row| row.contains('└')).unwrap();
        assert!(top >= 15, "overlay occupies only the lower half");
        assert!(bottom - top < 15);
        assert!(rows[..top]
            .iter()
            .any(|row| row.contains("visible response line")));
        assert!(rows[bottom + 1..]
            .iter()
            .any(|row| row.contains("composer draft remains visible")));
        assert!(rows.join("\n").contains("queued-one"));
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        let editing = draw_lines(&mut screen, 100, 30).join("\n");
        assert!(editing.contains("Edit queued prompt"));
        assert!(editing.contains("composer draft remains visible"));
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        for i in 0..20 {
            screen.set_input_text(&format!("pending-{i}"));
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        open_queue(&mut screen, &mut backend);
        for _ in 0..21 {
            queue_key(&mut screen, &mut backend, KeyCode::Down);
        }
        let rows = draw_lines(&mut screen, 80, 24);
        assert!(rows.join("\n").contains("› 22  pending-19"));
        // Narrow and tiny terminals must still render safely.
        for (w, h) in [(30, 12), (8, 5), (1, 1)] {
            draw_lines(&mut screen, w, h);
        }
        fs::remove_dir_all(state).unwrap();
    }
    #[test]
    fn queue_edit_renders_saved_text_and_alt_enter_starts_blank_without_erasing_saved_item() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let state = crate::fixture_directory::create_unique_fixture_directory("queue-edit-prefill");
        let mut screen = screen_in(&state);
        let mut backend = HangingBackend {
            requests: vec![],
            sender: None,
            cancels: 0,
        };
        for text in ["first", "saved queued text"] {
            screen.set_input_text(text);
            screen
                .apply_action(KeyAction::Submit, &mut backend)
                .unwrap();
        }
        open_queue(&mut screen, &mut backend);
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        let rows = draw_lines(&mut screen, 100, 30);
        let header = rows
            .iter()
            .position(|row| row.contains("Edit queued prompt"))
            .unwrap();
        assert!(rows[header + 2].contains("saved queued text"), "{rows:?}");
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        assert_eq!(screen.prompt_queue[0].text, "saved queued text");
        screen
            .apply_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
                &mut backend,
            )
            .unwrap();
        let QueueMode::Edit { editor, .. } = &screen.queue_view.as_ref().unwrap().mode else {
            panic!("expected queue editor mode");
        };
        assert_eq!(editor.contents(), "");
        assert_eq!(screen.prompt_queue[0].text, "saved queued text");
        screen
            .apply_terminal_event(Event::Paste("discard this".into()), &mut backend)
            .unwrap();
        queue_key(&mut screen, &mut backend, KeyCode::Esc);
        assert_eq!(screen.prompt_queue[0].text, "saved queued text");
        screen
            .apply_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
                &mut backend,
            )
            .unwrap();
        screen
            .apply_terminal_event(Event::Paste("replacement text".into()), &mut backend)
            .unwrap();
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        assert_eq!(screen.prompt_queue[0].text, "replacement text");
        queue_key(&mut screen, &mut backend, KeyCode::Enter);
        let rows = draw_lines(&mut screen, 100, 30);
        let header = rows
            .iter()
            .position(|row| row.contains("Edit queued prompt"))
            .unwrap();
        assert!(rows[header + 2].contains("replacement text"));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn mbt_chat_screen_turn_phase_and_queue_statechart() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestRunner};

        #[derive(Debug, Clone)]
        enum ScreenOp {
            Submit(String),
            Reconnect { attempt: u8 },
            TextDelta(String),
            ToolCallsRequested,
            ToolApprovalRequested { calls: usize },
            AnswerApproval(bool),
            CommandStarted(String),
            CommandStdout(String),
            ToolResult { call_id: String, exit_code: i32 },
            CompleteTurn,
            FailTurn,
            CancelResponse,
            MarkLocationDirty,
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum RefTurn {
            Idle,
            Waiting,
            Streaming,
            Reconnecting(u8, u8),
            AwaitingApproval(usize),
            RunningCommand(String),
        }

        let op_strategy = prop_oneof![
            3 => "[a-z]{2,8}".prop_map(ScreenOp::Submit),
            2 => (1u8..=3).prop_map(|attempt| ScreenOp::Reconnect { attempt }),
            4 => "[a-z ]{1,12}".prop_map(ScreenOp::TextDelta),
            2 => Just(ScreenOp::ToolCallsRequested),
            2 => (1usize..=2).prop_map(|calls| ScreenOp::ToolApprovalRequested { calls }),
            2 => any::<bool>().prop_map(ScreenOp::AnswerApproval),
            2 => prop_oneof![Just("c1"), Just("c2")].prop_map(|s| ScreenOp::CommandStarted(s.into())),
            2 => "[a-z0-9]{1,8}".prop_map(ScreenOp::CommandStdout),
            2 => (prop_oneof![Just("c1"), Just("c2")], prop_oneof![Just(0i32), Just(1i32)])
                .prop_map(|(call_id, exit_code)| ScreenOp::ToolResult {
                    call_id: call_id.into(),
                    exit_code,
                }),
            2 => Just(ScreenOp::CompleteTurn),
            1 => Just(ScreenOp::FailTurn),
            2 => Just(ScreenOp::CancelResponse),
            1 => Just(ScreenOp::MarkLocationDirty),
        ];

        let mut runner = TestRunner::new(Config {
            cases: 40,
            failure_persistence: None,
            ..Config::default()
        });
        runner
            .run(&prop::collection::vec(op_strategy, 1..=20), |ops| {
                let state = crate::fixture_directory::create_unique_fixture_directory("chat-mbt");
                let mut screen = screen_in(&state);
                screen.wait_for_location();
                let mut backend = HangingBackend {
                    requests: Vec::new(),
                    sender: None,
                    cancels: 0,
                };
                let mut ref_turn = RefTurn::Idle;
                let mut ref_queue_len = 0usize;
                let mut ref_queue_held = false;

                for op in ops {
                    match op {
                        ScreenOp::Submit(text) => {
                            screen.set_input_text(&text);
                            screen
                                .apply_action(KeyAction::Submit, &mut backend)
                                .unwrap();
                            if ref_turn == RefTurn::Idle && ref_queue_len == 0 {
                                ref_turn = RefTurn::Waiting;
                            } else {
                                ref_queue_len += 1;
                            }
                        }
                        ScreenOp::Reconnect { attempt } => {
                            if ref_turn != RefTurn::Idle {
                                let finished = screen.apply_event(ResponseEvent::Reconnecting {
                                    attempt,
                                    attempts: 3,
                                });
                                prop_assert!(!finished);
                                ref_turn = RefTurn::Reconnecting(attempt, 3);
                            }
                        }
                        ScreenOp::TextDelta(delta) => {
                            if ref_turn != RefTurn::Idle {
                                let finished = screen.apply_event(ResponseEvent::TextDelta(delta));
                                prop_assert!(!finished);
                                ref_turn = RefTurn::Streaming;
                            }
                        }
                        ScreenOp::ToolCallsRequested => {
                            if ref_turn != RefTurn::Idle {
                                let finished =
                                    screen.apply_event(ResponseEvent::ToolCallsRequested {
                                        calls: vec![crate::tools::ToolCall {
                                            id: "c1".into(),
                                            name: "read_file".into(),
                                            arguments: serde_json::Map::new(),
                                        }],
                                        native: None,
                                    });
                                prop_assert!(!finished);
                                ref_turn = RefTurn::Waiting;
                            }
                        }
                        ScreenOp::ToolApprovalRequested { calls } => {
                            if ref_turn != RefTurn::Idle {
                                let (tx, _rx) = mpsc::channel();
                                let proposed = (0..calls)
                                    .map(|i| crate::agent::backend::ProposedAction {
                                        call_id: format!("a{i}"),
                                        tool: "write_file".into(),
                                        target: "src/a.rs".into(),
                                        grant_prefix: "src".into(),
                                        detail: "write".into(),
                                    })
                                    .collect();
                                let finished =
                                    screen.apply_event(ResponseEvent::ToolApprovalRequested(
                                        crate::agent::backend::ApprovalRequest {
                                            batch: 0,
                                            calls: proposed,
                                            reply: crate::agent::backend::ApprovalReply::new(0, tx),
                                        },
                                    ));
                                prop_assert!(!finished);
                                ref_turn = RefTurn::AwaitingApproval(calls);
                            }
                        }
                        ScreenOp::AnswerApproval(allow) => {
                            if let RefTurn::AwaitingApproval(remaining) = ref_turn {
                                let key = if allow {
                                    approval::ApprovalKey::Approve
                                } else {
                                    approval::ApprovalKey::Deny
                                };
                                screen.answer_approval(key);
                                ref_turn = if remaining <= 1 {
                                    RefTurn::Waiting
                                } else {
                                    RefTurn::AwaitingApproval(remaining - 1)
                                };
                            }
                        }
                        ScreenOp::CommandStarted(call_id) => {
                            if ref_turn != RefTurn::Idle {
                                let finished = screen.apply_event(ResponseEvent::CommandStarted {
                                    call_id: call_id.clone(),
                                });
                                prop_assert!(!finished);
                                ref_turn = RefTurn::RunningCommand(call_id);
                            }
                        }
                        ScreenOp::CommandStdout(text) => {
                            if let RefTurn::RunningCommand(ref call_id) = ref_turn {
                                let finished = screen.apply_event(ResponseEvent::CommandStdout {
                                    call_id: call_id.clone(),
                                    bytes: text.into_bytes(),
                                });
                                prop_assert!(!finished);
                            }
                        }
                        ScreenOp::ToolResult { call_id, exit_code } => {
                            if ref_turn != RefTurn::Idle {
                                let finished = screen.apply_event(ResponseEvent::ToolResult {
                                    call_id: call_id.clone(),
                                    tool: "run_command".into(),
                                    output: "ok".into(),
                                    content: "ok".into(),
                                    exit_code,
                                    detail: None,
                                    elapsed: Duration::ZERO,
                                    record: None,
                                });
                                prop_assert!(!finished);
                                match &ref_turn {
                                    RefTurn::RunningCommand(_)
                                    | RefTurn::Streaming
                                    | RefTurn::Reconnecting(_, _) => {
                                        ref_turn = RefTurn::Waiting;
                                    }
                                    RefTurn::Waiting | RefTurn::AwaitingApproval(_) => {}
                                    RefTurn::Idle => {}
                                }
                            }
                        }
                        ScreenOp::CompleteTurn => {
                            if ref_turn != RefTurn::Idle {
                                let finished = screen.apply_event(ResponseEvent::Completed);
                                prop_assert!(finished);
                                screen.turn = TurnState::Idle;
                                screen.drain_prompt_queue(&mut backend);
                                if !ref_queue_held && ref_queue_len > 0 {
                                    ref_queue_len -= 1;
                                    ref_turn = RefTurn::Waiting;
                                } else {
                                    ref_turn = RefTurn::Idle;
                                }
                            }
                        }
                        ScreenOp::FailTurn => {
                            if ref_turn != RefTurn::Idle {
                                let finished = screen.apply_event(ResponseEvent::Failed {
                                    message: "boom".into(),
                                    kind: crate::error::ErrorKind::Transport,
                                });
                                prop_assert!(finished);
                                screen.turn = TurnState::Idle;
                                ref_turn = RefTurn::Idle;
                                ref_queue_held = true;
                            }
                        }
                        ScreenOp::CancelResponse => {
                            if ref_turn != RefTurn::Idle {
                                screen.cancel_response(&mut backend);
                                ref_turn = RefTurn::Idle;
                                ref_queue_held = true;
                            }
                        }
                        ScreenOp::MarkLocationDirty => {
                            screen.apply_event(ResponseEvent::ToolCallReturned);
                            if matches!(ref_turn, RefTurn::Reconnecting(_, _)) {
                                ref_turn = RefTurn::Waiting;
                            }
                        }
                    }

                    // Step-by-step statechart invariant assertions against real ChatScreen.
                    prop_assert_eq!(screen.turn.is_active(), ref_turn != RefTurn::Idle);
                    prop_assert_eq!(screen.prompt_queue.len(), ref_queue_len);
                    prop_assert_eq!(screen.prompt_queue_held, ref_queue_held);
                    match &ref_turn {
                        RefTurn::Idle => {
                            prop_assert!(!screen.turn.has_approval());
                            prop_assert!(screen.turn.streaming_reply().is_none());
                        }
                        RefTurn::Waiting => {
                            prop_assert!(!screen.turn.has_approval());
                            prop_assert!(screen.turn.streaming_reply().is_none());
                            prop_assert!(screen
                                .turn
                                .active()
                                .and_then(ActiveTurn::reconnecting)
                                .is_none());
                        }
                        RefTurn::Streaming => {
                            prop_assert!(screen.turn.streaming_reply().is_some());
                            prop_assert!(!screen.turn.has_approval());
                        }
                        RefTurn::Reconnecting(a, n) => {
                            prop_assert_eq!(
                                screen.turn.active().and_then(ActiveTurn::reconnecting),
                                Some((*a, *n))
                            );
                            prop_assert!(!screen.turn.has_approval());
                        }
                        RefTurn::AwaitingApproval(_) => {
                            prop_assert!(screen.turn.has_approval());
                            prop_assert!(screen.turn.streaming_reply().is_none());
                        }
                        RefTurn::RunningCommand(_) => {
                            prop_assert!(!screen.turn.has_approval());
                            prop_assert!(screen.turn.streaming_reply().is_none());
                        }
                    }
                    // Render a frame in every reachable state to catch any UI layout/panic bug.
                    let _ = draw_lines(&mut screen, 100, 16);
                }

                let _ = fs::remove_dir_all(&state);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn load_resumed_attaching_slices_at_snapshot_tip_and_streams_without_duplication() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("chat-live-attach");
        let state = Directories::single_root(dir.clone());
        let store = session::open_store(&state);
        let mut recorder = session::recorder::Recorder::new(true, crate::agent::Origin::Serve);
        let selection = parse_selection("lab/m1");

        // Turn 1 completes cleanly (active_parent = 3).
        recorder.begin_turn(
            &store,
            &dir,
            &selection,
            "off",
            "turn 1",
            serde_json::json!({}),
        );
        recorder.text("answer 1");
        recorder.end_turn();
        let session_id = recorder.session_id().unwrap().to_string();
        let active_parent = recorder.session().unwrap().active_parent();
        assert_eq!(active_parent, Some(3));

        // Turn 2 is in flight up to snapshot_tip (prompt + command_started).
        recorder.begin_turn_as("run-2".into(), "turn 2", serde_json::json!({}));
        recorder.command_started("call-1".into());
        let snapshot_tip = recorder.session().unwrap().tip().unwrap();

        // Simulate Turn 2 finishing on disk *after* subscribe_attach returned
        // snapshot_tip, before the attaching client opens the file.
        recorder.tool_result(
            "call-1",
            "run_command",
            "ok",
            "ok",
            0,
            ahi_durable::ToolPresentation::new(None, Duration::ZERO),
        );
        recorder.text("answer 2");
        recorder.end_turn();

        let stored = store.open(&session_id).unwrap();
        let (mut screen, in_flight) = ChatScreen::load_resumed_attaching(
            &state,
            &stored,
            "run-2",
            snapshot_tip,
            active_parent,
        );
        // Completed Turn 1 is present, no partial_notice, and Turn 2's
        // post-snapshot entries are excluded from disk slicing.
        assert!(screen
            .messages
            .iter()
            .any(|m| m.role == TranscriptRole::Operator && m.text == "turn 1"));
        assert!(screen
            .messages
            .iter()
            .any(|m| m.role == TranscriptRole::Assistant && m.text == "answer 1"));
        assert!(!screen
            .messages
            .iter()
            .any(|m| m.text.contains("partial reply")));
        assert!(!screen.messages.iter().any(|m| m.text == "answer 2"));
        assert_eq!(in_flight.len(), 2);

        let (tx, rx) = mpsc::channel();
        screen.push_header();
        screen.apply_attached_turn(in_flight, rx);
        assert!(screen.response_in_progress());
        assert!(screen
            .messages
            .iter()
            .any(|m| m.role == TranscriptRole::Operator && m.text == "turn 2"));

        // Live stream delivers post-snapshot events and transitions cleanly to Idle.
        tx.send(ResponseEvent::ToolResult {
            call_id: "call-1".into(),
            tool: "run_command".into(),
            output: "ok".into(),
            content: "ok".into(),
            exit_code: 0,
            detail: None,
            elapsed: Duration::from_millis(5),
            record: None,
        })
        .unwrap();
        tx.send(ResponseEvent::TextDelta("answer 2".into()))
            .unwrap();
        tx.send(ResponseEvent::Completed).unwrap();
        assert!(screen.poll_backend());
        assert!(!screen.response_in_progress());
        let answer2_count = screen
            .messages
            .iter()
            .filter(|m| m.role == TranscriptRole::Assistant && m.text == "answer 2")
            .count();
        assert_eq!(
            answer2_count, 1,
            "post-snapshot reply must appear exactly once"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_child_task_updates_single_notice_row_in_place_and_parses_worker_commands() {
        assert_eq!(command::parse("/workers"), ParsedCommand::ListWorkers);
        assert_eq!(command::parse("/tasks"), ParsedCommand::ListWorkers);
        assert_eq!(
            command::parse("/worker cancel t1"),
            ParsedCommand::CancelWorker("t1".into())
        );
        assert_eq!(
            command::parse("/worker open t1"),
            ParsedCommand::OpenWorker("t1".into())
        );
        assert_eq!(
            command::parse("/worker auto-open"),
            ParsedCommand::WorkerAutoOpen(None)
        );
        assert_eq!(
            command::parse("/worker auto-open on"),
            ParsedCommand::WorkerAutoOpen(Some(true))
        );
        assert_eq!(
            command::parse("/worker auto-open off"),
            ParsedCommand::WorkerAutoOpen(Some(false))
        );

        let dir = crate::fixture_directory::create_unique_fixture_directory("chat-upsert-task");
        let state = Directories::single_root(dir.clone());
        let mut screen = ChatScreen::load_recording(
            &state,
            "lab/m1",
            session::recorder::Recorder::new(false, crate::agent::Origin::Tui),
        );
        screen.rex_target = None;
        screen.rex_auto_open = false;
        let mut task = session::ChildTask {
            task_id: "t1".into(),
            label: "reviewer".into(),
            summary: "audit diff".into(),
            child_session: "11111111-1111-4111-8111-111111111111".into(),
            child_run: Some("r1".into()),
            connector: None,
            status: session::ChildTaskStatus::Running,
            effects: None,
            detail: None,
        };
        screen.upsert_child_task(&task);
        let rows_after_running = screen.messages.len();
        assert!(screen.messages.last().unwrap().text.contains("running"));
        assert!(screen
            .messages
            .last()
            .unwrap()
            .text
            .contains("/worker cancel t1"));

        task.status = session::ChildTaskStatus::Ok;
        task.effects = Some("none".into());
        screen.upsert_child_task(&task);
        assert_eq!(
            screen.messages.len(),
            rows_after_running,
            "subsequent updates must replace the existing task row in place"
        );
        assert!(screen.messages.last().unwrap().text.contains("ok"));
        assert!(!screen
            .messages
            .last()
            .unwrap()
            .text
            .contains("/worker cancel t1"));

        // Without a Rex target, launch_worker_in_rex falls back to a manual resume hint.
        screen.launch_worker_in_rex("reviewer", "11111111-1111-4111-8111-111111111111");
        assert!(screen
            .messages
            .last()
            .unwrap()
            .text
            .contains("ahi tui --session 11111111-1111-4111-8111-111111111111"));

        // With a Rex target configured, running task cards advertise `/worker open`.
        screen.rex_target = Some(crate::terminal_host::Target::Rex {
            server: "main".into(),
            session: "session:22222222-2222-4222-8222-222222222222".into(),
        });
        task.task_id = "t2".into();
        task.status = session::ChildTaskStatus::Running;
        screen.upsert_child_task(&task);
        assert!(screen
            .messages
            .last()
            .unwrap()
            .text
            .contains("/worker open t2"));

        let _ = fs::remove_dir_all(&dir);
    }
}
