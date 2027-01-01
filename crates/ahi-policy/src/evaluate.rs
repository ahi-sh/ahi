//! Evaluate declared rules without performing effects.

use super::{path_within, ActionKind, ActionPolicy, Effect, ToolRule, Verdict, COMMAND_TOOL};

fn path_within_case_insensitive(prefix: &str, path: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.is_ascii() && path.is_ascii() {
        if path.len() < prefix.len() {
            return false;
        }
        let (head, rest) = path.as_bytes().split_at(prefix.len());
        head.eq_ignore_ascii_case(prefix.as_bytes()) && (rest.is_empty() || rest[0] == b'/')
    } else {
        path_within(&prefix.to_lowercase(), &path.to_lowercase())
    }
}

impl ToolRule {
    fn governs(&self, tool: &str) -> bool {
        self.tools.iter().any(|t| t == tool)
    }

    fn argv_matches(&self, argv: &[String]) -> bool {
        self.argv.as_deref().is_none_or(|prefix| {
            if self.exact_argv {
                argv == prefix
            } else {
                argv.len() >= prefix.len() && argv[..prefix.len()] == *prefix
            }
        })
    }

    pub fn selects_skill(&self, selector: &str, skill: &str) -> bool {
        if let Some(scope) = selector.strip_suffix("/*") {
            return skill.split_once('/').is_some_and(|(name, _)| name == scope);
        }
        selector == skill || (self.effect == Effect::Deny && selector.eq_ignore_ascii_case(skill))
    }

    pub fn selects_script(&self, skill: &str, script: &str) -> bool {
        self.skill_script.as_ref().is_some_and(|(id, path)| {
            self.selects_skill(id, skill)
                && (path == "scripts/**"
                    || path == script
                    || (self.effect == Effect::Deny && path.eq_ignore_ascii_case(script)))
        })
    }
}

impl ActionPolicy {
    /// Builtin tools that at least one rule could approve, in rule order.
    pub fn advertised_tools(&self) -> Vec<String> {
        let mut tools: Vec<String> = Vec::new();
        for rule in &self.rules {
            if rule.effect == Effect::Approve {
                for tool in &rule.tools {
                    if !tools.contains(tool) {
                        tools.push(tool.clone());
                    }
                }
            }
        }
        tools
    }

    pub fn rule(&self, id: &str) -> Option<&ToolRule> {
        self.rules.iter().find(|rule| rule.id == id)
    }

