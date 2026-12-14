//! The embeddable runtime harness: storage-as-truth conversations with
//! exactly-once submissions, crash recovery, and committed-state views.
//!
//! Prototype slice for the Pi Durable pattern alignment
//! (`docs/PI_DURABLE_PATTERN.md`). The harness holds one conversation's
//! exclusive lock through [`ahi_durable::Store::hold`] — the same
//! "one process owns a storage at a time" rule — and derives everything else
//! from the committed record. A restart reopens the same directory and finds
//! the same conversation; the daemon is not part of the model.

use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

use ahi_durable::{Entry, HeldSession, Kind, Role, Status, Store, StoreError, StoredMessage, Turn};
use serde_json::json;

use crate::runtime::view::{transcript_item, ConversationView};
use crate::tools;

/// A submission accepted by [`Runtime::submit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// The turn's run id, equal to the caller's request id.
    pub run_id: String,
    /// `true` when the same submission already existed in storage (settled or
    /// interrupted) and no new prompt entry was recorded.
    pub adopted: bool,
    /// When the turn had already closed: its status and recorded answer.
    pub settled: Option<(Status, String)>,
}

/// Work a crash left unfinished, classified from the committed record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnfinishedTurn {
    /// A submission's intent was recorded but no `turn` entry carrying its
    /// run id closed it. The prompt text comes from the intent's prompt
    /// message.
    InterruptedSubmission { run_id: String, prompt: String },
    /// A tool call started but no tool result was recorded. `rerunnable`
    /// comes from the tool's replay-safety declaration (`tools::replay_safe`):
    /// pure reads may rerun after they re-pass tool policy; every effectful
    /// tool is reported interrupted to the model instead, never repeated.
    InterruptedToolCall {
        call_id: String,
        name: String,
        rerunnable: bool,
    },
    /// Assistant text was still streaming. Checkpoints are recovery data,
    /// never replay.
    PartialAnswer,
}

/// The in-flight submission context that [`Runtime::settle`] closes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    run_id: String,
    prompt_sha256: String,
    prompt_seq: u64,
}

/// A durable conversation harness over one [`Store`] directory.
///
/// The root conversation is created on first use and is the same one after
/// every restart. Submissions, tool spawns, and turns are only ever read back
/// from committed entries; nothing live survives a drop.
pub struct Runtime {
    root: HeldSession,
    pending: Option<Pending>,
    watchers: Vec<SyncSender<Entry>>,
}

