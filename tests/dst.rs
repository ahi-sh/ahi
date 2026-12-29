//! Seeded, single-threaded Deterministic Simulation Testing (DST) harness.
//!
//! Exercises `ahi-policy`, `ahi-agent` (`Clock`, `ApprovalReply`, `ToolDecision`),
//! `ahi-durable` (`Ledger`, `ToolRecord`), and local turn admission, cancellation
//! and durable recovery across hundreds of deterministic PRNG seeds with virtual
//! time and injected faults. Any failure prints its exact 64-bit seed for
//! instant offline reproduction.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ahi_agent::{ApprovalReply, ApprovalRequest, Clock, ProposedAction, ToolDecision};
use ahi_durable::{
    Header, Kind, Ledger, Status, Store, StoreError, Submission, ToolRecord, Turn, SCHEMA,
};
use ahi_policy::{
    ActionKind, ActionPolicy, AuthorizedCall, BuiltinTool, Effect, ExecutionMode, ToolRule, Verdict,
};
use sha2::Digest;

/// Deterministic SplitMix64 PRNG (zero external dependencies).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        let mut z = self.0;
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }
}

/// Virtual clock implementing `ahi_agent::Clock` for instant deterministic
/// simulation of timeouts, `ASK_CEILING`, and `CANCEL_GRACE`.
struct SimClock {
    origin: Instant,
    elapsed_ms: AtomicU64,
    unix_epoch_secs: AtomicU64,
}

impl SimClock {
    fn new(start_unix: u64) -> Self {
        Self {
            origin: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
            unix_epoch_secs: AtomicU64::new(start_unix),
        }
    }

    fn advance(&self, delta: Duration) {
        let ms = delta.as_millis() as u64;
        self.elapsed_ms.fetch_add(ms, Ordering::Relaxed);
        self.unix_epoch_secs
            .fetch_add(delta.as_secs(), Ordering::Relaxed);
    }

    fn elapsed_secs(&self) -> u64 {
        self.elapsed_ms.load(Ordering::Relaxed) / 1000
    }
}

impl Clock for SimClock {
    fn now(&self) -> Instant {
        self.origin + Duration::from_millis(self.elapsed_ms.load(Ordering::Relaxed))
    }

    fn unix_seconds(&self) -> u64 {
        self.unix_epoch_secs.load(Ordering::Relaxed)
    }
}

fn random_policy(rng: &mut Rng) -> (ExecutionMode, ActionPolicy) {
    match rng.range(3) {
        0 => (ExecutionMode::ReadOnly, ActionPolicy::plan()),
        1 => (ExecutionMode::ReadWrite, ActionPolicy::trusted()),
        _ => {
            let paths = ["", "src", "docs", "scripts"];
            let mut rules = Vec::new();
            let count = 1 + rng.range(8);
            for idx in 0..count {
                let tool = BuiltinTool::ALL[rng.range(BuiltinTool::ALL.len())];
                let effect = if rng.chance(1, 3) {
                    Effect::Deny
                } else {
                    Effect::Approve
                };
                let ask = effect == Effect::Approve && rng.chance(1, 2);
                let path = if rng.chance(2, 3) {
                    Some(paths[rng.range(paths.len())].to_string())
                } else {
                    None
                };
                rules.push(ToolRule {
                    id: format!("sim-rule-{idx}"),
                    action: tool.default_action(),
                    tools: vec![tool.as_str().to_string()],
                    path,
                    argv: None,
                    exact_argv: false,
                    summary: None,
                    command_sha256: None,
                    ssh_target: None,
                    skill_script: None,
                    toolchain_env: Vec::new(),
                    effect,
                    ask,
                });
            }
            (
                ExecutionMode::Policy,
                ActionPolicy {
                    rules,
                    ..ActionPolicy::default()
                },
            )
        }
    }
}