    /// Skill selectors at least one rule could approve, in rule order.
    pub fn approved_skills(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for rule in &self.rules {
            if rule.action == ActionKind::Skill && rule.effect == Effect::Approve {
                if let Some(name) = rule.argv.as_ref().and_then(|argv| argv.first()) {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
        }
        names
    }

    /// The verdict for loading the skill called `name`: a deny rule matches
    /// without regard to case (`Deploy` is `deploy` to a deny), an approval
    /// only exactly, and a name no rule approves is denied.
    pub fn evaluate_skill(&self, name: &str) -> Verdict {
        let mut first_approve: Option<&str> = None;
        let mut first_ask: Option<&str> = None;
        for rule in &self.rules {
            if rule.action != ActionKind::Skill {
                continue;
            }
            let Some(selector) = rule.argv.as_ref().and_then(|argv| argv.first()) else {
                continue;
            };
            match rule.effect {
                Effect::Deny => {
                    if rule.selects_skill(selector, name) {
                        return Verdict::Deny {
                            rule_id: Some(rule.id.clone()),
                        };
                    }
                }
                Effect::Approve => {
                    if !rule.ask && first_approve.is_some() {
                        continue;
                    }
                    if rule.ask && (first_approve.is_some() || first_ask.is_some()) {
                        continue;
                    }
                    if rule.selects_skill(selector, name) {
                        if !rule.ask {
                            first_approve = Some(rule.id.as_str());
                        } else if first_ask.is_none() {
                            first_ask = Some(rule.id.as_str());
                        }
                    }
                }
            }
        }
        if let Some(id) = first_approve {
            Verdict::Approve {
                rule_id: id.to_owned(),
            }
        } else if let Some(id) = first_ask {
            Verdict::Ask {
                rule_id: id.to_owned(),
            }
        } else {
            Verdict::Deny { rule_id: None }
        }
    }

    pub fn evaluate_skill_command(
        &self,
        skill: &str,
        script: &str,
        path: &str,
        args: &[String],
    ) -> Verdict {
        let mut first_approve: Option<&str> = None;
        let mut first_ask: Option<&str> = None;
        for rule in &self.rules {
            if !rule.selects_script(skill, script) || !rule.argv_matches(args) {
                continue;
            }
            match rule.effect {
                Effect::Deny => {
                    if rule
                        .path
                        .as_deref()
                        .is_none_or(|prefix| path_within_case_insensitive(prefix, path))
                    {
                        return Verdict::Deny {
                            rule_id: Some(rule.id.clone()),
                        };
                    }
                }
                Effect::Approve => {
                    if !rule.ask && first_approve.is_some() {
                        continue;
                    }
                    if rule.ask && (first_approve.is_some() || first_ask.is_some()) {
                        continue;
                    }
                    if rule
                        .path
                        .as_deref()
                        .is_none_or(|prefix| path_within(prefix, path))
                    {
                        if !rule.ask {
                            first_approve = Some(rule.id.as_str());
                        } else if first_ask.is_none() {
                            first_ask = Some(rule.id.as_str());
                        }
                    }
                }
            }
        }
        if let Some(id) = first_approve {
            Verdict::Approve {
                rule_id: id.to_owned(),
            }
        } else if let Some(id) = first_ask {
            Verdict::Ask {
                rule_id: id.to_owned(),
            }
        } else {
            Verdict::Deny { rule_id: None }
        }
    }

    /// `path` is the file, directory, or working directory the call names;
    /// `argv` is empty for every tool but `run_command`.
    pub fn evaluate(&self, tool: &str, path: &str, argv: &[String]) -> Verdict {
        self.evaluate_target(tool, None, path, argv)
    }

    pub fn evaluate_ssh(&self, target: &str, path: &str, argv: &[String]) -> Verdict {
        self.evaluate_target(COMMAND_TOOL, Some(target), path, argv)
    }

    fn evaluate_target(
        &self,
        tool: &str,
        target: Option<&str>,
        path: &str,
        argv: &[String],
    ) -> Verdict {
        let mut first_approve: Option<&str> = None;
        let mut first_ask: Option<&str> = None;
        for rule in &self.rules {
            if rule.ssh_target.as_deref() != target
                || rule.skill_script.is_some()
                || !rule.governs(tool)
                || !rule.argv_matches(argv)
            {
                continue;
            }
            match rule.effect {
                Effect::Deny => {
                    if rule
                        .path
                        .as_deref()
                        .is_none_or(|prefix| path_within_case_insensitive(prefix, path))
                    {
                        return Verdict::Deny {
                            rule_id: Some(rule.id.clone()),
                        };
                    }
                }
                Effect::Approve => {
                    if !rule.ask && first_approve.is_some() {
                        continue;
                    }
                    if rule.ask && (first_approve.is_some() || first_ask.is_some()) {
                        continue;
                    }
                    if rule
                        .path
                        .as_deref()
                        .is_none_or(|prefix| path_within(prefix, path))
                    {
                        if !rule.ask {
                            first_approve = Some(rule.id.as_str());
                        } else if first_ask.is_none() {
                            first_ask = Some(rule.id.as_str());
                        }
                    }
                }
            }
        }
        if let Some(id) = first_approve {
            Verdict::Approve {
                rule_id: id.to_owned(),
            }
        } else if let Some(id) = first_ask {
            Verdict::Ask {
                rule_id: id.to_owned(),
            }
        } else {
            Verdict::Deny { rule_id: None }
        }
    }

    /// Evaluate a multi-path tool call (such as `edit_files` or multi-path
    /// `git_inspect`). Every path is evaluated independently and combined with
    /// strict security precedence: any `Deny` dominates `Ask`, which dominates
    /// `Approve`. A batch is approved only when every path is approved.
    pub fn evaluate_paths(&self, tool: &str, paths: &[&str], argv: &[String]) -> Verdict {
        if paths.is_empty() {
            return self.evaluate(tool, "", argv);
        }
        let mut first_ask: Option<Verdict> = None;
        let mut first_approve: Option<Verdict> = None;
        for &path in paths {
            match self.evaluate(tool, path, argv) {
                deny @ Verdict::Deny { .. } => return deny,
                ask @ Verdict::Ask { .. } => {
                    if first_ask.is_none() {
                        first_ask = Some(ask);
                    }
                }
                approve @ Verdict::Approve { .. } => {
                    if first_approve.is_none() {
                        first_approve = Some(approve);
                    }
                }
            }
        }
        if let Some(ask) = first_ask {
            ask
        } else if let Some(approve) = first_approve {
            approve
        } else {
            Verdict::Deny { rule_id: None }
        }
    }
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
    fn evaluate_enforces_deny_over_approve_over_ask_and_case_folds_deny_paths() {
        let mut ask_write = rule(
            "ask-src",
            ActionKind::FileWrite,
            &["write_file"],
            Effect::Approve,
            true,
        );
        ask_write.path = Some("src".into());
        let mut approve_sub = rule(
            "ok-sub",
            ActionKind::FileWrite,
            &["write_file"],
            Effect::Approve,
            false,
        );
        approve_sub.path = Some("src/app".into());
        let mut deny_secret = rule(
            "deny-secret",
            ActionKind::FileWrite,
            &["write_file"],
            Effect::Deny,
            false,
        );
        deny_secret.path = Some("src/app/Secrets".into());

        let policy = ActionPolicy {
            rules: vec![ask_write, approve_sub, deny_secret],
            ..Default::default()
        };

        assert_eq!(policy.advertised_tools(), vec!["write_file"]);
        assert_eq!(policy.rule("ok-sub").map(|r| r.id.as_str()), Some("ok-sub"));
        assert!(policy.rule("missing").is_none());

        // Approve beats Ask when both match.
        assert_eq!(
            policy.evaluate("write_file", "src/app/main.rs", &[]),
            Verdict::Approve {
                rule_id: "ok-sub".into()
            }
        );
        // Only Ask matches outside src/app.
        assert_eq!(
            policy.evaluate("write_file", "src/other.rs", &[]),
            Verdict::Ask {
                rule_id: "ask-src".into()
            }
        );
        // Deny beats Approve even under different ASCII casing.
        assert_eq!(
            policy.evaluate("write_file", "SRC/APP/secrets/key.pem", &[]),
            Verdict::Deny {
                rule_id: Some("deny-secret".into())
            }
        );
        // Unmatched path or tool defaults to Deny { rule_id: None }.
        assert_eq!(
            policy.evaluate("write_file", "docs/readme.md", &[]),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate("read_file", "src/app/main.rs", &[]),
            Verdict::Deny { rule_id: None }
        );
    }

    #[test]
    fn evaluate_command_and_ssh_isolate_targets_and_match_exact_argv_prefix() {
        let mut local_cmd = rule(
            "local-cargo",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        local_cmd.argv = Some(vec!["cargo".into(), "test".into()]);
        local_cmd.path = Some("crates".into());

        let mut ssh_cmd = rule(
            "ssh-status",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            true,
        );
        ssh_cmd.ssh_target = Some("prod".into());
        ssh_cmd.argv = Some(vec!["git".into(), "status".into()]);

        let mut ssh_deny = rule(
            "ssh-deny",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        ssh_deny.ssh_target = Some("prod".into());
        ssh_deny.argv = Some(vec!["git".into(), "status".into(), "--ignored".into()]);

        let policy = ActionPolicy {
            rules: vec![local_cmd, ssh_cmd, ssh_deny],
            ..Default::default()
        };

        assert_eq!(
            policy.evaluate(
                COMMAND_TOOL,
                "crates/ahi-policy",
                &["cargo".into(), "test".into(), "--locked".into()]
            ),
            Verdict::Approve {
                rule_id: "local-cargo".into()
            }
        );
        // Shorter argv does not match longer prefix.
        assert_eq!(
            policy.evaluate(COMMAND_TOOL, "crates/ahi-policy", &["cargo".into()]),
            Verdict::Deny { rule_id: None }
        );
        // Local rule never authorizes SSH target, and SSH rule never authorizes local.
        assert_eq!(
            policy.evaluate_ssh("prod", "", &["cargo".into(), "test".into()]),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate(COMMAND_TOOL, "", &["git".into(), "status".into()]),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate_ssh("prod", "", &["git".into(), "status".into()]),
            Verdict::Ask {
                rule_id: "ssh-status".into()
            }
        );
        assert_eq!(
            policy.evaluate_ssh(
                "prod",
                "",
                &["git".into(), "status".into(), "--ignored".into()]
            ),
            Verdict::Deny {
                rule_id: Some("ssh-deny".into())
            }
        );
        assert_eq!(
            policy.evaluate_ssh("staging", "", &["git".into(), "status".into()]),
            Verdict::Deny { rule_id: None }
        );
    }

    #[test]
    fn exact_argv_matches_only_the_exact_token_sequence() {
        let mut help_rule = rule(
            "mysql-short-help",
            ActionKind::Command,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        help_rule.argv = Some(vec!["mysql".into(), "-h".into()]);
        help_rule.exact_argv = true;

        let mut ssh_help = rule(
            "ssh-help",
            ActionKind::SshCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        ssh_help.ssh_target = Some("prod".into());
        ssh_help.argv = Some(vec!["opsctl".into(), "--help".into()]);
        ssh_help.exact_argv = true;

        let policy = ActionPolicy {
            rules: vec![help_rule, ssh_help],
            ..Default::default()
        };

        assert_eq!(
            policy.evaluate(COMMAND_TOOL, "", &["mysql".into(), "-h".into()]),
            Verdict::Approve {
                rule_id: "mysql-short-help".into()
            }
        );
        assert_eq!(
            policy.evaluate(
                COMMAND_TOOL,
                "",
                &[
                    "mysql".into(),
                    "-h".into(),
                    "prod.db".into(),
                    "-e".into(),
                    "DROP TABLE users".into()
                ]
            ),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate(COMMAND_TOOL, "", &["mysql".into()]),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate_ssh("prod", "", &["opsctl".into(), "--help".into()]),
            Verdict::Approve {
                rule_id: "ssh-help".into()
            }
        );
        assert_eq!(
            policy.evaluate_ssh(
                "prod",
                "",
                &["opsctl".into(), "--help".into(), "destroy".into()]
            ),
            Verdict::Deny { rule_id: None }
        );
    }

    #[test]
    fn evaluate_skill_and_skill_command_enforce_selectors_and_case_folded_denies() {
        let mut ask_scope = rule(
            "ask-repo-skills",
            ActionKind::Skill,
            &["load_skill"],
            Effect::Approve,
            true,
        );
        ask_scope.argv = Some(vec!["repo/*".into()]);

        let mut ok_exact = rule(
            "ok-lint",
            ActionKind::Skill,
            &["load_skill"],
            Effect::Approve,
            false,
        );
        ok_exact.argv = Some(vec!["repo/lint".into()]);

        let mut deny_deploy = rule(
            "deny-deploy",
            ActionKind::Skill,
            &["load_skill"],
            Effect::Deny,
            false,
        );
        deny_deploy.argv = Some(vec!["repo/deploy".into()]);

        let mut ok_script = rule(
            "ok-script",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            false,
        );
        ok_script.skill_script = Some(("repo/*".into(), "scripts/**".into()));
        ok_script.path = Some("work".into());

        let mut ask_script = rule(
            "ask-script",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Approve,
            true,
        );
        ask_script.skill_script = Some(("operator/ops".into(), "scripts/check.py".into()));
        ask_script.argv = Some(vec!["--dry-run".into()]);

        let mut deny_script = rule(
            "deny-script",
            ActionKind::SkillCommand,
            &[COMMAND_TOOL],
            Effect::Deny,
            false,
        );
        deny_script.skill_script = Some(("repo/lint".into(), "scripts/Danger.sh".into()));
        deny_script.path = Some("work/Prod".into());

        let policy = ActionPolicy {
            rules: vec![
                ask_scope,
                ok_exact,
                deny_deploy,
                ok_script,
                ask_script,
                deny_script,
            ],
            ..Default::default()
        };

        assert_eq!(policy.approved_skills(), vec!["repo/*", "repo/lint"]);
        assert_eq!(
            policy.evaluate_skill("repo/lint"),
            Verdict::Approve {
                rule_id: "ok-lint".into()
            }
        );
        // Exact approve is case-sensitive; wildcard repo/* still catches repo/Lint as Ask.
        assert_eq!(
            policy.evaluate_skill("repo/Lint"),
            Verdict::Ask {
                rule_id: "ask-repo-skills".into()
            }
        );
        // Deny matches case-insensitively.
        assert_eq!(
            policy.evaluate_skill("REPO/DEPLOY"),
            Verdict::Deny {
                rule_id: Some("deny-deploy".into())
            }
        );
        assert_eq!(
            policy.evaluate_skill("other/tool"),
            Verdict::Deny { rule_id: None }
        );

        // Skill commands: glob approval, exact ask with argv prefix, and case-folded deny.
        assert_eq!(
            policy.evaluate_skill_command("repo/lint", "scripts/check.sh", "work/sub", &[]),
            Verdict::Approve {
                rule_id: "ok-script".into()
            }
        );
        assert_eq!(
            policy.evaluate_skill_command("repo/lint", "scripts/danger.sh", "work/prod/a", &[]),
            Verdict::Deny {
                rule_id: Some("deny-script".into())
            }
        );
        assert_eq!(
            policy.evaluate_skill_command(
                "operator/ops",
                "scripts/check.py",
                "",
                &["--dry-run".into(), "--verbose".into()]
            ),
            Verdict::Ask {
                rule_id: "ask-script".into()
            }
        );
        assert_eq!(
            policy.evaluate_skill_command("operator/ops", "scripts/check.py", "", &[]),
            Verdict::Deny { rule_id: None }
        );
        // SkillCommand rule must not leak into ordinary evaluate().
        assert_eq!(
            policy.evaluate(COMMAND_TOOL, "work", &[]),
            Verdict::Deny { rule_id: None }
        );
    }

    #[test]
    fn evaluate_paths_enforces_strict_deny_over_ask_over_approve_across_batch() {
        let mut ok_src = rule(
            "ok-src",
            ActionKind::ToolCall,
            &["git_inspect"],
            Effect::Approve,
            false,
        );
        ok_src.path = Some("src".into());
        let mut ask_docs = rule(
            "ask-docs",
            ActionKind::ToolCall,
            &["git_inspect"],
            Effect::Approve,
            true,
        );
        ask_docs.path = Some("docs".into());
        let mut deny_secret = rule(
            "deny-secret",
            ActionKind::ToolCall,
            &["git_inspect"],
            Effect::Deny,
            false,
        );
        deny_secret.path = Some("src/secrets".into());

        let policy = ActionPolicy {
            rules: vec![ok_src, ask_docs, deny_secret],
            default_mode: None,
            named: std::collections::BTreeMap::new(),
        };

        assert_eq!(
            policy.evaluate_paths("git_inspect", &["src/a.rs", "src/b.rs"], &[]),
            Verdict::Approve {
                rule_id: "ok-src".into()
            }
        );
        assert_eq!(
            policy.evaluate_paths("git_inspect", &["src/a.rs", "docs/spec.md"], &[]),
            Verdict::Ask {
                rule_id: "ask-docs".into()
            }
        );
        assert_eq!(
            policy.evaluate_paths(
                "git_inspect",
                &["src/a.rs", "docs/spec.md", "src/SECRETS/key.pem"],
                &[]
            ),
            Verdict::Deny {
                rule_id: Some("deny-secret".into())
            }
        );
    }
}
