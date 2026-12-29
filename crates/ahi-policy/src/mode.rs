//! Per-turn execution modes independent of workspace trust and presentation.

use serde::{Deserialize, Serialize};

use super::{ActionKind, ActionPolicy, BuiltinTool, Effect, ToolRule};

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    #[default]
    Policy,
    #[serde(rename = "plan", alias = "read-only")]
    ReadOnly,
    #[serde(rename = "trusted", alias = "read-write")]
    ReadWrite,
    /// Trusted, plus file tools on absolute host paths. Built in, never the
    /// startup default, never remembered, never cycled into.
    #[serde(rename = "full-access")]
    FullAccess,
    #[serde(untagged)]
    Named(String),
}

impl ExecutionMode {
    pub fn label(&self) -> &str {
        match self {
            Self::Policy => "Policy",
            Self::ReadOnly => "Plan",
            Self::ReadWrite => "Trusted",
            Self::FullAccess => "Full Access",
            Self::Named(name) => name,
        }
    }

    /// Whether file tools may name absolute paths outside the working
    /// directory. Only Full Access does; every other mode keeps the
    /// workspace-relative contract.
    pub fn host_paths(&self) -> bool {
        matches!(self, Self::FullAccess)
    }

    pub fn allows(&self, tool: &str) -> bool {
        self != &Self::ReadOnly
            || BuiltinTool::parse(tool).is_some_and(BuiltinTool::allowed_in_plan)
    }
}

impl ActionPolicy {
    pub fn plan() -> Self {
        let mut policy = Self::trusted();
        policy
            .rules
            .retain(|r| r.tools.iter().all(|t| ExecutionMode::ReadOnly.allows(t)));
        policy
    }

    /// Explicit interactive trust grants ordinary tools without an argv prefix.
    pub fn trusted() -> Self {
        let mut rules = Vec::new();
        for tool in BuiltinTool::ALL {
            if tool == BuiltinTool::LoadSkill {
                continue;
            }
            let name = tool.as_str();
            rules.push(ToolRule {
                id: format!("trusted-{name}"),
                action: tool.default_action(),
                tools: vec![name.into()],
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
            });
        }
        for scope in ["operator", "repo"] {
            rules.push(ToolRule {
                id: format!("trusted-{scope}-skills"),
                action: ActionKind::Skill,
                tools: vec!["load_skill".into()],
                path: None,
                argv: Some(vec![format!("{scope}/*")]),
                exact_argv: false,
                summary: None,
                command_sha256: None,
                ssh_target: None,
                skill_script: None,
                toolchain_env: Vec::new(),
                effect: Effect::Approve,
                ask: false,
            });
            rules.push(ToolRule {
                id: format!("trusted-{scope}-skill-scripts"),
                action: ActionKind::SkillCommand,
                tools: vec!["run_command".into()],
                path: None,
                argv: None,
                exact_argv: false,
                summary: None,
                command_sha256: None,
                ssh_target: None,
                skill_script: Some((format!("{scope}/*"), "scripts/**".into())),
                toolchain_env: Vec::new(),
                effect: Effect::Approve,
                ask: false,
            });
        }
        Self {
            rules,
            ..Self::default()
        }
    }

    pub fn from_installed_mode(
        installed: Option<Self>,
        mode: &ExecutionMode,
    ) -> Result<Self, String> {
        match mode {
            ExecutionMode::ReadOnly => Ok(Self::plan()),
            ExecutionMode::ReadWrite | ExecutionMode::FullAccess => {
                let mut policy = Self::trusted();
                if let Some(installed) = installed {
                    policy.named = installed.named;
                }
                Ok(policy)
            }
            ExecutionMode::Policy => Ok(installed.unwrap_or_default()),
            ExecutionMode::Named(_) => installed
                .ok_or_else(|| "workspace modes file missing".to_string())?
                .select_named(mode),
        }
    }

