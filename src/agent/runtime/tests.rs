use super::*;
use crate::agent::backend::HttpBackend;

#[test]
fn a_panicked_turn_is_closed_failed_and_the_session_takes_the_next() {
    let root = std::env::temp_dir().join(format!("ahi-runtime-panic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let state = Directories::single_root(&root);
    let runtime = Runtime::open(&state);
    let header = runtime
        .create_session(Some(&root), "local", "vendor/model", "off")
        .unwrap();
    let live = runtime.live(&header.id).unwrap();
    let (sender, events) = mpsc::channel();
    let (reply, decisions) = mpsc::channel();
    {
        let mut live = lock(&live);
        live.progress = Some(sender);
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
                since: Instant::now(),
            },
        ));
    }
    assert_eq!(runtime.open_turns(), 1);

    close_failed(&live, &header.id, "r1", "the turn thread panicked");

    assert_eq!(
        decisions.recv().unwrap(),
        vec![ToolDecision::Unattended; 2],
        "the waiting ask is answered"
    );
    assert_eq!(runtime.open_turns(), 0);
    assert!(lock(&live).turn.asks().is_none());
    let doc = lock(&live).result_of("r1").unwrap();
    assert_eq!(doc["status"], "failed");
    assert_eq!(doc["error"]["kind"], "turn");
    assert_eq!(doc["error"]["message"], "the turn thread panicked");
    let Progress::Finished(result) = events.recv().unwrap() else {
        panic!("expected a terminal result");
    };
    assert_eq!(result, doc);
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
fn dropping_the_runtime_releases_the_session_writer() {
    let root = std::env::temp_dir().join(format!("ahi-runtime-idle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let state = Directories::single_root(&root);
    let runtime = Runtime::open(&state);
    let header = runtime
        .create_session(Some(&root), "local", "vendor/model", "off")
        .unwrap();
    let store = crate::session::open_store(&state);
    #[cfg(unix)]
    assert!(
        matches!(store.hold(&header.id), Err(StoreError::Conflict(_))),
        "the runtime holds the file"
    );
    drop(runtime);
    let reopened = store.hold(&header.id).unwrap();
    assert_eq!(reopened.id(), header.id);
    drop(reopened);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn runtime_uses_injected_clock_and_emits_correlated_trace_events() {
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

    let root = std::env::temp_dir().join(format!("ahi-runtime-trace-{}", std::process::id()));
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
    let runtime = Runtime::open_with_ports(
        &state,
        Arc::clone(&clock) as Arc<dyn ahi_agent::Clock>,
        Arc::clone(&sink) as Arc<dyn ahi_agent::TraceSink>,
    );
    let header = runtime
        .create_session(Some(&root), "local", "vendor/model", "low")
        .unwrap();
    clock.unix.store(1_700_000_456, Ordering::Relaxed);
    runtime.shutdown(Duration::from_secs(1));

    let events = lock(&sink.events).clone();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event, "session.created");
    assert_eq!(events[0].unix_seconds, 1_700_000_123);
    assert_eq!(events[0].session_id.as_deref(), Some(header.id.as_str()));
    assert_eq!(events[1].event, "runtime.shutdown");
    assert_eq!(events[1].unix_seconds, 1_700_000_456);
    assert_eq!(events[1].detail["cancelled_turns"], 0);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn mbt_runtime_live_turn_refines_tla_protocol() {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, TestRunner};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static MBT_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Clone)]
    enum TurnOperation {
        StartTurn,
        RaiseAsk { calls: usize },
        AnswerAsk { idx: usize, allow: bool },
        CancelTurn,
        PanicTurn,
        CloseTurnOk,
        ChangeSettings { model_idx: u8, thinking_idx: u8 },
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
        3 => Just(TurnOperation::StartTurn),
        3 => (1usize..=3).prop_map(|calls| TurnOperation::RaiseAsk { calls }),
        3 => (0usize..4, any::<bool>()).prop_map(|(idx, allow)| TurnOperation::AnswerAsk { idx, allow }),
        2 => Just(TurnOperation::CancelTurn),
        1 => Just(TurnOperation::PanicTurn),
        3 => Just(TurnOperation::CloseTurnOk),
        2 => (0u8..3, 0u8..4).prop_map(|(model_idx, thinking_idx)| TurnOperation::ChangeSettings {
            model_idx,
            thinking_idx,
        }),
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
                std::env::temp_dir().join(format!("ahi-runtime-mbt-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let state = Directories::single_root(&root);
            let runtime = Runtime::open(&state);
            let header = runtime
                .create_session(Some(&root), "local", "vendor/m0", "off")
                .unwrap();
            let mut ref_phase = RefPhase::Idle;
            let mut ref_model = "vendor/m0".to_string();
            let mut ref_thinking = "off".to_string();
            let mut next_run = 1u64;
            let mut next_ask = 1u64;
            let mut ask_rxs: HashMap<String, Receiver<Vec<ToolDecision>>> = HashMap::new();

            for op in ops {
                match op {
                    TurnOperation::StartTurn => {
                        if !ref_phase.is_open() {
                            let run_id = format!("r{next_run}");
                            next_run += 1;
                            let live = runtime.live(&header.id).unwrap();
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
                    TurnOperation::RaiseAsk { calls } => {
                        let ask_id = format!("a{next_ask}");
                        next_ask += 1;
                        let (tx, rx) = mpsc::channel();
                        let live = runtime.live(&header.id).unwrap();
                        let inserted = lock(&live).turn.insert_ask(
                            ask_id.clone(),
                            PendingAsk {
                                reply: ApprovalReply::new(0, tx),
                                calls,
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
                    TurnOperation::AnswerAsk { idx, allow } => {
                        let target_ask = match &ref_phase {
                            RefPhase::AwaitingAsk(_, set) => {
                                set.iter().nth(idx % set.len()).cloned()
                            }
                            _ => None,
                        };
                        if let Some(ask_id) = target_ask {
                            runtime.answer(&header.id, &ask_id, &[allow]).unwrap();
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
                            let err = runtime.answer(&header.id, "nonexistent", &[allow]);
                            prop_assert!(err.is_err());
                        }
                    }
                    TurnOperation::CancelTurn => {
                        if let Some(run_id) = ref_phase.run_id().map(str::to_string) {
                            runtime.cancel(&header.id, &run_id).unwrap();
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
                            prop_assert!(runtime.cancel(&header.id, "r999").is_err());
                        }
                    }
                    TurnOperation::PanicTurn => {
                        if let Some(run_id) = ref_phase.run_id().map(str::to_string) {
                            let live = runtime.live(&header.id).unwrap();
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
                    TurnOperation::CloseTurnOk => {
                        if let Some(run_id) = ref_phase.run_id().map(str::to_string) {
                            let live = runtime.live(&header.id).unwrap();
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
                    TurnOperation::ChangeSettings {
                        model_idx,
                        thinking_idx,
                    } => {
                        let model = format!("vendor/m{model_idx}");
                        let thinking = ["off", "low", "medium", "high"][thinking_idx as usize];
                        let res =
                            runtime.settings(&header.id, Some(("local", &model)), Some(thinking));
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
                }

                // Step-by-step TLA+ refinement invariant assertions against real Runtime.
                prop_assert_eq!(runtime.open_turns(), usize::from(ref_phase.is_open()));
                let live = runtime.live(&header.id).unwrap();
                let live = lock(&live);
                let settings = live.session().settings();
                prop_assert_eq!(live.turn.open_run_id(), ref_phase.run_id());
                prop_assert_eq!(&settings.model, &ref_model);
                prop_assert_eq!(&settings.thinking, &ref_thinking);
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