/// Run one deterministic seeded simulation of multi-round tool calls,
/// operator approval channels (including drops & cancellations), and
/// `ahi_durable::Ledger` accounting.
fn run_turn_simulation(seed: u64) {
    let mut rng = Rng::new(seed);
    let (mode, policy) = random_policy(&mut rng);
    let mut ledger = Ledger::default();
    let paths = [
        "src/lib.rs",
        "docs/guide.md",
        "scripts/build.sh",
        "README.md",
    ];

    let mut expected_effect = false;
    let mut expected_unknown = false;
    let mut interrupted = false;

    let rounds = 1 + rng.range(5);
    for round in 0..rounds {
        let batch_len = 1 + rng.range(6);
        ledger.requested(batch_len);

        // Phase 1: evaluate policy for each proposed call.
        let mut verdicts = Vec::with_capacity(batch_len);
        let mut pending_indices = Vec::new();
        for idx in 0..batch_len {
            let tool = BuiltinTool::ALL[rng.range(BuiltinTool::ALL.len())];
            let path = paths[rng.range(paths.len())];
            let verdict = if !mode.allows(tool.as_str()) {
                Verdict::Deny { rule_id: None }
            } else {
                policy.evaluate(tool.as_str(), path, &[])
            };
            if matches!(verdict, Verdict::Ask { .. }) {
                pending_indices.push(idx);
            }
            verdicts.push((tool, path, verdict));
        }

        // Phase 2: simulate the single-owner ApprovalReply channel.
        let mut decisions_by_index: BTreeMap<usize, ToolDecision> = BTreeMap::new();
        let mut batch_cancelled = false;
        if !pending_indices.is_empty() {
            let (tx, rx) = mpsc::channel();
            let calls = pending_indices
                .iter()
                .map(|&idx| ProposedAction {
                    call_id: format!("r{round}-c{idx}"),
                    tool: verdicts[idx].0.as_str().to_string(),
                    target: verdicts[idx].1.to_string(),
                    grant_prefix: verdicts[idx].1.to_string(),
                    detail: String::new(),
                })
                .collect();
            let req = ApprovalRequest {
                batch: round as u64 + 1,
                calls,
                reply: ApprovalReply::new(round as u64 + 1, tx),
            };
            // Fault injection: 20% chance the UI/client drops ApprovalReply without answering.
            if rng.chance(1, 5) {
                drop(req);
            } else {
                let answers: Vec<ToolDecision> = pending_indices
                    .iter()
                    .map(|_| match rng.range(4) {
                        0 => ToolDecision::Approve,
                        1 => ToolDecision::ApproveForSession,
                        2 => ToolDecision::Deny,
                        _ => ToolDecision::Unattended,
                    })
                    .collect();
                req.reply.send(answers);
            }
            match rx.recv() {
                Ok(answers) if answers.len() == pending_indices.len() => {
                    for (idx, decision) in pending_indices.into_iter().zip(answers) {
                        if decision == ToolDecision::Unattended {
                            ledger.unattended(1);
                        }
                        decisions_by_index.insert(idx, decision);
                    }
                }
                _ => {
                    batch_cancelled = true;
                }
            }
        }

        // Phase 3: mint AuthorizedCall tokens and simulate execution + mid-batch crashes.
        for (idx, (tool, path, verdict)) in verdicts.into_iter().enumerate() {
            // Fault injection: 10% chance turn is interrupted mid-batch before returning.
            if rng.chance(1, 10) {
                interrupted = true;
                break;
            }
            let auth: Option<AuthorizedCall> = if batch_cancelled {
                None
            } else {
                match verdict {
                    v @ Verdict::Approve { .. } => AuthorizedCall::from_approve(v),
                    v @ Verdict::Ask { .. } => {
                        let approved = matches!(
                            decisions_by_index.get(&idx),
                            Some(ToolDecision::Approve | ToolDecision::ApproveForSession)
                        );
                        AuthorizedCall::from_operator_approval(v, approved)
                    }
                    v @ Verdict::Deny { .. } => {
                        assert!(
                            AuthorizedCall::from_approve(v.clone()).is_none()
                                && AuthorizedCall::from_operator_approval(v, true).is_none(),
                            "seed=0x{seed:016x}: Deny verdict minted AuthorizedCall"
                        );
                        None
                    }
                }
            };

            let Some(_proof) = auth else {
                ledger.returned(126, None);
                continue;
            };

            // Invariant: Plan mode NEVER executes a mutating tool.
            if mode == ExecutionMode::ReadOnly {
                assert!(
                    !matches!(
                        tool.default_action(),
                        ActionKind::FileWrite | ActionKind::Command | ActionKind::Delegate
                    ),
                    "seed=0x{seed:016x}: Plan mode authorized mutating tool {}",
                    tool.as_str()
                );
            }

            // Simulate tool execution outcome.
            match tool.default_action() {
                ActionKind::FileWrite => {
                    let ok = rng.chance(3, 4);
                    if ok {
                        expected_effect = true;
                    }
                    let rec = ToolRecord::Write {
                        tool: tool.as_str().into(),
                        path: path.into(),
                        outcome: if ok { "ok".into() } else { "io error".into() },
                        before: None,
                        after: ok.then(|| "hash".into()),
                        lines_added: usize::from(ok),
                        lines_removed: 0,
                    };
                    ledger.returned(if ok { 0 } else { 1 }, Some(&rec));
                }
                ActionKind::Command => {
                    let fate = rng.range(3);
                    let (ran, exit_code) = match fate {
                        0 => {
                            expected_effect = true;
                            (Some(true), 0)
                        }
                        1 => {
                            // Real process exited 126: must count as error, not policy denial.
                            expected_effect = true;
                            (Some(true), 126)
                        }
                        _ => {
                            expected_unknown = true;
                            (None, 1)
                        }
                    };
                    let rec = ToolRecord::Command {
                        argv: vec!["cmd".into()],
                        cwd: String::new(),
                        outcome: if exit_code == 0 {
                            "ok".into()
                        } else {
                            "failed".into()
                        },
                        ran,
                        exit_code: Some(exit_code),
                        duration_ms: 1,
                    };
                    ledger.returned(exit_code, Some(&rec));
                }
                _ => {
                    ledger.returned(0, None);
                }
            }
        }

        if interrupted {
            break;
        }
    }

    ledger.close();
    assert_eq!(
        ledger.interrupted, interrupted,
        "seed=0x{seed:016x}: interrupted flag mismatch"
    );
    assert!(
        ledger.denied + ledger.errors <= ledger.calls,
        "seed=0x{seed:016x}: denied+errors exceeded calls"
    );
    let expected = if interrupted || expected_unknown {
        "unknown"
    } else if expected_effect {
        "some"
    } else {
        "none"
    };
    assert_eq!(
        ledger.effects(),
        expected,
        "seed=0x{seed:016x}: ledger effects mismatch"
    );
}