    pub fn select_named(mut self, mode: &ExecutionMode) -> Result<Self, String> {
        if let ExecutionMode::Named(name) = mode {
            self.rules = self
                .named
                .remove(name)
                .ok_or_else(|| format!("workspace mode `{name}` is unavailable"))?;
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_access_is_a_distinct_built_in_mode_on_the_wire() {
        let mode: ExecutionMode =
            serde_json::from_value(serde_json::Value::String("full-access".into())).unwrap();
        assert_eq!(mode, ExecutionMode::FullAccess);
        assert_eq!(mode.label(), "Full Access");
        assert!(mode.host_paths());
        assert!(!ExecutionMode::ReadWrite.host_paths());
        assert!(!ExecutionMode::ReadOnly.host_paths());
        assert!(!ExecutionMode::Policy.host_paths());
        assert!(!ExecutionMode::Named("custom".into()).host_paths());
        assert_eq!(
            serde_json::to_value(&mode).unwrap(),
            serde_json::Value::String("full-access".into())
        );
        for legacy in ["read-write", "trusted"] {
            let mode: ExecutionMode =
                serde_json::from_value(serde_json::Value::String(legacy.into())).unwrap();
            assert_eq!(mode, ExecutionMode::ReadWrite, "{legacy}");
        }
    }

    #[test]
    fn execution_mode_labels_and_plan_filtering_match_contract() {
        assert_eq!(ExecutionMode::Policy.label(), "Policy");
        assert_eq!(ExecutionMode::ReadOnly.label(), "Plan");
        assert_eq!(ExecutionMode::ReadWrite.label(), "Trusted");
        assert_eq!(ExecutionMode::Named("ci".into()).label(), "ci");

        assert!(ExecutionMode::ReadOnly.allows("read_file"));
        assert!(ExecutionMode::ReadOnly.allows("load_skill"));
        assert!(!ExecutionMode::ReadOnly.allows("write_file"));
        assert!(!ExecutionMode::ReadOnly.allows("run_command"));
        assert!(!ExecutionMode::ReadOnly.allows("unknown_tool"));
        assert!(ExecutionMode::ReadWrite.allows("write_file"));
        assert!(ExecutionMode::Policy.allows("run_command"));
    }

    #[test]
    fn plan_trusted_and_named_modes_construct_expected_policies() {
        let plan = ActionPolicy::plan();
        assert!(plan.advertised_tools().contains(&"read_file".to_string()));
        assert!(!plan.advertised_tools().contains(&"write_file".to_string()));
        assert!(!plan.advertised_tools().contains(&"run_command".to_string()));

        let trusted = ActionPolicy::trusted();
        assert!(trusted
            .advertised_tools()
            .contains(&"write_file".to_string()));
        assert!(trusted
            .advertised_tools()
            .contains(&"run_command".to_string()));
        assert!(trusted
            .approved_skills()
            .contains(&"operator/*".to_string()));
        assert!(trusted.approved_skills().contains(&"repo/*".to_string()));
        assert!(trusted.rule("trusted-load_skill").is_none());

        let mut installed = ActionPolicy::default();
        installed.named.insert("review".into(), plan.rules.clone());

        let from_rw =
            ActionPolicy::from_installed_mode(Some(installed.clone()), &ExecutionMode::ReadWrite)
                .unwrap();
        assert!(from_rw.named.contains_key("review"));
        assert!(from_rw
            .advertised_tools()
            .contains(&"write_file".to_string()));

        let from_plan = ActionPolicy::from_installed_mode(None, &ExecutionMode::ReadOnly).unwrap();
        assert!(!from_plan
            .advertised_tools()
            .contains(&"write_file".to_string()));

        let from_policy =
            ActionPolicy::from_installed_mode(Some(installed.clone()), &ExecutionMode::Policy)
                .unwrap();
        assert!(from_policy.rules.is_empty());
        assert!(from_policy.named.contains_key("review"));

        let named_ok = ActionPolicy::from_installed_mode(
            Some(installed),
            &ExecutionMode::Named("review".into()),
        )
        .unwrap();
        assert_eq!(named_ok.rules, plan.rules);

        assert!(
            ActionPolicy::from_installed_mode(None, &ExecutionMode::Named("review".into()))
                .is_err()
        );
        assert!(ActionPolicy::default()
            .select_named(&ExecutionMode::Named("missing".into()))
            .is_err());
    }
}