impl Runtime {
    /// Open the store under `dir`, creating the root conversation on first
    /// use, and hold its exclusive lock. The same directory always yields the
    /// same conversation.
    ///
    /// The prototype records an unassigned agent header; the real slice takes
    /// the conversation's agent (gateway, model, tools) as Pi Durable's
    /// `harness.root(..., { agent })` does.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let store = Store::open_dir(dir);
        let root = open_root(&store)?;
        Ok(Self {
            root,
            pending: None,
            watchers: Vec::new(),
        })
    }

    /// The root conversation's durable session id.
    pub fn session_id(&self) -> &str {
        self.root.id()
    }

    /// Record a submission exactly-once.
    ///
    /// `request_id` keys the turn: a retried submission that already settled
    /// returns the recorded answer and writes nothing; a retried submission
    /// that a crash interrupted adopts its stored intent entry instead of
    /// duplicating it. Otherwise the submission intent and the prompt commit
    /// as one atomic append before any work runs.
    pub fn submit(&mut self, prompt: &str, request_id: &str) -> Result<Submission, StoreError> {
        if let Some(turn_entry) = self.root.find_turn(request_id) {
            let seq = turn_entry.seq;
            let status = match &turn_entry.kind {
                Kind::Turn(turn) => turn.status,
                _ => {
                    return Err(StoreError::Corrupt(format!(
                        "turn {request_id} resolved to a non-turn entry"
                    )));
                }
            };
            let answer = self.root.answer_of(seq).unwrap_or_default();
            return Ok(Submission {
                run_id: request_id.to_string(),
                adopted: true,
                settled: Some((status, answer)),
            });
        }

        let prompt_sha256 = crate::session::sha256_hex(prompt.as_bytes());
        if let Some(prompt_seq) = submitted_prompt(&self.root, request_id) {
            self.pending = Some(Pending {
                run_id: request_id.to_string(),
                prompt_sha256,
                prompt_seq,
            });
            return Ok(Submission {
                run_id: request_id.to_string(),
                adopted: true,
                settled: None,
            });
        }

        let parent = self.root.active_parent();
        let appended = crate::session::append_now(
            &mut self.root,
            parent,
            vec![
                Kind::Submission {
                    run_id: request_id.to_string(),
                    prompt_sha256: prompt_sha256.clone(),
                },
                Kind::Message(StoredMessage {
                    role: Role::Operator,
                    text: prompt.to_string(),
                    tool: None,
                    presentation: None,
                }),
            ],
        )?
        .to_vec();
        let prompt_seq = appended
            .last()
            .map(|entry| entry.seq)
            .expect("append_at returns one entry per kind");
        self.notify(&appended);
        self.pending = Some(Pending {
            run_id: request_id.to_string(),
            prompt_sha256,
            prompt_seq,
        });
        Ok(Submission {
            run_id: request_id.to_string(),
            adopted: false,
            settled: None,
        })
    }

    /// Close the in-flight submission: the assistant answer and the turn
    /// outcome commit as one chain under the prompt entry.
    pub fn settle(&mut self, status: Status, answer: &str) -> Result<(), StoreError> {
        let Some(pending) = self.pending.take() else {
            return Err(StoreError::Conflict("no submission is in flight".into()));
        };
        let appended = crate::session::append_now(
            &mut self.root,
            Some(pending.prompt_seq),
            vec![
                Kind::Message(StoredMessage {
                    role: Role::Assistant,
                    text: answer.to_string(),
                    tool: None,
                    presentation: None,
                }),
                Kind::Turn(Turn {
                    run_id: pending.run_id,
                    status,
                    prompt_sha256: pending.prompt_sha256,
                    result: json!({ "answer": answer }),
                }),
            ],
        )?
        .to_vec();
        self.notify(&appended);
        Ok(())
    }

    /// Classify work the last process left unfinished, read from the
    /// committed record alone.
    pub fn resume(&self) -> Vec<UnfinishedTurn> {
        unfinished_from(self.root.entries())
    }

    /// Snapshot the conversation from committed state. A client that joins
    /// late starts here.
    pub fn view(&self) -> ConversationView {
        ConversationView {
            session_id: self.root.id().to_string(),
            transcript: self
                .root
                .entries()
                .iter()
                .filter_map(transcript_item)
                .collect(),
            tip: self.root.tip(),
            unfinished: self.resume(),
        }
    }

    /// Subscribe to future committed entries. The snapshot comes first; the
    /// channel then carries each appended entry. A detached or too-slow
    /// client is dropped from the watch set and re-snapshots on reconnect —
    /// joining late is always from storage.
    pub fn subscribe(&mut self) -> (ConversationView, Receiver<Entry>) {
        let (sender, receiver) = sync_channel(64);
        self.watchers.push(sender);
        (self.view(), receiver)
    }

    /// Push appended entries to every live watcher; drop watchers that
    /// disconnected or fell behind.
    fn notify(&mut self, appended: &[Entry]) {
        self.watchers.retain(|watcher| {
            appended
                .iter()
                .all(|entry| watcher.try_send(entry.clone()).is_ok())
        });
    }
}

/// Open or create the root conversation: the earliest lineage-less session,
/// so the same directory always yields the same conversation. A real slice
/// marks the root explicitly instead of ordering by creation time.
fn open_root(store: &Store) -> Result<HeldSession, StoreError> {
    let (summaries, _) = store.list()?;
    let root = summaries
        .iter()
        .filter(|summary| summary.header.lineage.is_none())
        .min_by_key(|summary| (summary.header.started.clone(), summary.header.id.clone()));
    match root {
        Some(summary) => store.hold(&summary.header.id),
        None => store.create(crate::session::new_header(
            ".",
            "unassigned",
            "unassigned",
            "off",
        )),
    }
}

/// The prompt message committed as the child of the submission intent for
/// `run_id`, if that intent exists without a closing turn: the same
/// submission interrupted mid-run.
fn submitted_prompt(session: &HeldSession, run_id: &str) -> Option<u64> {
    let entries = session.entries();
    let intent = entries
        .iter()
        .find(|entry| matches!(&entry.kind, Kind::Submission { run_id: id, .. } if id == run_id))?;
    entries
        .iter()
        .find(|entry| {
            entry.parent == Some(intent.seq)
                && matches!(&entry.kind, Kind::Message(message) if message.role == Role::Operator)
        })
        .map(|entry| entry.seq)
}

