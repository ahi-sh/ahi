//! Pairing of tool calls with their results, shared by every protocol's replay.
//!
//! Tool exchanges are replayed only when complete: an assistant call is sent
//! with the result that answers it, and a result is sent only after the
//! assistant message that requested it. A turn that failed between a request
//! and its results therefore never produces an invalid follow-up request.

mod manager;
pub(in crate::agent::backend) use manager::ContextManager;
use std::collections::{HashMap, HashSet};

use crate::agent::message::{ChatMessage, ToolPayload, TranscriptRole};
use crate::tools::ToolCall;

/// Soft tool-result budget, independent of the serialized request ceiling.
const FOLD_TRIGGER_BYTES: usize = 64 * 1024;
/// Minimum single tool-result size eligible for superseded folding.
const MIN_FOLDABLE_BYTES: usize = 1024;

/// Fixed-size bit set over message indexes.
struct BitSet(Vec<u64>);

impl BitSet {
    fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)])
    }

    fn set(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    fn get(&self, index: usize) -> bool {
        self.0
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Fold {
    None,
    Duplicates,
    Superseded,
}

/// Which calls and results form complete exchanges in a transcript.
pub(super) struct Exchanges {
    /// Result messages whose call was found in the preceding assistant message.
    paired_results: BitSet,
    /// `(assistant message index, position of the call in its batch)`, sorted.
    answered: Vec<(u32, u16)>,
    folded: HashMap<usize, String>,
}

impl Exchanges {
    pub(super) fn of(messages: &[ChatMessage]) -> Self {
        Self::plan(messages, Fold::None, &HashMap::new())
    }

    /// Total bytes across paired tool results without allocating pairing tables.
    pub(super) fn paired_bytes(messages: &[ChatMessage]) -> usize {
        let mut total_result_bytes = 0usize;
        let mut open: Option<(&[ToolCall], u64)> = None;
        for message in messages {
            match (&message.role, &message.tool) {
                (TranscriptRole::Assistant, Some(ToolPayload::Calls { calls, .. })) => {
                    open = Some((calls, 0));
                }
                (TranscriptRole::Assistant | TranscriptRole::Operator, _) => open = None,
                (
                    TranscriptRole::Tool { .. },
                    Some(ToolPayload::Result {
                        call_id, content, ..
                    }),
                ) => {
                    if let Some((calls, taken)) = &mut open {
                        let position =
                            calls.iter().take(64).enumerate().position(|(p, call)| {
                                call.id == *call_id && *taken & (1 << p) == 0
                            });
                        if let Some(position) = position {
                            *taken |= 1 << position;
                            total_result_bytes = total_result_bytes.saturating_add(content.len());
                        }
                    }
                }
                _ => {}
            }
        }
        total_result_bytes
    }

    fn plan(messages: &[ChatMessage], mode: Fold, hints: &HashMap<usize, usize>) -> Self {
        let mut paired_results = BitSet::new(messages.len());
        let mut answered = Vec::new();
        // Record `(result_msg_index, assistant_msg_index, &ToolCall, content_len)`
        // for potential superseded-output folding.
        let mut paired_meta: Vec<(usize, usize, &ToolCall, usize)> = Vec::new();
        // The open assistant batch: its index and which positions are answered.
        let mut open: Option<(usize, &[ToolCall], u64)> = None;
        for (index, message) in messages.iter().enumerate() {
            match (&message.role, &message.tool) {
                (TranscriptRole::Assistant, Some(ToolPayload::Calls { calls, .. })) => {
                    open = Some((index, calls, 0));
                }
                (TranscriptRole::Assistant | TranscriptRole::Operator, _) => open = None,
                (
                    TranscriptRole::Tool { .. },
                    Some(ToolPayload::Result {
                        call_id, content, ..
                    }),
                ) => {
                    if let Some((assistant, calls, taken)) = &mut open {
                        // First unanswered call with this id; a batch has at
                        // most 32 calls, so a u64 occupancy mask suffices.
                        let position =
                            calls.iter().take(64).enumerate().position(|(p, call)| {
                                call.id == *call_id && *taken & (1 << p) == 0
                            });
                        if let Some(position) = position {
                            *taken |= 1 << position;
                            answered.push((*assistant as u32, position as u16));
                            paired_results.set(index);
                            if mode != Fold::None {
                                paired_meta.push((
                                    index,
                                    *assistant,
                                    &calls[position],
                                    content.len(),
                                ));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        answered.sort_unstable();
        let folded = if mode != Fold::None {
            compute_superseded_folds(&paired_meta, messages, mode, hints)
        } else {
            HashMap::new()
        };
        Self {
            paired_results,
            answered,
            folded,
        }
    }

    /// Whether the call at `position` in the assistant message at `index` has
    /// a paired result.
    pub(super) fn is_answered(&self, index: usize, position: usize) -> bool {
        let Ok(index) = u32::try_from(index) else {
            return false;
        };
        let Ok(position) = u16::try_from(position) else {
            return false;
        };
        self.answered.binary_search(&(index, position)).is_ok()
    }

    /// Whether the tool result at `index` answers a call in the preceding
    /// assistant message.
    pub(super) fn is_paired_result(&self, index: usize) -> bool {
        self.paired_results.get(index)
    }
}

/// Keep the earliest exact search/listing so later occurrences can append a
/// reference without changing the prefix. Reads and mutations use the newest
/// batch instead, since a later edit can invalidate earlier file contents.
fn compute_superseded_folds(
    paired: &[(usize, usize, &ToolCall, usize)],
    messages: &[ChatMessage],
    mode: Fold,
    hints: &HashMap<usize, usize>,
) -> HashMap<usize, String> {
    let mut folded = HashMap::new();
    let Some(&(_, latest_assistant, _, _)) = paired.last() else {
        return folded;
    };

    let mut ids = HashSet::new();
    let mut ambiguous = HashSet::new();
    for &(_, _, call, _) in paired {
        if !ids.insert(call.id.as_str()) {
            ambiguous.insert(call.id.as_str());
        }
    }
    let mut first = HashMap::new();
    for &(index, batch, call, bytes) in paired {
        if bytes < MIN_FOLDABLE_BYTES || !is_discovery(call) {
            continue;
        }
        if let Some(key) = repeat_key(call, &messages[index], hints.get(&index), mode) {
            let (previous, id) = *first.entry(key).or_insert((batch, call.id.as_str()));
            if previous != batch
                && !id.is_empty()
                && !ambiguous.contains(id)
                && id.len() <= 128
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            {
                folded.insert(
                    index,
                    format!("[identical {} output retained at call {id}]", call.name),
                );
            }
        }
    }

    // Track paths mutated or re-read in strictly later assistant batches, and
    // exact repeat keys seen in strictly later assistant batches.
    let mut mutated_paths: HashSet<String> = HashSet::new();
    let mut global_mutation = false;
    let mut seen_repeat_keys: HashSet<RepeatKey<'_>> = HashSet::new();

    // Process one assistant batch at a time from newest to oldest.
    let mut end = paired.len();
    while end > 0 {
        let batch_assistant = paired[end - 1].1;
        let mut start = end - 1;
        while start > 0 && paired[start - 1].1 == batch_assistant {
            start -= 1;
        }
        let batch = &paired[start..end];

        let mut batch_keys: Vec<Option<RepeatKey<'_>>> = Vec::with_capacity(batch.len());
        for &(result_idx, _, call, byte_len) in batch {
            if is_discovery(call) {
                batch_keys.push(None);
                continue;
            }
            let key = repeat_key(call, &messages[result_idx], hints.get(&result_idx), mode);
            if batch_assistant < latest_assistant && byte_len >= MIN_FOLDABLE_BYTES {
                let read_target = call_read_path(call);
                let superseded_reason = if let Some(path) = read_target {
                    if global_mutation || mutated_paths.contains(path) {
                        Some(format!("later edit of `{path}`"))
                    } else if key.as_ref().is_some_and(|k| seen_repeat_keys.contains(k)) {
                        Some(format!("newer read of `{path}`"))
                    } else {
                        None
                    }
                } else if key.as_ref().is_some_and(|k| seen_repeat_keys.contains(k)) {
                    Some(format!("newer `{}` call", call.name))
                } else {
                    None
                };

                if let Some(reason) = superseded_reason {
                    folded.insert(
                        result_idx,
                        format!(
                            "[superseded by {reason}; {byte_len} bytes omitted from replay — full output preserved in session log]"
                        ),
                    );
                }
            }
            batch_keys.push(key);
        }

        // Commit this batch's keys/mutations only for strictly earlier batches.
        for (&(_, _, call, _), key) in batch.iter().zip(batch_keys) {
            if let Some(key) = key {
                seen_repeat_keys.insert(key);
            }
            if mode == Fold::Superseded && !is_discovery(call) {
                collect_mutated_paths(call, &mut mutated_paths, &mut global_mutation);
            }
        }

        end = start;
    }

    folded
}

fn is_discovery(call: &ToolCall) -> bool {
    matches!(
        call.name.as_str(),
        "search_files" | "find_files" | "list_dir"
    )
}

fn call_read_path(call: &ToolCall) -> Option<&str> {
    match call.name.as_str() {
        "read_file" => call.arguments.get("path").and_then(|v| v.as_str()),
        _ => None,
    }
}

#[derive(Eq, Hash, PartialEq)]
enum RepeatKey<'a> {
    Read(String, &'a str),
    Operation(String),
}

fn repeat_key<'a>(
    call: &ToolCall,
    result: &'a ChatMessage,
    hint: Option<&usize>,
    mode: Fold,
) -> Option<RepeatKey<'a>> {
    if call.name == "read_file" || is_discovery(call) {
        // The same path and range can return a different revision. Borrow the
        // result so comparing evidence does not duplicate large buffers.
        let (
            TranscriptRole::Tool { exit_code: 0 },
            Some(ToolPayload::Result { content, name, .. }),
        ) = (&result.role, &result.tool)
        else {
            return None;
        };
        let content = content.get(..hint.copied().unwrap_or(content.len()))?;
        if name != &call.name || content.len() < MIN_FOLDABLE_BYTES {
            return None;
        }
        return Some(RepeatKey::Read(
            serde_json::to_string(&(&call.name, &call.arguments)).ok()?,
            content,
        ));
    }
    if mode == Fold::Duplicates {
        return None;
    }
    operation_key(call).map(RepeatKey::Operation)
}

fn operation_key(call: &ToolCall) -> Option<String> {
    match call.name.as_str() {
        "run_command" => {
            let argv = call.arguments.get("argv")?;
            let path = call
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Some(format!("run_command:{path}:{argv}"))
        }
        "git_inspect" => {
            let op = call.arguments.get("operation")?.as_str()?;
            let path = call
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Some(format!("git_inspect:{op}:{path}"))
        }
        _ => None,
    }
}

fn collect_mutated_paths(call: &ToolCall, mutated: &mut HashSet<String>, global: &mut bool) {
    match call.name.as_str() {
        "edit_file" | "edit_lines" | "write_file" => {
            if let Some(p) = call.arguments.get("path").and_then(|v| v.as_str()) {
                mutated.insert(p.to_owned());
            }
        }
        "edit_files" => {
            if call.arguments.get("dry_run").and_then(|v| v.as_bool()) == Some(true) {
                return;
            }
            if let Some(edits) = call.arguments.get("edits").and_then(|v| v.as_array()) {
                for entry in edits {
                    if let Some(p) = entry.get("path").and_then(|v| v.as_str()) {
                        mutated.insert(p.to_owned());
                    }
                }
            }
        }
        "workspace_checkpoint"
            if call.arguments.get("operation").and_then(|v| v.as_str()) == Some("restore") =>
        {
            *global = true;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::call;
    use serde_json::json;

    fn assistant(ids: &[&str]) -> ChatMessage {
        let mut message = ChatMessage::new(TranscriptRole::Assistant, "");
        message.tool = Some(ToolPayload::Calls {
            calls: ids
                .iter()
                .map(|id| call(id, "read_file", json!({"path": "a"})))
                .collect(),
            native: None,
        });
        message
    }

    fn result(id: &str) -> ChatMessage {
        let mut message = ChatMessage::new(TranscriptRole::Tool { exit_code: 0 }, "");
        message.tool = Some(ToolPayload::Result {
            call_id: id.into(),
            name: "read_file".into(),
            content: String::new(),
        });
        message
    }

    #[test]
    fn pairs_each_result_once_and_only_with_the_open_batch() {
        let transcript = vec![
            ChatMessage::new(TranscriptRole::Operator, "q"),
            assistant(&["a", "b"]),
            result("a"),
            result("a"),
            ChatMessage::new(TranscriptRole::Notice, "n"),
            result("unknown"),
            ChatMessage::new(TranscriptRole::Assistant, "answer"),
            result("b"),
        ];
        let exchanges = Exchanges::of(&transcript);
        assert!(exchanges.is_answered(1, 0));
        assert!(!exchanges.is_answered(1, 1));
        assert!(exchanges.is_paired_result(2));
        assert!(!exchanges.is_paired_result(3));
        assert!(!exchanges.is_paired_result(5));
        assert!(!exchanges.is_paired_result(7));
    }

    #[test]
    fn bitset_spans_words() {
        let mut set = BitSet::new(130);
        set.set(0);
        set.set(64);
        set.set(129);
        assert!(set.get(0) && set.get(64) && set.get(129));
        assert!(!set.get(1) && !set.get(65) && !set.get(500));
    }

    #[test]
    fn replay_stays_verbatim_below_trigger_and_folds_superseded_outputs_above_trigger() {
        let big_body = "x".repeat(40_000);
        let mk_call = |id: &str, name: &str, args: serde_json::Value| {
            let mut msg = ChatMessage::new(TranscriptRole::Assistant, "");
            msg.tool = Some(ToolPayload::Calls {
                calls: vec![call(id, name, args)],
                native: None,
            });
            msg
        };
        let mk_res = |id: &str, name: &str, content: &str| {
            let mut msg = ChatMessage::new(TranscriptRole::Tool { exit_code: 0 }, "");
            msg.tool = Some(ToolPayload::Result {
                call_id: id.into(),
                name: name.into(),
                content: content.into(),
            });
            msg
        };

        // Below 64 KiB: 100% verbatim for KV-cache prefix stability.
        let small = vec![
            ChatMessage::new(TranscriptRole::Operator, "edit a.rs"),
            mk_call("c1", "read_file", json!({"path": "a.rs"})),
            mk_res("c1", "read_file", &"y".repeat(2000)),
            mk_call(
                "c2",
                "edit_file",
                json!({"path": "a.rs", "old": "a", "new": "b"}),
            ),
            mk_res("c2", "edit_file", "edited a.rs"),
        ];
        assert!(Exchanges::paired_bytes(&small) < FOLD_TRIGGER_BYTES);

        // Above 64 KiB: superseded read_file + superseded run_command fold cleanly;
        // non-superseded read_file and latest batch stay untouched.
        let large = vec![
            ChatMessage::new(TranscriptRole::Operator, "fix a.rs"),
            mk_call("r1", "read_file", json!({"path": "a.rs"})),
            mk_res("r1", "read_file", &big_body),
            mk_call("r2", "read_file", json!({"path": "keep.rs"})),
            mk_res("r2", "read_file", &"k".repeat(4000)),
            mk_call("cmd1", "run_command", json!({"argv": ["cargo", "test"]})),
            mk_res("cmd1", "run_command", &big_body),
            mk_call(
                "e1",
                "edit_files",
                json!({"edits": [{"path": "a.rs", "old": "a", "new": "b"}]}),
            ),
            mk_res("e1", "edit_files", "applied 1 file edit"),
            mk_call("cmd2", "run_command", json!({"argv": ["cargo", "test"]})),
            mk_res("cmd2", "run_command", "test result: ok"),
        ];
        let ex = Exchanges::plan(&large, Fold::Superseded, &HashMap::new());
        assert!(
            ex.folded[&2].starts_with("[superseded by later edit of `a.rs`; 40000 bytes omitted")
        );
        // keep.rs was never edited or re-read -> untouched
        assert!(!ex.folded.contains_key(&4));
        // cmd1 superseded by identical cmd2 -> folded
        assert!(ex.folded[&6]
            .starts_with("[superseded by newer `run_command` call; 40000 bytes omitted"));
        // latest batch cmd2 -> untouched
        assert!(!ex.folded.contains_key(&10));
    }
}
