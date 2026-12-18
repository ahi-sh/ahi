//! Offline scheduling experiment. No network, tool execution or durable writes.

use super::super::{request_body, ModelMetadata, Protocol, RequestContext, ThinkingLevel};
use super::*;
use crate::tools::call;
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread;

const START: usize = (FOLD_TRIGGER_BYTES * 7).div_ceil(10);
const INSTRUCTION: &str = "Summarize goals, decisions, unresolved questions and evidence. Preserve uncertainty. Do not call tools.";

fn paired_bytes(messages: &[ChatMessage]) -> usize {
    let exchanges = Exchanges::of(messages);
    messages
        .iter()
        .enumerate()
        .filter_map(|(i, msg)| match &msg.tool {
            Some(ToolPayload::Result { content, .. }) if exchanges.is_paired_result(i) => {
                Some(content.len())
            }
            _ => None,
        })
        .sum()
}

struct Prepared {
    snapshot: Vec<ChatMessage>,
    replacements: HashMap<usize, String>,
}

impl Prepared {
    fn prepare(snapshot: Vec<ChatMessage>) -> Self {
        let replacements = Exchanges::with_trigger(&snapshot, START - 1).folded;
        Self {
            snapshot,
            replacements,
        }
    }

    fn apply(self, current: &[ChatMessage]) -> Option<Vec<ChatMessage>> {
        let tail = current.strip_prefix(self.snapshot.as_slice())?;
        let mut view = self.snapshot;
        for (i, replacement) in self.replacements {
            if let Some(ToolPayload::Result { content, .. }) = &mut view[i].tool {
                *content = replacement;
            }
        }
        view.extend_from_slice(tail);
        Some(view)
    }
}

fn next_view(job: &Receiver<Prepared>, current: &[ChatMessage]) -> Option<Vec<ChatMessage>> {
    let prepared = match job.try_recv() {
        Ok(ready) => ready,
        Err(TryRecvError::Empty) if paired_bytes(current) >= FOLD_TRIGGER_BYTES => {
            job.recv().ok()?
        }
        Err(_) => return None,
    };
    prepared.apply(current)
}

fn read(messages: &mut Vec<ChatMessage>, id: &str, content: &str) {
    let mut assistant = ChatMessage::new(TranscriptRole::Assistant, "");
    assistant.tool = Some(ToolPayload::Calls {
        calls: vec![call(id, "read_file", json!({"path":"src/a.rs"}))],
        native: None,
    });
    let mut result = ChatMessage::new(TranscriptRole::Tool { exit_code: 0 }, "");
    result.tool = Some(ToolPayload::Result {
        name: "read_file".into(),
        call_id: id.into(),
        content: content.into(),
    });
    messages.extend([assistant, result]);
}

fn wire(protocol: Protocol, messages: &[ChatMessage]) -> Value {
    let metadata = ModelMetadata {
        max_tokens: std::num::NonZeroU64::new(1024),
        ..Default::default()
    };
    let context = RequestContext::new(
        "fixture",
        ThinkingLevel::Off,
        &metadata,
        messages,
        None,
        false,
    );
    serde_json::from_slice(&request_body(protocol, &context).unwrap()).unwrap()
}

fn snapshot() -> Vec<ChatMessage> {
    let mut log = vec![ChatMessage::new(
        TranscriptRole::Operator,
        "Compare revisions",
    )];
    let evidence = "A".repeat(24 * 1024);
    read(&mut log, "first", &evidence);
    assert!(paired_bytes(&log) < START);
    read(&mut log, "second", &evidence);
    assert!((START..FOLD_TRIGGER_BYTES).contains(&paired_bytes(&log)));
    log
}