/// Classify the committed record. Order: interrupted submissions in commit
/// order (a submission intent with no closing `turn`), then interrupted tool
/// calls after the last closed turn in commit order, then partial answer
/// state.
fn unfinished_from(entries: &[Entry]) -> Vec<UnfinishedTurn> {
    let closed: std::collections::HashSet<&str> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            Kind::Turn(turn) => Some(turn.run_id.as_str()),
            _ => None,
        })
        .collect();
    let mut unfinished: Vec<UnfinishedTurn> = Vec::new();
    for entry in entries {
        let Kind::Submission { run_id, .. } = &entry.kind else {
            continue;
        };
        if closed.contains(run_id.as_str()) {
            continue;
        }
        let prompt = entries
            .iter()
            .find(|child| {
                child.parent == Some(entry.seq)
                    && matches!(&child.kind, Kind::Message(message) if message.role == Role::Operator)
            })
            .and_then(|child| match &child.kind {
                Kind::Message(message) => Some(message.text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        unfinished.push(UnfinishedTurn::InterruptedSubmission {
            run_id: run_id.clone(),
            prompt,
        });
    }
    let start = entries
        .iter()
        .rposition(|entry| matches!(entry.kind, Kind::Turn(_)))
        .map_or(0, |index| index + 1);
    let mut pending_calls: Vec<(String, String, bool)> = Vec::new();
    let mut partial = false;
    for entry in &entries[start..] {
        match &entry.kind {
            Kind::Message(message) => match message.role {
                Role::Operator => {}
                Role::Assistant => {}
                Role::Tool { .. } => {
                    if let Some(ahi_durable::StoredToolPayload::Result { call_id, .. }) =
                        &message.tool
                    {
                        pending_calls.retain(|(pending, _, _)| pending != call_id);
                    }
                }
            },
            Kind::ToolStarted { call_id, name } => pending_calls.push((
                call_id.clone(),
                name.clone(),
                crate::tools::replay_safe(name),
            )),
            // A spawned command is an OS effect: never rerun, always
            // reported interrupted.
            Kind::CommandStarted { call_id } => {
                pending_calls.push((call_id.clone(), tools::RUN_COMMAND.to_string(), false))
            }
            Kind::TextCheckpoint { .. } => partial = true,
            _ => {}
        }
    }
    unfinished.extend(
        pending_calls
            .into_iter()
            .map(
                |(call_id, name, rerunnable)| UnfinishedTurn::InterruptedToolCall {
                    call_id,
                    name,
                    rerunnable,
                },
            ),
    );
    if partial {
        unfinished.push(UnfinishedTurn::PartialAnswer);
    }
    unfinished
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::TranscriptItem;

    fn open_runtime(purpose: &str) -> Runtime {
        let dir = crate::fixture_directory::create_unique_fixture_directory(purpose);
        Runtime::open(dir).expect("runtime opens over a fixture directory")
    }

    #[test]
    fn root_conversation_is_stable_across_restart() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("runtime-root");
        let first = Runtime::open(dir.clone()).expect("first open");
        let session_id = first.session_id().to_string();
        drop(first);
        let second = Runtime::open(dir).expect("second open");
        assert_eq!(second.session_id(), session_id);
    }

    #[test]
    fn settled_submissions_answer_exactly_once() {
        let mut runtime = open_runtime("runtime-settled");
        let first = runtime
            .submit("fix the flaky test", "job-42")
            .expect("submit");
        assert!(!first.adopted);
        assert_eq!(first.settled, None);
        runtime.settle(Status::Ok, "done").expect("settle");
        let retried = runtime
            .submit("fix the flaky test", "job-42")
            .expect("resubmit");
        assert!(retried.adopted);
        assert_eq!(retried.settled, Some((Status::Ok, "done".into())));
        let prompts = runtime
            .view()
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Operator { .. }))
            .count();
        assert_eq!(prompts, 1, "a retried settled submission records nothing");
    }

    #[test]
    fn interrupted_submissions_are_adopted_not_duplicated() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("runtime-adopt");
        let mut runtime = Runtime::open(dir.clone()).expect("open");
        runtime.submit("same prompt", "job-1").expect("submit");
        drop(runtime); // crash mid-turn
        let mut reopened = Runtime::open(dir).expect("reopen");
        assert_eq!(
            reopened.resume(),
            vec![UnfinishedTurn::InterruptedSubmission {
                run_id: "job-1".into(),
                prompt: "same prompt".into(),
            }]
        );
        let retried = reopened.submit("same prompt", "job-1").expect("resubmit");
        assert!(retried.adopted);
        assert_eq!(retried.settled, None);
        let prompts = reopened
            .view()
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Operator { .. }))
            .count();
        assert_eq!(
            prompts, 1,
            "a retried interrupted submission adopts the stored prompt"
        );
    }

    #[test]
    fn interrupted_tool_calls_are_classified() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("runtime-tool");
        let mut runtime = Runtime::open(dir.clone()).expect("open");
        runtime.submit("run it", "job-2").expect("submit");
        let prompt_seq = runtime.view().tip.expect("prompt is committed");
        crate::session::append_now(
            &mut runtime.root,
            Some(prompt_seq),
            vec![Kind::CommandStarted {
                call_id: "c1".into(),
            }],
        )
        .expect("append spawn marker");
        drop(runtime); // crash during the tool call
        let reopened = Runtime::open(dir).expect("reopen");
        assert_eq!(
            reopened.resume(),
            vec![
                UnfinishedTurn::InterruptedSubmission {
                    run_id: "job-2".into(),
                    prompt: "run it".into(),
                },
                UnfinishedTurn::InterruptedToolCall {
                    call_id: "c1".into(),
                    name: tools::RUN_COMMAND.to_string(),
                    rerunnable: false,
                },
            ]
        );
    }

    #[test]
    fn replay_safety_decides_rerun_versus_report_interrupted() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("runtime-replay");
        let mut runtime = Runtime::open(dir.clone()).expect("open");
        runtime.submit("inspect", "job-5").expect("submit");
        let prompt_seq = runtime.view().tip.expect("prompt is committed");
        crate::session::append_now(
            &mut runtime.root,
            Some(prompt_seq),
            vec![
                Kind::ToolStarted {
                    call_id: "read-1".into(),
                    name: tools::READ_FILE.to_string(),
                },
                Kind::ToolStarted {
                    call_id: "edit-1".into(),
                    name: tools::EDIT_FILE.to_string(),
                },
            ],
        )
        .expect("append tool-start markers");
        drop(runtime); // crash while both calls run
        let reopened = Runtime::open(dir).expect("reopen");
        let unfinished = reopened.resume();
        let read = unfinished
            .iter()
            .find_map(|item| match item {
                UnfinishedTurn::InterruptedToolCall {
                    call_id,
                    rerunnable,
                    ..
                } if call_id == "read-1" => Some(*rerunnable),
                _ => None,
            })
            .expect("the interrupted read is classified");
        assert!(
            read,
            "a pure read is safe to rerun after it re-passes policy"
        );
        let edit = unfinished
            .iter()
            .find_map(|item| match item {
                UnfinishedTurn::InterruptedToolCall {
                    call_id,
                    rerunnable,
                    ..
                } if call_id == "edit-1" => Some(*rerunnable),
                _ => None,
            })
            .expect("the interrupted edit is classified");
        assert!(
            !edit,
            "an edit is never rerun; the model is told it was interrupted"
        );
    }

    #[test]
    fn a_distinct_retried_submission_is_a_new_submission() {
        let mut runtime = open_runtime("runtime-distinct");
        runtime.submit("first", "job-a").expect("submit a");
        runtime.settle(Status::Ok, "one").expect("settle a");
        let second = runtime.submit("first", "job-b").expect("submit b");
        assert!(
            !second.adopted,
            "a new run id is a new submission, even for the same prompt"
        );
        let prompts = runtime
            .view()
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Operator { .. }))
            .count();
        assert_eq!(prompts, 2);
    }

    #[test]
    fn partial_answers_are_recovery_data_never_replay() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("runtime-partial");
        let mut runtime = Runtime::open(dir.clone()).expect("open");
        runtime.submit("write it", "job-3").expect("submit");
        let prompt_seq = runtime.view().tip.expect("prompt is committed");
        crate::session::append_now(
            &mut runtime.root,
            Some(prompt_seq),
            vec![Kind::TextCheckpoint {
                delta: "partial answer".into(),
            }],
        )
        .expect("append stream checkpoint");
        drop(runtime); // crash mid-stream
        let reopened = Runtime::open(dir).expect("reopen");
        assert!(reopened.resume().contains(&UnfinishedTurn::PartialAnswer));
        let assistants = reopened
            .view()
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Assistant { .. }))
            .count();
        assert_eq!(
            assistants, 0,
            "checkpoints never project as assistant messages"
        );
    }

    #[test]
    fn subscribers_receive_committed_deltas() {
        let mut runtime = open_runtime("runtime-watch");
        runtime.submit("hello", "job-4").expect("submit");
        let (snapshot, receiver) = runtime.subscribe();
        assert_eq!(snapshot.transcript.len(), 1);
        runtime.settle(Status::Ok, "hi").expect("settle");
        let answer = receiver.recv().expect("answer delta");
        assert!(matches!(
            answer.kind,
            Kind::Message(ref message) if message.role == Role::Assistant
        ));
        let turn = receiver.recv().expect("turn delta");
        assert!(matches!(turn.kind, Kind::Turn(_)));
    }
}
