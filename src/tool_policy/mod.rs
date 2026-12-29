//! Application-side `ahi.modes.yaml` / `ahi.tools.yaml` loading, workspace
//! resolution, and shipped policy examples.
//!
//! Pure policy evaluation, execution modes, scoped session grants, and
//! `AuthorizedCall` capability tokens live in the `ahi-policy` workspace crate.

mod cli_catalog;
pub(crate) mod cli_packs;
mod config;
pub(crate) mod examples;

pub(crate) use cli_catalog::{cli_catalog_summary, doctor_cli_summary};
pub(crate) use cli_packs::{CliPackCatalog, ProjectedCliTool};

pub(crate) use ahi_policy::{
    grants, normalize_host_path, normalize_relative_path, path_within, ActionKind, ActionPolicy,
    AuthorizedCall, CommandCatalog, Effect, ExecutionMode, ToolRule, Verdict, BUILTIN,
    COMMAND_TOOL, DELEGATE_TOOL, FILE_NAME, LEGACY_FILE_NAME, PROTECTED, RETIRED_FILE_NAME,
    SKILL_TOOL, WRITE_TOOLS,
};

pub(crate) use config::{
    load, load_compiled_file_with_config_dir, load_compiled_with_config_dir, load_file,
    load_file_with_config_dir,
};
#[cfg(test)]
pub(crate) use config::{parse, parse_compiled_with_packs, parse_with_packs};

use std::path::Path;

pub(crate) const WORKSPACE_DELEGATION_SELECTOR: &str = "local:workspace";

