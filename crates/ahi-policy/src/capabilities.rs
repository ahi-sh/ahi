use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};

use super::{
    ActionKind, ActionPolicy, Effect, ExecutionMode, ToolRule, Verdict, COMMAND_TOOL,
    DELEGATE_TOOL, PROTECTED,
};

const MAX_SUMMARY_BYTES: usize = 32 * 1024;

#[derive(Default)]
pub struct CommandCatalog {
    pub argv: bool,
    pub ssh_targets: Vec<String>,
    pub scripts: BTreeMap<String, Vec<ScriptCall>>,
}

#[derive(Serialize)]
pub struct ScriptCall {
    script: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
}

impl ActionPolicy {
    pub fn ssh_targets(&self) -> Vec<String> {
        let mut names = Vec::new();
        for rule in &self.rules {
            if rule.effect != Effect::Approve || rule.action != ActionKind::SshCommand {
                continue;
            }
            let Some(name) = rule.ssh_target.as_ref() else {
                continue;
            };
            if !names.contains(name)
                && !matches!(
                    self.evaluate_ssh(
                        name,
                        rule.path.as_deref().unwrap_or(""),
                        rule.argv.as_deref().unwrap_or_default()
                    ),
                    Verdict::Deny { .. }
                )
            {
                names.push(name.clone());
            }
        }
        names
    }

    /// Build the advertised command catalog from pure `(skill_id, runnable_scripts)` pairs.
    pub fn command_catalog_from_scripts(
        &self,
        skill_scripts: impl IntoIterator<Item = (String, Vec<String>)>,
    ) -> CommandCatalog {
        let argv = self.rules.iter().any(|rule| {
            rule.action == ActionKind::Command
                && rule.effect == Effect::Approve
                && !matches!(
                    self.evaluate(
                        COMMAND_TOOL,
                        rule.path.as_deref().unwrap_or(""),
                        rule.argv.as_deref().unwrap_or_default()
                    ),
                    Verdict::Deny { .. }
                )
        });
        let mut scripts = BTreeMap::new();
        for (id, runnable) in skill_scripts {
            let approvals: Vec<_> = self
                .rules
                .iter()
                .filter(|rule| {
                    rule.effect == Effect::Approve
                        && rule
                            .skill_script
                            .as_ref()
                            .is_some_and(|(selector, _)| rule.selects_skill(selector, &id))
                })
                .collect();
            if approvals.is_empty() {
                continue;
            }
            for script in runnable {
                let approved = approvals.iter().find(|rule| {
                    rule.selects_script(&id, &script)
                        && !matches!(
                            self.evaluate_skill_command(
                                &id,
                                &script,
                                rule.path.as_deref().unwrap_or(""),
                                rule.argv.as_deref().unwrap_or_default()
                            ),
                            Verdict::Deny { .. }
                        )
                });
                if let Some(rule) = approved {
                    scripts
                        .entry(id.clone())
                        .or_insert_with(Vec::new)
                        .push(ScriptCall {
                            script,
                            path: rule.path.clone().unwrap_or_default(),
                            args: rule.argv.clone().unwrap_or_default(),
                        });
                }
            }
        }
        CommandCatalog {
            argv,
            scripts,
            ssh_targets: self.ssh_targets(),
        }
    }

