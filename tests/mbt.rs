//! Stateful Model-Based Testing (MBT) suites using `proptest` sequence
//! generation with automatic shrinking.
//!
//! Each suite drives the real production implementation alongside a minimal
//! pure reference model over generated transition sequences and asserts
//! equivalence of return values, observable state, and security/durability
//! invariants after every step.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ahi_durable::{
    Header, Kind, Role, Settings, Status, Store, StoreError, StoredMessage, Summary, Turn, SCHEMA,
};
use ahi_policy::grants::SessionGrant;
use ahi_policy::{
    path_within, ActionPolicy, AuthorizedCall, BuiltinTool, Effect, ExecutionMode, ToolRule,
    Verdict,
};
use proptest::prelude::*;
use serde_json::json;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ahi-mbt-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ============================================================================
// Suite 1: ahi_durable::Store + ReadSession / HeldSession Crash-Recovery MBT
// ============================================================================

#[derive(Debug, Clone)]
enum StoreOp {
    AppendOperator(String),
    AppendAssistant(String),
    AppendCheckpoint(String),
    CloseTurn { status: Status },
    ModelChange { gateway: String, model: String },
    ThinkingChange(String),
    SimulateCrashTornTail,
    SyncReplica,
    AttemptForkImportConflict,
}

fn arb_status() -> impl Strategy<Value = Status> {
    prop_oneof![
        Just(Status::Ok),
        Just(Status::Failed),
        Just(Status::Cancelled),
        Just(Status::Timeout),
    ]
}

fn arb_store_op() -> impl Strategy<Value = StoreOp> {
    prop_oneof![
        4 => "[a-z0-9 ]{1,24}".prop_map(StoreOp::AppendOperator),
        4 => "[a-z0-9 ]{1,24}".prop_map(StoreOp::AppendAssistant),
        2 => "[a-z0-9]{1,12}".prop_map(StoreOp::AppendCheckpoint),
        3 => arb_status().prop_map(|status| StoreOp::CloseTurn { status }),
        2 => ("[a-z]{2,6}", "[a-z0-9-]{2,8}")
            .prop_map(|(gateway, model)| StoreOp::ModelChange { gateway, model }),
        2 => prop_oneof![Just("off"), Just("low"), Just("medium"), Just("high")]
            .prop_map(|s| StoreOp::ThinkingChange(s.to_string())),
        2 => Just(StoreOp::SimulateCrashTornTail),
        2 => Just(StoreOp::SyncReplica),
        1 => Just(StoreOp::AttemptForkImportConflict),
    ]
}

#[derive(Debug, Clone)]
struct RefEntry {
    seq: u64,
    parent: Option<u64>,
    status: Option<Status>,
    assistant_text: Option<String>,
}

struct StoreRefModel {
    entries: Vec<RefEntry>,
    parent: Option<u64>,
    settings: Settings,
    next_run: u64,
    turns: usize,
    last_turn: Option<(String, Status)>,
    replica_len: usize,
}

impl StoreRefModel {
    fn new(header: &Header) -> Self {
        Self {
            entries: Vec::new(),
            parent: None,
            settings: Settings {
                gateway: header.gateway.clone(),
                model: header.model.clone(),
                thinking: header.thinking.clone(),
            },
            next_run: 1,
            turns: 0,
            last_turn: None,
            replica_len: 0,
        }
    }

    fn push(&mut self, status: Option<Status>, assistant_text: Option<String>) -> u64 {
        let seq = self.entries.len() as u64 + 1;
        let parent = self.parent;
        self.entries.push(RefEntry {
            seq,
            parent,
            status,
            assistant_text,
        });
        self.parent = Some(seq);
        seq
    }