pub(crate) fn workspace_file(root: &Path) -> std::path::PathBuf {
    let primary = root.join(FILE_NAME);
    if primary.symlink_metadata().is_err() && root.join(LEGACY_FILE_NAME).symlink_metadata().is_ok()
    {
        root.join(LEGACY_FILE_NAME)
    } else {
        primary
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedPolicy {
    pub(crate) policy: ActionPolicy,
    pub(crate) projected_tools: Vec<ProjectedCliTool>,
}

pub(crate) fn resolve_policy(
    directory: &Path,
    explicit: Option<&Path>,
    mode: &ExecutionMode,
) -> crate::error::Result<ActionPolicy> {
    resolve_policy_with_config_dir(directory, None, explicit, mode)
}

pub(crate) fn resolve_policy_with_config_dir(
    directory: &Path,
    config_dir: Option<&Path>,
    explicit: Option<&Path>,
    mode: &ExecutionMode,
) -> crate::error::Result<ActionPolicy> {
    Ok(resolve_policy_bundle_with_config_dir(directory, config_dir, explicit, mode)?.policy)
}

pub(crate) fn resolve_policy_bundle_with_config_dir(
    directory: &Path,
    config_dir: Option<&Path>,
    explicit: Option<&Path>,
    mode: &ExecutionMode,
) -> crate::error::Result<ResolvedPolicy> {
    let compiled = match explicit {
        Some(path) => Some(load_compiled_file_with_config_dir(
            path, config_dir, &BUILTIN,
        )?),
        None => load_compiled_with_config_dir(directory, config_dir, &BUILTIN)?,
    };
    let mut projected_tools = match (&compiled, mode) {
        (Some(compiled), ExecutionMode::Policy) => compiled.projected_default.clone(),
        (Some(compiled), ExecutionMode::Named(name)) => compiled
            .projected_named
            .get(name)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let policy = from_installed_policy(compiled.map(|c| c.policy), mode)?;
    if !mode.allows(COMMAND_TOOL) {
        projected_tools.clear();
    }
    Ok(ResolvedPolicy {
        policy,
        projected_tools,
    })
}

pub(crate) fn from_installed_policy(
    installed: Option<ActionPolicy>,
    mode: &ExecutionMode,
) -> crate::error::Result<ActionPolicy> {
    ActionPolicy::from_installed_mode(installed, mode).map_err(crate::error::Error::new)
}

pub(crate) fn command_catalog_for_skills<'a>(
    policy: &ActionPolicy,
    skills: impl Iterator<Item = &'a crate::skills::Skill>,
) -> CommandCatalog {
    policy.command_catalog_from_scripts(
        skills.map(|skill| (skill.id(), crate::skills::runnable_scripts(skill))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const TOOLS: [&str; 8] = [
        "read_file",
        "list_dir",
        "find_files",
        "search_files",
        "edit_file",
        "edit_lines",
        "write_file",
        "run_command",
    ];

    fn argv(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|t| t.to_string()).collect()
    }

    fn policy(src: &str) -> ActionPolicy {
        parse(src, "ahi.tools.yaml", &TOOLS).unwrap()
    }

    #[test]
    fn scoped_example_enforces_files_scripts_and_workers() {
        let p = parse(
            include_str!("../../examples/modes/scoped-development.yaml"),
            "scoped-development",
            &BUILTIN,
        )
        .unwrap();
        assert!(matches!(
            p.evaluate("write_file", "docs/draft", &[]),
            Verdict::Approve { .. }
        ));
        assert!(matches!(
            p.evaluate("write_file", "docs/published/post", &[]),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            p.evaluate("read_file", "src-other/file", &[]),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            p.evaluate_skill_command("repo/review", "scripts/check.sh", "crates/api", &[]),
            Verdict::Ask { .. }
        ));
        assert!(matches!(
            p.evaluate_skill_command("repo/review", "scripts/check.sh", "crates/cli", &[]),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            p.evaluate("delegate", "", &[WORKSPACE_DELEGATION_SELECTOR.into()]),
            Verdict::Ask { .. }
        ));
    }

    #[test]
    fn compact_commands_match_both_directory_and_argv_prefix() {
        let src = "version: 2\ndefault_mode: review\nmodes:\n  review:\n    ask:\n      commands:\n        - argv_prefixes: [[cargo, test], [cargo, check]]\n          working_dirs: [crates/api, crates/cli]\n";
        let policy = policy(src);
        for (dir, subcommand, asks) in [
            ("crates/api", "test", true),
            ("crates/cli/src", "check", true),
            ("crates/api-old", "test", false),
            ("", "check", false),
            ("crates/api", "publish", false),
        ] {
            let verdict = policy.evaluate(
                "run_command",
                dir,
                &["cargo".into(), subcommand.into(), "--quiet".into()],
            );
            match (asks, verdict) {
                (true, Verdict::Ask { .. }) | (false, Verdict::Deny { .. }) => {}
                (_, unexpected) => panic!("{dir} cargo {subcommand}: {unexpected:?}"),
            }
        }
        let remote = parse(
            &src.replace(
                "        - argv_prefixes:",
                "        - ssh_target: build-arm\n          argv_prefixes:",
            ),
            "fixture",
            &TOOLS,
        )
        .unwrap();
        let args = argv(&["cargo", "test"]);
        assert!(matches!(
            remote.evaluate_ssh("build-arm", "crates/api", &args),
            Verdict::Ask { .. }
        ));
        assert!(matches!(
            remote.evaluate_ssh("BUILD-ARM", "crates/api", &args),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            remote.evaluate("run_command", "crates/api", &args),
            Verdict::Deny { .. }
        ));
        let catalog = command_catalog_for_skills(&remote, std::iter::empty());
        assert!(!catalog.argv);
        assert_eq!(catalog.ssh_targets, ["build-arm"]);
        for mode in [
            ExecutionMode::ReadOnly,
            ExecutionMode::ReadWrite,
            ExecutionMode::FullAccess,
        ] {
            let built_in = from_installed_policy(Some(remote.clone()), &mode).unwrap();
            assert!(matches!(
                built_in.evaluate_ssh("build-arm", "crates/api", &args),
                Verdict::Deny { .. }
            ));
        }
        for invalid in ["[]", "['']", "[../elsewhere]", "null"] {
            assert!(parse(
                &src.replace("[crates/api, crates/cli]", invalid),
                "fixture",
                &TOOLS
            )
            .is_err());
        }
    }

    fn error(src: &str) -> String {
        parse(src, "ahi.tools.yaml", &TOOLS)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn deny_wins_then_approve_then_ask_then_default_deny() {
        let policy = policy(
            "version: 1\ndefault: deny\nrules:\n\
             - {id: ask-all, action: tool_call, match: {tool: read_file}, effect: approve, ask: true}\n\
             - {id: src, action: tool_call, match: {tool: read_file, path: ./src/}, effect: approve, sandbox: default}\n\
             - {id: secrets, action: tool_call, match: {tool: read_file, path: src/secrets}, effect: deny}\n",
        );
        let approve = |rule: &str| Verdict::Approve {
            rule_id: rule.into(),
        };
        assert_eq!(
            policy.evaluate("read_file", "src/main.rs", &[]),
            approve("src")
        );
        assert_eq!(
            policy.evaluate("read_file", "src/secrets/key", &[]),
            Verdict::Deny {
                rule_id: Some("secrets".into())
            }
        );
        assert_eq!(
            policy.evaluate("read_file", "srcx/main.rs", &[]),
            Verdict::Ask {
                rule_id: "ask-all".into()
            }
        );
        assert_eq!(
            policy.evaluate("list_dir", "", &[]),
            Verdict::Deny { rule_id: None }
        );
        // Case variants of a denied path stay denied, never approved.
        for variant in ["SRC/secrets/key", "src/SECRETS/key", "Src/Secrets"] {
            assert_eq!(
                policy.evaluate("read_file", variant, &[]),
                Verdict::Deny {
                    rule_id: Some("secrets".into())
                },
                "{variant}"
            );
        }
        assert_eq!(
            policy.evaluate("read_file", "SRC/main.rs", &[]),
            Verdict::Ask {
                rule_id: "ask-all".into()
            }
        );
        assert_eq!(policy.advertised_tools(), ["read_file"]);
    }

    #[test]
    fn file_write_rules_cover_one_or_both_write_tools_by_path() {
        let policy = policy(
            "version: 1\nrules:\n\
             - {id: edit-src, action: file_write, match: {tool: edit_file, path: src}, effect: approve}\n\
             - {id: new-docs, action: file_write, match: {tool: write_file, path: docs}, effect: approve, ask: true}\n\
             - {id: any-tests, action: file_write, match: {path: tests}, effect: approve}\n\
             - {id: no-lock, action: file_write, match: {path: Cargo.lock}, effect: deny}\n",
        );
        assert_eq!(
            policy.advertised_tools(),
            [
                "edit_file",
                "write_file",
                "edit_files",
                "edit_lines",
                "workspace_checkpoint",
            ],
            "all write tools advertised, in first-seen order"
        );
        assert_eq!(
            policy.rules[2].tools,
            [
                "edit_file",
                "edit_files",
                "edit_lines",
                "write_file",
                "workspace_checkpoint",
            ],
            "a rule naming no tool governs every write tool"
        );
        assert_eq!(
            policy.evaluate("edit_lines", "tests/x.rs", &[]),
            Verdict::Approve {
                rule_id: "any-tests".into()
            }
        );
        assert_eq!(
            policy.evaluate("edit_lines", "src/main.rs", &[]),
            Verdict::Deny { rule_id: None },
            "edit-src governs edit_file only"
        );
        assert_eq!(policy.rules[0].action, ActionKind::FileWrite);
        let approve = |rule: &str| Verdict::Approve {
            rule_id: rule.into(),
        };
        assert_eq!(
            policy.evaluate("edit_file", "src/main.rs", &[]),
            approve("edit-src")
        );
        assert_eq!(
            policy.evaluate("write_file", "src/main.rs", &[]),
            Verdict::Deny { rule_id: None },
            "edit-src governs edit_file only"
        );
        assert_eq!(
            policy.evaluate("write_file", "docs/new.md", &[]),
            Verdict::Ask {
                rule_id: "new-docs".into()
            }
        );
        assert_eq!(
            policy.evaluate("write_file", "tests/x.rs", &[]),
            approve("any-tests")
        );
        assert_eq!(
            policy.evaluate("edit_file", "tests/x.rs", &[]),
            approve("any-tests")
        );
        assert_eq!(
            policy.evaluate("edit_file", "Cargo.lock", &[]),
            Verdict::Deny {
                rule_id: Some("no-lock".into())
            }
        );
        assert_eq!(
            policy.evaluate("read_file", "src/main.rs", &[]),
            Verdict::Deny { rule_id: None },
            "write rules never approve reads"
        );
    }

    #[test]
    fn command_rules_match_an_argv_prefix_and_a_working_directory() {
        let policy = policy(
            "version: 1\nrules:\n\
             - {id: cargo-test, action: command, match: {argv: [cargo, test]}, effect: approve, toolchain_env: [CARGO_TARGET_DIR]}\n\
             - {id: cargo-any, action: command, match: {argv: [cargo]}, effect: approve, ask: true}\n\
             - {id: scripts, action: command, match: {argv: [sh], path: scripts}, effect: approve, ask: true}\n\
             - {id: remote-build, action: command, match: {ssh_target: arm, argv: [make], path: fw}, effect: approve, ask: true}\n\
             - {id: remote-clean, action: command, match: {ssh_target: arm, argv: [make, clean], path: fw}, effect: deny}\n\
             - {id: no-publish, action: command, match: {argv: [cargo, publish]}, effect: deny}\n",
        );
        assert_eq!(policy.advertised_tools(), ["run_command"]);
        assert_eq!(policy.rules[0].action, ActionKind::Command);
        assert_eq!(policy.rules[0].toolchain_env, ["CARGO_TARGET_DIR"]);
        let approve = |rule: &str| Verdict::Approve {
            rule_id: rule.into(),
        };
        let ask = |rule: &str| Verdict::Ask {
            rule_id: rule.into(),
        };
        assert_eq!(
            policy.evaluate_ssh("arm", "fw/src", &argv(&["make"])),
            ask("remote-build")
        );
        assert_eq!(
            policy.evaluate_ssh("arm", "FW/src", &argv(&["make", "clean"])),
            Verdict::Deny {
                rule_id: Some("remote-clean".into())
            }
        );
        assert_eq!(
            policy.evaluate_ssh("arm", "host", &argv(&["make"])),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate_ssh("arm", "", &argv(&["cargo", "test"])),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate("run_command", "fw", &argv(&["make"])),
            Verdict::Deny { rule_id: None }
        );
        assert_eq!(
            policy.evaluate(
                "run_command",
                "",
                &argv(&["cargo", "test", "--all-features"])
            ),
            approve("cargo-test")
        );
        assert_eq!(
            policy.evaluate("run_command", "", &argv(&["cargo", "test"])),
            approve("cargo-test"),
            "the prefix itself matches"
        );
        assert_eq!(
            policy.evaluate("run_command", "", &argv(&["cargo", "build"])),
            ask("cargo-any")
        );
        assert_eq!(
            policy.evaluate("run_command", "", &argv(&["cargo"])),
            ask("cargo-any")
        );
        assert_eq!(
            policy.evaluate("run_command", "", &argv(&["cargo", "publish", "--dry-run"])),
            Verdict::Deny {
                rule_id: Some("no-publish".into())
            },
            "deny wins over the wider approve"
        );
        assert_eq!(
            policy.evaluate("run_command", "", &argv(&["cargotest"])),
            Verdict::Deny { rule_id: None },
            "tokens compare whole, not as string prefixes"
        );
        assert_eq!(
            policy.evaluate("run_command", "scripts/ci", &argv(&["sh", "run.sh"])),
            ask("scripts")
        );
        assert_eq!(
            policy.evaluate("run_command", "src", &argv(&["sh", "run.sh"])),
            Verdict::Deny { rule_id: None },
            "cwd outside the rule's path"
        );
        assert_eq!(
            policy.evaluate("read_file", "src/a.rs", &[]),
            Verdict::Deny { rule_id: None },
            "command rules never approve reads"
        );
        assert_eq!(policy.rule("cargo-any").map(|r| r.ask), Some(true));
    }

    #[test]
    fn rejects_unknown_fields_kinds_tools_profiles_and_escaping_paths() {
        let rule = |body: &str| format!("version: 1\nrules:\n- {{id: r, {body}}}\n");
        for (src, expected) in [
            ("version: 99\n".to_string(), "version 99 is not supported"),
            ("version: 1\ndefault: approve\n".into(), "default must be deny"),
            ("version: 1\nextra: 1\n".into(), "unknown field `extra`"),
            (
                rule("action: outbound_message, match: {tool: read_file}, effect: approve"),
                "action `outbound_message` is not implemented yet",
            ),
            (
                rule("action: tool_call, match: {tool: bash}, effect: approve"),
                "`bash` is not a builtin tool",
            ),
            (
                rule("action: tool_call, match: {tool: edit_file}, effect: approve"),
                "govern it with action: file_write",
            ),
            (
                rule("action: file_write, match: {tool: read_file}, effect: approve"),
                "is not a file-writing tool",
            ),
            (
                rule("action: tool_call, match: {path: src}, effect: approve"),
                "match.tool is required",
            ),
            (
                rule("action: vcs_push, match: {tool: read_file}, effect: approve"),
                "action `vcs_push` is not implemented yet",
            ),
            (
                rule("action: tool_call, match: {tool: run_command}, effect: approve"),
                "govern it with action: command",
            ),
            (
                rule("action: command, match: {path: src}, effect: approve"),
                "match.argv is required",
            ),
            (rule("action: command, match: {argv: [make], ssh_target: 'build*'}, effect: approve"),"exact saved target"),
            (rule("action: command, match: {argv: [make], ssh_target: arm}, effect: approve, toolchain_env: [CARGO_TARGET_DIR]"),"do not forward local"),
            (rule("action: tool_call, match: {tool: read_file, ssh_target: arm}, effect: approve"),"only to action: command"),
            (
                rule("action: command, match: {argv: []}, effect: approve"),
                "at least one non-empty token",
            ),
            (
                rule("action: command, match: {tool: read_file, argv: [ls]}, effect: approve"),
                "governs `run_command` only",
            ),
            (
                rule("action: tool_call, match: {tool: read_file, argv: [ls]}, effect: approve"),
                "match.argv applies only to action: command",
            ),
            (
                rule("action: file_write, match: {path: src}, effect: approve, toolchain_env: [CARGO_HOME]"),
                "toolchain_env applies only to action: command",
            ),
            (
                rule("action: command, match: {argv: [cargo]}, effect: approve, toolchain_env: [AWS_SECRET_ACCESS_KEY]"),
                "toolchain_env",
            ),
            (
                rule("action: tool_call, match: {tool: read_file}, effect: deny, ask: true"),
                "ask applies only to effect: approve",
            ),
            (
                rule("action: tool_call, match: {tool: read_file}, effect: approve, sandbox: docker"),
                "only sandbox: default is implemented",
            ),
            (
                rule("action: tool_call, match: {tool: read_file, path: ../up}, effect: approve"),
                "match.path must be relative",
            ),
            (
                rule("action: tool_call, match: {tool: read_file, path: /etc}, effect: approve"),
                "match.path must be relative",
            ),
            (
                rule("action: tool_call, match: {tool: read_file, glob: x}, effect: approve"),
                "unknown field `glob`",
            ),
            (
                "version: 1\nrules:\n- &a {id: r, action: tool_call, match: {tool: read_file}, effect: approve}\n".into(),
                "aliases and anchors are not allowed",
            ),
        ] {
            let message = error(&src);
            assert!(message.contains(expected), "{src}: {message}");
        }
    }

    #[test]
    fn normalization_is_lexical_and_refuses_escapes() {
        assert_eq!(normalize_relative_path(".").as_deref(), Some(""));
        assert_eq!(
            normalize_relative_path("./a//b/./c/").as_deref(),
            Some("a/b/c")
        );
        for bad in [
            "/etc",
            "a/../b",
            "..",
            "a\\b",
            "a\0b",
            "a\nb",
            "a\u{202E}b",
            "\u{200B}x",
        ] {
            assert_eq!(normalize_relative_path(bad), None, "{bad:?}");
        }
        assert!(path_within("", "anything"));
        assert!(path_within("src", "src"));
        #[cfg(unix)]
        assert_eq!(normalize_host_path("/").as_deref(), Some("/"));
        #[cfg(unix)]
        for same in ["//etc///hosts/", "/etc/./hosts"] {
            assert_eq!(normalize_host_path(same).as_deref(), Some("/etc/hosts"));
        }
        for bad in [
            "",
            "etc/hosts",
            "./x",
            "/etc/../shadow",
            "/a\0b",
            "/a\nb",
            "/a\u{202E}b",
            "/\u{200B}x",
        ] {
            assert_eq!(normalize_host_path(bad), None, "{bad:?}");
        }
        #[cfg(not(windows))]
        assert_eq!(normalize_host_path("/a\\b"), None);
        #[cfg(windows)]
        {
            assert_eq!(normalize_host_path(r"C:\").as_deref(), Some("C:/"));
            assert_eq!(
                normalize_host_path(r"C:\work\todo").as_deref(),
                Some("C:/work/todo")
            );
            for bad in [
                r"C:relative",
                r"\rooted",
                r"\\server\share\f",
                r"\\.\pipe\f",
                r"C:\work\f:stream",
            ] {
                assert_eq!(normalize_host_path(bad), None);
            }
        }
        assert!(path_within("/etc", "/etc/hosts"));
        assert!(!path_within("/etc", "/etcx/hosts"));
        assert!(path_within("src", "src/a"));
        assert!(!path_within("src", "srcx/a"));
    }

    #[test]
    fn missing_file_is_absent_policy() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("actions-missing");
        assert_eq!(load(&dir, &TOOLS).unwrap(), None);
        fs::write(
            dir.join(FILE_NAME),
            "version: 1\nrules:\n- {id: r, action: tool_call, match: {tool: list_dir}, effect: approve}\n",
        )
        .unwrap();
        assert_eq!(
            load(&dir, &TOOLS).unwrap().unwrap().advertised_tools(),
            ["list_dir"]
        );
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn an_explicit_file_must_exist_and_the_examples_parse() {
        let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/tools");
        let mut seen = 0;
        for entry in std::fs::read_dir(&examples).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "yaml") {
                continue;
            }
            seen += 1;
            let result = load_file(&path, &TOOLS);
            let name = path.file_name().unwrap().to_str().unwrap();
            if name == "invalid-version.yaml" {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("version 99 is not supported"), "{error}");
                assert!(error.contains(name), "origin names the file: {error}");
            } else {
                let policy = result.unwrap_or_else(|err| panic!("{name}: {err}"));
                let advertised = policy.advertised_tools();
                if name == "deny-all.yaml" {
                    assert!(advertised.is_empty(), "{name}");
                } else {
                    assert!(!advertised.is_empty(), "{name}");
                }
            }
        }
        assert_eq!(
            seen,
            examples::EXAMPLES.len() + 1,
            "examples/tools changed; update this test and its README"
        );
        // The explicit lookup never treats a missing file as "no policy".
        let missing = examples.join("missing.yaml");
        let error = load_file(&missing, &TOOLS).unwrap_err().to_string();
        assert!(
            error.starts_with("failed to read") && error.contains("missing.yaml"),
            "{error}"
        );
        assert!(load(&examples, &TOOLS).unwrap().is_none());
    }
}

#[cfg(test)]
mod delegate_tests {
    use super::*;
    use crate::error::Result;

    fn parse_rules(rules: &str) -> Result<ActionPolicy> {
        parse(&format!("version: 1\nrules:\n{rules}"), "test", &BUILTIN)
    }

    #[test]
    fn delegate_rules_require_a_workspace_profile() {
        let policy = parse_rules(
            "- {id: child, action: delegate, match: {local_profile: workspace}, effect: approve, ask: true}\n",
        ).unwrap();
        assert_eq!(policy.advertised_tools(), ["delegate"]);
        assert_eq!(policy.rules[0].action, ActionKind::Delegate);
        assert!(matches!(
            policy.evaluate(DELEGATE_TOOL, "", &[WORKSPACE_DELEGATION_SELECTOR.to_owned()]),
            Verdict::Ask { rule_id } if rule_id == "child"
        ));
        assert!(matches!(
            policy.evaluate(DELEGATE_TOOL, "", &["workspace".into()]),
            Verdict::Deny { rule_id: None }
        ));
        for (bad, message) in [
            ("- {id: x, action: delegate, match: {}, effect: approve}\n", "match.local_profile: workspace"),
            ("- {id: x, action: delegate, match: {worker: docs}, effect: approve}\n", "remote worker labels"),
            ("- {id: x, action: delegate, match: {local_profile: rex-scratch}, effect: approve}\n", "match.local_profile: workspace"),
            ("- {id: x, action: delegate, match: {worker: w, path: src}, effect: approve}\n", "match.path does not apply"),
            ("- {id: x, action: tool_call, match: {tool: read_file, worker: w}, effect: approve}\n", "match.worker is obsolete"),
            ("- {id: x, action: tool_call, match: {tool: delegate}, effect: approve}\n", "govern it with action: delegate"),
        ] {
            let error = parse_rules(bad).unwrap_err().to_string();
            assert!(error.contains(message), "{bad}: {error}");
        }
    }

    #[test]
    fn skill_rules_name_a_skill_and_govern_load_skill() {
        let policy = parse_rules(
            "- {id: review, action: skill, match: {skill: repo/rust-review}, effect: approve}\n\
             - {id: release, action: skill, match: {skill: repo/release}, effect: approve, ask: true}\n\
             - {id: no-deploy, action: skill, match: {skill: repo/deploy}, effect: deny}\n\
             - {id: twice, action: skill, match: {skill: repo/rust-review}, effect: approve}\n",
        )
        .unwrap();
        assert_eq!(policy.advertised_tools(), ["load_skill"]);
        assert_eq!(
            policy.approved_skills(),
            ["repo/rust-review", "repo/release"]
        );
        assert_eq!(policy.rules[0].action, ActionKind::Skill);
        assert_eq!(
            policy.rules[0].argv,
            Some(vec!["repo/rust-review".to_string()])
        );
        assert!(matches!(
            policy.evaluate_skill("repo/rust-review"),
            Verdict::Approve { rule_id } if rule_id == "review"
        ));
        assert!(matches!(
            policy.evaluate_skill("repo/release"),
            Verdict::Ask { rule_id } if rule_id == "release"
        ));
        assert!(matches!(
            policy.evaluate_skill("repo/deploy"),
            Verdict::Deny { rule_id: Some(rule_id) } if rule_id == "no-deploy"
        ));
        assert!(
            matches!(
                policy.evaluate_skill("repo/Deploy"),
                Verdict::Deny { rule_id: Some(rule_id) } if rule_id == "no-deploy"
            ),
            "deny ignores case"
        );
        assert!(
            matches!(
                policy.evaluate_skill("repo/Rust-Review"),
                Verdict::Deny { rule_id: None }
            ),
            "approve is exact"
        );
        assert!(matches!(
            policy.evaluate_skill("repo/other"),
            Verdict::Deny { rule_id: None }
        ));
        let operator = parse_rules(
            "- {id: operators, action: skill, match: {skill: 'operator/*'}, effect: approve}\n\
             - {id: private, action: skill, match: {skill: operator/private}, effect: deny}\n",
        )
        .unwrap();
        assert!(
            matches!(operator.evaluate_skill("operator/review"), Verdict::Approve { rule_id } if rule_id == "operators")
        );
        assert!(
            matches!(operator.evaluate_skill("operator/private"), Verdict::Deny { rule_id: Some(rule_id) } if rule_id == "private")
        );
        assert!(matches!(
            operator.evaluate_skill("repo/review"),
            Verdict::Deny { rule_id: None }
        ));
        // Deny beats approve for the same name.
        let both = parse_rules(
            "- {id: yes, action: skill, match: {skill: repo/x}, effect: approve}\n\
             - {id: no, action: skill, match: {skill: repo/X}, effect: deny}\n",
        )
        .unwrap();
        assert!(matches!(
            both.evaluate_skill("repo/x"),
            Verdict::Deny { rule_id: Some(rule_id) } if rule_id == "no"
        ));
        for (bad, message) in [
            ("- {id: x, action: skill, match: {}, effect: approve}\n", "match.skill is required"),
            ("- {id: x, action: skill, match: {skill: 'a b'}, effect: approve}\n", "expected repo/<skill-name> or operator/<skill-name>"),
            ("- {id: x, action: skill, match: {skill: repo/*}, effect: approve}\n", "expected repo/<skill-name> or operator/<skill-name>"),
            ("- {id: x, action: skill, match: {skill: unscoped}, effect: approve}\n", "expected repo/<skill-name> or operator/<skill-name>"),
            ("- {id: x, action: skill, match: {skill: s, path: src}, effect: approve}\n", "match.path does not apply"),
            ("- {id: x, action: skill, match: {skill: s, tool: read_file}, effect: approve}\n", "omit match.tool"),
            ("- {id: x, action: skill, match: {skill: s, worker: w}, effect: approve}\n", "match.worker is obsolete"),
            ("- {id: x, action: tool_call, match: {tool: read_file, skill: s}, effect: approve}\n", "match.skill applies only"),
            ("- {id: x, action: delegate, match: {worker: w, skill: s}, effect: approve}\n", "match.skill applies only"),
            ("- {id: x, action: tool_call, match: {tool: load_skill}, effect: approve}\n", "govern it with action: skill"),
        ] {
            let error = parse_rules(bad).unwrap_err().to_string();
            assert!(error.contains(message), "{bad}: {error}");
        }
    }

    #[test]
    fn cli_tools_introspection_never_widens_to_mutating_or_unapproved_commands() {
        let p = parse(
            include_str!("../../examples/modes/cli-tools.yaml"),
            "cli-tools",
            &BUILTIN,
        )
        .unwrap();
        let eval = |tokens: &[&str]| {
            p.evaluate(
                COMMAND_TOOL,
                "",
                &tokens.iter().map(|t| (*t).to_string()).collect::<Vec<_>>(),
            )
        };
        for approved in [
            &["cargo", "--help"][..],
            &["cargo", "-h"],
            &["cargo", "--version"],
            &["cargo", "-V"],
            &["cargo", "check"],
            &["cargo", "test", "--lib"],
            &["cargo", "fmt", "--help"],
            &["cargo", "clippy", "--fix", "--help"],
            &["git", "--help"],
            &["git", "status", "--short"],
        ] {
            assert!(
                matches!(eval(approved), Verdict::Approve { .. }),
                "{approved:?}"
            );
        }
        for asked in [&["cargo", "fmt"][..], &["cargo", "clippy", "--fix"]] {
            assert!(matches!(eval(asked), Verdict::Ask { .. }), "{asked:?}");
        }
        for denied in [
            &["cargo", "--help", "publish"][..],
            &["cargo", "-h", "prod", "publish"],
            &["cargo", "--version", "extra"],
            &["cargo", "-V", "extra"],
            &["cargo", "publish"],
            &["cargo", "publish", "--help"],
            &["cargo", "install", "ripgrep"],
            &["cargo", "build"],
            &["git", "push"],
            &["git", "reset", "--hard"],
            &["rm", "--help"],
            &["sh", "-c", "true"],
        ] {
            assert!(matches!(eval(denied), Verdict::Deny { .. }), "{denied:?}");
        }
        // Trailing args after `<ask-subcommand> --help` fall back to the `ask`
        // rule rather than auto-approving via exact-match introspection.
        for asked_extra in [
            &["cargo", "fmt", "--help", "--check"][..],
            &["cargo", "fmt", "-h", "extra"],
            &["cargo", "clippy", "--fix", "--help", "--allow-dirty"],
        ] {
            assert!(
                matches!(eval(asked_extra), Verdict::Ask { .. }),
                "{asked_extra:?}"
            );
        }

        // introspect: false denies --help while keeping explicit read_only subcommands approved.
        let strict = parse(
            "version: 2\ndefault_mode: tight\nmodes:\n  tight:\n    cli_tools:\n      - program: mycli\n        introspect: false\n        read_only: [status]\n        ask: [apply]\n",
            "tight",
            &BUILTIN,
        )
        .unwrap();
        assert!(matches!(
            strict.evaluate(COMMAND_TOOL, "", &["mycli".into(), "status".into()]),
            Verdict::Approve { .. }
        ));
        assert!(matches!(
            strict.evaluate(COMMAND_TOOL, "", &["mycli".into(), "--help".into()]),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            strict.evaluate(
                COMMAND_TOOL,
                "",
                &["mycli".into(), "apply".into(), "--help".into()]
            ),
            Verdict::Ask { .. }
        ));

        for bad in [
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: 'cargo test'\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: cargo\n        introspect: false\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: cargo\n        read_only: ['']\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: cargo\n        working_dirs: []\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: cargo\n        summary: '   '\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: cargo\n        summary: \"bad\\u202Ebidi\"\n",
            &format!(
                "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_tools:\n      - program: cargo\n        summary: {}\n",
                "a".repeat(201)
            ),
            "version: 1\nrules:\n- {id: r, action: tool_call, match: {tool: read_file, exact_argv: true}, effect: approve}\n",
            "version: 1\nrules:\n- {id: r, action: tool_call, match: {tool: read_file}, effect: approve, summary: nope}\n",
        ] {
            assert!(parse(bad, "bad", &BUILTIN).is_err(), "{bad}");
        }
    }

    #[test]
    fn cli_catalog_summary_lists_non_denied_clis_summaries_ssh_and_omits_unrestricted_rules() {
        let p = parse(
            include_str!("../../examples/modes/cli-tools.yaml"),
            "cli-tools",
            &BUILTIN,
        )
        .unwrap();
        let catalog = command_catalog_for_skills(&p, std::iter::empty());
        let summary =
            cli_catalog_summary(&p, &catalog).expect("narrow CLI policy produces summary");
        assert!(summary
            .contains("cargo — Rust build, check, and test toolchain [allow: --help, --version"));
        assert!(summary.contains("check, test, metadata, tree; ask: fmt, clippy --fix]"));
        assert!(summary.contains(
            "git — Inspect repository status, diffs, and history [allow: --help, --version, status, diff, log, show]"
        ));
        // Short alias flags are collapsed when --help/--version are already present.
        assert!(!summary.contains("-h,"));
        assert!(!summary.contains("-V,"));
        // Denied subcommands are never advertised.
        assert!(!summary.contains("publish"));
        assert!(!summary.contains("install"));
        assert!(!summary.contains("push"));

        // Unrestricted built-in Trusted mode omits the narrow CLI list.
        let trusted = ActionPolicy::trusted();
        let trusted_catalog = command_catalog_for_skills(&trusted, std::iter::empty());
        assert!(cli_catalog_summary(&trusted, &trusted_catalog).is_none());

        // SSH cli_tools appear only when the saved target is active in CommandCatalog.
        let remote = parse(
            "version: 2\ndefault_mode: remote\nmodes:\n  remote:\n    cli_tools:\n      - program: opsctl\n        ssh_target: build-arm\n        summary: Manage remote build host\n        read_only: [status]\n        ask: [deploy]\n        deny: [wipe]\n",
            "remote",
            &BUILTIN,
        )
        .unwrap();
        let active = command_catalog_for_skills(&remote, std::iter::empty());
        let remote_summary =
            cli_catalog_summary(&remote, &active).expect("SSH CLI summary present");
        assert!(
            remote_summary.contains(
                "Remote SSH CLIs from policy: build-arm: opsctl — Manage remote build host [allow: --help, --version, deploy --help, status; ask: deploy]."
            ),
            "{remote_summary}"
        );
        assert!(!remote_summary.contains("wipe"));
        // If the SSH target is not loaded/active, it is omitted from the catalog.
        let inactive = CommandCatalog::default();
        assert!(cli_catalog_summary(&remote, &inactive).is_none());
        // Doctor summary surfaces both local and SSH CLIs concisely.
        assert!(doctor_cli_summary(&remote)
            .expect("doctor summary")
            .contains("ssh: build-arm: opsctl — Manage remote build host"));
    }

    #[test]
    fn cli_packs_load_by_scoped_id_and_only_allow_narrowing() {
        let argv =
            |tokens: &[&str]| -> Vec<String> { tokens.iter().map(|t| (*t).to_string()).collect() };
        let mut catalog = CliPackCatalog::default();
        let pack = cli_packs::parse_manifest(
            "version: 1\nname: ahi-signal\nprogram: ahi-signal\nsummary: DSP capture analyzer\nread_only: [stats, fft-peaks]\nask: [export]\ndeny: [purge]\nworking_dirs: [captures]\n",
            "ahi-signal.yaml",
            cli_packs::CliPackScope::Operator,
            "ahi-signal",
        )
        .unwrap();
        catalog.insert_for_test(pack);

        let full = parse_with_packs(
            "version: 2\ndefault_mode: dsp\nmodes:\n  dsp:\n    cli_packs:\n      - operator/ahi-signal\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .unwrap();
        assert!(matches!(
            full.evaluate("run_command", "captures", &argv(&["ahi-signal", "--help"])),
            Verdict::Approve { .. }
        ));
        assert!(matches!(
            full.evaluate(
                "run_command",
                "captures/run1",
                &argv(&["ahi-signal", "stats", "a.csv"])
            ),
            Verdict::Approve { .. }
        ));
        assert!(matches!(
            full.evaluate("run_command", "captures", &argv(&["ahi-signal", "export"])),
            Verdict::Ask { .. }
        ));
        assert!(matches!(
            full.evaluate("run_command", "captures", &argv(&["ahi-signal", "purge"])),
            Verdict::Deny { .. }
        ));

        let narrowed = parse_with_packs(
            "version: 2\ndefault_mode: dsp-ro\nmodes:\n  dsp-ro:\n    cli_packs:\n      - id: operator/ahi-signal\n        read_only_only: true\n        working_dirs: [captures/lab]\n        extra_deny: [fft-peaks]\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .unwrap();
        assert!(matches!(
            narrowed.evaluate(
                "run_command",
                "captures/lab",
                &argv(&["ahi-signal", "stats", "a.csv"])
            ),
            Verdict::Approve { .. }
        ));
        assert!(matches!(
            narrowed.evaluate("run_command", "captures", &argv(&["ahi-signal", "stats"])),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            narrowed.evaluate(
                "run_command",
                "captures/lab",
                &argv(&["ahi-signal", "export"])
            ),
            Verdict::Deny { .. }
        ));
        assert!(matches!(
            narrowed.evaluate(
                "run_command",
                "captures/lab",
                &argv(&["ahi-signal", "fft-peaks", "a.csv"])
            ),
            Verdict::Deny { .. }
        ));

        for bad in [
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs: [ahi-signal]\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs: [repo/ahi-signal]\n",
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs:\n      - id: operator/ahi-signal\n        working_dirs: [.]\n",
        ] {
            assert!(
                parse_with_packs(bad, "bad.yaml", &BUILTIN, &catalog).is_err(),
                "expected failure for {bad}"
            );
        }
    }

    #[test]
    fn cli_pack_v2_projection_respects_expose_read_only_and_deny() {
        let dir = tempfile::tempdir().unwrap();
        let clis = dir.path().join("clis");
        std::fs::create_dir_all(&clis).unwrap();
        std::fs::write(
            clis.join("ahi-pdf.yaml"),
            r#"version: 2
name: ahi-pdf
program: ahi-pdf
summary: PDF inspection and text extraction
output_protocol: envelope_v1
read_only:
  - inspect
  - read
  - search
ask:
  - stamp
tools:
  - name: pdf_inspect
    label: Inspect PDF
    description: Inspect page count and metadata of a PDF.
    prompt_snippet: Use pdf_inspect first before pdf_read.
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path]
      properties:
        path:
          type: string
          format: workspace_path
    argv: [inspect, "{path}"]
  - name: pdf_search
    description: Search a PDF for a pattern.
    effect: read_only
    parameters:
      type: object
      additionalProperties: false
      required: [path, pattern]
      properties:
        path:
          type: string
          format: workspace_path
        pattern:
          type: string
    argv: [search, "{path}", "{pattern}"]
  - name: pdf_stamp
    description: Stamp a PDF file.
    effect: mutate
    parameters:
      type: object
      additionalProperties: false
      required: [path]
      properties:
        path:
          type: string
          format: workspace_write_path
    argv: [stamp, "{path}"]
"#,
        )
        .unwrap();
        let catalog = CliPackCatalog::discover(dir.path(), Some(dir.path()));

        // Default exposure is `command`: zero projected tools.
        let cmd_only = parse_compiled_with_packs(
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs: [operator/ahi-pdf]\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .unwrap();
        assert!(cmd_only.projected_default.is_empty());

        // `expose: tools` projects all non-denied tools.
        let all_tools = parse_compiled_with_packs(
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs:\n      - id: operator/ahi-pdf\n        expose: tools\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .unwrap();
        let names: Vec<&str> = all_tools
            .projected_default
            .iter()
            .map(|t| t.spec.name.as_str())
            .collect();
        assert_eq!(names, ["pdf_inspect", "pdf_search", "pdf_stamp"]);
        assert_eq!(
            all_tools.projected_default[0].output_protocol,
            cli_packs::OutputProtocol::EnvelopeV1
        );

        // `read_only_only: true` + `extra_deny: [search]` strips both mutate and denied subcommands.
        let narrowed = parse_compiled_with_packs(
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs:\n      - id: operator/ahi-pdf\n        read_only_only: true\n        extra_deny: [search]\n        expose: tools\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .unwrap();
        let narrowed_names: Vec<&str> = narrowed
            .projected_default
            .iter()
            .map(|t| t.spec.name.as_str())
            .collect();
        assert_eq!(narrowed_names, ["pdf_inspect"]);

        // Explicit subset selection works and rejects unknown names.
        let subset = parse_compiled_with_packs(
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs:\n      - id: operator/ahi-pdf\n        expose: [pdf_inspect]\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .unwrap();
        assert_eq!(subset.projected_default.len(), 1);
        assert_eq!(subset.projected_default[0].spec.name, "pdf_inspect");

        assert!(parse_compiled_with_packs(
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs:\n      - id: operator/ahi-pdf\n        expose: [pdf_missing]\n",
            "modes.yaml",
            &BUILTIN,
            &catalog,
        )
        .is_err());

        // Duplicate projected tool names across two packs fail closed.
        std::fs::write(
            clis.join("other-pdf.yaml"),
            r#"version: 2
name: other-pdf
program: other-pdf
summary: Conflicting tool name
read_only: [inspect]
tools:
  - name: pdf_inspect
    description: Duplicate tool name.
    parameters:
      type: object
      additionalProperties: false
      properties: {}
    argv: [inspect]
"#,
        )
        .unwrap();
        let dup_catalog = CliPackCatalog::discover(dir.path(), Some(dir.path()));
        assert!(parse_compiled_with_packs(
            "version: 2\ndefault_mode: m\nmodes:\n  m:\n    cli_packs:\n      - id: operator/ahi-pdf\n        expose: [pdf_inspect]\n      - id: operator/other-pdf\n        expose: [pdf_inspect]\n",
            "modes.yaml",
            &BUILTIN,
            &dup_catalog,
        )
        .is_err());
    }
}
