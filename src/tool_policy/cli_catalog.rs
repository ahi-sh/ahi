//! Concise, policy-derived summary of approved local and SSH CLIs for `run_command`.
//!
//! Only rules whose own `(target, path, argv)` is not shadowed by a deny rule appear.
//! Unrestricted local command policies (`argv: None`, e.g. built-in Trusted mode)
//! omit the local CLI list rather than enumerating an open shell.

use std::collections::BTreeMap;

use super::{ActionKind, ActionPolicy, CommandCatalog, Effect, Verdict, COMMAND_TOOL};

const MAX_CATALOG_BYTES: usize = 4 * 1024;

#[derive(Default)]
struct CliGroup {
    summary: Option<String>,
    allow: Vec<String>,
    ask: Vec<String>,
}

/// Render a compact, bounded summary of local and/or active SSH CLI programs
/// and subcommand prefixes permitted by `policy` (without widening authority).
pub(crate) fn cli_catalog_summary(
    policy: &ActionPolicy,
    commands: &CommandCatalog,
) -> Option<String> {
    let mut out = String::new();
    if commands.argv {
        if let Some(items) = render_local_entries(policy, MAX_CATALOG_BYTES) {
            out.push_str(" Local CLIs from policy (inspect with --help when allowed): ");
            out.push_str(&items);
            out.push('.');
        }
    }
    if !commands.ssh_targets.is_empty() && out.len() + 40 < MAX_CATALOG_BYTES {
        let budget = MAX_CATALOG_BYTES.saturating_sub(out.len());
        if let Some(items) = render_ssh_entries(policy, &commands.ssh_targets, budget) {
            out.push_str(" Remote SSH CLIs from policy: ");
            out.push_str(&items);
            out.push('.');
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Concise operator-facing summary of local and SSH CLIs configured in `policy`,
/// for `ahi doctor` and `ahi tools list`.
pub(crate) fn doctor_cli_summary(policy: &ActionPolicy) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(local) = render_local_entries(policy, MAX_CATALOG_BYTES) {
        parts.push(local);
    }
    let ssh_targets = policy.ssh_targets();
    if !ssh_targets.is_empty() {
        if let Some(remote) = render_ssh_entries(policy, &ssh_targets, MAX_CATALOG_BYTES) {
            parts.push(format!("ssh: {remote}"));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

fn render_local_entries(policy: &ActionPolicy, budget: usize) -> Option<String> {
    let mut groups: BTreeMap<(String, String), CliGroup> = BTreeMap::new();
    for rule in &policy.rules {
        if rule.action != ActionKind::Command || rule.effect != Effect::Approve {
            continue;
        }
        let path = rule.path.as_deref().unwrap_or("");
        let Some(argv) = rule.argv.as_deref() else {
            // Unrestricted command approval (e.g. Trusted mode): no narrow CLI list.
            if !matches!(
                policy.evaluate(COMMAND_TOOL, path, &[]),
                Verdict::Deny { .. }
            ) {
                return None;
            }
            continue;
        };
        let Some(program) = argv.first() else {
            continue;
        };
        if matches!(
            policy.evaluate(COMMAND_TOOL, path, argv),
            Verdict::Deny { .. }
        ) {
            continue;
        }
        let suffix = argv_suffix(argv);
        let entry = groups
            .entry((program.clone(), path.to_string()))
            .or_default();
        if entry.summary.is_none() {
            entry.summary = rule.summary.clone();
        }
        let target = if rule.ask {
            &mut entry.ask
        } else {
            &mut entry.allow
        };
        if !target.contains(&suffix) {
            target.push(suffix);
        }
    }
    format_groups(
        groups
            .into_iter()
            .map(|((program, path), group)| (None, program, path, group)),
        budget,
    )
}

fn render_ssh_entries(
    policy: &ActionPolicy,
    active_targets: &[String],
    budget: usize,
) -> Option<String> {
    let mut groups: BTreeMap<(String, String, String), CliGroup> = BTreeMap::new();
    for rule in &policy.rules {
        if rule.action != ActionKind::SshCommand || rule.effect != Effect::Approve {
            continue;
        }
        let Some(ssh_target) = rule.ssh_target.as_deref() else {
            continue;
        };
        if !active_targets.iter().any(|name| name == ssh_target) {
            continue;
        }
        let path = rule.path.as_deref().unwrap_or("");
        let Some(argv) = rule.argv.as_deref() else {
            continue;
        };
        let Some(program) = argv.first() else {
            continue;
        };
        if matches!(
            policy.evaluate_ssh(ssh_target, path, argv),
            Verdict::Deny { .. }
        ) {
            continue;
        }
        let suffix = argv_suffix(argv);
        let entry = groups
            .entry((ssh_target.to_string(), program.clone(), path.to_string()))
            .or_default();
        if entry.summary.is_none() {
            entry.summary = rule.summary.clone();
        }
        let bucket = if rule.ask {
            &mut entry.ask
        } else {
            &mut entry.allow
        };
        if !bucket.contains(&suffix) {
            bucket.push(suffix);
        }
    }
    format_groups(
        groups
            .into_iter()
            .map(|((target, program, path), group)| (Some(target), program, path, group)),
        budget,
    )
}

fn argv_suffix(argv: &[String]) -> String {
    if argv.len() == 1 {
        "*".to_string()
    } else {
        argv[1..].join(" ")
    }
}

fn format_groups(
    groups: impl IntoIterator<Item = (Option<String>, String, String, CliGroup)>,
    budget: usize,
) -> Option<String> {
    let mut out = String::new();
    let mut first = true;
    for (ssh_target, program, path, mut group) in groups {
        compact_probes(&mut group.allow);
        compact_probes(&mut group.ask);
        group.ask.retain(|item| !group.allow.contains(item));
        if group.allow.is_empty() && group.ask.is_empty() {
            continue;
        }
        let mut item = String::new();
        if !first {
            item.push_str("; ");
        }
        if let Some(target) = ssh_target {
            item.push_str(&target);
            item.push_str(": ");
        }
        item.push_str(&program);
        if !path.is_empty() {
            item.push_str(" (in ");
            item.push_str(&path);
            item.push(')');
        }
        if let Some(summary) = group.summary.as_deref() {
            item.push_str(" — ");
            item.push_str(summary);
        }
        item.push_str(" [");
        let mut has_allow = false;
        if !group.allow.is_empty() {
            item.push_str("allow: ");
            item.push_str(&group.allow.join(", "));
            has_allow = true;
        }
        if !group.ask.is_empty() {
            if has_allow {
                item.push_str("; ");
            }
            item.push_str("ask: ");
            item.push_str(&group.ask.join(", "));
        }
        item.push(']');
        if out.len() + item.len() + 64 > budget {
            if !first {
                out.push_str("; ...");
            }
            break;
        }
        out.push_str(&item);
        first = false;
    }
    if first {
        None
    } else {
        Some(out)
    }
}

/// Drop short flag aliases (`-h`, `-V`, `<sub> -h`) when the corresponding
/// long flag (`--help`, `--version`, `<sub> --help`) is already listed, and
/// drop `<sub> --help` when `<sub>` itself is already allowed as a prefix.
fn compact_probes(items: &mut Vec<String>) {
    let snapshot = items.clone();
    items.retain(|entry| {
        if entry == "-h" && snapshot.iter().any(|other| other == "--help") {
            return false;
        }
        if entry == "-V" && snapshot.iter().any(|other| other == "--version") {
            return false;
        }
        if let Some(prefix) = entry.strip_suffix(" -h") {
            let long = format!("{prefix} --help");
            if snapshot
                .iter()
                .any(|other| other == &long || other == prefix)
            {
                return false;
            }
        }
        if let Some(prefix) = entry.strip_suffix(" --help") {
            if snapshot.iter().any(|other| other == prefix) {
                return false;
            }
        }
        true
    });
}
