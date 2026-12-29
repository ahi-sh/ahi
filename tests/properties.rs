//! Property-based tests verifying security, accounting, and normalization
//! invariants across `ahi-policy`, `ahi-durable`, `ahi-agent`, and
//! `ahi::precommit::policy`.

use ahi::precommit::policy::{Effect as HookEffect, HookRule, Policy as HookPolicy, SystemAuth};
use ahi_agent::parse_selection;
use ahi_durable::{Ledger, ToolRecord};
use ahi_policy::{
    normalize_relative_path, path_within, ActionKind, ActionPolicy, AuthorizedCall, BuiltinTool,
    Effect, ExecutionMode, ToolRule, Verdict,
};
use proptest::prelude::*;

fn arb_tool_name() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&BuiltinTool::NAMES[..])
}

fn arb_segment() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_-]{1,8}"
}

fn arb_rel_path() -> impl Strategy<Value = String> {
    prop::collection::vec(arb_segment(), 0..4).prop_map(|parts| parts.join("/"))
}

fn arb_argv() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec("[a-z0-9_-]{1,6}", 0..4)
}

fn arb_rule(id_idx: usize) -> impl Strategy<Value = ToolRule> {
    (
        arb_tool_name(),
        prop::option::of(arb_rel_path()),
        prop::option::of(arb_argv()),
        prop::bool::ANY,
        prop::bool::ANY,
    )
        .prop_map(move |(tool, path, argv, is_deny, ask)| {
            let builtin = BuiltinTool::parse(tool).expect("known builtin");
            ToolRule {
                id: format!("r{id_idx}"),
                action: builtin.default_action(),
                tools: vec![tool.to_string()],
                path,
                argv,
                exact_argv: false,
                summary: None,
                command_sha256: None,
                ssh_target: None,
                skill_script: None,
                toolchain_env: Vec::new(),
                effect: if is_deny {
                    Effect::Deny
                } else {
                    Effect::Approve
                },
                ask,
            }
        })
}

fn arb_policy() -> impl Strategy<Value = ActionPolicy> {
    (0usize..8)
        .prop_flat_map(|len| (0..len).map(arb_rule).collect::<Vec<_>>())
        .prop_map(|rules| ActionPolicy {
            rules,
            ..ActionPolicy::default()
        })
}

fn verdict_rank(verdict: &Verdict) -> u8 {
    match verdict {
        Verdict::Deny { .. } => 0,
        Verdict::Ask { .. } => 1,
        Verdict::Approve { .. } => 2,
    }
}

