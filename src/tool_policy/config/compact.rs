//! Version 2 groups common grants. Expand into the same validator and evaluator as v1.
use super::*;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Modes {
    #[serde(rename = "version")]
    _version: u32,
    default_mode: String,
    #[serde(default)]
    modes: BTreeMap<String, Mode>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Mode {
    allow: Permissions,
    ask: Permissions,
    deny: Permissions,
    cli_tools: Vec<CliTool>,
    cli_packs: Vec<CliPackUse>,
    rules: Vec<RawRule>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CliPackUse {
    Id(String),
    Configured(CliPackRef),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(untagged)]
enum ExposeMode {
    #[default]
    Default,
    Keyword(String),
    Selected(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliPackRef {
    id: String,
    #[serde(default)]
    expose: ExposeMode,
    #[serde(default)]
    read_only_only: bool,
    #[serde(default)]
    working_dirs: Option<Vec<String>>,
    #[serde(default)]
    extra_deny: Vec<SubcommandPrefix>,
    #[serde(default)]
    ssh_target: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SubcommandPrefix {
    Single(String),
    Tokens(Vec<String>),
}

impl SubcommandPrefix {
    fn into_tokens(self) -> Vec<String> {
        match self {
            Self::Single(token) => vec![token],
            Self::Tokens(tokens) => tokens,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliTool {
    program: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default = "default_true")]
    introspect: bool,
    #[serde(default)]
    read_only: Vec<SubcommandPrefix>,
    #[serde(default)]
    ask: Vec<SubcommandPrefix>,
    #[serde(default)]
    deny: Vec<SubcommandPrefix>,
    #[serde(default = "workspace_root")]
    working_dirs: Vec<String>,
    #[serde(default)]
    toolchain_env: Vec<String>,
    #[serde(default)]
    ssh_target: Option<String>,
    #[serde(default)]
    command_sha256: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Permissions {
    tools: Vec<String>,
    files: Vec<Files>,
    workers: Vec<String>,
    local_profiles: Vec<String>,
    write_files: bool,
    skills: Vec<String>,
    skill_scripts: Vec<SkillScripts>,
    commands: Vec<Commands>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Files {
    tools: Vec<String>,
    paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SkillScripts {
    Scope(String),
    Group(ScriptGroup),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptGroup {
    skills: Vec<String>,
    scripts: Vec<String>,
    #[serde(default = "workspace_root")]
    working_dirs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Commands {
    #[serde(default)]
    ssh_target: Option<String>,
    #[serde(default)]
    programs: Vec<String>,
    #[serde(default)]
    argv_prefixes: Vec<Vec<String>>,
    #[serde(default = "workspace_root")]
    working_dirs: Vec<String>,
    #[serde(default)]
    toolchain_env: Vec<String>,
}

fn workspace_root() -> Vec<String> {
    vec![".".into()]
}

impl Modes {
    pub(super) fn compile(
        self,
        origin: &str,
        builtin: &[&str],
        packs: &CliPackCatalog,
    ) -> Result<super::CompiledPolicy> {
        let mut named = BTreeMap::new();
        let mut named_projected: BTreeMap<String, Vec<super::super::cli_packs::ProjectedCliTool>> =
            BTreeMap::new();
        for (name, mode) in self.modes {
            if !crate::util::rule_id::valid_rule_id(&name)
                || matches!(
                    name.as_str(),
                    "plan" | "trusted" | "full-access" | "read-only" | "read-write" | "policy"
                )
            {
                return Err(Error::new(format!(
                    "{origin}: invalid or reserved mode name `{name}`"
                )));
            }
            let mut rules = mode.rules;
            for (label, effect, ask, grants) in [
                ("allow", Effect::Approve, false, mode.allow),
                ("ask", Effect::Approve, true, mode.ask),
                ("deny", Effect::Deny, false, mode.deny),
            ] {
                let mut push = |action: &str, matcher: RawMatch, env| {
                    let id = format!("{label}-{}", rules.len() + 1);
                    rules.push(RawRule {
                        id,
                        action: action.into(),
                        matcher,
                        effect,
                        ask,
                        sandbox: None,
                        toolchain_env: env,
                        summary: None,
                        command_sha256: None,
                    });
                };
                for tool in grants.tools {
                    push(
                        "tool_call",
                        RawMatch {
                            tool: Some(tool),
                            ..Default::default()
                        },
                        None,
                    );
                }
                for files in grants.files {
                    if files.tools.is_empty()
                        || files.paths.is_empty()
                        || files.paths.iter().any(|p| p.trim().is_empty())
                        || files.tools.len().saturating_mul(files.paths.len()) > 1024
                    {
                        return Err(Error::new(format!("{origin}: files requires nonempty tools and paths (at most 1024 pairs)")));
                    }
                    for tool in files.tools {
                        for path in &files.paths {
                            push(
                                if WRITE_TOOLS.contains(&tool.as_str()) {
                                    "file_write"
                                } else {
                                    "tool_call"
                                },
                                RawMatch {
                                    tool: Some(tool.clone()),
                                    path: Some(path.clone()),
                                    ..Default::default()
                                },
                                None,
                            );
                        }
                    }
                }
                for profile in grants.local_profiles {
                    push(
                        "delegate",
                        RawMatch {
                            local_profile: Some(profile),
                            ..Default::default()
                        },
                        None,
                    );
                }
                if !grants.workers.is_empty() {
                    return Err(Error::new(format!(
                        "{origin}: remote worker labels are no longer supported"
                    )));
                }
                if grants.write_files {
                    push("file_write", RawMatch::default(), None);
                }
                for skill in grants.skills {
                    push(
                        "skill",
                        RawMatch {
                            skill: Some(skill),
                            ..Default::default()
                        },
                        None,
                    );
                }
                for entry in grants.skill_scripts {
                    let group = match entry {
                        SkillScripts::Group(group) => group,
                        SkillScripts::Scope(scope) => ScriptGroup {
                            skills: vec![scope],
                            scripts: vec!["scripts/**".into()],
                            working_dirs: workspace_root(),
                        },
                    };
                    let count = group
                        .skills
                        .len()
                        .saturating_mul(group.scripts.len())
                        .saturating_mul(group.working_dirs.len());
                    if !(1..=1024).contains(&count)
                        || group.working_dirs.iter().any(|p| p.trim().is_empty())
                    {
                        return Err(Error::new(format!("{origin}: skill script group requires 1–1024 skill/script/directory combinations")));
                    }
                    for skill in group.skills {
                        for script in &group.scripts {
                            for dir in &group.working_dirs {
                                push(
                                    "skill_command",
                                    RawMatch {
                                        skill: Some(skill.clone()),
                                        script: Some(script.clone()),
                                        path: Some(dir.clone()),
                                        ..Default::default()
                                    },
                                    None,
                                );
                            }
                        }
                    }
                }
                for commands in grants.commands {
                    let prefixes = match (
                        commands.programs.is_empty(),
                        commands.argv_prefixes.is_empty(),
                    ) {
                        (true, false) => commands.argv_prefixes,
                        (false, true) => commands.programs.into_iter().map(|p| vec![p]).collect(),
                        _ => {
                            return Err(Error::new(format!(
                                "{origin}: a command group needs either programs or argv_prefixes"
                            )))
                        }
                    };
                    if commands.working_dirs.is_empty()
                        || commands
                            .working_dirs
                            .iter()
                            .any(|dir| dir.trim().is_empty())
                    {
                        return Err(Error::new(format!(
                            "{origin}: working_dirs requires a nonempty list of directories"
                        )));
                    }
                    if prefixes.len().saturating_mul(commands.working_dirs.len()) > 1024 {
                        return Err(Error::new(format!(
                            "{origin}: command group exceeds 1024 prefix/directory pairs"
                        )));
                    }
                    for prefix in prefixes {
                        for dir in &commands.working_dirs {
                            push(
                                "command",
                                RawMatch {
                                    ssh_target: commands.ssh_target.clone(),
                                    argv: Some(prefix.clone()),
                                    path: Some(dir.clone()),
                                    ..Default::default()
                                },
                                Some(commands.toolchain_env.clone()),
                            );
                        }
                    }
                }
            }
            for cli in mode.cli_tools {
                compile_cli_tool(cli, origin, &mut rules)?;
            }
            let mut mode_projected = Vec::new();
            let mut seen_projected = std::collections::BTreeSet::new();
            for pack_use in mode.cli_packs {
                compile_cli_pack(
                    pack_use,
                    packs,
                    origin,
                    &mut rules,
                    &mut mode_projected,
                    &mut seen_projected,
                )?;
            }
            let policy = compile_rules(
                RawPolicy {
                    version: 1,
                    default: None,
                    rules,
                },
                &format!("{origin}: mode {name}"),
                builtin,
            )?;
            // Never project tools whose subcommand prefix is denied by this mode's compiled policy.
            mode_projected.retain(|tool| {
                let mut probe = Vec::with_capacity(1 + tool.spec.leading_literals().len());
                probe.push(tool.program.clone());
                probe.extend(tool.spec.leading_literals());
                let verdict = match tool.ssh_target.as_deref() {
                    Some(target) => policy.evaluate_ssh(target, &tool.working_dir, &probe),
                    None => policy.evaluate(COMMAND_TOOL, &tool.working_dir, &probe),
                };
                !matches!(verdict, crate::tool_policy::Verdict::Deny { .. })
            });
            named.insert(name.clone(), policy.rules);
            if !mode_projected.is_empty() {
                named_projected.insert(name, mode_projected);
            }
        }
        let rules = if self.default_mode == "plan" {
            ActionPolicy::plan().rules
        } else {
            named.get(&self.default_mode).cloned().ok_or_else(|| {
                Error::new(format!(
                    "{origin}: unknown default_mode `{}`",
                    self.default_mode
                ))
            })?
        };
        let default_projected = if self.default_mode == "plan" {
            Vec::new()
        } else {
            named_projected
                .get(&self.default_mode)
                .cloned()
                .unwrap_or_default()
        };
        Ok(super::CompiledPolicy {
            policy: ActionPolicy {
                rules,
                default_mode: Some(self.default_mode),
                named,
            },
            projected_default: default_projected,
            projected_named: named_projected,
        })
    }
}

fn compile_cli_tool(cli: CliTool, origin: &str, rules: &mut Vec<RawRule>) -> Result<()> {
    if cli.program.is_empty()
        || cli
            .program
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::new(format!(
            "{origin}: cli_tools.program must be a single non-empty token"
        )));
    }
    if cli.working_dirs.is_empty() || cli.working_dirs.iter().any(|dir| dir.trim().is_empty()) {
        return Err(Error::new(format!(
            "{origin}: cli_tools.working_dirs requires a nonempty list of directories"
        )));
    }
    if !cli.introspect && cli.read_only.is_empty() && cli.ask.is_empty() && cli.deny.is_empty() {
        return Err(Error::new(format!(
            "{origin}: cli_tools entry for `{}` must enable introspect or list read_only, ask, or deny subcommands",
            cli.program
        )));
    }

    let parse_prefixes = |items: Vec<SubcommandPrefix>, field: &str| -> Result<Vec<Vec<String>>> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let tokens = item.into_tokens();
            if tokens.is_empty()
                || tokens
                    .iter()
                    .any(|token| token.is_empty() || token.contains(char::from(0)))
            {
                return Err(Error::new(format!(
                    "{origin}: cli_tools.{field} for `{}` requires non-empty tokens",
                    cli.program
                )));
            }
            let mut argv = Vec::with_capacity(tokens.len() + 1);
            argv.push(cli.program.clone());
            argv.extend(tokens);
            out.push(argv);
        }
        Ok(out)
    };

    let summary = parse_cli_summary(
        cli.summary,
        origin,
        &format!("cli_tools.summary for `{}`", cli.program),
    )?;
    let read_only = parse_prefixes(cli.read_only, "read_only")?;
    let ask = parse_prefixes(cli.ask, "ask")?;
    let deny = parse_prefixes(cli.deny, "deny")?;

    // (label, effect, ask, exact_argv, argv)
    let mut expanded: Vec<(&'static str, Effect, bool, bool, Vec<String>)> = Vec::new();
    if cli.introspect {
        for flag in ["--help", "-h", "--version", "-V"] {
            expanded.push((
                "cli-introspect",
                Effect::Approve,
                false,
                true,
                vec![cli.program.clone(), flag.to_string()],
            ));
        }
        for prefix in &ask {
            for flag in ["--help", "-h"] {
                let mut probe = prefix.clone();
                probe.push(flag.to_string());
                expanded.push(("cli-introspect", Effect::Approve, false, true, probe));
            }
        }
    }
    for prefix in read_only {
        expanded.push(("cli-read", Effect::Approve, false, false, prefix));
    }
    for prefix in ask {
        expanded.push(("cli-ask", Effect::Approve, true, false, prefix));
    }
    for prefix in deny {
        expanded.push(("cli-deny", Effect::Deny, false, false, prefix));
    }

    if expanded.len().saturating_mul(cli.working_dirs.len()) > 1024 {
        return Err(Error::new(format!(
            "{origin}: cli_tools entry for `{}` exceeds 1024 expanded rules",
            cli.program
        )));
    }
    let env = if cli.ssh_target.is_some() && cli.toolchain_env.is_empty() {
        None
    } else {
        Some(cli.toolchain_env)
    };
    for (label, effect, ask_flag, exact_argv, argv) in expanded {
        for dir in &cli.working_dirs {
            let id = format!("{label}-{}", rules.len() + 1);
            rules.push(RawRule {
                id,
                action: "command".into(),
                matcher: RawMatch {
                    ssh_target: cli.ssh_target.clone(),
                    argv: Some(argv.clone()),
                    exact_argv,
                    path: Some(dir.clone()),
                    ..Default::default()
                },
                effect,
                ask: ask_flag,
                sandbox: None,
                toolchain_env: env.clone(),
                summary: (effect == Effect::Approve)
                    .then(|| summary.clone())
                    .flatten(),
                command_sha256: (effect == Effect::Approve)
                    .then(|| cli.command_sha256.clone())
                    .flatten(),
            });
        }
    }
    Ok(())
}

fn compile_cli_pack(
    pack_use: CliPackUse,
    packs: &CliPackCatalog,
    origin: &str,
    rules: &mut Vec<RawRule>,
    projected: &mut Vec<super::super::cli_packs::ProjectedCliTool>,
    seen_projected: &mut std::collections::BTreeSet<String>,
) -> Result<()> {
    let config = match pack_use {
        CliPackUse::Id(id) => CliPackRef {
            id,
            expose: ExposeMode::Default,
            read_only_only: false,
            working_dirs: None,
            extra_deny: Vec::new(),
            ssh_target: None,
        },
        CliPackUse::Configured(cfg) => cfg,
    };
    if !super::super::cli_packs::valid_scoped_pack_id(&config.id) {
        return Err(Error::new(format!(
            "{origin}: cli_packs id `{}` must be a scoped pack ID (`operator/<name>` or `repo/<name>`)",
            config.id
        )));
    }
    let pack = packs.get(&config.id).ok_or_else(|| {
        Error::new(format!(
            "{origin}: cli_packs references unknown or invalid pack `{}` (expected a valid manifest under operator `<config>/clis/` or repo `.ahi/clis/`)",
            config.id
        ))
    })?;
    if config.ssh_target.is_some() && pack.command_sha256.is_some() {
        return Err(Error::new(format!(
            "{origin}: cli_packs `{}` cannot bind ssh_target when manifest pins command_sha256",
            config.id
        )));
    }
    let working_dirs = match config.working_dirs {
        None => pack.working_dirs.clone(),
        Some(requested) => {
            if requested.is_empty()
                || requested
                    .iter()
                    .any(|dir| dir.trim().is_empty() || !pack.allows_working_dir(dir))
            {
                return Err(Error::new(format!(
                    "{origin}: cli_packs `{}` working_dirs may only narrow the manifest's allowed directories",
                    config.id
                )));
            }
            requested
        }
    };
    let mut deny: Vec<SubcommandPrefix> = pack
        .deny
        .iter()
        .cloned()
        .map(SubcommandPrefix::Tokens)
        .collect();
    deny.extend(config.extra_deny);
    let ask = if config.read_only_only {
        Vec::new()
    } else {
        pack.ask
            .iter()
            .cloned()
            .map(SubcommandPrefix::Tokens)
            .collect()
    };
    let cli = CliTool {
        program: pack.program.clone(),
        summary: pack.summary.clone(),
        introspect: pack.introspect,
        read_only: pack
            .read_only
            .iter()
            .cloned()
            .map(SubcommandPrefix::Tokens)
            .collect(),
        ask,
        deny,
        working_dirs,
        toolchain_env: if config.ssh_target.is_some() {
            Vec::new()
        } else {
            pack.toolchain_env.clone()
        },
        ssh_target: config.ssh_target.clone(),
        command_sha256: pack.command_sha256.clone(),
    };
    let primary_dir =
        normalize_relative_path(cli.working_dirs.first().map(String::as_str).unwrap_or("."))
            .unwrap_or_default();
    compile_cli_tool(cli, origin, rules)?;

    let selected_tools: Vec<&super::super::cli_packs::ProjectedToolSpec> = match &config.expose {
        ExposeMode::Default => Vec::new(),
        ExposeMode::Keyword(kw) if kw == "command" => Vec::new(),
        ExposeMode::Keyword(kw) if kw == "tools" => {
            if pack.tools.is_empty() {
                return Err(Error::new(format!(
                    "{origin}: cli_packs `{}` requested `expose: tools` but manifest declares no `tools`",
                    config.id
                )));
            }
            pack.tools.iter().collect()
        }
        ExposeMode::Keyword(other) => {
            return Err(Error::new(format!(
                "{origin}: cli_packs `{}` has invalid expose `{other}` (expected `command`, `tools`, or a list of tool names)",
                config.id
            )));
        }
        ExposeMode::Selected(names) => {
            if names.is_empty() {
                return Err(Error::new(format!(
                    "{origin}: cli_packs `{}` expose list must not be empty",
                    config.id
                )));
            }
            let mut picks = Vec::with_capacity(names.len());
            for want in names {
                let spec = pack.tools.iter().find(|t| t.name == *want).ok_or_else(|| {
                    Error::new(format!(
                        "{origin}: cli_packs `{}` expose references unknown tool `{want}`",
                        config.id
                    ))
                })?;
                picks.push(spec);
            }
            picks
        }
    };
    for spec in selected_tools {
        if config.read_only_only && spec.effect == super::super::cli_packs::ToolEffectHint::Mutate {
            continue;
        }
        if !seen_projected.insert(spec.name.clone()) {
            return Err(Error::new(format!(
                "{origin}: duplicate projected tool name `{}` across cli_packs in the same mode",
                spec.name
            )));
        }
        projected.push(super::super::cli_packs::ProjectedCliTool {
            pack_id: config.id.clone(),
            program: pack.program.clone(),
            working_dir: primary_dir.clone(),
            ssh_target: config.ssh_target.clone(),
            output_protocol: pack.output_protocol,
            spec: spec.clone(),
        });
    }
    Ok(())
}
