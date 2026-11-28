//! Evaluate declared rules without performing effects.

use super::{path_within, ActionKind, ActionPolicy, Effect, ToolRule, Verdict};

impl ToolRule {
    fn governs(&self, tool: &str) -> bool {
        self.tools.iter().any(|t| t == tool)
    }

    fn argv_matches(&self, argv: &[String]) -> bool {
        self.argv
            .as_deref()
            .is_none_or(|prefix| argv.len() >= prefix.len() && argv[..prefix.len()] == *prefix)
    }

    pub(super) fn selects_skill(&self, selector: &str, skill: &str) -> bool {
        if let Some(scope) = selector.strip_suffix("/*") {
            return skill.split_once('/').is_some_and(|(name, _)| name == scope);
        }
        selector == skill || (self.effect == Effect::Deny && selector.eq_ignore_ascii_case(skill))
    }

    pub(super) fn selects_script(&self, skill: &str, script: &str) -> bool {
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
    pub(crate) fn advertised_tools(&self) -> Vec<String> {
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

    pub(crate) fn rule(&self, id: &str) -> Option<&ToolRule> {
        self.rules.iter().find(|rule| rule.id == id)
    }

    /// Skill selectors at least one rule could approve, in rule order.
    pub(crate) fn approved_skills(&self) -> Vec<String> {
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
    pub(crate) fn evaluate_skill(&self, name: &str) -> Verdict {
        let skill_rules = || {
            self.rules
                .iter()
                .filter(|rule| rule.action == ActionKind::Skill)
        };
        let matches = |rule: &ToolRule| {
            rule.argv
                .as_ref()
                .and_then(|argv| argv.first())
                .is_some_and(|selector| rule.selects_skill(selector, name))
        };
        if let Some(rule) = skill_rules().find(|rule| rule.effect == Effect::Deny && matches(rule))
        {
            return Verdict::Deny {
                rule_id: Some(rule.id.clone()),
            };
        }
        let approving = |rule: &&ToolRule| rule.effect == Effect::Approve && matches(rule);
        if let Some(rule) = skill_rules().find(|rule| approving(rule) && !rule.ask) {
            return Verdict::Approve {
                rule_id: rule.id.clone(),
            };
        }
        if let Some(rule) = skill_rules().find(approving) {
            return Verdict::Ask {
                rule_id: rule.id.clone(),
            };
        }
        Verdict::Deny { rule_id: None }
    }

    pub(crate) fn evaluate_skill_command(
        &self,
        skill: &str,
        script: &str,
        path: &str,
        args: &[String],
    ) -> Verdict {
        let matching = |rule: &ToolRule| {
            let deny = rule.effect == Effect::Deny;
            rule.selects_script(skill, script)
                && rule.argv_matches(args)
                && rule.path.as_deref().is_none_or(|prefix| {
                    if deny {
                        path_within(&prefix.to_lowercase(), &path.to_lowercase())
                    } else {
                        path_within(prefix, path)
                    }
                })
        };
        if let Some(rule) = self
            .rules
            .iter()
            .find(|rule| rule.effect == Effect::Deny && matching(rule))
        {
            return Verdict::Deny {
                rule_id: Some(rule.id.clone()),
            };
        }
        for ask in [false, true] {
            if let Some(rule) = self
                .rules
                .iter()
                .find(|rule| rule.effect == Effect::Approve && rule.ask == ask && matching(rule))
            {
                return if ask {
                    Verdict::Ask {
                        rule_id: rule.id.clone(),
                    }
                } else {
                    Verdict::Approve {
                        rule_id: rule.id.clone(),
                    }
                };
            }
        }
        Verdict::Deny { rule_id: None }
    }

    /// `path` is the file, directory, or working directory the call names;
    /// `argv` is empty for every tool but `run_command`.
    pub(crate) fn evaluate(&self, tool: &str, path: &str, argv: &[String]) -> Verdict {
        self.evaluate_target(tool, None, path, argv)
    }

    pub(crate) fn evaluate_ssh(&self, target: &str, path: &str, argv: &[String]) -> Verdict {
        self.evaluate_target(super::COMMAND_TOOL, Some(target), path, argv)
    }

    fn evaluate_target(
        &self,
        tool: &str,
        target: Option<&str>,
        path: &str,
        argv: &[String],
    ) -> Verdict {
        let matching = || {
            self.rules.iter().filter(move |rule| {
                rule.ssh_target.as_deref() == target
                    && rule.skill_script.is_none()
                    && rule.governs(tool)
                    && rule.argv_matches(argv)
                    && rule
                        .path
                        .as_deref()
                        .is_none_or(|prefix| path_within(prefix, path))
            })
        };
        // Deny rules match without regard to case: macOS and Windows
        // filesystems usually resolve `SRC/x` and `src/x` to the same file, and
        // canonicalization keeps the requested spelling. Approvals stay exact,
        // so a differently cased path falls through to ask or default deny.
        let folded = path.to_lowercase();
        if let Some(rule) = self.rules.iter().find(|rule| {
            rule.effect == Effect::Deny
                && rule.ssh_target.as_deref() == target
                && rule.skill_script.is_none()
                && rule.governs(tool)
                && rule.argv_matches(argv)
                && rule
                    .path
                    .as_deref()
                    .is_none_or(|prefix| path_within(&prefix.to_lowercase(), &folded))
        }) {
            return Verdict::Deny {
                rule_id: Some(rule.id.clone()),
            };
        }
        if let Some(rule) = matching().find(|rule| rule.effect == Effect::Approve && !rule.ask) {
            return Verdict::Approve {
                rule_id: rule.id.clone(),
            };
        }
        if let Some(rule) = matching().find(|rule| rule.effect == Effect::Approve) {
            return Verdict::Ask {
                rule_id: rule.id.clone(),
            };
        }
        Verdict::Deny { rule_id: None }
    }
}
