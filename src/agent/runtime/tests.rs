use super::*;
use crate::agent::backend::HttpBackend;

#[test]
fn a_panicked_turn_is_closed_failed_and_the_session_takes_the_next() {
    let root = std::env::temp_dir().join(format!("ahi-service-panic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let state = Directories::single_root(&root);
    let service = Runtime::open(&state);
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
            backend: Arc::new(Mutex::new(Box::new(HttpBackend::new(state.clone(), true)))),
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
    let service = Runtime::open(&state);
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
    let service = Runtime::open_with_ports(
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
            let root =
                std::env::temp_dir().join(format!("ahi-service-mbt-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let state = Directories::single_root(&root);
            let service = Runtime::open(&state);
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
                                backend: Arc::new(Mutex::new(Box::new(HttpBackend::new(
                                    state.clone(),
                                    true,
                                )))),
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
                            close_failed(&live, &header.id, &run_id, "the turn thread panicked");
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
                            live.recorder
                                .finish_turn(Status::Ok, json!({"status": "ok", "run_id": run_id}));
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
                        let res =
                            service.settings(&header.id, Some(("local", &model)), Some(thinking));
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

                // Step-by-step TLA+ refinement invariant assertions against real Runtime.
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
    let service = Runtime::open(&state);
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
            backend: Arc::new(Mutex::new(Box::new(HttpBackend::new(state.clone(), true)))),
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
