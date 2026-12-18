//! Offline scheduling experiment. No network, tool execution or durable writes.

use super::super::super::{request_body, ModelMetadata, Protocol, RequestContext, ThinkingLevel};
use super::super::TranscriptRole;
use super::*;
use crate::tools::call;
use serde_json::{json, Value};
static RUNNING: AtomicBool = AtomicBool::new(false);

const START: usize = (FOLD_TRIGGER_BYTES * 7).div_ceil(10);
const INSTRUCTION: &str = "Summarize goals, decisions, unresolved questions and evidence. Preserve uncertainty. Do not call tools.";

fn paired_bytes(messages: &[ChatMessage]) -> usize {
    Exchanges::of(messages).paired_bytes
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
    let mut manager = ContextManager::new(log.clone(), &ModelMetadata::default());
    assert_eq!(manager.view(&RUNNING, None).unwrap(), log);
    let pending = manager.pending.take().expect("background plan");
    let (release, gate) = mpsc::channel();
    manager.pending = Some(gate);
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
    manager.append(log[boundary].clone(), vec![log[boundary + 1].clone()], None);
    assert_eq!(manager.view(&RUNNING, None).unwrap(), log);
    release
        .send(pending.recv_timeout(Duration::from_secs(5)).unwrap())
        .unwrap();
    let view = manager.view(&RUNNING, None).unwrap().to_vec();
    assert_eq!(view[boundary..], log[boundary..]);
    assert_eq!(manager.view(&RUNNING, None).unwrap(), view);
    assert!(manager.pending.is_none());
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
    let mut manager = ContextManager::new(log.clone(), &ModelMetadata::default());
    manager.view(&RUNNING, None).unwrap();
    read(&mut log, "third", &"B".repeat(20 * 1024));
    manager.append(log[5].clone(), vec![log[6].clone()], None);
    assert!(paired_bytes(&log) >= FOLD_TRIGGER_BYTES);
    let view = manager.view(&RUNNING, None).unwrap().to_vec();
    assert_eq!(view[5..], log[5..]);
    for protocol in Protocol::ALL {
        let body = wire(protocol, &view).to_string();
        assert!(body.contains(&"A".repeat(24 * 1024)));
        assert!(body.contains(&"B".repeat(20 * 1024)));
        let mut baseline = ContextManager::new(log.clone(), &ModelMetadata::default());
        let baseline = wire(protocol, baseline.view(&RUNNING, None).unwrap()).to_string();
        assert_eq!(baseline, body);
    }
    let mut extended = view.clone();
    read(&mut extended, "fourth", &"C".repeat(24 * 1024));
    assert!(paired_bytes(&extended) > FOLD_TRIGGER_BYTES);
    manager.append(extended[7].clone(), vec![extended[8].clone()], None);
    let extended = manager.view(&RUNNING, None).unwrap();
    for protocol in Protocol::ALL {
        let body = wire(protocol, extended).to_string();
        assert!(
            body.contains(&"A".repeat(24 * 1024)),
            "{protocol:?} lost A after view grew"
        );
        assert!(body.contains(&"B".repeat(20 * 1024)));
        assert!(body.contains(&"C".repeat(24 * 1024)));
    }
}

#[test]
fn invalidation_disconnects_old_plan_and_budget_retry_is_finite() {
    let mut manager = ContextManager::new(snapshot(), &ModelMetadata::default());
    manager.view(&RUNNING, None).unwrap();
    assert!(manager.pending.is_some());
    manager.preload()[0].text = "Different goal".into();
    assert!(manager.pending.is_none());
    assert!(manager.shrink());
    assert!(!manager.shrink());
    assert_eq!(
        manager.view(&RUNNING, None).unwrap()[0].text,
        "Different goal"
    );
}

#[test]
fn wait_observes_cancellation_deadline_and_worker_failure() {
    let mut log = snapshot();
    read(&mut log, "third", &"B".repeat(20 * 1024));
    let mut manager = ContextManager::new(log, &ModelMetadata::default());
    let (tx, rx) = mpsc::channel();
    manager.pending = Some(rx);
    assert!(manager.view(&AtomicBool::new(true), None).is_err());
    drop(tx);
    let (tx, rx) = mpsc::channel();
    manager.pending = Some(rx);
    assert!(manager.view(&RUNNING, Some(Instant::now())).is_err());
    drop(tx);
    let (tx, rx) = mpsc::channel();
    manager.pending = Some(rx);
    drop(tx);
    assert!(paired_bytes(manager.view(&RUNNING, None).unwrap()) < FOLD_TRIGGER_BYTES);
}

#[test]
fn failed_or_differently_scoped_reads_cannot_replace_evidence() {
    let mut log = snapshot();
    read(&mut log, "third", &"B".repeat(20 * 1024));
    assert!(Exchanges::plan(&log, Fold::Duplicates, &HashMap::new())
        .folded
        .contains_key(&2));
    log[4].role = TranscriptRole::Tool { exit_code: 1 };
    assert!(Exchanges::plan(&log, Fold::Duplicates, &HashMap::new())
        .folded
        .is_empty());
    log[4].role = TranscriptRole::Tool { exit_code: 0 };
    let Some(ToolPayload::Calls { calls, .. }) = &mut log[3].tool else {
        panic!("missing read");
    };
    calls[0]
        .arguments
        .insert("slices".into(), json!([{"offset":1,"limit":2}]));
    assert!(Exchanges::plan(&log, Fold::Duplicates, &HashMap::new())
        .folded
        .is_empty());
}

#[test]
fn discovery_references_are_exact_and_keep_the_first_response_stable() {
    let mut log = snapshot();
    for msg in &mut log {
        match &mut msg.tool {
            Some(ToolPayload::Calls { calls, .. }) => calls[0].name = "search_files".into(),
            Some(ToolPayload::Result { name, .. }) => *name = "search_files".into(),
            None => {}
        }
    }
    let metadata: ModelMetadata =
        serde_json::from_value(json!({"inputLimits":{"maxRequestBytes":41000}})).unwrap();
    let mut manager = ContextManager::new(log[..3].to_vec(), &metadata);
    assert_eq!(manager.view(&RUNNING, None).unwrap(), &log[..3]);
    let mut result = log[4].clone();
    let Some(ToolPayload::Result { content, .. }) = &mut result.tool else {
        panic!("missing result")
    };
    let size = content.len();
    content.push_str("\n[hint]");
    manager.append(log[3].clone(), vec![result], Some(size));
    let view = manager.view(&RUNNING, None).unwrap();
    assert_eq!(&view[..3], &log[..3]);
    for protocol in Protocol::ALL {
        let body = wire(protocol, view).to_string();
        assert!(body.contains("[identical search_files output retained at call first]"));
        assert!(body.contains("[hint]"));
        assert_eq!(body.matches(&"A".repeat(size)).count(), 1);
    }
    assert!(manager.shrink());
    assert!(!manager.shrink());
    let Some(ToolPayload::Result { content, .. }) = &mut log[4].tool else {
        panic!("missing result")
    };
    content.push('B');
    let mut changed = ContextManager::new(log.clone(), &metadata);
    assert_eq!(changed.view(&RUNNING, None).unwrap(), log);
}
