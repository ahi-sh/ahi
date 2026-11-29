use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};

use super::{ActionKind, ActionPolicy, Effect, ExecutionMode, ToolRule, Verdict};

const MAX_SUMMARY_BYTES: usize = 32 * 1024;

#[derive(Default)]
pub(crate) struct CommandCatalog {
    pub(crate) argv: bool,
    pub(crate) ssh_targets: Vec<String>,
    pub(crate) scripts: BTreeMap<String, Vec<ScriptCall>>,
}

#[derive(Serialize)]
pub(crate) struct ScriptCall {
    script: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
}

impl ActionPolicy {
    pub(crate) fn ssh_targets(&self) -> Vec<String> {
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

    pub(crate) fn command_catalog<'a>(
        &self,
        skills: impl Iterator<Item = &'a crate::skills::Skill>,
    ) -> CommandCatalog {
        let argv = self.rules.iter().any(|rule| {
            rule.action == ActionKind::Command
                && rule.effect == Effect::Approve
                && !matches!(
                    self.evaluate(
                        super::COMMAND_TOOL,
                        rule.path.as_deref().unwrap_or(""),
                        rule.argv.as_deref().unwrap_or_default()
                    ),
                    Verdict::Deny { .. }
                )
        });
        let mut scripts = BTreeMap::new();
        for skill in skills {
            let id = skill.id();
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
            for script in crate::skills::runnable_scripts(skill) {
                // Denies cover prefixes. If a rule's own minimum arguments and
                // directory are denied, every extension of that call is denied too.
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

    pub(crate) fn capability_details(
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
        if advertised
            .iter()
            .any(|name| matches!(*name, "write_file" | "edit_file" | "edit_lines"))
        {
            details.push_str(&format!(
                "\nFile writes exclude protected names {}, Git metadata, skill roots and ahi state.",
                json!(crate::tools::PROTECTED),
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
        if advertised.contains(&super::DELEGATE_TOOL) {
            details.push_str(
                "\nDelegation requires a configured connector or an authorized local profile.",
            );
        }
        let preamble_length = details.len();
        for rule in &self.rules {
            let tools: Vec<_> = rule
                .tools
                .iter()
                .map(String::as_str)
                .filter(|tool| advertised.contains(tool))
                .collect();
            if tools.is_empty() || !rule_visible(rule, visible_skills, commands) {
                continue;
            }
            let line = describe_rule(rule, &tools).to_string();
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
