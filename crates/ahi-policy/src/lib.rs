//! Pure authorization policy evaluation, execution modes, scoped session
//! grants, and capability tokens for `ahi`.
//!
//! This crate performs no filesystem, process, network, or terminal I/O.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod authorization;
mod builtin;
mod capabilities;
mod evaluate;
pub mod grants;
#[cfg(kani)]
mod kani_proofs;
mod mode;

pub use authorization::AuthorizedCall;
pub use builtin::{BuiltinTool, BUILTIN, LOCAL_DELEGATION_SELECTOR, PROTECTED};
pub use capabilities::{CommandCatalog, ScriptCall};
pub use mode::ExecutionMode;

use std::collections::BTreeMap;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "ahi.modes.yaml";
pub const LEGACY_FILE_NAME: &str = "ahi.tools.yaml";
/// The name this file had before 0.7.0. Its presence is an error, never silence.
pub const RETIRED_FILE_NAME: &str = "ahi.actions.yaml";

/// Builtin tools that change files. They are governed by `action: file_write`
/// rules, never by `tool_call`, so the filename states the trust boundary.
pub const WRITE_TOOLS: [&str; 5] = [
    "edit_file",
    "edit_files",
    "edit_lines",
    "write_file",
    "workspace_checkpoint",
];
/// The builtin tool that runs a program. Governed by `action: command`
/// rules, matched on an argv prefix and a working directory.
pub const COMMAND_TOOL: &str = "run_command";
/// The builtin tool that hands a task to a worker. Governed by
/// `action: delegate` rules, matched on the worker's label.
pub const DELEGATE_TOOL: &str = "delegate";
/// The builtin tool `action: skill` rules govern. The tool is advertised
/// only when an approved skill exists and validates; the runtime decides.
pub const SKILL_TOOL: &str = "load_skill";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ActionKind {
    ToolCall,
    FileWrite,
    Command,
    SshCommand,
    SkillCommand,
    Delegate,
    /// `action: skill`: the model may read the named skill's text through
    /// `load_skill`. Matched on the name alone.
    Skill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Approve,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ToolRule {
    pub id: String,
    pub action: ActionKind,
    /// The tools this rule governs. One for `tool_call`; one or more write
    /// tools for `file_write`.
    pub tools: Vec<String>,
    /// Normalized workspace-relative prefix. Empty means the whole workspace.
    /// For `command`, the working directory the command may run in.
    pub path: Option<String>,
    /// `command` only: the argv prefix the command must start with, compared
    /// token by token, exactly. For `delegate`, the one worker label the rule
    /// names; for `skill`, the one skill name.
    pub argv: Option<Vec<String>>,
    /// When `true` on a command rule, `argv` matches only the exact token
    /// sequence rather than any command starting with that prefix.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exact_argv: bool,
    /// Optional operator-authored one-line description for CLI catalog display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional 64-hex SHA-256 digest pin for a workspace-relative executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    /// Skill identity and script selectors for a skill-relative command.
    pub skill_script: Option<(String, String)>,
    /// `command` only: toolchain variable names passed through to the
    /// process in addition to the base set, as in `ahi.hooks.yaml`.
    pub toolchain_env: Vec<String>,
    pub effect: Effect,
    pub ask: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ActionPolicy {
    pub rules: Vec<ToolRule>,
    pub default_mode: Option<String>,
    pub named: BTreeMap<String, Vec<ToolRule>>,
}

/// The verdict from declared rules alone. Operator grants are applied by the
/// caller between `Approve` and `Ask`; a matching deny rule beats any grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Approve { rule_id: String },
    Ask { rule_id: String },
    Deny { rule_id: Option<String> },
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Valid identifier grammar shared across `ahi.hooks.yaml`, `ahi.modes.yaml`,
/// skills, SSH targets, and delegation worker labels: 1 to 64 ASCII letters,
/// digits, `-`, `_`, or `.`.
pub fn valid_rule_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Component-wise prefix test on normalized relative paths.
pub fn path_within(prefix: &str, path: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Lexically normalize a workspace-relative path to `a/b/c` form.
///
/// Refuses absolute paths, `..`, backslashes, drive prefixes, NUL, control
/// characters, and invisible formatting characters that could make an
/// approval prompt show a different path than the one used. `.` and empty
/// components are dropped, so `.` becomes `""`.
/// This is a policy key, not a containment proof: callers that touch the
/// filesystem must still check the canonical path.
pub fn normalize_relative_path(path: &str) -> Option<String> {
    if path.starts_with('/')
        || path.contains('\\')
        || path
            .chars()
            .any(|c| c.is_control() || is_invisible_format(c))
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        let mut components = Path::new(part).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => parts.push(part),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Lexically normalize an absolute host path to `/a/b/c` form (on Windows,
/// `C:/a/b/c`). Only Full Access accepts these; every other mode never calls
/// this. Refuses relative paths, `..` components, backslashes on Unix, NUL,
/// control characters, and invisible formatting characters.
pub fn normalize_host_path(path: &str) -> Option<String> {
    if path
        .chars()
        .any(|c| c.is_control() || is_invisible_format(c))
    {
        return None;
    }
    if cfg!(not(windows)) && path.contains('\\') {
        return None;
    }
    let mut components = Path::new(path).components();
    let mut out = String::new();
    match components.next()? {
        Component::RootDir if !cfg!(windows) => {}
        #[cfg(windows)]
        Component::Prefix(prefix) => {
            use std::path::Prefix;
            let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
                return None;
            };
            out.push(char::from(drive));
            out.push(':');
            if !matches!(components.next(), Some(Component::RootDir)) {
                return None;
            }
        }
        _ => return None,
    }
    for part in components {
        let Component::Normal(name) = part else {
            return None;
        };
        let name = name.to_str()?;
        #[cfg(windows)]
        if name.contains([':', '/', '\\']) || name.ends_with(['.', ' ']) {
            return None;
        }
        out.push('/');
        out.push_str(name);
    }
    if out.is_empty() || (cfg!(windows) && out.ends_with(':')) {
        out.push('/');
    }
    Some(out)
}

/// Bidirectional controls, zero-width characters, and similar `Cf` code points.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_rule_id_bounds_characters_and_length() {
        assert!(valid_rule_id("cargo-test"));
        assert!(valid_rule_id("worker_1.local"));
        assert!(valid_rule_id(&"a".repeat(64)));
        assert!(!valid_rule_id(""));
        assert!(!valid_rule_id(&"a".repeat(65)));
        assert!(!valid_rule_id("bad/name"));
    }

    #[test]
    fn path_within_enforces_component_boundaries() {
        assert!(path_within("", "src/lib.rs"));
        assert!(path_within("src", "src"));
        assert!(path_within("src", "src/lib.rs"));
        assert!(!path_within("src", "src2/lib.rs"));
        assert!(!path_within("src/lib", "src"));
    }

    #[test]
    fn normalize_relative_path_cleans_and_rejects_unsafe_inputs() {
        assert_eq!(normalize_relative_path("."), Some(String::new()));
        assert_eq!(
            normalize_relative_path("./src//lib.rs"),
            Some("src/lib.rs".into())
        );
        assert_eq!(normalize_relative_path("a/./b/"), Some("a/b".into()));
        assert_eq!(normalize_relative_path("/etc/passwd"), None);
        assert_eq!(normalize_relative_path("../secret"), None);
        assert_eq!(normalize_relative_path("src/../secret"), None);
        assert_eq!(normalize_relative_path("src\\lib.rs"), None);
        assert_eq!(normalize_relative_path("src/\0lib.rs"), None);
        assert_eq!(normalize_relative_path("src/\u{202E}lib.rs"), None);
        assert_eq!(normalize_relative_path("src/\u{200B}lib.rs"), None);
    }

    #[test]
    fn normalize_host_path_handles_platform_roots_and_rejects_unsafe_inputs() {
        #[cfg(not(windows))]
        {
            assert_eq!(normalize_host_path("/"), Some("/".into()));
            assert_eq!(normalize_host_path("/tmp/a/b"), Some("/tmp/a/b".into()));
            assert_eq!(normalize_host_path("/tmp/../etc"), None);
            assert_eq!(normalize_host_path("/tmp/a\\b"), None);
            assert_eq!(normalize_host_path("/tmp/\nfoo"), None);
            assert_eq!(normalize_host_path("/tmp/\u{FEFF}foo"), None);
        }
        #[cfg(windows)]
        {
            assert_eq!(normalize_host_path("C:\\"), Some("C:/".into()));
            assert_eq!(
                normalize_host_path("C:\\tmp\\a\\b"),
                Some("C:/tmp/a/b".into())
            );
            assert_eq!(normalize_host_path("/"), None);
            assert_eq!(normalize_host_path("C:relative"), None);
            assert_eq!(normalize_host_path("C:\\tmp\\..\\etc"), None);
            assert_eq!(normalize_host_path("C:\\tmp\\bad."), None);
            assert_eq!(normalize_host_path("C:\\tmp\\\nfoo"), None);
            assert_eq!(normalize_host_path("C:\\tmp\\\u{FEFF}foo"), None);
        }
        assert_eq!(normalize_host_path("relative/path"), None);
    }
}
