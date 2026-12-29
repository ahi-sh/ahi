//! Concise, policy-derived summary of approved local CLIs for `run_command`.
//!
//! Only rules whose own `(path, argv)` is not shadowed by a deny rule appear.
//! Unrestricted command policies (`argv: None`, e.g. built-in Trusted mode)
//! return `None` rather than enumerating an open shell.

use std::collections::BTreeMap;

use super::{ActionKind, ActionPolicy, Effect, Verdict, COMMAND_TOOL};

const MAX_CATALOG_BYTES: usize = 4 * 1024;

#[derive(Default)]
struct CliGroup {
    allow: Vec<String>,
    ask: Vec<String>,
}

/// Render a compact, bounded one-paragraph summary of local CLI programs and
/// subcommand prefixes permitted by `policy` (without widening authority).
pub(crate) fn cli_catalog_summary(policy: &ActionPolicy) -> Option<String> {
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
        let suffix = if argv.len() == 1 {
            "*".to_string()
        } else {
            argv[1..].join(" ")
        };
        let entry = groups
            .entry((program.clone(), path.to_string()))
            .or_default();
        let target = if rule.ask {
            &mut entry.ask
        } else {
            &mut entry.allow
        };
        if !target.contains(&suffix) {
            target.push(suffix);
        }
    }
    if groups.is_empty() {
        return None;
    }

    let mut out = String::from(" Local CLIs from policy (inspect with --help when allowed): ");
    let mut first = true;
    for ((program, path), mut group) in groups {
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
        item.push_str(&program);
        if !path.is_empty() {
            item.push_str(" (in ");
            item.push_str(&path);
            item.push(')');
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
        if out.len() + item.len() + 5 > MAX_CATALOG_BYTES {
            out.push_str("; ...");
            break;
        }
        out.push_str(&item);
        first = false;
    }
    if first {
        return None;
    }
    out.push('.');
    Some(out)
}

/// Drop short flag aliases (`-h`, `-V`, `<sub> -h`) when the corresponding
/// long flag (`--help`, `--version`, `<sub> --help`) is already listed.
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
            if snapshot.iter().any(|other| other == &long) {
                return false;
            }
        }
        true
    });
}
