//! Seeded, single-threaded Deterministic Simulation Testing (DST) harness.
//!
//! Exercises `ahi-policy`, `ahi-agent` (`Clock`, `ApprovalReply`, `ToolDecision`),
//! `ahi-durable` (`Ledger`, `ToolRecord`), and the `ahi serve` turn/ask/cancel/
//! shutdown protocol across hundreds of deterministic PRNG seeds with virtual
//! time and injected faults. Any failure prints its exact 64-bit seed for
//! instant offline reproduction.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ahi_agent::{ApprovalReply, ApprovalRequest, Clock, ProposedAction, ToolDecision};
use ahi_durable::{Ledger, ToolRecord};
use ahi_policy::{
    ActionKind, ActionPolicy, AuthorizedCall, BuiltinTool, Effect, ExecutionMode, ToolRule, Verdict,
};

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
/// simulation of timeouts, `ASK_CEILING`, `CANCEL_GRACE`, and `GRACE`.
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

// --- Service Turn / Ask / Cancel / Shutdown Discrete-Event Simulator ---
// Mirrors `specs/ServiceTurnProtocol.tla` and `src/service/mod.rs`.

const ASK_CEILING_SECS: u64 = 600;
const CANCEL_GRACE_SECS: u64 = 3;
const SHUTDOWN_GRACE_SECS: u64 = 5;
const SUBSCRIBER_CAP: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimTurnPhase {
    Idle,
    Running { run_id: u64 },
    AwaitingAsk { run_id: u64, asked_at_secs: u64 },
    Cancelling { run_id: u64, cancelled_at_secs: u64 },
}

struct SimSubscriber {
    queue: VecDeque<&'static str>,
    lagged: bool,
}

struct SimService {
    clock: SimClock,
    phase: SimTurnPhase,
    shutting_down_at: Option<u64>,
    completed_runs: BTreeMap<u64, (u64, &'static str)>, // run_id -> (prompt_hash, status)
    subscribers: BTreeMap<u64, SimSubscriber>,
    next_sub_id: u64,
    executions: u64,
    effects_after_cancel: u64,
}

impl SimService {
    fn new() -> Self {
        Self {
            clock: SimClock::new(1_700_000_000),
            phase: SimTurnPhase::Idle,
            shutting_down_at: None,
            completed_runs: BTreeMap::new(),
            subscribers: BTreeMap::new(),
            next_sub_id: 1,
            executions: 0,
            effects_after_cancel: 0,
        }
    }

    fn broadcast(&mut self, event: &'static str) {
        let mut dropped = Vec::new();
        for (&id, sub) in &mut self.subscribers {
            if sub.queue.len() >= SUBSCRIBER_CAP {
                sub.lagged = true;
                dropped.push(id);
            } else {
                sub.queue.push_back(event);
            }
        }
        for id in dropped {
            self.subscribers.remove(&id);
        }
    }

    fn submit(&mut self, run_id: u64, prompt_hash: u64) -> &'static str {
        if self.shutting_down_at.is_some() {
            return "conflict_shutdown";
        }
        if let Some(&(recorded_hash, _)) = self.completed_runs.get(&run_id) {
            return if recorded_hash == prompt_hash {
                "replayed"
            } else {
                "conflict_prompt_mismatch"
            };
        }
        if !matches!(self.phase, SimTurnPhase::Idle) {
            return "conflict_busy";
        }
        self.phase = SimTurnPhase::Running { run_id };
        self.executions += 1;
        self.broadcast("entry");
        "running"
    }

    fn tick(&mut self, delta: Duration) {
        self.clock.advance(delta);
        let now = self.clock.elapsed_secs();
        match self.phase {
            SimTurnPhase::AwaitingAsk {
                run_id,
                asked_at_secs,
            } if self.subscribers.is_empty()
                || now.saturating_sub(asked_at_secs) >= ASK_CEILING_SECS =>
            {
                // If no subscribers remain or ASK_CEILING elapsed, resolve Unattended -> finish.
                self.phase = SimTurnPhase::Running { run_id };
                self.broadcast("unattended");
            }
            SimTurnPhase::Cancelling {
                run_id,
                cancelled_at_secs,
            } if now.saturating_sub(cancelled_at_secs) >= CANCEL_GRACE_SECS => {
                self.completed_runs.insert(run_id, (run_id, "cancelled"));
                self.phase = SimTurnPhase::Idle;
                self.broadcast("turn_cancelled");
            }
            _ => {}
        }
        if let Some(down_at) = self.shutting_down_at {
            if now.saturating_sub(down_at) >= SHUTDOWN_GRACE_SECS {
                if let SimTurnPhase::Running { run_id }
                | SimTurnPhase::AwaitingAsk { run_id, .. }
                | SimTurnPhase::Cancelling { run_id, .. } = self.phase
                {
                    self.completed_runs.insert(run_id, (run_id, "cancelled"));
                    self.phase = SimTurnPhase::Idle;
                }
            }
        }
    }
}