    fn active_parent(&self) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.status == Some(Status::Ok))
            .map(|e| e.seq)
    }

    fn answer_of(&self, seq: u64) -> Option<String> {
        let mut cursor = self.entries.get(seq as usize - 1)?.parent;
        while let Some(id) = cursor {
            let entry = self.entries.get(id as usize - 1)?;
            if entry.status.is_some() {
                return None;
            }
            if let Some(text) = &entry.assistant_text {
                return Some(text.clone());
            }
            cursor = entry.parent;
        }
        None
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn mbt_durable_store_crash_recovery_branching_and_replication(
        ops in prop::collection::vec(arb_store_op(), 1..=20),
    ) {
        let root = fresh_temp_dir("store");
        let primary = Store::open_dir(root.join("primary"));
        let replica = Store::open_dir(root.join("replica"));
        let session_id = "22222222-2222-4222-8222-222222222222";
        let header = Header {
            id: session_id.into(),
            started: "2026-01-01T00:00:00Z".into(),
            host: "mbt-host".into(),
            cwd: "/workspace".into(),
            gateway: "gw0".into(),
            model: "m0".into(),
            thinking: "off".into(),
            ahi_version: "0.37.0".into(),
            schema: SCHEMA,
            lineage: None,
        };

        let mut held = primary.create(header.clone()).expect("create session");
        let mut model = StoreRefModel::new(&header);
        let mut export_counter = 0usize;

        for (step, op) in ops.into_iter().enumerate() {
            let ts = format!("2026-01-01T00:00:{:02}Z", step % 60);
            match op {
                StoreOp::AppendOperator(text) => {
                    let parent = model.parent;
                    let added = held
                        .append_at(
                            parent,
                            ts,
                            vec![Kind::Message(StoredMessage {
                                role: Role::Operator,
                                text,
                                tool: None,
                                presentation: None,
                            })],
                        )
                        .expect("append operator");
                    let expected_seq = model.push(None, None);
                    prop_assert_eq!(added.len(), 1);
                    prop_assert_eq!(added[0].seq, expected_seq);
                }
                StoreOp::AppendAssistant(text) => {
                    let parent = model.parent;
                    let added = held
                        .append_at(
                            parent,
                            ts,
                            vec![Kind::Message(StoredMessage {
                                role: Role::Assistant,
                                text: text.clone(),
                                tool: None,
                                presentation: None,
                            })],
                        )
                        .expect("append assistant");
                    let expected_seq = model.push(None, Some(text));
                    prop_assert_eq!(added[0].seq, expected_seq);
                }
                StoreOp::AppendCheckpoint(delta) => {
                    let parent = model.parent;
                    let added = held
                        .append_at(parent, ts, vec![Kind::TextCheckpoint { delta }])
                        .expect("append checkpoint");
                    let expected_seq = model.push(None, None);
                    prop_assert_eq!(added[0].seq, expected_seq);
                }
                StoreOp::CloseTurn { status } => {
                    let run_id = format!("r{}", model.next_run);
                    model.next_run += 1;
                    let parent = model.parent;
                    let added = held
                        .append_at(
                            parent,
                            ts,
                            vec![Kind::Turn(Turn {
                                run_id: run_id.clone(),
                                status,
                                prompt_sha256: "deadbeef".into(),
                                result: json!({"status": status.as_str()}),
                            })],
                        )
                        .expect("append turn");
                    let seq = model.push(Some(status), None);
                    model.turns += 1;
                    model.last_turn = Some((run_id, status));
                    prop_assert_eq!(added[0].seq, seq);
                    prop_assert_eq!(held.answer_of(seq), model.answer_of(seq));
                    // Failed/cancelled/timeout turns leave the next turn branching from active_parent.
                    if status != Status::Ok {
                        model.parent = model.active_parent();
                    }
                }
                StoreOp::ModelChange { gateway, model: m } => {
                    let parent = model.parent;
                    held.append_at(
                        parent,
                        ts,
                        vec![Kind::ModelChange {
                            gateway: gateway.clone(),
                            model: m.clone(),
                        }],
                    )
                    .expect("append model change");
                    model.push(None, None);
                    model.settings.gateway = gateway;
                    model.settings.model = m;
                }
                StoreOp::ThinkingChange(level) => {
                    let parent = model.parent;
                    held.append_at(
                        parent,
                        ts,
                        vec![Kind::ThinkingChange {
                            level: level.clone(),
                        }],
                    )
                    .expect("append thinking change");
                    model.push(None, None);
                    model.settings.thinking = level;
                }
                StoreOp::SimulateCrashTornTail => {
                    let path = held.path().to_path_buf();
                    drop(held);
                    // Inject an incomplete JSONL line without trailing newline.
                    let mut raw = OpenOptions::new().append(true).open(&path).expect("open raw");
                    raw.write_all(br#"{"seq":999,"type":"text_checkpoint","delta":"torn"#)
                        .expect("write torn tail");
                    drop(raw);

                    // Reader must skip the torn tail cleanly.
                    let reader = primary.open(session_id).expect("open after torn tail");
                    prop_assert_eq!(reader.entries().len(), model.entries.len());
                    prop_assert_eq!(reader.active_parent(), model.active_parent());
                    prop_assert_eq!(reader.settings(), model.settings.clone());

                    // Holding truncates the torn tail so subsequent writes remain valid JSONL.
                    held = primary.hold(session_id).expect("re-hold after torn tail");
                    prop_assert_eq!(held.entries().len(), model.entries.len());
                }
                StoreOp::SyncReplica => {
                    export_counter += 1;
                    let export_path = root.join(format!("export-{export_counter}.jsonl"));
                    primary
                        .export(session_id, &export_path)
                        .expect("export primary");
                    let (imported, added) = replica.import(&export_path).expect("import replica");
                    let expected_added = model.entries.len() - model.replica_len;
                    prop_assert_eq!(added, expected_added);
                    prop_assert_eq!(imported.entries().len(), model.entries.len());
                    prop_assert_eq!(imported.active_parent(), model.active_parent());
                    model.replica_len = model.entries.len();
                    drop(imported);
                }
                StoreOp::AttemptForkImportConflict => {
                    if model.replica_len > 0 {
                        export_counter += 1;
                        let fork_path = root.join(format!("fork-{export_counter}.jsonl"));
                        let fork = Store::open_dir(root.join(format!("fork-{export_counter}")));
                        let mut divergent = fork.create(header.clone()).expect("create fork");
                        divergent.append_at(None, ts, vec![Kind::ThinkingChange {
                            level: "divergent-branch-marker".into(),
                        }]).expect("write fork");
                        fork.export(session_id, &fork_path).expect("export fork");
                        let res = replica.import(&fork_path);
                        let is_conflict = matches!(res, Err(StoreError::Conflict(_)));
                        prop_assert!(is_conflict, "divergent history must be refused with Conflict");
                        // Replica must remain untouched.
                        let check = replica.open(session_id).expect("reopen replica");
                        prop_assert_eq!(check.entries().len(), model.replica_len);
                    }
                }
            }

            // Step-by-step invariant checks against reference model.
            prop_assert_eq!(held.entries().len(), model.entries.len());
            prop_assert_eq!(held.active_parent(), model.active_parent());
            prop_assert_eq!(held.settings(), model.settings.clone());
            let summary = held.summary();
            prop_assert_eq!(summary.entries, model.entries.len());
            prop_assert_eq!(summary.turns, model.turns);
            prop_assert_eq!(summary.last_turn.clone(), model.last_turn.clone());
            let scanned = Summary::scan(held.path()).expect("scan summary");
            prop_assert_eq!(scanned, summary);
        }

        drop(held);
        let _ = fs::remove_dir_all(&root);
    }
}

// ============================================================================
// Suite 2: SessionGrants + ActionPolicy Stateful Non-Escalation MBT
// ============================================================================

#[derive(Debug, Clone)]
enum PolicyOp {
    AddRule {
        tool_idx: usize,
        path_idx: usize,
        deny: bool,
        ask: bool,
    },
    RecordGrant {
        ws_idx: usize,
        gw_idx: usize,
        dest_idx: usize,
        mode_idx: usize,
        tool_idx: usize,
        prefix_idx: usize,
    },
    CheckCall {
        ws_idx: usize,
        gw_idx: usize,
        dest_idx: usize,
        mode_idx: usize,
        tool_idx: usize,
        path_idx: usize,
        upper_case_path: bool,
        operator_approved: bool,
    },
}

const SAMPLE_PATHS: [&str; 6] = [
    "src/lib.rs",
    "src/app/main.rs",
    "src2/lib.rs",
    "docs/guide.md",
    "tests/unit.rs",
    "src/secrets/key.pem",
];
const SAMPLE_PREFIXES: [&str; 4] = ["src", "src/app", "docs", "src/secrets"];
const SAMPLE_WORKSPACES: [&str; 2] = ["/ws/alpha", "/ws/beta"];
const SAMPLE_GATEWAYS: [&str; 2] = ["local", "openai"];
const SAMPLE_DESTS: [&str; 2] = ["http://127.0.0.1:8000", "https://api.openai.com"];

fn mode_from_idx(idx: usize) -> ExecutionMode {
    match idx % 3 {
        0 => ExecutionMode::Policy,
        1 => ExecutionMode::ReadOnly,
        _ => ExecutionMode::ReadWrite,
    }
}

fn arb_policy_op() -> impl Strategy<Value = PolicyOp> {
    prop_oneof![
        3 => (0..BuiltinTool::ALL.len(), 0..SAMPLE_PREFIXES.len(), any::<bool>(), any::<bool>())
            .prop_map(|(tool_idx, path_idx, deny, ask)| PolicyOp::AddRule {
                tool_idx,
                path_idx,
                deny,
                ask,
            }),
        2 => (
            0..SAMPLE_WORKSPACES.len(),
            0..SAMPLE_GATEWAYS.len(),
            0..SAMPLE_DESTS.len(),
            0..3usize,
            0..BuiltinTool::ALL.len(),
            0..SAMPLE_PREFIXES.len(),
        )
            .prop_map(|(ws_idx, gw_idx, dest_idx, mode_idx, tool_idx, prefix_idx)| {
                PolicyOp::RecordGrant {
                    ws_idx,
                    gw_idx,
                    dest_idx,
                    mode_idx,
                    tool_idx,
                    prefix_idx,
                }
            }),
        5 => (
            0..SAMPLE_WORKSPACES.len(),
            0..SAMPLE_GATEWAYS.len(),
            0..SAMPLE_DESTS.len(),
            0..3usize,
            0..BuiltinTool::ALL.len(),
            0..SAMPLE_PATHS.len(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(ws_idx, gw_idx, dest_idx, mode_idx, tool_idx, path_idx, upper_case_path, operator_approved)| {
                    PolicyOp::CheckCall {
                        ws_idx,
                        gw_idx,
                        dest_idx,
                        mode_idx,
                        tool_idx,
                        path_idx,
                        upper_case_path,
                        operator_approved,
                    }
                },
            ),
    ]
}

fn grant_matches(
    grants: &[SessionGrant],
    ws: &str,
    mode: &ExecutionMode,
    gw: &str,
    dest: &str,
    tool: &str,
    path: &str,
) -> bool {
    grants.iter().any(|g| {
        g.root == std::path::Path::new(ws)
            && g.mode == *mode
            && g.gateway == gw
            && g.destination == dest
            && g.tool == tool
            && !g.skill_script
            && g.ssh.is_none()
            && !g.prefix.is_empty()
            && path_within(&g.prefix, path)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn mbt_policy_and_session_grants_never_escalate_authority(
        ops in prop::collection::vec(arb_policy_op(), 1..=25),
    ) {
        let mut policy = ActionPolicy::default();
        let mut grants: Vec<SessionGrant> = Vec::new();
        let mut next_rule = 0usize;
        // Independent reference set of explicit denies: (tool_name, lowercase_prefix).
        let mut ref_denies: Vec<(&'static str, String)> = Vec::new();

        for op in ops {
            match op {
                PolicyOp::AddRule {
                    tool_idx,
                    path_idx,
                    deny,
                    ask,
                } => {
                    let tool = BuiltinTool::ALL[tool_idx];
                    if tool == BuiltinTool::LoadSkill {
                        continue;
                    }
                    let prefix = SAMPLE_PREFIXES[path_idx];
                    next_rule += 1;
                    policy.rules.push(ToolRule {
                        id: format!("r-{next_rule}"),
                        action: tool.default_action(),
                        tools: vec![tool.as_str().into()],
                        path: Some(prefix.into()),
                        argv: None,
                        exact_argv: false,
                        summary: None,
                        command_sha256: None,
                        ssh_target: None,
                        skill_script: None,
                        toolchain_env: Vec::new(),
                        effect: if deny { Effect::Deny } else { Effect::Approve },
                        ask: !deny && ask,
                    });
                    if deny {
                        ref_denies.push((tool.as_str(), prefix.to_lowercase()));
                    }
                }
                PolicyOp::RecordGrant {
                    ws_idx,
                    gw_idx,
                    dest_idx,
                    mode_idx,
                    tool_idx,
                    prefix_idx,
                } => {
                    let tool = BuiltinTool::ALL[tool_idx];
                    grants.push(SessionGrant {
                        root: PathBuf::from(SAMPLE_WORKSPACES[ws_idx]),
                        mode: mode_from_idx(mode_idx),
                        gateway: SAMPLE_GATEWAYS[gw_idx].into(),
                        destination: SAMPLE_DESTS[dest_idx].into(),
                        tool: tool.as_str().into(),
                        skill_script: false,
                        ssh: None,
                        prefix: SAMPLE_PREFIXES[prefix_idx].into(),
                        argv: Vec::new(),
                    });
                }
                PolicyOp::CheckCall {
                    ws_idx,
                    gw_idx,
                    dest_idx,
                    mode_idx,
                    tool_idx,
                    path_idx,
                    upper_case_path,
                    operator_approved,
                } => {
                    let tool = BuiltinTool::ALL[tool_idx];
                    if tool == BuiltinTool::LoadSkill {
                        continue;
                    }
                    let mode = mode_from_idx(mode_idx);
                    let raw_path = SAMPLE_PATHS[path_idx];
                    let path = if upper_case_path {
                        raw_path.to_ascii_uppercase()
                    } else {
                        raw_path.to_string()
                    };
                    let effective = ActionPolicy::from_installed_mode(Some(policy.clone()), &mode)
                        .expect("installed mode");
                    let verdict = effective.evaluate(tool.as_str(), &path, &[]);

                    let matched_grant = grant_matches(
                        &grants,
                        SAMPLE_WORKSPACES[ws_idx],
                        &mode,
                        SAMPLE_GATEWAYS[gw_idx],
                        SAMPLE_DESTS[dest_idx],
                        tool.as_str(),
                        &path,
                    );
                    let token = AuthorizedCall::from_approve(verdict.clone())
                        .or_else(|| {
                            AuthorizedCall::from_session_grant(verdict.clone(), matched_grant)
                        })
                        .or_else(|| {
                            AuthorizedCall::from_operator_approval(
                                verdict.clone(),
                                operator_approved,
                            )
                        });

                    // Invariant 1: In Policy mode, any explicit deny (case-folded) ALWAYS blocks
                    // authorization regardless of grants or operator approval.
                    if mode == ExecutionMode::Policy {
                        let lower = path.to_lowercase();
                        let explicitly_denied = ref_denies.iter().any(|(denied_tool, prefix)| {
                            *denied_tool == tool.as_str() && path_within(prefix, &lower)
                        });
                        if explicitly_denied {
                            let is_deny = matches!(verdict, Verdict::Deny { rule_id: Some(_) });
                            prop_assert!(is_deny, "explicit deny must win over all approvals/grants");
                            prop_assert!(token.is_none(), "AuthorizedCall must never mint from Deny");
                        }
                    }

                    // Invariant 2: Plan mode NEVER authorizes mutating, command, or delegate tools,
                    // regardless of grants or operator approval.
                    if mode == ExecutionMode::ReadOnly && !tool.allowed_in_plan() {
                        let is_deny = matches!(verdict, Verdict::Deny { .. });
                        prop_assert!(is_deny, "Plan mode must deny {}", tool.as_str());
                        prop_assert!(token.is_none());
                    }

                    // Invariant 3: Whenever verdict is Ask, token mints iff a matching-scope grant
                    // OR explicit operator approval is present (never from cross-workspace/gateway grant).
                    if matches!(verdict, Verdict::Ask { .. }) {
                        prop_assert_eq!(token.is_some(), matched_grant || operator_approved);
                    }
                }
            }
        }
    }
}