    pub fn capability_details(
        &self,
        mode: &ExecutionMode,
        advertised: &[&str],
        visible_skills: &[String],
        commands: &CommandCatalog,
    ) -> String {
        if advertised.is_empty() {
            return String::new();
        }
        let mut details = String::from("\n\nRuntime policy: matching rules apply in this order: deny, approve, ask. Unmatched calls are denied. Path prefixes match whole components. Argv prefixes match exact tokens. The remaining selectors apply within the rule's target.");
        if advertised.iter().any(|name| {
            crate::BuiltinTool::parse(name)
                .is_some_and(|t| t.default_action() == ActionKind::FileWrite)
        }) {
            details.push_str(&format!(
                "\nFile writes exclude protected names {}, Git metadata, skill roots and ahi state.",
                json!(PROTECTED),
            ));
        }
        if mode.host_paths() {
            details.push_str("\nFile tools accept absolute host paths. Command working directories stay inside the workspace.");
        }
        if advertised.contains(&"run_command") {
            details.push_str("\nCommands run argv directly. The working directory does not confine a program's filesystem access.");
            if !commands.ssh_targets.is_empty() {
                details.push_str("\nCommand rules without ssh_target authorize local execution. An ssh_target rule matches one saved target and a working directory relative to its checkout.");
            }
        }
        if advertised.contains(&DELEGATE_TOOL) {
            details.push_str(
                "\nDelegation requires a configured connector or an authorized local profile.",
            );
        }
        let preamble_length = details.len();
        let mut lines: Vec<String> = Vec::new();
        let mut cmd_groups: BTreeMap<(Option<String>, Option<String>, String), CommandRuleGroup> =
            BTreeMap::new();
        let mut cmd_order: Vec<(Option<String>, Option<String>, String)> = Vec::new();
        for rule in &self.rules {
            let tools: Vec<_> = rule
                .tools
                .iter()
                .map(String::as_str)
                .filter(|tool| advertised.contains(tool))
                .collect();
            if tools.is_empty()
                || !rule_visible(rule, visible_skills, commands)
                || is_redundant_short_probe(rule, &self.rules)
            {
                continue;
            }
            if matches!(rule.action, ActionKind::Command | ActionKind::SshCommand) {
                if let Some(argv) = rule.argv.as_deref() {
                    if let Some(program) = argv.first() {
                        let key = (rule.ssh_target.clone(), rule.path.clone(), program.clone());
                        if !cmd_groups.contains_key(&key) {
                            cmd_order.push(key.clone());
                        }
                        let group = cmd_groups.entry(key).or_default();
                        let suffix = if argv.len() == 1 {
                            "*".to_string()
                        } else {
                            argv[1..].join(" ")
                        };
                        let bucket = match (rule.effect, rule.ask, rule.exact_argv) {
                            (Effect::Deny, _, true) => &mut group.deny_exact,
                            (Effect::Deny, _, false) => &mut group.deny_prefix,
                            (Effect::Approve, true, true) => &mut group.ask_exact,
                            (Effect::Approve, true, false) => &mut group.ask_prefix,
                            (Effect::Approve, false, true) => &mut group.approve_exact,
                            (Effect::Approve, false, false) => &mut group.approve_prefix,
                        };
                        if !bucket.contains(&suffix) {
                            bucket.push(suffix);
                        }
                        continue;
                    }
                }
            }
            lines.push(describe_rule(rule, &tools).to_string());
        }
        for key in cmd_order {
            if let Some(group) = cmd_groups.remove(&key) {
                let (ssh_target, path, program) = key;
                lines.push(
                    describe_command_group(
                        ssh_target.as_deref(),
                        path.as_deref(),
                        &program,
                        &group,
                    )
                    .to_string(),
                );
            }
        }
        for line in lines {
            if details.len() + line.len() + 1 > MAX_SUMMARY_BYTES {
                details.truncate(preamble_length);
                details.push_str("\nRule details exceed the summary limit.");
                break;
            }
            details.push('\n');
            details.push_str(&line);
        }
        details
    }
}

#[derive(Default)]
struct CommandRuleGroup {
    approve_prefix: Vec<String>,
    approve_exact: Vec<String>,
    ask_prefix: Vec<String>,
    ask_exact: Vec<String>,
    deny_prefix: Vec<String>,
    deny_exact: Vec<String>,
}