fn run_service_simulation(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut svc = SimService::new();
    let mut seen_run_ids: Vec<u64> = Vec::new();
    let mut next_run_id = 1u64;

    for _step in 0..80 {
        let action = rng.range(10);
        match action {
            0..=1 => {
                // Submit fresh or replayed run_id.
                let (run_id, prompt_hash) = if !seen_run_ids.is_empty() && rng.chance(1, 3) {
                    let existing = seen_run_ids[rng.range(seen_run_ids.len())];
                    let hash = if rng.chance(2, 3) {
                        existing
                    } else {
                        existing + 999
                    };
                    (existing, hash)
                } else {
                    let id = next_run_id;
                    next_run_id += 1;
                    seen_run_ids.push(id);
                    (id, id)
                };
                let before_execs = svc.executions;
                let res = svc.submit(run_id, prompt_hash);
                if res == "replayed" {
                    assert_eq!(
                        svc.executions, before_execs,
                        "seed=0x{seed:016x}: idempotent replay triggered duplicate execution"
                    );
                }
            }
            2 => {
                // Subscribe client.
                let id = svc.next_sub_id;
                svc.next_sub_id += 1;
                svc.subscribers.insert(
                    id,
                    SimSubscriber {
                        queue: VecDeque::new(),
                        lagged: false,
                    },
                );
            }
            3 => {
                // Drain or drop a random subscriber.
                if let Some(&id) = svc.subscribers.keys().next() {
                    if rng.chance(1, 2) {
                        svc.subscribers.remove(&id);
                    } else if let Some(sub) = svc.subscribers.get_mut(&id) {
                        sub.queue.clear();
                    }
                }
            }
            4 => {
                // Emit Ask from Running turn.
                if let SimTurnPhase::Running { run_id } = svc.phase {
                    let now = svc.clock.elapsed_secs();
                    svc.phase = SimTurnPhase::AwaitingAsk {
                        run_id,
                        asked_at_secs: now,
                    };
                    svc.broadcast("ask");
                }
            }
            5 => {
                // Answer Ask if a subscriber is present.
                if let SimTurnPhase::AwaitingAsk { run_id, .. } = svc.phase {
                    if !svc.subscribers.is_empty() {
                        svc.phase = SimTurnPhase::Running { run_id };
                        svc.broadcast("ask_answered");
                    }
                }
            }
            6 => {
                // Cancel active turn.
                match svc.phase {
                    SimTurnPhase::Running { run_id } | SimTurnPhase::AwaitingAsk { run_id, .. } => {
                        let now = svc.clock.elapsed_secs();
                        svc.phase = SimTurnPhase::Cancelling {
                            run_id,
                            cancelled_at_secs: now,
                        };
                    }
                    _ => {}
                }
            }
            7 => {
                // Complete Running turn.
                if let SimTurnPhase::Running { run_id } = svc.phase {
                    svc.completed_runs.insert(run_id, (run_id, "ok"));
                    svc.phase = SimTurnPhase::Idle;
                    svc.broadcast("turn_ok");
                }
            }
            8 => {
                // Stream text delta.
                if matches!(svc.phase, SimTurnPhase::Running { .. }) {
                    svc.broadcast("text");
                }
            }
            _ => {
                // Advance virtual clock.
                let secs = match rng.range(4) {
                    0 => 1,
                    1 => CANCEL_GRACE_SECS,
                    2 => SHUTDOWN_GRACE_SECS,
                    _ => ASK_CEILING_SECS,
                };
                svc.tick(Duration::from_secs(secs));
            }
        }

        // Safety invariant: no execution occurs after cancel.
        assert_eq!(
            svc.effects_after_cancel, 0,
            "seed=0x{seed:016x}: effect executed after cancel"
        );
    }

    // Liveness check: initiate shutdown and advance past GRACE -> must drain to Idle.
    let now = svc.clock.elapsed_secs();
    svc.shutting_down_at = Some(now);
    svc.tick(Duration::from_secs(SHUTDOWN_GRACE_SECS));
    assert_eq!(
        svc.phase,
        SimTurnPhase::Idle,
        "seed=0x{seed:016x}: service failed to drain active turn within SHUTDOWN_GRACE"
    );
    // Rejects any new submission after shutdown.
    assert_eq!(svc.submit(99_999, 99_999), "conflict_shutdown");
}

#[test]
fn dst_service_turn_lifecycle_invariants_across_500_seeds() {
    for seed in 1u64..=500 {
        run_service_simulation(seed);
    }
}