#[test]
fn dst_turn_authorization_and_ledger_invariants_across_250_seeds() {
    for seed in 1u64..=250 {
        run_turn_simulation(seed);
    }
}

const ASK_CEILING_SECS: u64 = 600;
const CANCEL_GRACE_SECS: u64 = 3;
const TIMESTAMP: &str = "2026-12-15T00:00:00Z";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Running,
    AwaitingAsk { expires: u64 },
    Cancelling { expires: u64 },
}

fn run_local_schedule(seed: u64, store: &Store) {
    let mut rng = Rng::new(seed);
    let clock = SimClock::new(1_700_000_000);
    let id = format!("00000000-0000-4000-8000-{seed:012x}");
    let mut writer = seed.is_multiple_of(20).then(|| {
        store
            .create(Header {
                id: id.clone(),
                started: TIMESTAMP.into(),
                host: "simulation".into(),
                cwd: "/workspace".into(),
                gateway: "local".into(),
                model: "fixture".into(),
                thinking: "off".into(),
                ahi_version: env!("CARGO_PKG_VERSION").into(),
                schema: SCHEMA,
                lineage: None,
            })
            .unwrap()
    });

    let mut phase = Phase::Idle;
    let mut pending: Option<Submission> = None;
    let mut settled = BTreeMap::new();
    let mut attempts = 0;
    let mut active_parent = None;
    let mut sequence = 0;
    let mut approved_calls = 0;
    let mut cancel_snapshot = None;
    let mut approval = None;
    let mut decisions = None;
    let graceful_exit = rng.chance(1, 2);
    for step in 0..80 {
        let mut settlement = None;
        let mut answer = None;
        let event = match (graceful_exit, step) {
            (true, 78) => 5,
            (true, 79) => 8,
            _ => rng.range(10),
        };
        match event {
            0..=2 => {
                let run_id = format!("run-{}", rng.range(12));
                let prompt = format!("prompt-{}", rng.range(3));
                let submission = Submission {
                    run_id: run_id.clone(),
                    prompt_sha256: sha2::Sha256::digest(prompt.as_bytes())
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect(),
                    settings: serde_json::json!({"mode":"policy"}),
                };
                let busy = pending.is_some() || settled.contains_key(&run_id);
                if let Some(writer) = writer.as_mut() {
                    let result = writer.submit_at(
                        active_parent,
                        TIMESTAMP.into(),
                        submission.clone(),
                        prompt,
                    );
                    if busy {
                        assert!(
                            matches!(result, Err(StoreError::Conflict(_))),
                            "duplicate admission at step {step}"
                        );
                    } else {
                        result.unwrap();
                    }
                }
                if !busy {
                    pending = Some(submission);
                    phase = Phase::Running;
                    attempts = 0;
                    sequence += 1;
                }
            }
            3 if phase == Phase::Running => {
                let (tx, rx) = mpsc::channel();
                approval = Some(ApprovalReply::new(step, tx));
                decisions = Some(rx);
                phase = Phase::AwaitingAsk {
                    expires: clock.elapsed_secs() + ASK_CEILING_SECS,
                };
            }
            4 if matches!(phase, Phase::AwaitingAsk { .. }) => {
                answer = Some(if rng.chance(1, 2) {
                    ToolDecision::Approve
                } else {
                    ToolDecision::Deny
                });
                phase = Phase::Running;
            }
            5 if matches!(phase, Phase::Running | Phase::AwaitingAsk { .. }) => {
                if approval.is_some() {
                    answer = Some(ToolDecision::Unattended);
                }
                cancel_snapshot = Some((approved_calls, attempts));
                phase = Phase::Cancelling {
                    expires: clock.elapsed_secs() + CANCEL_GRACE_SECS,
                };
            }
            6 if phase == Phase::Running => settlement = Some(Status::Ok),
            7 if phase == Phase::Running => {
                let run_id = pending.as_ref().unwrap().run_id.clone();
                let attempt = if rng.chance(1, 3) {
                    attempts
                } else {
                    attempts + 1
                };
                if let Some(writer) = writer.as_mut() {
                    let result = writer.append_at(
                        writer.tip(),
                        TIMESTAMP.into(),
                        vec![Kind::ProviderAttempt { run_id, attempt }],
                    );
                    if attempt == attempts {
                        assert!(
                            matches!(result, Err(StoreError::Conflict(_))),
                            "duplicate attempt at step {step}"
                        );
                    } else {
                        result.unwrap();
                    }
                }
                if attempt > attempts {
                    attempts = attempt;
                    sequence += 1;
                }
            }
            _ => {
                let delta = if graceful_exit && step == 79 {
                    CANCEL_GRACE_SECS
                } else {
                    [1, CANCEL_GRACE_SECS, ASK_CEILING_SECS][rng.range(3)]
                };
                clock.advance(Duration::from_secs(delta));
                match phase {
                    Phase::AwaitingAsk { expires } if clock.elapsed_secs() >= expires => {
                        answer = Some(ToolDecision::Unattended);
                        phase = Phase::Running;
                    }
                    Phase::Cancelling { expires } if clock.elapsed_secs() >= expires => {
                        settlement = Some(Status::Cancelled)
                    }
                    _ => {}
                }
            }
        }
        if let Some(decision) = answer {
            approval.take().unwrap().send(vec![decision]);
            let received = decisions.take().unwrap().try_recv().unwrap();
            if received == [ToolDecision::Approve] {
                approved_calls += 1;
            }
        }
        assert_eq!(
            approval.is_some(),
            matches!(phase, Phase::AwaitingAsk { .. })
        );
        if let Some(snapshot) = cancel_snapshot {
            assert_eq!(
                (approved_calls, attempts),
                snapshot,
                "work started during cancellation"
            );
        }
        if let Some(status) = settlement {
            let submission = pending.take().unwrap();
            let turn = Turn {
                run_id: submission.run_id.clone(),
                prompt_sha256: submission.prompt_sha256.clone(),
                status,
                result: serde_json::json!({"run_id":submission.run_id,"status":status,"attempts":attempts}),
            };
            if let Some(writer) = writer.as_mut() {
                writer
                    .append_at(
                        writer.tip(),
                        TIMESTAMP.into(),
                        vec![Kind::Turn(turn.clone())],
                    )
                    .unwrap();
            }
            sequence += 1;
            if status == Status::Ok {
                active_parent = Some(sequence);
            }
            assert!(settled.insert(submission.run_id, turn).is_none());
            phase = Phase::Idle;
            cancel_snapshot = None;
        }
        if let Some(writer) = &writer {
            assert_eq!(writer.tip().unwrap_or_default(), sequence);
            assert_eq!(
                writer.pending_submission(),
                pending.as_ref(),
                "pending request at step {step}"
            );
            assert_eq!(
                writer.active_parent(),
                active_parent,
                "branch head at step {step}"
            );
        }
    }

    if graceful_exit {
        assert_eq!(
            phase,
            Phase::Idle,
            "owner retained work after the cancellation grace period"
        );
        assert!(pending.is_none());
    }
    if writer.is_some() {
        drop(writer);
        let reopened = store.hold(&id).unwrap();
        assert_eq!(reopened.active_parent(), active_parent);
        assert_eq!(reopened.pending_submission(), pending.as_ref());
        for (run_id, turn) in settled {
            assert_eq!(reopened.find_turn(&run_id).unwrap().kind, Kind::Turn(turn));
        }
        if let Some(submission) = pending {
            assert!(reopened.find_turn(&submission.run_id).is_none());
        }
    }
}

#[test]
fn dst_local_turn_recovery_across_500_seeds() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_dir(directory.path());
    for seed in 1u64..=500 {
        if let Err(failure) = std::panic::catch_unwind(|| run_local_schedule(seed, &store)) {
            eprintln!("local turn schedule failed at seed {seed:#018x}");
            std::panic::resume_unwind(failure);
        }
    }
}