fn describe_command_group(
    ssh_target: Option<&str>,
    working_dir: Option<&str>,
    program: &str,
    group: &CommandRuleGroup,
) -> Value {
    let mut description = json!({
        "action": "command",
        "tools": [COMMAND_TOOL],
        "program": program,
    });
    if let Some(target) = ssh_target {
        description["ssh_target"] = json!(target);
    }
    if let Some(prefix) = working_dir {
        description["working_directory_prefix"] = json!(prefix);
    }
    if !group.approve_prefix.is_empty() {
        description["approve_prefix"] = json!(group.approve_prefix);
    }
    if !group.approve_exact.is_empty() {
        description["approve_exact"] = json!(group.approve_exact);
    }
    if !group.ask_prefix.is_empty() {
        description["ask_prefix"] = json!(group.ask_prefix);
    }
    if !group.ask_exact.is_empty() {
        description["ask_exact"] = json!(group.ask_exact);
    }
    if !group.deny_prefix.is_empty() {
        description["deny_prefix"] = json!(group.deny_prefix);
    }
    if !group.deny_exact.is_empty() {
        description["deny_exact"] = json!(group.deny_exact);
    }
    description
}

fn rule_visible(rule: &ToolRule, visible_skills: &[String], commands: &CommandCatalog) -> bool {
    match rule.action {
        ActionKind::Skill => rule
            .argv
            .as_ref()
            .and_then(|argv| argv.first())
            .is_some_and(|selector| {
                visible_skills
                    .iter()
                    .any(|id| rule.selects_skill(selector, id))
            }),
        ActionKind::SkillCommand => commands.scripts.iter().any(|(id, paths)| {
            paths
                .iter()
                .any(|call| rule.selects_script(id, &call.script))
        }),
        ActionKind::Command => commands.argv,
        ActionKind::SshCommand => rule
            .ssh_target
            .as_ref()
            .is_some_and(|name| commands.ssh_targets.contains(name)),
        _ => true,
    }
}

fn is_redundant_short_probe(rule: &ToolRule, all_rules: &[ToolRule]) -> bool {
    if !rule.exact_argv || rule.effect != Effect::Approve || rule.ask {
        return false;
    }
    if !matches!(rule.action, ActionKind::Command | ActionKind::SshCommand) {
        return false;
    }
    let Some(argv) = rule.argv.as_deref() else {
        return false;
    };
    let Some((last, prefix)) = argv.split_last() else {
        return false;
    };
    let long_flag = match last.as_str() {
        "-h" => "--help",
        "-V" => "--version",
        _ => return false,
    };
    all_rules.iter().any(|other| {
        other.exact_argv
            && other.effect == Effect::Approve
            && !other.ask
            && other.action == rule.action
            && other.ssh_target == rule.ssh_target
            && other.path == rule.path
            && other.argv.as_deref().is_some_and(|other_argv| {
                other_argv.len() == argv.len()
                    && &other_argv[..prefix.len()] == prefix
                    && other_argv.last().map(String::as_str) == Some(long_flag)
            })
    })
}

