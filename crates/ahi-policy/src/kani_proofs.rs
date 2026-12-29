//! Bounded model-checking proof harnesses for `ahi-policy`.
//!
//! Run with:
//! ```sh
//! cargo kani --package ahi-policy
//! ```

use crate::{path_within, AuthorizedCall, BuiltinTool, ExecutionMode, Verdict};

/// Proves that `AuthorizedCall` can never be minted from `Verdict::Deny` under
/// any combination of rule presence, session-grant match, or operator approval.
#[kani::proof]
fn prove_authorized_call_never_mints_from_deny() {
    let has_rule_id: bool = kani::any();
    let grant_matched: bool = kani::any();
    let approved: bool = kani::any();

    let rule_id = if has_rule_id {
        Some(String::from("deny-rule"))
    } else {
        None
    };

    assert!(AuthorizedCall::from_approve(Verdict::Deny {
        rule_id: rule_id.clone()
    })
    .is_none());
    assert!(AuthorizedCall::from_session_grant(
        Verdict::Deny {
            rule_id: rule_id.clone()
        },
        grant_matched
    )
    .is_none());
    assert!(AuthorizedCall::from_operator_approval(Verdict::Deny { rule_id }, approved).is_none());
}

/// Proves that `Verdict::Ask` never bypasses explicit approval or a verified
/// session grant, and mints an `AuthorizedCall` iff that guard holds.
#[kani::proof]
fn prove_authorized_call_requires_explicit_approval_for_ask() {
    let grant_matched: bool = kani::any();
    let approved: bool = kani::any();

    let ask = Verdict::Ask {
        rule_id: String::from("ask-rule"),
    };
    assert!(AuthorizedCall::from_approve(ask.clone()).is_none());

    let via_grant = AuthorizedCall::from_session_grant(ask.clone(), grant_matched);
    assert_eq!(via_grant.is_some(), grant_matched);

    let via_operator = AuthorizedCall::from_operator_approval(ask, approved);
    assert_eq!(via_operator.is_some(), approved);
}

/// Proves exhaustively across all 14 compiled-in `BuiltinTool` variants that
/// Plan (`ExecutionMode::ReadOnly`) never allows file-write, command, or
/// delegation tools.
#[kani::proof]
fn prove_plan_mode_never_allows_mutating_builtin_tools() {
    let idx: usize = kani::any();
    kani::assume(idx < BuiltinTool::ALL.len());
    let tool = BuiltinTool::ALL[idx];

    let is_mutating_or_exec = matches!(
        tool,
        BuiltinTool::EditFile
            | BuiltinTool::EditFiles
            | BuiltinTool::EditLines
            | BuiltinTool::WriteFile
            | BuiltinTool::WorkspaceCheckpoint
            | BuiltinTool::RunCommand
            | BuiltinTool::Delegate
    );

    if is_mutating_or_exec {
        assert!(!tool.allowed_in_plan());
        assert!(!ExecutionMode::ReadOnly.allows(tool.as_str()));
    }
}

/// Proves that `ExecutionMode::host_paths()` is true exclusively for
/// `ExecutionMode::FullAccess`.
#[kani::proof]
fn prove_host_paths_exclusive_to_full_access() {
    let tag: u8 = kani::any();
    kani::assume(tag < 5);
    let mode = match tag {
        0 => ExecutionMode::Policy,
        1 => ExecutionMode::ReadOnly,
        2 => ExecutionMode::ReadWrite,
        3 => ExecutionMode::FullAccess,
        _ => ExecutionMode::Named(String::from("custom")),
    };

    assert_eq!(mode.host_paths(), matches!(mode, ExecutionMode::FullAccess));
}

/// Proves component-boundary soundness of `path_within` over bounded symbolic
/// path strings: a non-empty prefix matches a strictly longer path only when
/// separated by `'/'` (never a sibling like `"src2"` matching `"src"`).
#[kani::proof]
#[kani::unwind(8)]
fn prove_path_within_component_boundary_soundness() {
    let p_len: usize = kani::any();
    let s_len: usize = kani::any();
    kani::assume(p_len >= 1 && p_len <= 4);
    kani::assume(s_len >= 1 && s_len <= 6);

    let alphabet = [b'a', b'b', b'/'];
    let mut prefix_buf = [b'a'; 4];
    let mut path_buf = [b'a'; 6];

    for b in prefix_buf.iter_mut().take(p_len) {
        let pick: usize = kani::any();
        kani::assume(pick < alphabet.len());
        *b = alphabet[pick];
    }
    for b in path_buf.iter_mut().take(s_len) {
        let pick: usize = kani::any();
        kani::assume(pick < alphabet.len());
        *b = alphabet[pick];
    }

    let prefix = std::str::from_utf8(&prefix_buf[..p_len]).expect("ASCII");
    let path = std::str::from_utf8(&path_buf[..s_len]).expect("ASCII");

    if path_within(prefix, path) && path != prefix {
        assert!(path.len() > prefix.len());
        assert_eq!(&path.as_bytes()[..prefix.len()], prefix.as_bytes());
        assert_eq!(path.as_bytes()[prefix.len()], b'/');
    }
}