#[test]
fn prepare_while_foreground_advances_then_inject_once() {
    let mut log = snapshot();
    let copy = log.clone();
    let (release, gate) = channel();
    let (send, job) = channel();
    let worker = thread::spawn(move || {
        gate.recv().unwrap();
        send.send(Prepared::prepare(copy)).unwrap();
    });
    let mut summary_request = log.clone();
    summary_request.push(ChatMessage::new(TranscriptRole::Operator, INSTRUCTION));
    for protocol in Protocol::ALL {
        let original = wire(protocol, &log);
        let mut summary = wire(protocol, &summary_request);
        let field = if protocol == Protocol::OpenAiResponses {
            "input"
        } else {
            "messages"
        };
        let instruction = summary[field].as_array_mut().unwrap().pop().unwrap();
        assert!(instruction.to_string().contains(INSTRUCTION));
        assert_eq!(original, summary);
    }
    let boundary = log.len();
    log.push(ChatMessage::new(
        TranscriptRole::Assistant,
        "First revision recorded",
    ));
    log.push(ChatMessage::new(
        TranscriptRole::Operator,
        "Keep the old value for comparison",
    ));
    assert!(next_view(&job, &log).is_none());
    release.send(()).unwrap();
    worker.join().unwrap();
    let view = next_view(&job, &log).unwrap();
    assert_eq!(view[boundary..], log[boundary..]);
    assert!(next_view(&job, &log).is_none());
    assert_eq!(paired_bytes(&log), 48 * 1024);
    assert!(paired_bytes(&view) < 25 * 1024);
    for protocol in Protocol::ALL {
        let before = wire(protocol, &log).to_string();
        let after = wire(protocol, &view).to_string();
        assert!(after.contains("Keep the old value for comparison"));
        assert!(after.contains(&"A".repeat(24 * 1024)));
        assert!(!after.contains(INSTRUCTION));
        assert!(before.len() > after.len() + 23 * 1024);
        eprintln!(
            "{protocol:?}: {} -> {} request bytes",
            before.len(),
            after.len()
        );
    }
}

#[test]
fn threshold_wait_keeps_changed_evidence_and_rejects_stale_views() {
    let mut log = snapshot();
    let copy = log.clone();
    let (send, job) = channel();
    read(&mut log, "third", &"B".repeat(20 * 1024));
    assert!(paired_bytes(&log) >= FOLD_TRIGGER_BYTES);
    let worker = thread::spawn(move || send.send(Prepared::prepare(copy)).unwrap());
    let view = next_view(&job, &log).unwrap();
    worker.join().unwrap();
    assert_eq!(view[5..], log[5..]);
    for protocol in Protocol::ALL {
        let body = wire(protocol, &view).to_string();
        assert!(body.contains(&"A".repeat(24 * 1024)));
        assert!(body.contains(&"B".repeat(20 * 1024)));
        let baseline = wire(protocol, &log).to_string();
        assert_eq!(baseline, body);
    }
    let mut extended = view.clone();
    read(&mut extended, "fourth", &"C".repeat(24 * 1024));
    assert!(paired_bytes(&extended) > FOLD_TRIGGER_BYTES);
    for protocol in Protocol::ALL {
        let body = wire(protocol, &extended).to_string();
        assert!(
            body.contains(&"A".repeat(24 * 1024)),
            "{protocol:?} lost A after view grew"
        );
        assert!(body.contains(&"B".repeat(20 * 1024)));
        assert!(body.contains(&"C".repeat(24 * 1024)));
    }
    let stale = Prepared::prepare(snapshot());
    log[0].text = "Different goal".into();
    assert!(stale.apply(&log).is_none());
    assert!(next_view(&job, &log).is_none());
}

#[test]
fn failed_or_differently_scoped_reads_cannot_replace_evidence() {
    let mut log = snapshot();
    read(&mut log, "third", &"B".repeat(20 * 1024));
    assert!(Exchanges::of(&log).folded.contains_key(&2));
    log[4].role = TranscriptRole::Tool { exit_code: 1 };
    assert!(Exchanges::of(&log).folded.is_empty());
    log[4].role = TranscriptRole::Tool { exit_code: 0 };
    let Some(ToolPayload::Calls { calls, .. }) = &mut log[3].tool else {
        panic!("missing read");
    };
    calls[0]
        .arguments
        .insert("slices".into(), json!([{"offset":1,"limit":2}]));
    assert!(Exchanges::of(&log).folded.is_empty());
}