fn describe_rule(rule: &ToolRule, tools: &[&str]) -> Value {
    let effect = match (rule.effect, rule.ask) {
        (Effect::Deny, _) => "deny",
        (Effect::Approve, true) => "ask",
        (Effect::Approve, false) => "approve",
    };
    let mut description = json!({"effect": effect, "tools": tools});
    if let Some(target) = &rule.ssh_target {
        description["ssh_target"] = json!(target);
    }
    if let Some(prefix) = &rule.path {
        let field = match rule.action {
            ActionKind::Command | ActionKind::SshCommand | ActionKind::SkillCommand => {
                "working_directory_prefix"
            }
            _ => "path_prefix",
        };
        description[field] = json!(prefix);
    }
    if let Some(prefix) = &rule.argv {
        match rule.action {
            ActionKind::Skill => description["skill_selector"] = json!(prefix.first()),
            ActionKind::Delegate => description["worker_or_local_profile_prefix"] = json!(prefix),
            ActionKind::SkillCommand => description["script_args_prefix"] = json!(prefix),
            _ if rule.exact_argv => description["argv_exact"] = json!(prefix),
            _ => description["argv_prefix"] = json!(prefix),
        }
    }
    match rule.action {
        ActionKind::Command | ActionKind::SshCommand => description["action"] = json!("command"),
        ActionKind::SkillCommand => {
            if let Some((skill, script)) = &rule.skill_script {
                description["skill_selector"] = json!(skill);
                description["script_selector"] = json!(script);
            }
        }
        _ => {}
    }
    description
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str, action: ActionKind, tools: &[&str], effect: Effect, ask: bool) -> ToolRule {
        ToolRule {
            id: id.into(),
            action,
            tools: tools.iter().map(|s| (*s).into()).collect(),
            path: None,
            argv: None,
            exact_argv: false,
            summary: None,
            command_sha256: None,
            ssh_target: None,
            skill_script: None,
            toolchain_env: Vec::new(),
            effect,
            ask,
        }
    }

    #[test]
    fn ssh_targets_and_command_catalog_filter_denied_entries_and_deduplicate() {
        let mut ssh_a1 = rule(
            "ssh-a1",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        ssh_a1.ssh_target = Some("alpha".into());
        let mut ssh_a2 = rule(
            "ssh-a2",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            true,
        );
        ssh_a2.ssh_target = Some("alpha".into());
        let mut ssh_b = rule(
            "ssh-b",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        ssh_b.ssh_target = Some("beta".into());
        let mut ssh_b_deny = rule(
            "ssh-b-deny",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        ssh_b_deny.ssh_target = Some("beta".into());

        let mut cmd_ok = rule(
            "cmd-ok",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        cmd_ok.argv = Some(vec!["cargo".into()]);

        let mut script_ok = rule(
            "script-ok",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        script_ok.skill_script = Some(("repo/tools".into(), "scripts/**".into()));
        script_ok.path = Some("sub".into());
        script_ok.argv = Some(vec!["--check".into()]);

        let mut script_deny = rule(
            "script-deny",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        script_deny.skill_script = Some(("repo/tools".into(), "scripts/blocked.sh".into()));

        let policy = ActionPolicy {
            rules: vec![
                ssh_a1,
                ssh_a2,
                ssh_b,
                ssh_b_deny,
                cmd_ok,
                script_ok,
                script_deny,
            ],
            ..Default::default()
        };

        assert_eq!(policy.ssh_targets(), vec!["alpha"]);

        let catalog = policy.command_catalog_from_scripts([(
            "repo/tools".into(),
            vec!["scripts/run.sh".into(), "scripts/blocked.sh".into()],
        )]);
        assert!(catalog.argv);
        assert_eq!(catalog.ssh_targets, vec!["alpha"]);
        let calls = &catalog.scripts["repo/tools"];
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].script, "scripts/run.sh");
        assert_eq!(calls[0].path, "sub");
        assert_eq!(calls[0].args, vec!["--check"]);

        // Denied-only or shadowed command rules must not advertise argv execution,
        // and non-SshCommand approve rules must not leak into ssh_targets.
        let mut cmd_approve = rule(
            "cmd-a",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        cmd_approve.argv = Some(vec!["rm".into()]);
        let mut cmd_deny = rule(
            "cmd-d",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        cmd_deny.argv = Some(vec!["rm".into()]);
        let mut fake_ssh = rule(
            "fake-ssh",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        fake_ssh.ssh_target = Some("ghost".into());
        let mut denied_script_rule = rule(
            "s-deny",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        denied_script_rule.skill_script = Some(("repo/only-denied".into(), "scripts/**".into()));

        let denied_policy = ActionPolicy {
            rules: vec![cmd_approve, cmd_deny, fake_ssh, denied_script_rule],
            ..Default::default()
        };
        assert!(denied_policy.ssh_targets().is_empty());
        let denied_catalog = denied_policy.command_catalog_from_scripts([(
            "repo/only-denied".into(),
            vec!["scripts/run.sh".into()],
        )]);
        assert!(!denied_catalog.argv);
        assert!(denied_catalog.scripts.is_empty());
    }

    #[test]
    fn capability_details_renders_modes_selectors_and_respects_size_limit() {
        let empty = ActionPolicy::default();
        assert_eq!(
            empty.capability_details(&ExecutionMode::Policy, &[], &[], &CommandCatalog::default()),
            ""
        );

        let mut write_r = rule(
            "w",
            ActionKind::FileWrite,
            &["write_file"],
            Effect::Approve,
            true,
        );
        write_r.path = Some("src".into());
        let mut cmd_r = rule(
            "c",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        cmd_r.path = Some("crates".into());
        cmd_r.argv = Some(vec!["cargo".into()]);
        let mut ssh_r = rule(
            "s",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        ssh_r.ssh_target = Some("alpha".into());
        let mut skill_r = rule(
            "sk",
            ActionKind::Skill,
            &["load_skill"],
            Effect::Approve,
            false,
        );
        skill_r.argv = Some(vec!["repo/docs".into()]);
        let mut script_r = rule(
            "sc",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        script_r.skill_script = Some(("repo/docs".into(), "scripts/gen.py".into()));
        script_r.argv = Some(vec!["--fast".into()]);
        let mut del_r = rule(
            "d",
            ActionKind::Delegate,
            &[DELEGATE_TOOL],
            Effect::Deny,
            false,
        );
        del_r.argv = Some(vec!["worker".into()]);

        let mut hidden_skill_r = rule(
            "sk-hidden",
            ActionKind::Skill,
            &["load_skill"],
            Effect::Approve,
            false,
        );
        hidden_skill_r.argv = Some(vec!["repo/secret".into()]);
        let mut hidden_script_r = rule(
            "sc-hidden",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        hidden_script_r.skill_script = Some(("repo/docs".into(), "scripts/missing.py".into()));
        let mut hidden_ssh_r = rule(
            "s-hidden",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        hidden_ssh_r.ssh_target = Some("beta".into());

        let policy = ActionPolicy {
            rules: vec![
                write_r,
                cmd_r,
                ssh_r,
                skill_r,
                hidden_skill_r,
                script_r,
                hidden_script_r,
                hidden_ssh_r,
                del_r,
            ],
            ..Default::default()
        };
        let catalog = CommandCatalog {
            argv: true,
            ssh_targets: vec!["alpha".into()],
            scripts: BTreeMap::from([(
                "repo/docs".into(),
                vec![ScriptCall {
                    script: "scripts/gen.py".into(),
                    path: String::new(),
                    args: vec!["--fast".into()],
                }],
            )]),
        };
        let details = policy.capability_details(
            &ExecutionMode::FullAccess,
            &["write_file", COMMAND_TOOL, "load_skill", DELEGATE_TOOL],
            &["repo/docs".into()],
            &catalog,
        );
        assert!(details.contains("File writes exclude protected names"));
        assert!(details.contains("File tools accept absolute host paths."));
        assert!(details.contains("Commands run argv directly."));
        assert!(details.contains("An ssh_target rule matches one saved target"));
        assert!(details.contains("Delegation requires a configured connector"));
        assert!(details.contains("\"path_prefix\":\"src\""));
        assert!(details.contains("\"working_directory_prefix\":\"crates\""));
        assert!(details.contains("\"action\":\"command\""));
        assert!(details.contains("\"ssh_target\":\"alpha\""));
        assert!(details.contains("\"skill_selector\":\"repo/docs\""));
        assert!(!details.contains("\"argv_prefix\":[\"repo/docs\"]"));
        assert!(details.contains("\"script_selector\":\"scripts/gen.py\""));
        assert!(details.contains("\"script_args_prefix\":[\"--fast\"]"));
        assert!(details.contains("\"worker_or_local_profile_prefix\":[\"worker\"]"));
        assert!(details.contains("\"effect\":\"deny\""));
        // Rules whose targets are absent from visible_skills / CommandCatalog stay hidden.
        assert!(!details.contains("repo/secret"));
        assert!(!details.contains("scripts/missing.py"));
        assert!(!details.contains("\"ssh_target\":\"beta\""));

        // When catalog.argv is false, local Command rules are omitted from capability_details.
        let no_argv_catalog = CommandCatalog {
            argv: false,
            ssh_targets: Vec::new(),
            scripts: BTreeMap::new(),
        };
        let no_argv_details = policy.capability_details(
            &ExecutionMode::Policy,
            &[COMMAND_TOOL],
            &[],
            &no_argv_catalog,
        );
        assert!(!no_argv_details.contains("\"working_directory_prefix\":\"crates\""));

        // Exceeding MAX_SUMMARY_BYTES truncates back to preamble + limit notice.
        let huge_rules: Vec<ToolRule> = (0..300)
            .map(|i| {
                let mut r = rule(
                    &format!("r-{i}"),
                    ActionKind::FileWrite,
                    &["write_file"],
                    Effect::Approve,
                    false,
                );
                r.path = Some(format!("dir/{}/{}", "segment".repeat(16), i));
                r
            })
            .collect();
        let huge = ActionPolicy {
            rules: huge_rules,
            ..Default::default()
        };
        let truncated = huge.capability_details(
            &ExecutionMode::Policy,
            &["write_file"],
            &[],
            &CommandCatalog::default(),
        );
        assert!(truncated.contains("Rule details exceed the summary limit."));
        assert!(truncated.len() < MAX_SUMMARY_BYTES);
    }

    #[test]
    fn capability_details_renders_exact_argv_and_compacts_short_probe_aliases() {
        let mut long_help = rule(
            "help",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        long_help.argv = Some(vec!["cargo".into(), "--help".into()]);
        long_help.exact_argv = true;

        let mut short_help = rule(
            "help-short",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        short_help.argv = Some(vec!["cargo".into(), "-h".into()]);
        short_help.exact_argv = true;

        let mut lone_short_version = rule(
            "ver-short",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        lone_short_version.argv = Some(vec!["cargo".into(), "-V".into()]);
        lone_short_version.exact_argv = true;

        let policy = ActionPolicy {
            rules: vec![long_help, short_help, lone_short_version],
            ..Default::default()
        };
        let catalog = CommandCatalog {
            argv: true,
            ssh_targets: Vec::new(),
            scripts: BTreeMap::new(),
        };
        let details =
            policy.capability_details(&ExecutionMode::Policy, &[COMMAND_TOOL], &[], &catalog);
        assert!(details.contains("\"program\":\"cargo\""));
        assert!(details.contains("\"approve_exact\":[\"--help\",\"-V\"]"));
        assert!(!details.contains("\"-h\""));
    }

    #[test]
    fn capability_details_compacts_many_command_rules_per_program() {
        let mut rules = Vec::new();
        for sub in ["stats", "fft-peaks", "pcap-summary", "decode-frame"] {
            let mut r = rule(
                &format!("sig-{sub}"),
                ActionKind::Command,
                &[COMMAND_TOOL],
                Effect::Approve,
                false,
            );
            r.argv = Some(vec!["ahi-signal".into(), sub.into()]);
            rules.push(r);
        }
        let mut help = rule(
            "sig-help",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        help.argv = Some(vec!["ahi-signal".into(), "--help".into()]);
        help.exact_argv = true;
        rules.push(help);
        let mut deny = rule(
            "sig-deny",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        deny.argv = Some(vec!["ahi-signal".into(), "export".into()]);
        rules.push(deny);

        let policy = ActionPolicy {
            rules,
            ..Default::default()
        };
        let catalog = CommandCatalog {
            argv: true,
            ssh_targets: Vec::new(),
            scripts: BTreeMap::new(),
        };
        let details =
            policy.capability_details(&ExecutionMode::Policy, &[COMMAND_TOOL], &[], &catalog);
        let program_lines: Vec<_> = details
            .lines()
            .filter(|line| line.contains("\"program\":\"ahi-signal\""))
            .collect();
        assert_eq!(program_lines.len(), 1, "{details}");
        assert!(program_lines[0].contains(
            "\"approve_prefix\":[\"stats\",\"fft-peaks\",\"pcap-summary\",\"decode-frame\"]"
        ));
        assert!(program_lines[0].contains("\"approve_exact\":[\"--help\"]"));
        assert!(program_lines[0].contains("\"deny_prefix\":[\"export\"]"));
    }
}