fn flip_ascii_case(input: &str, mask: u64) -> String {
    input
        .chars()
        .enumerate()
        .map(|(i, ch)| {
            if (mask >> (i % 64)) & 1 == 1 {
                if ch.is_ascii_lowercase() {
                    ch.to_ascii_uppercase()
                } else if ch.is_ascii_uppercase() {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                }
            } else {
                ch
            }
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn policy_deny_always_dominates_approve_and_ask(
        mut policy in arb_policy(),
        tool in arb_tool_name(),
        path in arb_rel_path(),
        argv in arb_argv(),
        insert_pos in 0usize..10,
    ) {
        let deny_rule = ToolRule {
            id: "explicit-deny".into(),
            action: BuiltinTool::parse(tool).unwrap().default_action(),
            tools: vec![tool.to_string()],
            path: Some(path.clone()),
            argv: Some(argv.clone()),
            exact_argv: false,
            summary: None,
            command_sha256: None,
            ssh_target: None,
            skill_script: None,
            toolchain_env: Vec::new(),
            effect: Effect::Deny,
            ask: false,
        };
        let pos = insert_pos.min(policy.rules.len());
        policy.rules.insert(pos, deny_rule);

        let verdict = policy.evaluate(tool, &path, &argv);
        let is_explicit_deny = matches!(verdict, Verdict::Deny { rule_id: Some(_) });
        prop_assert!(is_explicit_deny);
        prop_assert!(AuthorizedCall::from_approve(verdict.clone()).is_none());
        prop_assert!(AuthorizedCall::from_operator_approval(verdict.clone(), true).is_none());
        prop_assert!(AuthorizedCall::from_session_grant(verdict, true).is_none());
    }

    #[test]
    fn adding_any_deny_rule_never_widens_authority(
        policy in arb_policy(),
        extra_path in prop::option::of(arb_rel_path()),
        extra_argv in prop::option::of(arb_argv()),
        extra_tool in arb_tool_name(),
        query_tool in arb_tool_name(),
        query_path in arb_rel_path(),
        query_argv in arb_argv(),
    ) {
        let before = policy.evaluate(query_tool, &query_path, &query_argv);
        let mut tighter = policy;
        tighter.rules.push(ToolRule {
            id: "added-deny".into(),
            action: BuiltinTool::parse(extra_tool).unwrap().default_action(),
            tools: vec![extra_tool.to_string()],
            path: extra_path,
            argv: extra_argv,
            exact_argv: false,
            summary: None,
            command_sha256: None,
            ssh_target: None,
            skill_script: None,
            toolchain_env: Vec::new(),
            effect: Effect::Deny,
            ask: false,
        });
        let after = tighter.evaluate(query_tool, &query_path, &query_argv);
        prop_assert!(verdict_rank(&after) <= verdict_rank(&before));
    }

    #[test]
    fn case_folded_deny_matches_any_ascii_case_permutation(
        tool in arb_tool_name(),
        prefix in arb_rel_path(),
        suffix in arb_segment(),
        case_mask in any::<u64>(),
    ) {
        let full_path = if prefix.is_empty() {
            suffix
        } else {
            format!("{prefix}/{suffix}")
        };
        let policy = ActionPolicy {
            rules: vec![
                ToolRule {
                    id: "allow-all".into(),
                    action: BuiltinTool::parse(tool).unwrap().default_action(),
                    tools: vec![tool.to_string()],
                    path: None,
                    argv: None,
                    exact_argv: false,
                    summary: None,
                    command_sha256: None,
                    ssh_target: None,
                    skill_script: None,
                    toolchain_env: Vec::new(),
                    effect: Effect::Approve,
                    ask: false,
                },
                ToolRule {
                    id: "deny-prefix".into(),
                    action: BuiltinTool::parse(tool).unwrap().default_action(),
                    tools: vec![tool.to_string()],
                    path: Some(prefix),
                    argv: None,
                    exact_argv: false,
                    summary: None,
                    command_sha256: None,
                    ssh_target: None,
                    skill_script: None,
                    toolchain_env: Vec::new(),
                    effect: Effect::Deny,
                    ask: false,
                },
            ],
            ..ActionPolicy::default()
        };
        let permuted = flip_ascii_case(&full_path, case_mask);
        prop_assert_eq!(
            policy.evaluate(tool, &permuted, &[]),
            Verdict::Deny { rule_id: Some("deny-prefix".into()) }
        );
    }

    #[test]
    fn exact_argv_rule_never_matches_extra_or_fewer_tokens(
        program in "[a-z0-9_-]{1,8}",
        flag in prop_oneof![Just("--help"), Just("-h"), Just("--version"), Just("-V")],
        extra in prop::collection::vec("[a-z0-9_-]{1,8}", 1..4),
    ) {
        let exact = vec![program.clone(), flag.to_string()];
        let policy = ActionPolicy {
            rules: vec![ToolRule {
                id: "introspect".into(),
                action: ActionKind::Command,
                tools: vec!["run_command".into()],
                path: None,
                argv: Some(exact.clone()),
                exact_argv: true,
                summary: None,
                command_sha256: None,
                ssh_target: None,
                skill_script: None,
                toolchain_env: Vec::new(),
                effect: Effect::Approve,
                ask: false,
            }],
            ..ActionPolicy::default()
        };
        let approved = matches!(
            policy.evaluate("run_command", "", &exact),
            Verdict::Approve { .. }
        );
        prop_assert!(approved);
        let mut extended = exact;
        extended.extend(extra);
        prop_assert_eq!(
            policy.evaluate("run_command", "", &extended),
            Verdict::Deny { rule_id: None }
        );
        prop_assert_eq!(
            policy.evaluate("run_command", "", &[program]),
            Verdict::Deny { rule_id: None }
        );
    }

    #[test]
    fn plan_mode_never_authorizes_mutating_tools(
        path in arb_rel_path(),
        argv in arb_argv(),
    ) {
        let plan = ActionPolicy::plan();
        for tool in BuiltinTool::ALL {
            if matches!(
                tool.default_action(),
                ActionKind::FileWrite | ActionKind::Command | ActionKind::Delegate
            ) {
                prop_assert!(!ExecutionMode::ReadOnly.allows(tool.as_str()));
                let verdict = plan.evaluate(tool.as_str(), &path, &argv);
                let is_denied = matches!(verdict, Verdict::Deny { .. });
                prop_assert!(is_denied);
                prop_assert!(AuthorizedCall::from_approve(verdict).is_none());
            }
        }
    }

    #[test]
    fn normalize_relative_path_is_safe_and_idempotent(input in "\\PC{0,64}") {
        if let Some(norm) = normalize_relative_path(&input) {
            prop_assert!(!norm.starts_with('/'));
            prop_assert!(!norm.contains('\\'));
            prop_assert!(!norm.chars().any(char::is_control));
            prop_assert!(!norm.split('/').any(|part| part == ".." || part == "."));
            prop_assert_eq!(normalize_relative_path(&norm), Some(norm));
        }
    }

    #[test]
    fn normalize_relative_path_always_rejects_parent_traversal(
        prefix in arb_rel_path(),
        suffix in arb_rel_path(),
    ) {
        let escaped = match (prefix.is_empty(), suffix.is_empty()) {
            (true, true) => "..".to_string(),
            (true, false) => format!("../{suffix}"),
            (false, true) => format!("{prefix}/.."),
            (false, false) => format!("{prefix}/../{suffix}"),
        };
        prop_assert_eq!(normalize_relative_path(&escaped), None);
    }

    #[test]
    fn path_within_enforces_whole_component_boundaries(
        prefix in arb_segment(),
        child in arb_segment(),
        extra_char in "[a-z0-9_-]",
    ) {
        let nested = format!("{prefix}/{child}");
        let sibling = format!("{prefix}{extra_char}");
        let sibling_nested = format!("{prefix}{extra_char}/{child}");
        prop_assert!(path_within("", &prefix));
        prop_assert!(path_within(&prefix, &prefix));
        prop_assert!(path_within(&prefix, &nested));
        // "src" must never match "src-other" or "srcx".
        prop_assert!(!path_within(&prefix, &sibling));
        prop_assert!(!path_within(&prefix, &sibling_nested));
    }

    #[test]
    fn ledger_effects_never_report_none_after_effect_or_interruption(
        outcomes in prop::collection::vec((0u8..6, -1i32..130), 1..20),
        leave_pending in prop::bool::ANY,
    ) {
        let mut ledger = Ledger::default();
        let total_calls = outcomes.len() + usize::from(leave_pending);
        ledger.requested(total_calls);

        let mut saw_effect = false;
        let mut saw_unknown = false;
        for (kind, exit_code) in &outcomes {
            let record = match kind {
                0 => None,
                1 => {
                    saw_effect = true;
                    Some(ToolRecord::Write {
                        tool: "write_file".into(),
                        path: "a.txt".into(),
                        outcome: "ok".into(),
                        before: None,
                        after: Some("abc".into()),
                        lines_added: 1,
                        lines_removed: 0,
                    })
                }
                2 => Some(ToolRecord::Write {
                    tool: "write_file".into(),
                    path: "a.txt".into(),
                    outcome: "failed".into(),
                    before: None,
                    after: None,
                    lines_added: 0,
                    lines_removed: 0,
                }),
                3 => {
                    saw_effect = true;
                    Some(ToolRecord::Command {
                        argv: vec!["true".into()],
                        cwd: String::new(),
                        outcome: "ok".into(),
                        ran: Some(true),
                        exit_code: Some(*exit_code),
                        duration_ms: 1,
                    })
                }
                4 => {
                    saw_unknown = true;
                    Some(ToolRecord::Command {
                        argv: vec!["cmd".into()],
                        cwd: String::new(),
                        outcome: "unknown".into(),
                        ran: None,
                        exit_code: None,
                        duration_ms: 1,
                    })
                }
                _ => Some(ToolRecord::Skill {
                    name: "repo/s".into(),
                    root: "repo".into(),
                    file: None,
                    outcome: "ok".into(),
                    sha256: "00".into(),
                    bytes: 4,
                }),
            };
            ledger.returned(*exit_code, record.as_ref());
        }

        ledger.close();
        prop_assert_eq!(ledger.interrupted, leave_pending);
        prop_assert!(ledger.denied + ledger.errors <= ledger.calls);

        if leave_pending || saw_unknown {
            prop_assert_eq!(ledger.effects(), "unknown");
        } else if saw_effect {
            prop_assert_eq!(ledger.effects(), "some");
        } else {
            prop_assert_eq!(ledger.effects(), "none");
        }
    }

    #[test]
    fn precommit_hook_policy_deny_always_beats_exact_approve(
        hook_id in "[a-z0-9-]{1,12}",
        entry in "[a-z0-9 _-]{1,24}",
        other_entry in "[a-z0-9 _-]{1,24}",
        deny_all_entries in prop::bool::ANY,
    ) {
        let mut policy = HookPolicy {
            rules: vec![HookRule {
                id: "allow".into(),
                hook: hook_id.clone(),
                entry: Some(entry.clone()),
                effect: HookEffect::Approve,
                toolchain_env: Vec::new(),
            }],
            toolchain_env: Vec::new(),
            path_present: true,
        };
        prop_assert_eq!(policy.authorize_system(&hook_id, &entry), SystemAuth::Allowed);
        if other_entry != entry {
            prop_assert_eq!(policy.authorize_system(&hook_id, &other_entry), SystemAuth::EntryMismatch);
        }

        policy.rules.push(HookRule {
            id: "deny".into(),
            hook: hook_id.clone(),
            entry: if deny_all_entries { None } else { Some(entry.clone()) },
            effect: HookEffect::Deny,
            toolchain_env: Vec::new(),
        });
        prop_assert_eq!(policy.authorize_system(&hook_id, &entry), SystemAuth::Denied);
    }

    #[test]
    fn evaluate_paths_enforces_strict_deny_over_ask_over_approve(
        policy in arb_policy(),
        tool in arb_tool_name(),
        paths in prop::collection::vec(arb_rel_path(), 1..8),
        argv in arb_argv(),
    ) {
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let batch = policy.evaluate_paths(tool, &refs, &argv);
        let min_rank = refs
            .iter()
            .map(|p| verdict_rank(&policy.evaluate(tool, p, &argv)))
            .min()
            .expect("non-empty paths");
        prop_assert_eq!(verdict_rank(&batch), min_rank);
        if min_rank == 0 {
            prop_assert!(AuthorizedCall::from_approve(batch.clone()).is_none());
            prop_assert!(AuthorizedCall::from_operator_approval(batch.clone(), true).is_none());
            prop_assert!(AuthorizedCall::from_session_grant(batch, true).is_none());
        }
    }

    #[test]
    fn parse_selection_round_trips_gateway_and_slashed_model(
        gateway in "[a-zA-Z0-9._-]{1,16}",
        model_parts in prop::collection::vec("[a-zA-Z0-9._:-]{1,12}", 1..4),
    ) {
        let model = model_parts.join("/");
        let parsed = parse_selection(&format!("  {gateway}/{model}  "));
        prop_assert_eq!(parsed.gateway, gateway);
        prop_assert_eq!(parsed.model, model);
    }
}
