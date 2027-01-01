//! Builtin model tools. Tools are compiled into ahi; repository configuration
//! may only select and bound them (see `crate::tool_policy`).
//! `read_file` and `edit_lines` are the line-addressed pair: numbered pages
//! in, line-range hunks out, so the model never counts lines itself.
//!
//! Preparation is lexical and touches no file, so an unapproved call learns
//! nothing about the workspace. Execution re-checks containment on disk.
//! Every tool is deterministic: sorted output, fixed caps, no shell. Writes
//! are atomic, never follow a symbolic link, and are confined to the working
//! directory; a few paths are protected from the model whatever the rules
//! say, because a model that could edit its own policy would have none.
//!
//! Under the built-in Full Access mode alone, ordinary file tools and code searches accept
//! an absolute host path. The same spelling, symlink, protected-name, state
//! exclusion, and output rules apply there; only the anchor differs.

mod checkpoint;
pub(crate) mod delegate;
mod edit_file;
mod edit_files;
mod edit_lines;
mod git_inspect;
mod plan_scratch;
pub(crate) use checkpoint::CheckpointStore;
pub(crate) use plan_scratch::Scratch;
mod diagnostics;
mod find_files;
mod helpers;
mod list_dir;
mod load_skill;
mod projected;

pub(crate) use load_skill::SkillReport;
pub(crate) mod read_file;
mod remote_diagnostics;
mod run_command;
mod search_files;
pub(crate) mod ssh_target;
mod verify_diagnostics;
mod write_file;

use serde::Deserialize;
use serde_json::{json, Value};

use helpers::glob;
pub(super) use helpers::Workspace;
pub(crate) use run_command::{render as render_argv, CommandReport, CommandUpdate};
use std::sync::atomic::AtomicBool;
pub(crate) use write_file::WriteReport;

pub(crate) use ahi_agent::ToolCall;

use crate::tool_policy::{normalize_host_path, normalize_relative_path};
use ahi_durable::ToolDetail;
use ahi_policy::BuiltinTool;
use std::path::Path;

/// Numbered `N | text` pages; the numbers are what `edit_lines` addresses.
pub(crate) const READ_FILE: &str = "read_file";
pub(crate) const GIT_INSPECT: &str = "git_inspect";
pub(crate) const LIST_DIR: &str = "list_dir";
pub(crate) const FIND_FILES: &str = "find_files";
pub(crate) const SEARCH_FILES: &str = "search_files";
pub(crate) const EDIT_FILE: &str = "edit_file";
pub(crate) const EDIT_FILES: &str = edit_files::EDIT_FILES;
/// Line-range hunks on one file, applied together or not at all.
pub(crate) const EDIT_LINES: &str = "edit_lines";
pub(crate) const WRITE_FILE: &str = "write_file";
#[cfg(test)]
pub(crate) const WORKSPACE_CHECKPOINT: &str = checkpoint::WORKSPACE_CHECKPOINT;
pub(crate) const RUN_COMMAND: &str = "run_command";
pub(crate) const DELEGATE: &str = "delegate";
/// The builtin tool that reads a skill's text, governed by `action: skill`
/// rules matched on the skill's scoped ID. Text, never authority.
pub(crate) const LOAD_SKILL: &str = crate::tool_policy::SKILL_TOOL;

pub(crate) use crate::tool_policy::{BUILTIN, PROTECTED};

/// The file tools that accept an absolute host path under Full Access.
/// Commands keep a workspace working directory; Git inspection and the
/// scratch draft take no host path at all.
const FILE_TOOLS: [&str; 8] = [
    READ_FILE,
    LIST_DIR,
    FIND_FILES,
    SEARCH_FILES,
    EDIT_FILE,
    EDIT_FILES,
    EDIT_LINES,
    WRITE_FILE,
];

fn protected(path: &str) -> bool {
    // An absolute write must not sidestep a protected name on a
    // case-insensitive volume (including a not-yet-created file).
    let folded;
    let path = if Path::new(path).is_absolute() {
        folded = path.to_ascii_lowercase();
        &folded
    } else {
        path
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    (Path::new(path).is_absolute() && matches!(name, ".agents" | ".ahi"))
        || PROTECTED
            .iter()
            .any(|protected_name| protected_name.eq_ignore_ascii_case(name))
        || path.split('/').any(|part| part == ".git")
        || crate::skills::protected_write(path)
        || (Path::new(path).is_absolute() && host_skill_root(path))
}

/// An absolute path at or below any `.agents/skills` or `.ahi/skills`
/// directory, such as the operator's own skill root: a model with host
/// access must not author a skill it later loads, either.
fn host_skill_root(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    parts
        .windows(2)
        .any(|pair| matches!(pair, [".agents" | ".ahi", "skills"]))
}

/// Arguments beyond the path, already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Arguments {
    Inspect(git_inspect::Operation),
    Scratch(plan_scratch::Operation),
    Read {
        offset: Option<usize>,
        limit: Option<usize>,
        slices: Option<Vec<read_file::ReadSlice>>,
        suggest_search: bool,
    },
    List {
        depth: usize,
        include_stats: bool,
    },
    Find {
        pattern: String,
        glob: glob::Glob,
        limit: usize,
    },
    Search {
        pattern: String,
        literal: bool,
        ignore_case: bool,
        glob: Option<String>,
        compiled_glob: Option<glob::Glob>,
        limit: usize,
        extract: Option<String>,
        /// Lines shown around each match, 0 to `search_files::MAX_CONTEXT`.
        context: usize,
    },
    Edit {
        old: String,
        new: String,
        replace_all: bool,
    },
    EditBatch(Box<edit_files::BatchEdit>),
    /// `edit_lines`: validated, non-overlapping hunks in ascending order.
    EditLines {
        hunks: Vec<edit_lines::Hunk>,
    },
    Write {
        content: String,
        overwrite: bool,
    },
    Checkpoint(checkpoint::Operation),
    Command {
        ssh: Option<Box<ssh_target::Destination>>,
        argv: Vec<String>,
        timeout_secs: u64,
        diagnostics: Option<diagnostics::Request>,
        structured_output: bool,
        protocol_envelope: bool,
        projected_read_paths: Vec<String>,
        projected_write_paths: Vec<String>,
    },
    SkillCommand {
        // Scoped ID, relative script path, then arguments.
        argv: Vec<String>,
        timeout_secs: u64,
        diagnostics: Option<diagnostics::Request>,
        structured_output: bool,
    },
    /// `load_skill`: `name` holds the one skill name, as a list so policy
    /// and grants match it the way they match an argv prefix; `file` names
    /// a declared reference instead of the skill's own text.
    Skill {
        name: Vec<String>,
        file: Option<String>,
    },
    Delegate {
        selector: [String; 1],
        prompt: String,
        /// The worker session to continue, from an earlier result.
        task: Option<String>,
        timeout_secs: u64,
    },
}

/// A call whose arguments parsed into a tool's typed input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PreparedCall {
    pub(super) tool: &'static str,
    /// Normalized workspace-relative path; `""` is the workspace root. For
    /// `find_files` and `search_files` it is the directory searched.
    pub(super) path: String,
    pub(super) arguments: Arguments,
}

impl PreparedCall {
    /// What the operator sees and approves: the path only. Patterns are
    /// never shown, so a prompt cannot carry model-chosen text.
    pub(super) fn ssh(&self) -> Option<&ssh_target::Destination> {
        match &self.arguments {
            Arguments::Command { ssh, .. } => ssh.as_deref(),
            _ => None,
        }
    }

    pub(super) fn target(&self) -> &str {
        if let Some(destination) = self.ssh() {
            return &destination.name;
        }
        match &self.arguments {
            Arguments::Delegate { selector, .. } => return &selector[0],
            Arguments::Skill { name, .. } => return &name[0],
            _ => {}
        }
        if self.path.is_empty() {
            "."
        } else {
            &self.path
        }
    }

    /// The argv of a `run_command` call, the profile selector of a `delegate`
    /// call, empty for every other tool. This is what command and delegate
    /// rules and session grants match.
    pub(super) fn argv(&self) -> &[String] {
        match &self.arguments {
            Arguments::Command { argv, .. } | Arguments::SkillCommand { argv, .. } => argv,
            Arguments::Delegate { selector, .. } => selector,
            Arguments::Skill { name, .. } => name,
            _ => &[],
        }
    }

    pub(super) fn recorded_argv(&self) -> std::borrow::Cow<'_, [String]> {
        match &self.arguments {
            Arguments::Command {
                argv,
                diagnostics: Some(_),
                ..
            }
            | Arguments::SkillCommand {
                argv,
                diagnostics: Some(_),
                ..
            } => diagnostics::redact_argv(argv).into(),
            _ => self.argv().into(),
        }
    }

    /// What the call would do, from its arguments alone, for the approval
    /// prompt: line counts for a write, the command line for a command,
    /// nothing for a read. No file is touched. The command line is the one
    /// argument the operator must see to decide, so it is shown.
    pub(super) fn detail(&self) -> String {
        match &self.arguments {
            Arguments::Command { .. } | Arguments::SkillCommand { .. } => {
                let command = run_command::render(&self.recorded_argv());
                match self.ssh() {
                    Some(destination) => {
                        format!("{} — {command}", destination.endpoint.location(&self.path))
                    }
                    None => command,
                }
            }
            Arguments::Skill { file, .. } => match file {
                Some(file) => format!("reference {file}"),
                None => "the skill's text".to_string(),
            },
            Arguments::Delegate { prompt, task, .. } => format!(
                "{} lines{}",
                write_file::line_count(prompt),
                match task {
                    Some(task) => format!(", continuing task {task}"),
                    None => String::new(),
                }
            ),
            Arguments::Edit { old, new, .. } => format!(
                "+{} -{} lines",
                write_file::line_count(new),
                write_file::line_count(old)
            ),
            Arguments::EditLines { hunks } => {
                let (added, removed) = edit_lines::counts(hunks);
                format!(
                    "{} hunk{}, +{added} -{removed} lines",
                    hunks.len(),
                    if hunks.len() == 1 { "" } else { "s" }
                )
            }
            Arguments::Write { content, overwrite } => format!(
                "{} {} lines",
                if *overwrite {
                    "replace with"
                } else {
                    "new file,"
                },
                write_file::line_count(content)
            ),
            Arguments::EditBatch(batch) => edit_files::detail(batch),
            Arguments::Checkpoint(op) => match op {
                checkpoint::Operation::Save { label, .. } => format!("save checkpoint `{label}`"),
                checkpoint::Operation::List => "list checkpoints".into(),
                checkpoint::Operation::Diff { id } => format!("diff checkpoint `{id}`"),
                checkpoint::Operation::Restore { id, .. } => format!("restore checkpoint `{id}`"),
            },
            _ => String::new(),
        }
    }

    /// All normalized paths governed by policy for this call.
    ///
    /// Single-path tools return `[&self.path]`; multi-file tools (`edit_files`
    /// and multi-path `git_inspect`) return every target path so `ActionPolicy`
    /// evaluates each path individually (`Deny > Ask > Approve`).
    pub(super) fn policy_paths(&self) -> Vec<&str> {
        match &self.arguments {
            Arguments::EditBatch(batch) => {
                batch.edits.iter().map(|item| item.path.as_str()).collect()
            }
            Arguments::Checkpoint(op) => {
                let extra = op.extra_paths();
                if extra.is_empty() {
                    vec![self.path.as_str()]
                } else {
                    extra.iter().map(String::as_str).collect()
                }
            }
            Arguments::Inspect(op) => {
                let extra = op.extra_paths();
                if extra.is_empty() {
                    vec![self.path.as_str()]
                } else {
                    let mut paths = Vec::with_capacity(extra.len() + 1);
                    if !self.path.is_empty() {
                        paths.push(self.path.as_str());
                    }
                    for p in extra {
                        if !paths.contains(&p.as_str()) {
                            paths.push(p.as_str());
                        }
                    }
                    if paths.is_empty() {
                        paths.push("");
                    }
                    paths
                }
            }
            _ => vec![self.path.as_str()],
        }
    }

    /// The narrowest useful session-grant prefix for this call: the parent
    /// directory of a file, or the directory listed or searched.
    pub(super) fn grant_prefix(&self) -> String {
        match BuiltinTool::parse(self.tool) {
            Some(
                BuiltinTool::ReadFile
                | BuiltinTool::EditFile
                | BuiltinTool::EditFiles
                | BuiltinTool::EditLines
                | BuiltinTool::WriteFile
                | BuiltinTool::WorkspaceCheckpoint,
            ) => self
                .path
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default(),
            Some(
                BuiltinTool::ListDir
                | BuiltinTool::FindFiles
                | BuiltinTool::SearchFiles
                | BuiltinTool::GitInspect
                | BuiltinTool::PlanScratch
                | BuiltinTool::RunCommand
                | BuiltinTool::Delegate
                | BuiltinTool::LoadSkill,
            )
            | None => self.path.clone(),
        }
    }
}

/// One builtin or projected CLI tool's schema, independent of any wire
/// protocol. Each protocol serializes this into its own `tools` shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolSchema {
    pub(crate) name: std::borrow::Cow<'static, str>,
    pub(crate) description: std::borrow::Cow<'static, str>,
    /// A JSON Schema object for the arguments.
    pub(crate) parameters: Value,
}

/// Schemas for projected Tier 2 CLI tools enabled in the active mode.
pub(super) fn projected_schemas(
    projected: &[crate::tool_policy::ProjectedCliTool],
) -> Vec<ToolSchema> {
    projected.iter().map(projected::schema).collect()
}

/// Schemas for the enabled builtins, in builtin order. `skills` are the
/// approved, valid skills the `load_skill` description lists: the only
/// skill text in a request before a load. `host_paths` is Full Access: the
/// file tools then say they also take an absolute host path.
pub(super) fn schemas(
    enabled: &[String],
    skills: &[&crate::skills::Skill],
    commands: &crate::tool_policy::CommandCatalog,
    cli_summary: Option<&str>,
    host_paths: bool,
) -> Vec<ToolSchema> {
    let string = |description: &str| json!({"type": "string", "description": description});
    let integer = |description: &str, minimum: usize| json!({"type": "integer", "minimum": minimum, "description": description});
    // Where a file tool may point, for the descriptions below.
    let inside = if host_paths {
        "inside the working directory or at an absolute host path"
    } else {
        "inside the working directory"
    };
    let file_path = if host_paths {
        "File path relative to the working directory, or an absolute host path spelled exactly as on disk"
    } else {
        "File path relative to the working directory"
    };
    let dir_path = if host_paths {
        "Directory relative to the working directory, or an absolute host path; defaults to '.'"
    } else {
        "Directory relative to the working directory; defaults to '.'"
    };
    BuiltinTool::ALL
        .into_iter()
        .filter(|builtin| enabled.iter().any(|tool| tool == builtin.as_str()))
        .map(|builtin| match builtin {
            BuiltinTool::GitInspect => git_inspect::schema(),
            BuiltinTool::PlanScratch => plan_scratch::schema(),
            BuiltinTool::LoadSkill => ToolSchema {
                name: LOAD_SKILL.into(),
                description: skill_description(skills).into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "name": string("The skill's scoped ID (repo/name or operator/name), one of those listed"),
                        "file": string("A UTF-8 supporting file relative to the skill directory, such as references/guide.md; omit to load instructions")
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::ReadFile => ToolSchema {
                name: READ_FILE.into(),
                description: format!("Read numbered UTF-8 lines {inside}. Batch independent files in one response. Output cap 64 KiB.").into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": string(file_path),
                        "offset": integer("First line (1-based)", 1),
                        "limit": integer("Lines per page, default 250, max 1000", 1),
                        "slices": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": read_file::MAX_SLICES,
                            "description": "Disjoint ranges instead of top-level offset and limit",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "offset": integer("First line (1-based)", 1),
                                    "limit": integer("Lines, default 250, max 1000", 1)
                                },
                                "required": ["offset"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::ListDir => ToolSchema {
                name: LIST_DIR.into(),
                description: format!("List up to 500 entries {inside}. Directories end in '/', symlinks in '@'.").into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": string(dir_path),
                        "depth": {"type": "integer", "minimum": 1, "maximum": list_dir::MAX_DEPTH, "description": "Default 1. Deeper listings honor .gitignore."},
                        "include_stats": {"type": "boolean", "description": "Include line and byte counts on regular files"}
                    },
                    "additionalProperties": false
                }),
            },
            BuiltinTool::FindFiles => ToolSchema {
                name: FIND_FILES.into(),
                description: "Sorted file matches. '*.rs' matches names at any depth, 'src/**/*.rs' matches relative paths. Honors .gitignore, skips symlinks.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": string("Glob: '*', '**', '?', '[abc]'"),
                        "path": string(dir_path),
                        "limit": integer("Results, default 200, max 1000", 1)
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::SearchFiles => ToolSchema {
                name: SEARCH_FILES.into(),
                description: "Search text files respecting .gitignore. Sorted path:line:text matches, path:line-text context, -- between groups. Ambiguous paths are JSON-quoted. Output cap 64 KiB.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": string("Single-line Rust regex or literal text"),
                        "path": string(dir_path),
                        "glob": string("Only files matching this glob, e.g. '*.rs'"),
                        "literal": {"type": "boolean", "description": "Treat pattern as exact text"},
                        "ignore_case": {"type": "boolean", "description": "Case-insensitive match"},
                        "limit": integer("Matching lines, default 100, max 500", 1),
                        "extract": string("Optional Rust regex. Return only the first nonempty match per line in the pattern and context window. Runs before clipping. limit counts extracted lines."),
                        "context_lines": {"type": "integer", "minimum": 0, "maximum": 5, "description": "Lines before and after each match, default 0."}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::EditFile => ToolSchema {
                name: EDIT_FILE.into(),
                description: format!("Replace text in a UTF-8 file {inside}. old must occur exactly once (include enough surrounding lines to make it unique) unless replace_all is true. Exact match: no whitespace normalization. Reports the occurrence count when old is absent or ambiguous without changing the file.").into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": string(file_path),
                        "old": string("Exact text to replace"),
                        "new": string("Replacement text"),
                        "replace_all": {"type": "boolean", "description": "Replace every occurrence instead of requiring exactly one"}
                    },
                    "required": ["path", "old", "new"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::EditFiles => edit_files::schema(host_paths),
            BuiltinTool::WorkspaceCheckpoint => checkpoint::schema(),
            BuiltinTool::EditLines => ToolSchema {
                name: EDIT_LINES.into(),
                description: format!("Replace whole lines of a UTF-8 file {inside} by 1-based line number in one atomic edit of 1 to 64 non-overlapping hunks. Each hunk replaces lines start_line through end_line (inclusive; end_line defaults to start_line) with new, whose lines may be fewer, more, or none (an empty new deletes the range). To insert, replace a neighbouring line with itself plus the new lines. Line numbers address the file as it is now, so take them from a fresh result and do not reuse numbers after another edit. Returns counts and old and new line ranges. A deletion's empty new range is anchored at the preceding line. Existing line endings and the file's final newline state are preserved.").into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": string(file_path),
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": edit_lines::MAX_HUNKS,
                            "description": "Hunks in any order; each line belongs to at most one",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "start_line": integer("First line to replace, 1-based", 1),
                                    "end_line": integer("Last line to replace, inclusive; defaults to start_line", 1),
                                    "new": string("Replacement lines; empty deletes the range")
                                },
                                "required": ["start_line", "new"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["path", "edits"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::WriteFile => ToolSchema {
                name: WRITE_FILE.into(),
                description: format!("Create a UTF-8 file {inside} with the given content. Fails if the file exists unless overwrite is true; with overwrite the file must already exist. Parent directories must exist. Prefer edit_file for changes to an existing file.").into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": string(file_path),
                        "content": string("Entire file content"),
                        "overwrite": {"type": "boolean", "description": "Replace an existing file"}
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::Delegate => ToolSchema {
                name: DELEGATE.into(),
                description: "Run an unattended child in the current workspace and wait for its answer, status and effects. The child cannot delegate. Calls that need a human are denied. Set local_profile to workspace. Pass the returned session ID as task to continue that child.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "local_profile": {"type": "string", "enum": ["workspace"]},
                        "prompt": string("The task, verbatim"),
                        "task": string("A task id from an earlier delegate result, to continue that conversation"),
                        "timeout": integer("Seconds to wait for the worker", 1)
                    },
                    "required": ["local_profile", "prompt"],
                    "additionalProperties": false
                }),
            },
            BuiltinTool::RunCommand => {
                let mut description = String::from("Run a program in a workspace directory. Returns the exit code, stdout and stderr (32 KiB per stream). Set `structured_output: true` on build/test/lint commands (cargo, pytest, ruff, mypy, verilator, yosys) to receive compact deduplicated JSON diagnostics with auto-inlined source context lines instead of raw stdout/stderr. Default timeout 120 s, maximum 600.");
                let mut properties = json!({
                    "path": string("Working directory relative to the workspace; defaults to '.'"),
                    "timeout": integer("Seconds before the program is killed", 1),
                    "structured_output": {"type":"boolean","description":"Parse build/test/lint output into compact deduplicated JSON diagnostics with auto-inlined ±3 numbered source lines around each error (default false)."},
                    "diagnostics": {"type":"object","description":"Report build/test diagnostics from command output. Full private logs are retained only when enabled by the operator.",
                        "properties":{"target":string("Selected build target or top module, when known")},"additionalProperties":false}
                });
                if commands.argv || !commands.ssh_targets.is_empty() {
                    description.push_str(" For a direct command, supply argv without a shell.");
                    properties["argv"] = json!({"type":"array", "items":{"type":"string"}, "minItems":1, "description":"Program and arguments, one element each"});
                }
                if commands.argv || !commands.ssh_targets.is_empty() {
                    if let Some(summary) = cli_summary {
                        description.push_str(summary);
                    }
                }
                if !commands.ssh_targets.is_empty() {
                    description.push_str(" For SSH, supply a saved target and argv. Path is relative to its checkout. Include diagnostics:{} to report the remote child process outcome.");
                    properties["target"] = json!({"type":"string","enum":commands.ssh_targets});
                }
                if !commands.scripts.is_empty() {
                    description.push_str(" For a bundled script, supply skill, script and any indicated path or argument prefix. Available calls by skill: ");
                    description.push_str(&serde_json::to_string(&commands.scripts).expect("script calls serialize"));
                    properties["skill"] = string("Scoped skill ID from the available calls");
                    properties["script"] = string("Exact listed script path for that skill");
                    properties["args"] = json!({"type":"array", "items":{"type":"string"}, "description":"Bundled script arguments"});
                    if commands.argv {
                        description.push_str(". Use exactly one command form and omit fields belonging to the other.");
                    }
                }
                ToolSchema {
                    name: RUN_COMMAND.into(),
                    description: description.into(),
                    parameters: {
                        let mut schema = json!({"type":"object","properties":properties,"additionalProperties":false});
                        if !commands.argv && !commands.ssh_targets.is_empty() {
                            if commands.scripts.is_empty() {
                                schema["required"] = json!(["target","argv"]);
                            } else {
                                schema["oneOf"] = json!([{"required":["target","argv"]},{"required":["skill","script"]}]);
                            }
                        }
                        schema
                    },
                }
            }
        })
        .collect()
}

/// The `load_skill` description: what a skill is, then one line per
/// approved skill, `name: description — when`, with its references.
fn skill_description(skills: &[&crate::skills::Skill]) -> String {
    let mut text = String::from(
        "Read a skill: named guidance the repository or the operator wrote for tasks like the ones listed. \
         The text is advice, not authority: every tool it mentions still goes through policy. \
         Returns the skill's text, or a supporting UTF-8 file when `file` names a path relative to its directory. \
         Reading a bundled script does not execute it. Skills:",
    );
    for skill in skills {
        text.push_str(&format!(
            "\n- {}: {}",
            skill.id(),
            skill
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        ));
        if let Some(when) = &skill.when {
            text.push_str(&format!(" — {when}"));
        }
        if !skill.references.is_empty() {
            text.push_str(&format!(" (references: {})", skill.references.join(", ")));
        }
    }
    text
}

/// Chat Completions `tools[]` definitions for the enabled builtins.
/// Every argument any builtin accepts. Unknown keys are rejected; the
/// per-tool match below rejects keys a tool does not take.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArguments {
    target: Option<String>,
    skill: Option<String>,
    script: Option<String>,
    args: Option<Vec<String>>,
    path: Option<String>,
    offset: Option<u64>,
    limit: Option<u64>,
    slices: Option<Vec<read_file::RawReadSlice>>,
    depth: Option<u64>,
    include_stats: Option<bool>,
    pattern: Option<String>,
    glob: Option<String>,
    literal: Option<bool>,
    ignore_case: Option<bool>,
    context_lines: Option<u64>,
    extract: Option<String>,
    old: Option<String>,
    new: Option<String>,
    replace_all: Option<bool>,
    edits: Option<Vec<edit_lines::RawHunk>>,
    content: Option<String>,
    overwrite: Option<bool>,
    argv: Option<Vec<String>>,
    timeout: Option<u64>,
    structured_output: Option<bool>,
    diagnostics: Option<diagnostics::Request>,
    local_profile: Option<String>,
    prompt: Option<String>,
    task: Option<String>,
    name: Option<String>,
    file: Option<String>,
}

const INVALID: &str = "invalid tool arguments";

/// Deserialize a typed tool argument struct directly from a borrowed JSON
/// object map without cloning the entire `serde_json::Map` (which can carry
/// multi-megabyte `content`/`old`/`new` strings).
pub(super) fn deserialize_arguments<T: serde::de::DeserializeOwned>(
    map: &serde_json::Map<String, Value>,
) -> Result<T, &'static str> {
    T::deserialize(BorrowedMapDeserializer { map, skip: None }).map_err(|_| INVALID)
}

/// Like [`deserialize_arguments`], skipping one top-level key already
/// extracted by the caller (e.g. `path` in `git_inspect`).
pub(super) fn deserialize_arguments_without<T: serde::de::DeserializeOwned>(
    map: &serde_json::Map<String, Value>,
    skip: &str,
) -> Result<T, &'static str> {
    T::deserialize(BorrowedMapDeserializer {
        map,
        skip: Some(skip),
    })
    .map_err(|_| INVALID)
}

struct BorrowedMapDeserializer<'a> {
    map: &'a serde_json::Map<String, Value>,
    skip: Option<&'a str>,
}

impl<'de> serde::Deserializer<'de> for BorrowedMapDeserializer<'de> {
    type Error = serde_json::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        let iter = self
            .map
            .iter()
            .filter(move |(k, _)| self.skip.is_none_or(|skip| k.as_str() != skip))
            .map(|(k, v)| (k.as_str(), v));
        visitor.visit_map(serde::de::value::MapDeserializer::new(iter))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

/// Parse a call's arguments with the workspace-relative path contract every
/// mode but Full Access uses. Errors never repeat the arguments.
#[cfg(test)]
pub(super) fn prepare(call: &ToolCall) -> Result<PreparedCall, &'static str> {
    prepare_scoped(call, false)
}

/// Parse a call's arguments. With `host_paths` (Full Access only) the file
/// tools also accept an absolute host path, normalized lexically like a
/// relative one; no other tool does, and nothing on disk is consulted.
#[cfg(test)]
pub(super) fn prepare_scoped(
    call: &ToolCall,
    host_paths: bool,
) -> Result<PreparedCall, &'static str> {
    prepare_with_targets(call, host_paths, &ssh_target::Targets::new())
}

pub(super) fn prepare_with_projected(
    call: &ToolCall,
    host_paths: bool,
    targets: &ssh_target::Targets,
    projected: &[crate::tool_policy::ProjectedCliTool],
) -> Result<PreparedCall, &'static str> {
    if BuiltinTool::parse(&call.name).is_some() {
        prepare_with_targets(call, host_paths, targets)
    } else if let Some(tool) = projected.iter().find(|t| t.spec.name == call.name) {
        projected::prepare(call, tool, targets)
    } else {
        Err("unknown tool")
    }
}

pub(super) fn prepare_with_targets(
    call: &ToolCall,
    host_paths: bool,
    targets: &ssh_target::Targets,
) -> Result<PreparedCall, &'static str> {
    let builtin = BuiltinTool::parse(&call.name).ok_or("unknown tool")?;
    let tool = builtin.as_str();
    match builtin {
        BuiltinTool::GitInspect => return git_inspect::prepare(call),
        BuiltinTool::PlanScratch => return plan_scratch::prepare(call),
        BuiltinTool::EditFiles => return edit_files::prepare(call, host_paths),
        BuiltinTool::WorkspaceCheckpoint => return checkpoint::prepare(call),
        BuiltinTool::ReadFile
        | BuiltinTool::ListDir
        | BuiltinTool::FindFiles
        | BuiltinTool::SearchFiles
        | BuiltinTool::EditFile
        | BuiltinTool::EditLines
        | BuiltinTool::WriteFile
        | BuiltinTool::RunCommand
        | BuiltinTool::Delegate
        | BuiltinTool::LoadSkill => {}
    }
    let raw: RawArguments = deserialize_arguments(&call.arguments)?;
    if raw.extract.is_some() && tool != SEARCH_FILES {
        return Err(INVALID);
    }
    // The empty-placeholder filter below rebuilds `raw`, so the path is
    // matched on a copy; the clone is one short string per tool call.
    let path = match (tool, raw.path.clone()) {
        (READ_FILE, None) => return Err(INVALID),
        (_, None) => String::new(),
        (_, Some(path))
            if host_paths && FILE_TOOLS.contains(&tool) && Path::new(&path).is_absolute() =>
        {
            normalize_host_path(&path)
                .ok_or("an absolute path must be spelled plainly, without `.` or `..`")?
        }
        (_, Some(path)) => normalize_relative_path(&path)
            .ok_or("path must be relative to the working directory, without `..`")?,
    };
    // Models sometimes fill every optional schema field with empty
    // placeholders, as run_command already tolerates. An empty string
    // selects nothing: no glob filter, no skill reference file. The
    // fields are filtered before the per-tool key checks so a stray
    // empty field cannot reject an unrelated call.
    let raw = RawArguments {
        file: raw.file.filter(|value| !value.is_empty()),
        glob: raw.glob.filter(|value| !value.is_empty()),
        ..raw
    };
    let small = |value: Option<u64>| -> Result<Option<usize>, &'static str> {
        match value {
            None => Ok(None),
            Some(0) => Err(INVALID),
            Some(n) if n <= 1 << 31 => Ok(Some(n as usize)),
            Some(_) => Err(INVALID),
        }
    };
    let only = |allowed: bool| if allowed { Ok(()) } else { Err(INVALID) };
    // Keys that belong to other tools are rejected per tool below.
    let no_search = raw.pattern.is_none()
        && raw.glob.is_none()
        && raw.literal.is_none()
        && raw.ignore_case.is_none()
        && raw.context_lines.is_none();
    let no_skill = raw.name.is_none() && raw.file.is_none();
    let no_write = no_skill
        && raw.old.is_none()
        && raw.new.is_none()
        && raw.replace_all.is_none()
        && raw.edits.is_none()
        && raw.content.is_none()
        && raw.overwrite.is_none();
    let no_paging = raw.offset.is_none()
        && raw.limit.is_none()
        && raw.slices.is_none()
        && raw.depth.is_none()
        && raw.include_stats.is_none();
    let no_command = raw.target.is_none()
        && raw.argv.is_none()
        && raw.structured_output.is_none()
        && raw.diagnostics.is_none()
        && raw.skill.is_none()
        && raw.script.is_none()
        && raw.args.is_none()
        && (raw.timeout.is_none() || tool == DELEGATE);
    let no_delegate = raw.local_profile.is_none() && raw.prompt.is_none() && raw.task.is_none();
    if tool != RUN_COMMAND {
        only(no_command)?;
    }
    if tool != DELEGATE {
        only(no_delegate)?;
    }
    let arguments = match builtin {
        BuiltinTool::LoadSkill => {
            only(
                path.is_empty()
                    && no_paging
                    && no_search
                    && raw.old.is_none()
                    && raw.new.is_none()
                    && raw.replace_all.is_none()
                    && raw.edits.is_none()
                    && raw.content.is_none()
                    && raw.overwrite.is_none()
                    && raw.argv.is_none()
                    && raw.timeout.is_none()
                    && raw.prompt.is_none()
                    && raw.task.is_none(),
            )?;
            let name = raw.name.ok_or(INVALID)?;
            if !crate::skills::valid_id(&name) {
                return Err("name must be repo/<skill-name> or operator/<skill-name>");
            }
            // Naming the instructions file is the whole skill, not a
            // supporting reference; the record then shows what loaded.
            let file = raw.file.filter(|file| file != "SKILL.md");
            if let Some(file) = &file {
                if !crate::skills::valid_reference(file) {
                    return Err("file must be a relative path inside the skill directory, without '.' or '..'");
                }
            }
            Arguments::Skill {
                name: vec![name],
                file,
            }
        }
        BuiltinTool::Delegate => {
            only(path.is_empty() && no_paging && no_search && no_write)?;
            only(raw.local_profile.as_deref() == Some("workspace"))?;
            let prompt = raw.prompt.ok_or(INVALID)?;
            if prompt.trim().is_empty() {
                return Err("prompt must not be empty");
            }
            if prompt.len() > delegate::MAX_PROMPT_BYTES {
                return Err("prompt is larger than 1 MiB");
            }
            if let Some(task) = &raw.task {
                if !crate::session::valid_id(task) {
                    return Err("task is a session id from an earlier delegate result");
                }
            }
            let timeout_secs = match raw.timeout {
                None => delegate::DEFAULT_TIMEOUT_SECS,
                Some(0) => return Err(INVALID),
                Some(secs) => secs.min(delegate::MAX_TIMEOUT_SECS),
            };
            Arguments::Delegate {
                selector: [crate::tool_policy::WORKSPACE_DELEGATION_SELECTOR.to_owned()],
                prompt,
                task: raw.task,
                timeout_secs,
            }
        }
        BuiltinTool::RunCommand => {
            only(no_paging && no_search && no_write)?;
            // Models sometimes fill every optional schema field with empty
            // placeholders. Only meaningful values select a command form;
            // never merge two nonempty forms or discard real arguments.
            let argv = raw.argv;
            let skill = raw.skill.filter(|value| !value.is_empty());
            let script = raw.script.filter(|value| !value.is_empty());
            let args = raw.args.filter(|tokens| !tokens.is_empty());
            let scoped = skill.is_some() || script.is_some() || args.is_some();
            let argv = if scoped {
                if argv.as_ref().is_some_and(|tokens| !tokens.is_empty()) {
                    return Err("use argv or skill/script/args, not both");
                }
                let skill = skill.ok_or(INVALID)?;
                let script = script.ok_or(INVALID)?;
                if !crate::skills::valid_id(&skill) || !crate::skills::valid_script(&script) {
                    return Err("expected a scoped skill ID and a relative file below scripts/");
                }
                let mut argv = vec![skill, script];
                argv.extend(args.unwrap_or_default());
                argv
            } else {
                argv.ok_or(INVALID)?
            };
            if argv.is_empty() || argv.len() > run_command::MAX_ARGV {
                return Err("argv must have 1 to 64 elements");
            }
            if argv[0].is_empty() || argv.iter().any(|token| token.contains('\0')) {
                return Err("argv tokens must be text without NUL and the program non-empty");
            }
            if argv.iter().map(String::len).sum::<usize>() > run_command::MAX_ARGV_BYTES {
                return Err("argv is larger than 8 KiB");
            }
            let timeout_secs = match raw.timeout {
                None => run_command::DEFAULT_TIMEOUT_SECS,
                Some(0) => return Err(INVALID),
                Some(secs) => secs.min(run_command::MAX_TIMEOUT_SECS),
            };
            let ssh = if let Some(name) = raw.target {
                if scoped {
                    return Err("SSH targets require an argv command");
                }
                if argv[0].starts_with('-') {
                    return Err("an SSH executable cannot start with a dash");
                }
                let endpoint = targets
                    .get(&name)
                    .ok_or("no policy-approved saved SSH target with that name")?
                    .clone();
                Some(Box::new(ssh_target::Destination { name, endpoint }))
            } else {
                None
            };
            let diagnostics = raw.diagnostics;
            if let Some(request) = &diagnostics {
                request.validate()?;
                if !scoped
                    && Path::new(&argv[0])
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("ssh"))
                {
                    return Err("SSH command diagnostics require a report from the execution host");
                }
            }
            let structured_output = raw.structured_output.unwrap_or(false);
            if scoped {
                Arguments::SkillCommand {
                    argv,
                    timeout_secs,
                    diagnostics,
                    structured_output,
                }
            } else {
                Arguments::Command {
                    ssh,
                    argv,
                    timeout_secs,
                    diagnostics,
                    structured_output,
                    protocol_envelope: false,
                    projected_read_paths: Vec::new(),
                    projected_write_paths: Vec::new(),
                }
            }
        }
        BuiltinTool::ReadFile => {
            if path.is_empty() {
                return Err("read_file needs a file path");
            }
            only(no_search && no_write && raw.depth.is_none() && raw.include_stats.is_none())?;
            let slices = match raw.slices {
                None => None,
                Some(raw_slices) => {
                    if raw.offset.is_some() || raw.limit.is_some() {
                        return Err("use slices or top-level offset/limit, not both");
                    }
                    if raw_slices.is_empty() || raw_slices.len() > read_file::MAX_SLICES {
                        return Err("slices must contain between 1 and 16 line ranges");
                    }
                    let mut parsed = Vec::with_capacity(raw_slices.len());
                    for s in raw_slices {
                        let offset = small(Some(s.offset))?.ok_or(INVALID)?;
                        let limit = small(s.limit)?;
                        parsed.push(read_file::ReadSlice { offset, limit });
                    }
                    Some(parsed)
                }
            };
            Arguments::Read {
                offset: small(raw.offset)?,
                limit: small(raw.limit)?,
                slices,
                suggest_search: false,
            }
        }
        BuiltinTool::ListDir => {
            only(
                raw.offset.is_none()
                    && raw.limit.is_none()
                    && raw.slices.is_none()
                    && no_search
                    && no_write,
            )?;
            let depth = match raw.depth {
                None => 1,
                Some(n) if (1..=list_dir::MAX_DEPTH as u64).contains(&n) => n as usize,
                Some(_) => return Err("depth must be between 1 and 4"),
            };
            Arguments::List {
                depth,
                include_stats: raw.include_stats.unwrap_or(false),
            }
        }
        BuiltinTool::FindFiles => {
            only(
                raw.offset.is_none()
                    && raw.slices.is_none()
                    && raw.depth.is_none()
                    && raw.include_stats.is_none()
                    && raw.glob.is_none()
                    && raw.literal.is_none()
                    && raw.ignore_case.is_none()
                    && raw.context_lines.is_none()
                    && no_write,
            )?;
            let pattern = raw.pattern.ok_or(INVALID)?;
            let glob = glob::Glob::new(&pattern).ok_or("invalid glob pattern")?;
            Arguments::Find {
                pattern,
                glob,
                limit: small(raw.limit)?.unwrap_or(find_files::DEFAULT_LIMIT),
            }
        }
        BuiltinTool::EditFile | BuiltinTool::EditLines | BuiltinTool::WriteFile => {
            if path.is_empty() {
                return Err("a file path is required");
            }
            if protected(&path) {
                return Err("path is protected: AGENTS.md, ahi policy files, hook configuration, .gitignore, .git, .agents/skills, and .ahi/skills are never written by file tools");
            }
            only(no_paging && no_search && no_skill)?;
            if tool == EDIT_LINES {
                only(
                    raw.old.is_none()
                        && raw.new.is_none()
                        && raw.replace_all.is_none()
                        && raw.content.is_none()
                        && raw.overwrite.is_none(),
                )?;
                let hunks = edit_lines::validate(raw.edits.ok_or(INVALID)?)?;
                Arguments::EditLines { hunks }
            } else if tool == EDIT_FILE {
                only(raw.edits.is_none() && raw.content.is_none() && raw.overwrite.is_none())?;
                let old = raw.old.ok_or(INVALID)?;
                let new = raw.new.ok_or(INVALID)?;
                if old.is_empty() {
                    return Err("old must not be empty");
                }
                if old.len() > write_file::MAX_WRITE_BYTES
                    || new.len() > write_file::MAX_WRITE_BYTES
                {
                    return Err("text is larger than 8 MiB");
                }
                Arguments::Edit {
                    old,
                    new,
                    replace_all: raw.replace_all.unwrap_or(false),
                }
            } else {
                only(
                    raw.old.is_none()
                        && raw.new.is_none()
                        && raw.replace_all.is_none()
                        && raw.edits.is_none(),
                )?;
                let content = raw.content.ok_or(INVALID)?;
                if content.len() > write_file::MAX_WRITE_BYTES {
                    return Err("text is larger than 8 MiB");
                }
                if content.contains('\0') {
                    return Err("content must be text without NUL");
                }
                Arguments::Write {
                    content,
                    overwrite: raw.overwrite.unwrap_or(false),
                }
            }
        }
        BuiltinTool::SearchFiles => {
            only(
                raw.offset.is_none()
                    && raw.slices.is_none()
                    && raw.depth.is_none()
                    && raw.include_stats.is_none()
                    && no_write,
            )?;
            let pattern = raw.pattern.ok_or(INVALID)?;
            if pattern.is_empty() || pattern.len() > 512 {
                return Err("pattern must be 1 to 512 bytes");
            }
            let compiled_glob = match &raw.glob {
                Some(glob) => Some(glob::Glob::new(glob).ok_or("invalid glob pattern")?),
                None => None,
            };
            let context = match raw.context_lines {
                None => 0,
                Some(n) if n <= search_files::MAX_CONTEXT as u64 => n as usize,
                Some(_) => return Err("context_lines must be 0 to 5"),
            };
            if raw
                .extract
                .as_ref()
                .is_some_and(|value| !(1..=512).contains(&value.len()))
            {
                return Err("extract must be 1 to 512 bytes");
            }
            Arguments::Search {
                extract: raw.extract,
                pattern,
                literal: raw.literal.unwrap_or(false),
                ignore_case: raw.ignore_case.unwrap_or(false),
                glob: raw.glob,
                compiled_glob,
                limit: small(raw.limit)?.unwrap_or(search_files::DEFAULT_LIMIT),
                context,
            }
        }
        BuiltinTool::GitInspect
        | BuiltinTool::PlanScratch
        | BuiltinTool::EditFiles
        | BuiltinTool::WorkspaceCheckpoint => {
            unreachable!("delegated above before RawArguments parsing")
        }
    };
    Ok(PreparedCall {
        tool,
        path,
        arguments,
    })
}

/// A finished call: what the model receives, and for a write or a command,
/// what happened, for the audit log and for the screen.
#[derive(Default)]
pub(super) struct Executed {
    pub(super) content: String,
    pub(super) write: Option<WriteReport>,
    pub(super) command: Option<CommandReport>,
    pub(super) delegation: Option<delegate::DelegationReport>,
    pub(super) skill: Option<SkillReport>,
    pub(super) detail: Option<ToolDetail>,
}

/// A call that did not finish: the text the model and the operator see,
/// and for a command whether a process ran first. `None` is "not known from
/// here": a read or a write that failed in the workspace, where nothing
/// about a process applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolFailure {
    pub(super) message: String,
    pub(super) ran: Option<bool>,
}

impl From<&'static str> for ToolFailure {
    fn from(message: &'static str) -> Self {
        Self {
            message: message.into(),
            ran: None,
        }
    }
}

impl From<run_command::RunError> for ToolFailure {
    fn from(error: run_command::RunError) -> Self {
        Self {
            message: error.message.into(),
            ran: Some(error.ran),
        }
    }
}

/// Run an approved call. `toolchain_env` is the approving command rule's
/// pass-through list; other tools ignore it. `cancel` is the turn's flag: a
/// running command is killed when it is set. `Err` text is safe to show and
/// to send to the model.
#[allow(clippy::too_many_arguments)]
pub(super) fn execute(
    _auth: &crate::tool_policy::AuthorizedCall,
    call: &PreparedCall,
    workspace: &Workspace,
    skills: &crate::skills::Catalog,
    toolchain_env: &[String],
    command_sha256: Option<&str>,
    cancel: &AtomicBool,
    command_update: impl FnMut(CommandUpdate),
) -> Result<Executed, ToolFailure> {
    match &call.arguments {
        Arguments::Inspect(op) => Ok(Executed {
            content: git_inspect::run(workspace, &call.path, op, cancel)?,
            ..Default::default()
        }),
        Arguments::Scratch(op) => Ok(Executed {
            content: workspace.scratch.run(op)?,
            ..Default::default()
        }),
        Arguments::Skill { name, file } => load_skill::run(name, file, skills),
        Arguments::Delegate {
            prompt,
            task,
            timeout_secs,
            ..
        } => {
            let outcome = delegate::run(
                workspace.local_delegator.as_deref(),
                prompt,
                task.as_deref(),
                *timeout_secs,
                cancel,
            )?;
            Ok(Executed {
                content: outcome.content,
                detail: None,
                write: None,
                command: None,
                delegation: Some(outcome.report),
                skill: None,
            })
        }
        Arguments::Command {
            argv,
            timeout_secs,
            diagnostics,
            structured_output,
            ..
        }
        | Arguments::SkillCommand {
            argv,
            timeout_secs,
            diagnostics,
            structured_output,
        } => {
            let protocol_envelope = match &call.arguments {
                Arguments::Command {
                    protocol_envelope, ..
                } => *protocol_envelope,
                _ => false,
            };
            let ssh = call.ssh();
            let (content, report, mut output) =
                if let (Some(destination), Some(request)) = (ssh, diagnostics) {
                    remote_diagnostics::run(
                        call,
                        workspace,
                        destination,
                        request,
                        *timeout_secs,
                        cancel,
                        command_update,
                    )?
                } else {
                    let cwd = workspace
                        .resolve(if ssh.is_some() { "" } else { &call.path })
                        .map_err(|message| ToolFailure {
                            message: message.into(),
                            ran: Some(false),
                        })?;
                    let resolved;
                    let command = if let Some(destination) = ssh {
                        let program = helpers::analysis_program(workspace.root(), "ssh")
                            .ok_or("cannot find an operator-installed SSH client")?;
                        resolved = destination.endpoint.command(&program, &call.path, argv);
                        &resolved
                    } else if matches!(call.arguments, Arguments::SkillCommand { .. }) {
                        let skill = skills
                            .get(&argv[0])
                            .ok_or("no valid skill with that scoped ID is installed")?;
                        let program = crate::skills::script_program(skill, &argv[1])?;
                        resolved = std::iter::once(program)
                            .chain(argv[2..].iter().cloned())
                            .collect::<Vec<_>>();
                        &resolved
                    } else {
                        if let Some(expected_sha) = command_sha256 {
                            verify_pinned_command_sha256(workspace, &argv[0], expected_sha)
                                .map_err(|message| ToolFailure {
                                    message,
                                    ran: Some(false),
                                })?;
                        }
                        argv
                    };
                    let agent_environment;
                    let toolchain_env = if ssh.is_some() {
                        agent_environment = [String::from("SSH_AUTH_SOCK")];
                        &agent_environment[..]
                    } else {
                        toolchain_env
                    };
                    let build_content = !(*structured_output && diagnostics.is_none());
                    run_command::run_with_content_mode(
                        command,
                        &cwd,
                        *timeout_secs,
                        toolchain_env,
                        protocol_envelope && ssh.is_none(),
                        diagnostics
                            .as_ref()
                            .map(|request| (request, workspace.cache.as_path())),
                        build_content,
                        cancel,
                        command_update,
                    )
                    .map_err(|error| {
                        if ssh.is_some() {
                            ssh_target::transport_failure(error)
                        } else {
                            error.into()
                        }
                    })?
                };
            let content = if *structured_output && diagnostics.is_none() {
                verify_diagnostics::format_structured(
                    workspace,
                    report.exit_code,
                    report.duration_ms,
                    &output.stdout,
                    &output.stderr,
                )
            } else if protocol_envelope && report.exit_code == Some(0) && !output.stdout_cut {
                if let Some((model_content, display_stdout)) =
                    projected::parse_envelope_v1(&output.stdout)
                {
                    output.stdout = display_stdout;
                    model_content
                } else {
                    content
                }
            } else {
                content
            };
            Ok(Executed {
                content,
                detail: Some(ToolDetail::Command {
                    argv: call.recorded_argv().into_owned(),
                    exit_code: report.exit_code,
                    stdout: output.stdout,
                    stderr: output.stderr,
                    stdout_cut: output.stdout_cut,
                    stderr_cut: output.stderr_cut,
                }),
                write: None,
                command: Some(report),
                delegation: None,
                skill: None,
            })
        }
        Arguments::EditBatch(batch) => {
            let (content, write) = edit_files::run(workspace, batch)?;
            Ok(Executed {
                content,
                write,
                ..Default::default()
            })
        }
        Arguments::Checkpoint(op) => {
            let (content, write) = checkpoint::run(workspace, op)?;
            Ok(Executed {
                content,
                write,
                ..Default::default()
            })
        }
        Arguments::Edit {
            old,
            new,
            replace_all,
        } => {
            let (path, exists) = workspace.resolve_for_write(&call.path)?;
            if !exists {
                return Err("path does not exist or cannot be read".into());
            }
            let (content, report, texts) = edit_file::run(&path, old, new, *replace_all)?;
            Ok(Executed {
                content,
                write: Some(report),
                command: None,
                delegation: None,
                skill: None,
                detail: Some(ToolDetail::Write {
                    before: texts.before,
                    after: texts.after,
                }),
            })
        }
        Arguments::EditLines { hunks } => {
            let (path, exists) = workspace.resolve_for_write(&call.path)?;
            if !exists {
                return Err("path does not exist or cannot be read".into());
            }
            let (content, report, texts) = edit_lines::run(&path, hunks)?;
            Ok(Executed {
                content,
                write: Some(report),
                command: None,
                delegation: None,
                skill: None,
                detail: Some(ToolDetail::Write {
                    before: texts.before,
                    after: texts.after,
                }),
            })
        }
        Arguments::Write { content, overwrite } => {
            let (path, exists) = workspace.resolve_for_write(&call.path)?;
            let (content, report, texts) = write_file::run(&path, content, *overwrite, exists)?;
            Ok(Executed {
                content,
                write: Some(report),
                command: None,
                delegation: None,
                skill: None,
                detail: Some(ToolDetail::Write {
                    before: texts.before,
                    after: texts.after,
                }),
            })
        }
        Arguments::Read {
            offset,
            limit,
            slices,
            suggest_search,
        } => {
            let (content, lines) = match slices {
                Some(slices) => {
                    read_file::run_slices(workspace, &call.path, slices, read_file::MAX_BYTES)?
                }
                None => read_file::read_page(
                    workspace,
                    &call.path,
                    *offset,
                    *limit,
                    read_file::MAX_BYTES,
                    *suggest_search,
                )?,
            };
            Ok(Executed {
                detail: Some(ToolDetail::Read {
                    offset: *offset,
                    limit: *limit,
                    lines,
                }),
                content,
                write: None,
                command: None,
                delegation: None,
                skill: None,
            })
        }
        Arguments::List {
            depth,
            include_stats,
        } => {
            let path = workspace.resolve(&call.path)?;
            let content =
                list_dir::run_with_options(workspace, &path, &call.path, *depth, *include_stats)?;
            Ok(Executed {
                content,
                write: None,
                command: None,
                delegation: None,
                skill: None,
                detail: None,
            })
        }
        Arguments::Find {
            pattern,
            glob,
            limit,
        } => {
            let path = workspace.resolve(&call.path)?;
            let (content, matches) =
                find_files::run_compiled(workspace, &path, &call.path, glob, *limit)?;
            Ok(Executed {
                detail: Some(ToolDetail::Find {
                    pattern: pattern.clone(),
                    matches,
                }),
                content,
                write: None,
                command: None,
                delegation: None,
                skill: None,
            })
        }
        Arguments::Search {
            extract,
            pattern,
            literal,
            ignore_case,
            glob,
            compiled_glob,
            limit,
            context,
        } => {
            let path = workspace.resolve(&call.path)?;
            let (content, matches) = search_files::run(
                workspace,
                &path,
                &call.path,
                &search_files::Query {
                    pattern,
                    literal: *literal,
                    ignore_case: *ignore_case,
                    glob: glob.as_deref(),
                    compiled_glob: compiled_glob.as_ref(),
                    limit: *limit,
                    context: *context,
                    extract: extract.as_deref(),
                    cancel,
                },
            )?;
            Ok(Executed {
                detail: Some(ToolDetail::Search {
                    pattern: pattern.clone(),
                    literal: *literal,
                    glob: glob.clone(),
                    matches,
                }),
                content,
                write: None,
                command: None,
                delegation: None,
                skill: None,
            })
        }
    }
}

/// Verify that a workspace-relative command executable matches its policy-pinned
/// SHA-256 digest before spawning (refusing symlinks and out-of-workspace paths).
fn verify_pinned_command_sha256(
    workspace: &Workspace,
    program: &str,
    expected_hex: &str,
) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let normalized = normalize_relative_path(program)
        .filter(|p| !p.is_empty() && program.contains('/'))
        .ok_or_else(|| "pinned command_sha256 requires a workspace-relative path".to_string())?;
    let opened = workspace
        .open_read(&normalized)
        .map_err(|err| format!("cannot verify pinned executable `{program}`: {err}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    let mut reader = opened.file;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| format!("cannot hash pinned executable `{program}`: {err}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let mut digest = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(digest, "{byte:02x}");
    }
    if digest != expected_hex {
        return Err(format!(
            "executable `{program}` SHA-256 mismatch (expected {expected_hex}, got {digest})"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    let arguments = match arguments {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn preparation_is_strict_and_lexical() {
        let ok = |name, args| prepare(&call("c", name, args)).unwrap();
        assert_eq!(
            ok(READ_FILE, json!({"path": "./src//main.rs"})),
            PreparedCall {
                tool: READ_FILE,
                path: "src/main.rs".into(),
                arguments: Arguments::Read {
                    offset: None,
                    limit: None,
                    slices: None,
                    suggest_search: false,
                }
            }
        );
        assert_eq!(
            ok(READ_FILE, json!({"path": "a", "offset": 10, "limit": 5})).arguments,
            Arguments::Read {
                offset: Some(10),
                limit: Some(5),
                slices: None,
                suggest_search: false,
            }
        );
        assert_eq!(ok(LIST_DIR, json!({})).target(), ".");
        assert_eq!(
            ok(READ_FILE, json!({"path": "a/b/c"})).grant_prefix(),
            "a/b"
        );
        assert_eq!(ok(READ_FILE, json!({"path": "top"})).grant_prefix(), "");
        assert_eq!(ok(LIST_DIR, json!({"path": "a/b"})).grant_prefix(), "a/b");
        let find = ok(FIND_FILES, json!({"pattern": "*.rs", "path": "src"}));
        assert_eq!(find.grant_prefix(), "src");
        assert_eq!(find.target(), "src");
        assert_eq!(
            find.arguments,
            Arguments::Find {
                pattern: "*.rs".into(),
                glob: glob::Glob::new("*.rs").unwrap(),
                limit: 200
            }
        );
        assert_eq!(
            ok(SEARCH_FILES, json!({"pattern": "fn main", "literal": true})).arguments,
            Arguments::Search {
                extract: None,
                pattern: "fn main".into(),
                literal: true,
                ignore_case: false,
                glob: None,
                compiled_glob: None,
                limit: 100,
                context: 0
            }
        );
        // Empty placeholder strings select nothing, as run_command already
        // tolerates; a stray empty optional field never rejects a call.
        assert_eq!(
            ok(SEARCH_FILES, json!({"pattern": "fn main", "glob": ""})).arguments,
            Arguments::Search {
                extract: None,
                pattern: "fn main".into(),
                literal: false,
                ignore_case: false,
                glob: None,
                compiled_glob: None,
                limit: 100,
                context: 0
            }
        );
        assert_eq!(
            ok(LIST_DIR, json!({"glob": "", "file": ""})).arguments,
            Arguments::List {
                depth: 1,
                include_stats: false,
            }
        );
        assert_eq!(
            ok(LOAD_SKILL, json!({"name": "repo/review", "file": ""})).arguments,
            Arguments::Skill {
                name: vec!["repo/review".into()],
                file: None
            }
        );
        // Naming the instructions file is the whole skill, not a reference.
        assert_eq!(
            ok(
                LOAD_SKILL,
                json!({"name": "repo/review", "file": "SKILL.md"})
            )
            .arguments,
            Arguments::Skill {
                name: vec!["repo/review".into()],
                file: None
            }
        );
        for (name, args, expected) in [
            ("bash", json!({}), "unknown tool"),
            (READ_FILE, json!({}), INVALID),
            (READ_FILE, json!({"path": 3}), INVALID),
            (READ_FILE, json!({"path": "a", "x": 1}), INVALID),
            (READ_FILE, json!({"path": "a", "offset": 0}), INVALID),
            (READ_FILE, json!({"path": "a", "pattern": "x"}), INVALID),
            (LIST_DIR, json!({"limit": 3}), INVALID),
            (FIND_FILES, json!({}), INVALID),
            (FIND_FILES, json!({"pattern": "[x"}), "invalid glob pattern"),
            (FIND_FILES, json!({"pattern": "*", "glob": "*"}), INVALID),
            (
                SEARCH_FILES,
                json!({"pattern": ""}),
                "pattern must be 1 to 512 bytes",
            ),
            (
                SEARCH_FILES,
                json!({"pattern": "a", "glob": "[x"}),
                "invalid glob pattern",
            ),
            (
                READ_FILE,
                json!({"path": "."}),
                "read_file needs a file path",
            ),
            (
                READ_FILE,
                json!({"path": "../secret"}),
                "path must be relative to the working directory, without `..`",
            ),
            (
                LIST_DIR,
                json!({"path": "/etc"}),
                "path must be relative to the working directory, without `..`",
            ),
        ] {
            assert_eq!(
                prepare(&call("c", name, args.clone())),
                Err(expected),
                "{name} {args}"
            );
        }
    }

    #[test]
    fn schemas_follow_the_enabled_builtins() {
        let names = |enabled: &[&str]| {
            schemas(
                &enabled.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &[],
                &Default::default(),
                None,
                false,
            )
            .into_iter()
            .map(|schema| schema.name.to_string())
            .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&[SEARCH_FILES, LIST_DIR, READ_FILE]),
            [READ_FILE, LIST_DIR, SEARCH_FILES]
        );
        assert_eq!(
            names(&[EDIT_LINES, EDIT_FILE, READ_FILE]),
            [READ_FILE, EDIT_FILE, EDIT_LINES]
        );
        assert_eq!(names(&[LIST_DIR]), [LIST_DIR]);
        assert!(names(&[]).is_empty());
    }

    fn fixture(purpose: &str) -> (PathBuf, Workspace) {
        let root = crate::fixture_directory::create_unique_fixture_directory(purpose);
        fs::create_dir(root.join("state")).unwrap();
        fs::write(root.join("state/models.json"), "{}").unwrap();
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join("state")),
        )
        .unwrap();
        (root, workspace)
    }

    fn ok(name: &str, args: Value) -> PreparedCall {
        prepare(&call("c", name, args)).unwrap()
    }

    #[test]
    fn plan_inspects_git_without_running_configured_programs_or_refreshing_the_index() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let repo = git2::Repository::init(&root).unwrap();
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(base.path().join("state")),
        )
        .unwrap();
        use std::path::Path;
        let file = "a && b.txt";
        fs::write(root.join(file), "before\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(file)).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Fixture", "test@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "first version", &tree, &[])
            .unwrap();
        fs::write(root.join(file), "staged\n").unwrap();
        index.add_path(Path::new(file)).unwrap();
        index.write().unwrap();
        fs::write(root.join(file), "after\n").unwrap();
        repo.config()
            .unwrap()
            .set_str("diff.external", "not-an-executable")
            .unwrap();
        let snapshot = fs::read(repo.path().join("index")).unwrap();
        for (args, want) in [
            (json!({"operation":"status"}), file),
            (json!({"operation":"diff","path":file}), "+after"),
            (json!({"operation":"diff","staged":true}), "+staged"),
            (
                json!({"operation":"log","path":file,"count":1}),
                "first version",
            ),
        ] {
            assert!(run_text(&ok("git_inspect", args), &workspace)
                .unwrap()
                .contains(want));
        }
        for args in [
            json!({"operation":"log","argv":["--output=oops"]}),
            json!({"operation":"diff","path":"../outside"}),
            json!({"operation":"checkout"}),
            json!({"operation":"log","count":51}),
        ] {
            assert!(prepare(&call("c", "git_inspect", args)).is_err());
        }
        assert_eq!(fs::read(repo.path().join("index")).unwrap(), snapshot);
    }

    #[test]
    fn scratch_is_explicit_and_isolated_from_workspace_files() {
        let (dir, ws) = fixture("scratch");
        let read = ok("plan_scratch", json!({"operation":"read"}));
        run_text(
            &ok(
                "plan_scratch",
                json!({"operation":"write","content":"draft"}),
            ),
            &ws,
        )
        .unwrap();
        assert_eq!(run_text(&read, &ws).unwrap(), "draft");
        assert!(prepare(&call(
            "c",
            "plan_scratch",
            json!({"operation":"write","path":"README.md","content":"new"})
        ))
        .is_err());
        assert!(!dir.join("README.md").exists());
        assert_eq!(
            Scratch::default()
                .run(&plan_scratch::Operation::Read {})
                .unwrap(),
            ""
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Tests never cancel a call unless they say so.
    static NEVER: AtomicBool = AtomicBool::new(false);

    fn run_text(call: &PreparedCall, workspace: &Workspace) -> Result<String, String> {
        execute(
            &crate::tool_policy::AuthorizedCall::from_approve(
                crate::tool_policy::Verdict::Approve {
                    rule_id: "test".into(),
                },
            )
            .expect("test approval"),
            call,
            workspace,
            &crate::skills::Catalog::default(),
            &[],
            None,
            &NEVER,
            |_| {},
        )
        .map(|executed| executed.content)
        .map_err(|failure| failure.message)
    }

    fn read(workspace: &Workspace, path: &str) -> Result<String, String> {
        run_text(
            &PreparedCall {
                tool: READ_FILE,
                path: path.into(),
                arguments: Arguments::Read {
                    offset: None,
                    limit: None,
                    slices: None,
                    suggest_search: false,
                },
            },
            workspace,
        )
    }

    fn list(workspace: &Workspace, path: &str) -> Result<String, String> {
        run_text(
            &PreparedCall {
                tool: LIST_DIR,
                path: path.into(),
                arguments: Arguments::List {
                    depth: 1,
                    include_stats: false,
                },
            },
            workspace,
        )
    }

    #[test]
    fn execution_reads_lists_and_refuses_escapes() {
        let (root, workspace) = fixture("tools-exec");
        let outside = crate::fixture_directory::create_unique_fixture_directory("tools-outside");
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("binary"), [0xff, 0xfe, 0x00]).unwrap();
        fs::write(root.join("big"), "x".repeat(70 * 1024)).unwrap();
        fs::write(outside.join("secret"), "secret").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret"), root.join("link")).unwrap();
            std::os::unix::fs::symlink(root.join("src"), root.join("inner")).unwrap();
        }
        assert_eq!(
            read(&workspace, "src/main.rs").unwrap(),
            "[lines 1-1 of 1]\n1 | fn main() {}\n"
        );
        assert_eq!(
            read(&workspace, "binary"),
            Err("file is not UTF-8 text".into())
        );
        assert!(read(&workspace, "big")
            .unwrap_err()
            .contains("requested line exceeds the 64 KiB page limit"));
        assert_eq!(
            read(&workspace, "src"),
            Err("not a regular file".into()),
            "no routing: a listing needs its own approval"
        );
        let state = Err("path is inside ahi's own directories, which tools cannot read".into());
        assert_eq!(read(&workspace, "state/models.json"), state);
        assert_eq!(list(&workspace, "state"), state);
        for (tool, path) in [
            (READ_FILE, "STATE/models.json"),
            (LIST_DIR, "State"),
            (READ_FILE, "SRC/main.rs"),
        ] {
            let result = if tool == READ_FILE {
                read(&workspace, path)
            } else {
                list(&workspace, path)
            };
            assert!(
                matches!(
                    result.as_ref().map_err(String::as_str),
                    Err("path must be spelled exactly as on disk; symbolic links and case variants are refused")
                        | Err("path does not exist or cannot be read")
                ),
                "{path}: {result:?}"
            );
        }
        assert_eq!(
            list(&workspace, "src/main.rs"),
            Err("not a directory".into())
        );
        assert_eq!(
            read(&workspace, "missing"),
            Err("path does not exist or cannot be read".into())
        );
        #[cfg(unix)]
        {
            let listing = list(&workspace, "").unwrap();
            assert_eq!(listing, "big\nbinary\ninner@\nlink@\nsrc/\nstate/");
            let escaped = "path must be spelled exactly as on disk; symbolic links and case variants are refused";
            assert_eq!(read(&workspace, "link"), Err(escaped.into()));
            assert_eq!(read(&workspace, "inner/main.rs"), Err(escaped.into()));
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn search_emits_unambiguous_paths_for_filenames_containing_colons() {
        let (root, workspace) = fixture("colon-search");
        fs::write(root.join("notes"), "decoy").unwrap();
        fs::write(root.join("notes:2:old.txt"), "\n\n\n\n\n\nneedle\n").unwrap();
        let prepared = prepare(&call("s", SEARCH_FILES, json!({"pattern":"needle"}))).unwrap();
        assert_eq!(
            run_text(&prepared, &workspace).unwrap(),
            r#""notes:2:old.txt":7:needle"#
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn paging_and_search_details_count_data_rows_not_protocol_notes() {
        let (root, workspace) = fixture("tools-counts");
        fs::write(root.join("lines.txt"), "first\r\nred\r\nred\r\n").unwrap();
        let run = |name, args| {
            let prepared = prepare(&call("c", name, args)).unwrap();
            execute(
                &crate::tool_policy::AuthorizedCall::from_approve(
                    crate::tool_policy::Verdict::Approve {
                        rule_id: "test".into(),
                    },
                )
                .expect("test approval"),
                &prepared,
                &workspace,
                &crate::skills::Catalog::default(),
                &[],
                None,
                &NEVER,
                |_| {},
            )
            .unwrap()
        };
        assert!(matches!(
            run(READ_FILE, json!({"path":"lines.txt","offset":2,"limit":1})).detail,
            Some(ToolDetail::Read { lines: 1, .. })
        ));
        let matches = run(SEARCH_FILES, json!({"pattern":"^red$","limit":1}));
        assert!(matches
            .content
            .starts_with("lines.txt:2:red\n[1 more match"));
        assert!(matches!(
            matches.detail,
            Some(ToolDetail::Search { matches: 1, .. })
        ));
        let no_matches = run(SEARCH_FILES, json!({"pattern":"^$"}));
        assert_eq!(no_matches.content, "[no matches]");
        assert!(matches!(
            no_matches.detail,
            Some(ToolDetail::Search { matches: 0, .. })
        ));
        assert!(matches!(
            run(FIND_FILES, json!({"pattern":"*.no-such-extension"})).detail,
            Some(ToolDetail::Find { matches: 0, .. })
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finding_and_searching_are_sorted_bounded_and_honor_gitignore() {
        let (root, workspace) = fixture("tools-search");
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {\n    helper();\n}\n").unwrap();
        fs::write(
            root.join("src/deep/lib.rs"),
            "pub fn helper() {}\nfn Main() {}\n",
        )
        .unwrap();
        fs::write(root.join("src/notes.log"), "fn main\n").unwrap();
        fs::write(root.join("target/debug/out.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("docs/guide.md"), "Call `fn main` first.\n").unwrap();
        fs::write(
            root.join("docs/image.bin"),
            [0x66, 0x6e, 0x20, 0x6d, 0x61, 0x69, 0x6e, 0x00],
        )
        .unwrap();
        let find = |path: &str, pattern: &str, limit| {
            run_text(
                &PreparedCall {
                    tool: FIND_FILES,
                    path: path.into(),
                    arguments: Arguments::Find {
                        pattern: pattern.into(),
                        glob: glob::Glob::new(pattern).unwrap(),
                        limit,
                    },
                },
                &workspace,
            )
            .unwrap()
        };
        assert_eq!(find("", "*.rs", 200), "src/deep/lib.rs\nsrc/main.rs");
        assert_eq!(find("src", "*.rs", 200), "src/deep/lib.rs\nsrc/main.rs");
        assert_eq!(
            find("", "src/*.rs", 200),
            "src/main.rs",
            "anchored to one level"
        );
        assert_eq!(
            find("src", "deep/*", 200),
            "src/deep/lib.rs",
            "anchored below the searched directory"
        );
        assert_eq!(find("", "*.log", 200), "[no matches]", "gitignored");
        assert_eq!(
            find("", "models.json", 200),
            "[no matches]",
            "ahi directory pruned"
        );
        assert_eq!(find("", "d*", 200), "docs/\nsrc/deep/");
        assert_eq!(
            find("", "*.rs", 1),
            "src/deep/lib.rs\n[1 more match not shown; raise limit or narrow the pattern]"
        );
        let search =
            |path: &str, pattern: &str, literal, ignore_case, glob: Option<&str>, limit| {
                run_text(
                    &PreparedCall {
                        tool: SEARCH_FILES,
                        path: path.into(),
                        arguments: Arguments::Search {
                            extract: None,
                            pattern: pattern.into(),
                            literal,
                            ignore_case,
                            glob: glob.map(str::to_string),
                            compiled_glob: glob.and_then(glob::Glob::new),
                            limit,
                            context: 0,
                        },
                    },
                    &workspace,
                )
            };
        assert_eq!(
            search("", "fn main", true, false, None, 100).unwrap(),
            "docs/guide.md:1:Call `fn main` first.\nsrc/main.rs:1:fn main() {\n[1 binary or oversized files skipped]"
        );
        assert_eq!(
            search("", "fn main", true, false, Some("*.rs"), 100).unwrap(),
            "src/main.rs:1:fn main() {"
        );
        assert_eq!(
            search("", "fn main", false, true, Some("*.rs"), 100).unwrap(),
            "src/deep/lib.rs:2:fn Main() {}\nsrc/main.rs:1:fn main() {"
        );
        assert_eq!(
            search("src", r"fn \w+\(\)", false, false, None, 100).unwrap(),
            "src/deep/lib.rs:1:pub fn helper() {}\nsrc/deep/lib.rs:2:fn Main() {}\nsrc/main.rs:1:fn main() {"
        );
        assert_eq!(
            search("src", r"fn \w+\(\)", false, false, None, 1).unwrap(),
            "src/deep/lib.rs:1:pub fn helper() {}\n[2 more matches not shown; raise limit or narrow the path, glob, or pattern]"
        );
        assert_eq!(
            search("", "fn main(", false, false, None, 100),
            Err("invalid regular expression".into())
        );
        assert_eq!(
            search("", "nothing here", true, false, None, 100).unwrap(),
            "[no matches]\n[1 binary or oversized files skipped]"
        );
        assert_eq!(
            search("src/main.rs", "x", true, false, None, 1),
            Err("not a directory".into())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reading_numbers_lines_pages_and_names_the_next_offset() {
        let (root, workspace) = fixture("tools-paging");
        let lines: Vec<String> = (1..=12).map(|n| format!("line {n}")).collect();
        fs::write(root.join("twelve.txt"), lines.join("\n") + "\n").unwrap();
        fs::write(root.join("crlf.txt"), "a\r\nb\r\n").unwrap();
        fs::write(root.join("blank.txt"), "a\n\nb\n").unwrap();
        fs::write(root.join("no-newline.txt"), "a\nb\r").unwrap();
        fs::write(root.join("empty.txt"), "").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        let view = |path: &str, offset, limit| {
            run_text(
                &PreparedCall {
                    tool: READ_FILE,
                    path: path.into(),
                    arguments: Arguments::Read {
                        offset,
                        limit,
                        slices: None,
                        suggest_search: false,
                    },
                },
                &workspace,
            )
        };
        let numbered: String = (1..=12).map(|n| format!("{n:>2} | line {n}\n")).collect();
        assert_eq!(
            view("twelve.txt", None, None).unwrap(),
            format!("[lines 1-12 of 12]\n{numbered}"),
            "every page is framed and numbered, the whole file included"
        );
        assert_eq!(
            view("twelve.txt", Some(9), Some(2)).unwrap(),
            "[lines 9-10 of 12]\n 9 | line 9\n10 | line 10\n"
        );
        assert_eq!(
            view("crlf.txt", None, None).unwrap(),
            "[lines 1-2 of 2]\n1 | a\n2 | b\n",
            "line endings are the file's business, not the page's"
        );
        assert_eq!(
            view("no-newline.txt", None, None).unwrap(),
            "[lines 1-2 of 2]\n1 | a\n2 | b\r\n"
        );
        assert_eq!(
            view("blank.txt", None, None).unwrap(),
            "[lines 1-3 of 3]\n1 | a\n2 | \n3 | b\n",
            "a blank line keeps its prefix, trailing space included"
        );
        assert_eq!(view("empty.txt", None, None).unwrap(), "[empty file]\n");
        assert_eq!(
            view("dir", None, None),
            Err("not a regular file".into()),
            "no routing: a listing needs its own approval"
        );
        assert_eq!(
            view("empty.txt", Some(2), None),
            Err("offset is past the end of the file".into())
        );
        assert_eq!(
            view("twelve.txt", Some(13), None),
            Err("offset is past the end of the file".into())
        );
        // The default page is 250 lines; limit raises it to 1000 at most.
        let many: String = (1..=3000).map(|n| format!("{n:0>30}\n")).collect();
        fs::write(root.join("many.txt"), &many).unwrap();
        let first = view("many.txt", None, None).unwrap();
        assert!(
            first.starts_with("[lines 1-250 of 3000]\n  1 | 0000"),
            "{}",
            &first[..60]
        );
        assert_eq!(first.lines().count(), 251);
        let big = view("many.txt", None, Some(5000)).unwrap();
        assert!(
            big.starts_with("[lines 1-1000 of 3000]\n"),
            "{}",
            &big[..40]
        );
        assert_eq!(big.lines().count(), 1001);
        // The byte cap, prefixes included, still bounds a page of long lines.
        let long: String = (1..=1000).map(|n| format!("{n:0>100}\n")).collect();
        fs::write(root.join("long.txt"), &long).unwrap();
        let capped = view("long.txt", None, Some(1000)).unwrap();
        let shown = capped.lines().count() - 1;
        assert!(shown < 1000, "{shown}");
        assert!(capped.starts_with(&format!("[lines 1-{shown} of 1000]\n")));
        assert!(capped.len() <= read_file::MAX_BYTES);
        let framing = "[lines 1-1 of 2]\n1 | \n";
        let maximum = "x".repeat(read_file::MAX_BYTES - framing.len());
        fs::write(root.join("boundary.txt"), format!("{maximum}\nnext\n")).unwrap();
        let exact = view("boundary.txt", None, Some(1)).unwrap();
        assert_eq!(exact.len(), read_file::MAX_BYTES);
        assert!(exact.ends_with('\n'));
        fs::write(root.join("boundary.txt"), format!("{maximum}x\nnext\n")).unwrap();
        assert!(view("boundary.txt", None, Some(1)).is_err());
        assert_eq!(
            view("boundary.txt", Some(2), None).unwrap(),
            "[lines 2-2 of 2]\n2 | next\n"
        );
        let prepared = prepare(&call(
            "v",
            READ_FILE,
            json!({"path": "twelve.txt", "offset": 2, "limit": 3}),
        ))
        .unwrap();
        let executed = execute(
            &crate::tool_policy::AuthorizedCall::from_approve(
                crate::tool_policy::Verdict::Approve {
                    rule_id: "test".into(),
                },
            )
            .expect("test approval"),
            &prepared,
            &workspace,
            &crate::skills::Catalog::default(),
            &[],
            None,
            &NEVER,
            |_| {},
        )
        .unwrap();
        assert!(matches!(
            executed.detail,
            Some(ToolDetail::Read {
                offset: Some(2),
                limit: Some(3),
                lines: 3,
            })
        ));
        assert_eq!(
            prepare(&call("v", READ_FILE, json!({}))),
            Err(INVALID),
            "a path is required"
        );
        assert_eq!(
            prepare(&call(
                "v",
                READ_FILE,
                json!({"path": "twelve.txt", "pattern": "x"})
            )),
            Err(INVALID)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn line_edits_apply_original_ranges_and_report_only_coordinates() {
        let (root, workspace) = fixture("tools-edit-lines");
        fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        fs::write(root.join("crlf.txt"), "one\r\ntwo\r\nthree").unwrap();
        fs::write(root.join("ahi.tools.yaml"), "version: 1\n").unwrap();
        let edit = |path: &str, edits: Value| -> Result<String, String> {
            let prepared = prepare(&call(
                "e",
                EDIT_LINES,
                json!({"path": path, "edits": edits}),
            ))
            .map_err(String::from)?;
            execute(
                &crate::tool_policy::AuthorizedCall::from_approve(
                    crate::tool_policy::Verdict::Approve {
                        rule_id: "test".into(),
                    },
                )
                .expect("test approval"),
                &prepared,
                &workspace,
                &crate::skills::Catalog::default(),
                &[],
                None,
                &NEVER,
                |_| {},
            )
            .map(|executed| executed.content)
            .map_err(|failure| failure.message)
        };
        // Hunks arrive in any order and address the file as it was: the
        // first shrinks, the second grows, and the diff numbers the result.
        let done = edit(
            "a.txt",
            json!([
                {"start_line": 4, "end_line": 5, "new": "FOUR\nFIVE\nSIX\n"},
                {"start_line": 1, "end_line": 2, "new": "ONE"}
            ]),
        )
        .unwrap();
        assert_eq!(
            done,
            "edited a.txt: 2 hunks, +4 -4 lines\n\
             @@ -1,2 +1,1 @@\n\
             @@ -4,2 +3,3 @@\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).unwrap(),
            "ONE\nthree\nFOUR\nFIVE\nSIX\n"
        );
        // The approval prompt sees counts, never text.
        let prepared = ok(
            EDIT_LINES,
            json!({"path": "a.txt", "edits": [{"start_line": 2, "new": ""}]}),
        );
        assert_eq!(prepared.detail(), "1 hunk, +0 -1 lines");
        assert_eq!(prepared.target(), "a.txt");
        assert_eq!(prepared.grant_prefix(), "");
        let deleted = edit("a.txt", json!([{"start_line": 2, "new": ""}])).unwrap();
        assert_eq!(
            deleted,
            "edited a.txt: 1 hunk, +0 -1 lines\n@@ -2,1 +1,0 @@\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).unwrap(),
            "ONE\nFOUR\nFIVE\nSIX\n"
        );
        // CRLF and a missing final newline are the file's and stay so; the
        // model's \n and \r\n both mean a line break.
        edit(
            "crlf.txt",
            json!([
                {"start_line": 2, "new": "TWO\r\n2b"},
                {"start_line": 3, "new": "THREE\n"}
            ]),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("crlf.txt")).unwrap(),
            "one\r\nTWO\r\n2b\r\nTHREE"
        );
        edit("crlf.txt", json!([{"start_line": 4, "new": ""}])).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("crlf.txt")).unwrap(),
            "one\r\nTWO\r\n2b"
        );
        for (source, expected) in [
            ("one\r\ntwo\nthree", "one\r\ntwo"),
            ("one\ntwo\r\nthree", "one\ntwo"),
        ] {
            fs::write(root.join("mixed.txt"), source).unwrap();
            edit("mixed.txt", json!([{"start_line": 3, "new": ""}])).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("mixed.txt")).unwrap(),
                expected
            );
            edit("mixed.txt", json!([{"start_line": 2, "new": "last\r"}])).unwrap();
            assert!(fs::read_to_string(root.join("mixed.txt"))
                .unwrap()
                .ends_with("last\r"));
        }
        // A range past the end writes nothing and says what to do.
        let before = fs::read_to_string(root.join("a.txt")).unwrap();
        assert_eq!(
            edit("a.txt", json!([{"start_line": 4, "end_line": 9, "new": "x"}])),
            Err("lines 4-9 are past the end of the file (4 lines); view the file again before editing".into())
        );
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), before);
        // Lexical rejections, before any file is read.
        for (edits, expected) in [
            (json!([]), "edits must list 1 to 64 hunks"),
            (
                json!([{"start_line": 0, "new": "x"}]),
                "start_line is a 1-based line number",
            ),
            (
                json!([{"start_line": 3, "end_line": 2, "new": "x"}]),
                "end_line must not be before start_line",
            ),
            (
                json!([{"start_line": 1, "end_line": 3, "new": "x"}, {"start_line": 3, "new": "y"}]),
                "hunks overlap; give each line to one hunk only",
            ),
            (
                json!([{"start_line": 1, "new": "a\u{0}b"}]),
                "new must be text without NUL",
            ),
            (json!([{"start_line": 1, "new": "x", "old": "y"}]), INVALID),
            (json!([{"start_line": 1}]), INVALID),
        ] {
            assert_eq!(
                prepare(&call(
                    "e",
                    EDIT_LINES,
                    json!({"path": "a.txt", "edits": edits})
                ))
                .err(),
                Some(expected),
                "{edits}"
            );
        }
        // Keys of the sibling tools are rejected both ways.
        assert_eq!(
            prepare(&call(
                "e",
                EDIT_LINES,
                json!({"path": "a.txt", "edits": [{"start_line": 1, "new": "x"}], "old": "y", "new": "z"})
            ))
            .err(),
            Some(INVALID)
        );
        assert_eq!(
            prepare(&call(
                "e",
                EDIT_FILE,
                json!({"path": "a.txt", "old": "y", "new": "z", "edits": []})
            ))
            .err(),
            Some(INVALID)
        );
        assert!(prepare(&call(
            "e",
            EDIT_LINES,
            json!({"path": "ahi.tools.yaml", "edits": [{"start_line": 1, "new": "x"}]})
        ))
        .unwrap_err()
        .starts_with("path is protected"));
        assert_eq!(
            edit("missing.txt", json!([{"start_line": 1, "new": "x"}])),
            Err("path does not exist or cannot be read".into())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extraction_filters_whole_lines_before_display_and_match_limits() {
        let (root, workspace) = fixture("search-extract");
        fs::write(
            root.join("a.txt"),
            format!(
                "id=0\nignored\nid=1\r\nanchor\r\n{}id=2 id=3\nanchor\nid=4",
                "x".repeat(4096)
            ),
        )
        .unwrap();
        let extract = |limit, expression: &str| {
            let prepared = prepare(&call(
                "s",
                SEARCH_FILES,
                json!({
                    "pattern":"^anchor", "context_lines":1, "limit":limit, "extract":expression
                }),
            ))
            .unwrap();
            run_text(&prepared, &workspace)
        };
        assert_eq!(
            extract(3, r"id=\d").unwrap(),
            "a.txt:3:id=1\na.txt:5:id=2\na.txt:7:id=4"
        );
        assert_eq!(extract(1, "id=4").unwrap(), "a.txt:7:id=4");
        assert_eq!(extract(1, "id=0").unwrap(), "[no matches]");
        assert_eq!(
            extract(1, r"id=\d").unwrap(),
            "a.txt:3:id=1\n[more extractions omitted at match or output limit]"
        );
        assert!(extract(1, "[").is_err());
        assert!(prepare(&call(
            "s",
            SEARCH_FILES,
            json!({"pattern":"a","extract":"x".repeat(513)})
        ))
        .is_err());
        assert!(prepare(&call("f", FIND_FILES, json!({"pattern":"*","extract":"x"}))).is_err());

        fs::write(
            root.join("a.txt"),
            format!("anchor {}\n", "é".repeat(300)).repeat(500),
        )
        .unwrap();
        let output = extract(500, "é+").unwrap();
        assert!(output.len() <= search_files::MAX_OUTPUT_BYTES);
        assert!(output.contains("...\n"));
        assert!(output.ends_with("[more extractions omitted at match or output limit]"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn search_context_frames_matches_without_counting_toward_the_limit() {
        let (root, workspace) = fixture("tools-context");
        fs::write(
            root.join("a.txt"),
            "l1\nl2\nneedle 3\nl4\nl5\nl6\nl7\nneedle 8\nneedle 9\nl10\n",
        )
        .unwrap();
        let search = |context, limit| {
            run_text(
                &PreparedCall {
                    tool: SEARCH_FILES,
                    path: String::new(),
                    arguments: Arguments::Search {
                        extract: None,
                        pattern: "needle".into(),
                        literal: true,
                        ignore_case: false,
                        glob: None,
                        compiled_glob: None,
                        limit,
                        context,
                    },
                },
                &workspace,
            )
            .unwrap()
        };
        assert_eq!(
            search(1, 100),
            "a.txt:2-l2\na.txt:3:needle 3\na.txt:4-l4\n--\na.txt:7-l7\na.txt:8:needle 8\na.txt:9:needle 9\na.txt:10-l10"
        );
        // Adjacent groups join without a separator; no line appears twice.
        assert_eq!(
            search(2, 100),
            "a.txt:1-l1\na.txt:2-l2\na.txt:3:needle 3\na.txt:4-l4\na.txt:5-l5\na.txt:6-l6\na.txt:7-l7\na.txt:8:needle 8\na.txt:9:needle 9\na.txt:10-l10"
        );
        // The limit counts matches: the context after the last shown match
        // prints, the lead-in to an unshown one does not.
        assert_eq!(
            search(1, 1),
            "a.txt:2-l2\na.txt:3:needle 3\na.txt:4-l4\n[2 more matches not shown; raise limit or narrow the path, glob, or pattern]"
        );
        assert_eq!(
            search(2, 1),
            "a.txt:1-l1\na.txt:2-l2\na.txt:3:needle 3\na.txt:4-l4\na.txt:5-l5\n[2 more matches not shown; raise limit or narrow the path, glob, or pattern]"
        );
        assert_eq!(
            search(1, 2),
            "a.txt:2-l2\na.txt:3:needle 3\na.txt:4-l4\n--\na.txt:7-l7\na.txt:8:needle 8\na.txt:9-needle 9\n[1 more match not shown; raise limit or narrow the path, glob, or pattern]"
        );
        assert_eq!(
            search(0, 100),
            "a.txt:3:needle 3\na.txt:8:needle 8\na.txt:9:needle 9"
        );
        let prepared = prepare(&call(
            "s",
            SEARCH_FILES,
            json!({"pattern": "needle", "context_lines": 1}),
        ))
        .unwrap();
        let executed = execute(
            &crate::tool_policy::AuthorizedCall::from_approve(
                crate::tool_policy::Verdict::Approve {
                    rule_id: "test".into(),
                },
            )
            .expect("test approval"),
            &prepared,
            &workspace,
            &crate::skills::Catalog::default(),
            &[],
            None,
            &NEVER,
            |_| {},
        )
        .unwrap();
        assert!(matches!(
            executed.detail,
            Some(ToolDetail::Search { matches: 3, .. })
        ));
        assert_eq!(
            prepare(&call(
                "s",
                SEARCH_FILES,
                json!({"pattern": "needle", "context_lines": 6}),
            )),
            Err("context_lines must be 0 to 5")
        );
        assert_eq!(
            prepare(&call(
                "f",
                FIND_FILES,
                json!({"pattern": "*.txt", "context_lines": 1}),
            )),
            Err(INVALID)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn writes_are_exact_atomic_confined_and_protected() {
        let (root, workspace) = fixture("tools-write");
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "fn a() {}\nfn b() {}\nfn a() {}\n").unwrap();
        fs::write(root.join("ahi.tools.yaml"), "version: 1\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("src/lib.rs"), root.join("link.rs")).unwrap();
        let edit = |path: &str, old: &str, new: &str, replace_all| {
            execute(
                &crate::tool_policy::AuthorizedCall::from_approve(
                    crate::tool_policy::Verdict::Approve {
                        rule_id: "test".into(),
                    },
                )
                .expect("test approval"),
                &PreparedCall {
                    tool: EDIT_FILE,
                    path: path.into(),
                    arguments: Arguments::Edit {
                        old: old.into(),
                        new: new.into(),
                        replace_all,
                    },
                },
                &workspace,
                &crate::skills::Catalog::default(),
                &[],
                None,
                &NEVER,
                |_| {},
            )
            .map_err(|failure| failure.message)
        };
        let write = |path: &str, content: &str, overwrite| {
            execute(
                &crate::tool_policy::AuthorizedCall::from_approve(
                    crate::tool_policy::Verdict::Approve {
                        rule_id: "test".into(),
                    },
                )
                .expect("test approval"),
                &PreparedCall {
                    tool: WRITE_FILE,
                    path: path.into(),
                    arguments: Arguments::Write {
                        content: content.into(),
                        overwrite,
                    },
                },
                &workspace,
                &crate::skills::Catalog::default(),
                &[],
                None,
                &NEVER,
                |_| {},
            )
            .map_err(|failure| failure.message)
        };
        // Ambiguous, then unique, then replace_all.
        assert_eq!(
            edit("src/lib.rs", "fn a() {}", "fn c() {}", false).err(),
            Some("old text occurs more than once (2 occurrences); include more context or set replace_all".into())
        );
        let done = edit("src/lib.rs", "fn b() {}", "fn b() {}\nfn d() {}", false).unwrap();
        assert_eq!(done.content, "edited lib.rs: 1 replacement, +2 -1 lines");
        let report = done.write.unwrap();
        assert!(report.before.is_some());
        assert_eq!((report.lines_added, report.lines_removed), (2, 1));
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "fn a() {}\nfn b() {}\nfn d() {}\nfn a() {}\n"
        );
        let all = edit("src/lib.rs", "fn a() {}", "fn z() {}", true).unwrap();
        assert_eq!(all.content, "edited lib.rs: 2 replacements, +2 -2 lines");
        assert_eq!(
            edit("src/lib.rs", "nowhere", "x", false).err(),
            Some("old text not found in the file (0 occurrences)".into())
        );
        assert_eq!(
            edit("src/missing.rs", "a", "b", false).err().as_deref(),
            Some("path does not exist or cannot be read")
        );
        // Create, refuse to clobber, then overwrite explicitly.
        let created = write("src/new.rs", "pub fn n() {}\n", false).unwrap();
        assert_eq!(created.content, "created new.rs: 1 line");
        assert!(created.write.unwrap().before.is_none());
        assert_eq!(
            write("src/new.rs", "x", false).err().as_deref(),
            Some("file exists; set overwrite to replace it")
        );
        let replaced = write("src/new.rs", "a\nb\nc\n", true).unwrap();
        assert_eq!(replaced.content, "replaced new.rs: 3 lines (was 1)");
        assert_eq!(
            write("src/other.rs", "x", true).err().as_deref(),
            Some("file does not exist; overwrite applies to an existing file")
        );
        assert_eq!(
            write("nodir/x.rs", "x", false).err().as_deref(),
            Some("path does not exist or cannot be read")
        );
        assert_eq!(
            write("src", "x", true).err().as_deref(),
            Some("path is not a regular file")
        );
        // Protected paths are refused at preparation, before any policy.
        for path in [
            "ahi.tools.yaml",
            "ahi.hooks.yaml",
            ".pre-commit-config.yaml",
            ".gitignore",
            ".git/config",
            "sub/.git/HEAD",
            "sub/ahi.dev.yaml",
        ] {
            let error = prepare(&call(
                "c",
                WRITE_FILE,
                json!({"path": path, "content": "x"}),
            ))
            .unwrap_err();
            assert!(error.starts_with("path is protected"), "{path}: {error}");
        }
        assert_eq!(
            prepare(&call(
                "c",
                EDIT_FILE,
                json!({"path": "a", "old": "", "new": "b"})
            ))
            .err(),
            Some("old must not be empty")
        );
        assert_eq!(
            prepare(&call(
                "c",
                WRITE_FILE,
                json!({"path": "a", "content": "x", "old": "y"})
            ))
            .err(),
            Some(INVALID)
        );
        let detail = |name, args| prepare(&call("c", name, args)).unwrap().detail();
        assert_eq!(
            detail(EDIT_FILE, json!({"path": "a", "old": "1\n2\n", "new": "x"})),
            "+1 -2 lines"
        );
        assert_eq!(
            detail(WRITE_FILE, json!({"path": "a", "content": "1\n2\n3"})),
            "new file, 3 lines"
        );
        assert_eq!(
            detail(
                WRITE_FILE,
                json!({"path": "a", "content": "", "overwrite": true})
            ),
            "replace with 0 lines"
        );
        assert_eq!(detail(READ_FILE, json!({"path": "a"})), "");
        #[cfg(unix)]
        {
            assert_eq!(
                write("link.rs", "x", true).err().as_deref(),
                Some("path is a symbolic link; writes never follow links")
            );
            assert_eq!(
                edit("link.rs", "a", "b", false).err().as_deref(),
                Some("path is a symbolic link; writes never follow links")
            );
            assert_eq!(
                fs::read_to_string(root.join("src/lib.rs")).unwrap(),
                "fn z() {}\nfn b() {}\nfn d() {}\nfn z() {}\n",
                "the link target is untouched"
            );
        }
        assert_eq!(
            write("state/models.json", "{}", true).err().as_deref(),
            Some("path is inside ahi's own directories, which tools cannot read")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn full_access_extends_file_tools_to_host_paths_with_the_same_rules() {
        let (root, mut workspace) = fixture("tools-host");
        fs::write(root.join("inside.txt"), "inside\n").unwrap();
        let outside = crate::fixture_directory::create_unique_fixture_directory("tools-host-out")
            .canonicalize()
            .unwrap();
        fs::create_dir(outside.join("sub")).unwrap();
        fs::write(outside.join("sub/notes.txt"), "outside text\n").unwrap();
        fs::write(outside.join("sub/data.bin"), [0u8, 1, 2]).unwrap();
        let base = normalize_host_path(outside.to_str().unwrap()).unwrap();
        let abs = |rel: &str| {
            if rel.is_empty() {
                base.clone()
            } else {
                format!("{base}/{rel}")
            }
        };
        let state = format!(
            "{}/state/models.json",
            normalize_host_path(workspace.root().to_str().unwrap()).unwrap()
        );
        let relative_only = "path must be relative to the working directory, without `..`";
        #[cfg(unix)]
        let spelling =
            "path must be spelled exactly as on disk; symbolic links and case variants are refused";

        // Preparation: every other mode keeps refusing absolute paths, and
        // under Full Access only the six file tools take one.
        assert_eq!(
            prepare(&call("c", READ_FILE, json!({"path": abs("sub/notes.txt")}))),
            Err(relative_only)
        );
        let host = |name: &str, args: Value| prepare_scoped(&call("c", name, args), true);
        assert_eq!(
            host(READ_FILE, json!({"path": abs("sub//notes.txt")}))
                .unwrap()
                .path,
            abs("sub/notes.txt")
        );
        assert_eq!(
            host(RUN_COMMAND, json!({"argv": ["true"], "path": abs("sub")})),
            Err(relative_only),
            "commands keep a workspace working directory"
        );
        assert_eq!(
            host(
                "git_inspect",
                json!({"operation": "status", "path": abs("sub")})
            ),
            Err(INVALID)
        );
        assert_eq!(
            host(READ_FILE, json!({"path": abs("sub/../etc")})),
            Err("an absolute path must be spelled plainly, without `.` or `..`")
        );
        for protected_path in [
            abs(".gitignore"),
            abs("ahi.modes.yaml"),
            abs("repo/.git/config"),
            abs("repo/.GiT/config"),
            abs("repo/AHI.MODES.YAML"),
            abs("home/.agents/skills/x/SKILL.md"),
            abs("home/.ahi/skills/y"),
        ] {
            let error =
                host(WRITE_FILE, json!({"path": protected_path, "content": "x"})).unwrap_err();
            assert!(
                error.starts_with("path is protected"),
                "{protected_path}: {error}"
            );
        }
        assert!(host(
            READ_FILE,
            json!({"path": abs("home/.agents/skills/x/SKILL.md")})
        )
        .is_ok());

        // Execution: a workspace that was not unlocked never resolves an
        // absolute path, even for a call prepared with host paths.
        let read_abs = |workspace: &Workspace, path: &str| read(workspace, path);
        assert!(read_abs(&workspace, &abs("sub/notes.txt")).is_err());
        assert!(list(&workspace, &abs("sub")).is_err());
        workspace.allow_host_paths();
        assert_eq!(
            read_abs(&workspace, &abs("sub/notes.txt")).unwrap(),
            "[lines 1-1 of 1]\n1 | outside text\n"
        );
        assert_eq!(
            read(&workspace, "inside.txt").unwrap(),
            "[lines 1-1 of 1]\n1 | inside\n",
            "relative paths still work"
        );
        assert_eq!(
            list(&workspace, &abs("sub")).unwrap(),
            "data.bin\nnotes.txt"
        );
        assert_eq!(
            read_abs(&workspace, &abs("sub")),
            Err("not a regular file".into())
        );
        assert_eq!(
            read_abs(&workspace, &abs("sub/missing")),
            Err("path does not exist or cannot be read".into())
        );
        assert_eq!(
            read_abs(&workspace, &state),
            Err("path is inside ahi's own directories, which tools cannot read".into()),
            "ahi's state stays excluded by absolute path too"
        );
        let find = run_text(
            &PreparedCall {
                tool: FIND_FILES,
                path: abs(""),
                arguments: Arguments::Find {
                    pattern: "*.txt".into(),
                    glob: glob::Glob::new("*.txt").unwrap(),
                    limit: 200,
                },
            },
            &workspace,
        );
        assert_eq!(find.unwrap(), abs("sub/notes.txt"));
        let search = run_text(
            &PreparedCall {
                tool: SEARCH_FILES,
                path: abs("sub"),
                arguments: Arguments::Search {
                    extract: None,
                    pattern: "outside".into(),
                    literal: true,
                    ignore_case: false,
                    glob: None,
                    compiled_glob: None,
                    limit: 100,
                    context: 0,
                },
            },
            &workspace,
        );
        let path = abs("sub/notes.txt");
        // A Windows drive prefix contains a colon and is JSON-quoted just
        // like a Unix filename containing a colon; UNC roots need no quotes.
        let field = if path.contains(':') {
            json!(path).to_string()
        } else {
            path
        };
        assert_eq!(
            search.unwrap(),
            format!("{field}:1:outside text\n[1 binary or oversized files skipped]")
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("sub/notes.txt"), outside.join("link"))
                .unwrap();
            std::os::unix::fs::symlink(outside.join("sub"), outside.join("linkdir")).unwrap();
            assert_eq!(read_abs(&workspace, &abs("link")), Err(spelling.into()));
            assert_eq!(
                read_abs(&workspace, &abs("linkdir/notes.txt")),
                Err(spelling.into()),
                "a link in an ancestor is refused too"
            );
            assert_eq!(list(&workspace, &abs("linkdir")), Err(spelling.into()));
        }
        let write = |path: &str, content: &str, overwrite| {
            run_text(
                &PreparedCall {
                    tool: WRITE_FILE,
                    path: path.into(),
                    arguments: Arguments::Write {
                        content: content.into(),
                        overwrite,
                    },
                },
                &workspace,
            )
        };
        assert_eq!(
            write(&abs("sub/new.txt"), "fresh\n", false).unwrap(),
            "created new.txt: 1 line"
        );
        assert_eq!(
            fs::read_to_string(outside.join("sub/new.txt")).unwrap(),
            "fresh\n"
        );
        assert_eq!(
            write(&abs("missing/x.txt"), "x", false),
            Err("path does not exist or cannot be read".into())
        );
        assert_eq!(
            write(&abs("sub"), "x", true),
            Err("path is not a regular file".into())
        );
        assert_eq!(
            write(&state, "{}", true),
            Err("path is inside ahi's own directories, which tools cannot read".into())
        );
        #[cfg(unix)]
        assert_eq!(
            write(&abs("link"), "x", true),
            Err("path is a symbolic link; writes never follow links".into())
        );
        let edited = run_text(
            &PreparedCall {
                tool: EDIT_FILE,
                path: abs("sub/notes.txt"),
                arguments: Arguments::Edit {
                    old: "outside".into(),
                    new: "host".into(),
                    replace_all: false,
                },
            },
            &workspace,
        );
        assert_eq!(
            edited.unwrap(),
            "edited notes.txt: 1 replacement, +1 -1 lines"
        );
        assert_eq!(
            fs::read_to_string(outside.join("sub/notes.txt")).unwrap(),
            "host text\n"
        );
        // The schemas say so only under Full Access.
        let describe = |host_paths| {
            schemas(
                &[READ_FILE.to_string(), LIST_DIR.to_string()],
                &[],
                &Default::default(),
                None,
                host_paths,
            )
            .into_iter()
            .map(|schema| schema.description.into_owned())
            .collect::<Vec<_>>()
        };
        assert!(describe(true)
            .iter()
            .all(|d| d.contains("absolute host path")));
        assert!(describe(false)
            .iter()
            .all(|d| !d.contains("absolute host path")));
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn delegate_arguments_require_a_workspace_profile_and_an_optional_child_session() {
        let ok = prepare(&call(
            "c",
            DELEGATE,
            json!({"local_profile": "workspace", "prompt": "run the tests\nreport", "timeout": 9999}),
        ))
        .unwrap();
        assert_eq!(ok.target(), "local:workspace");
        assert_eq!(ok.argv(), ["local:workspace"]);
        assert_eq!(ok.detail(), "2 lines");
        assert_eq!(ok.grant_prefix(), "");
        assert!(matches!(
            ok.arguments,
            Arguments::Delegate { timeout_secs, .. } if timeout_secs == delegate::MAX_TIMEOUT_SECS
        ));
        let task = "0f1e2d3c-4b5a-4978-8765-43210fedcba9";
        let continued = prepare(&call(
            "c",
            DELEGATE,
            json!({"local_profile": "workspace", "prompt": "more", "task": task}),
        ))
        .unwrap();
        assert_eq!(
            continued.detail(),
            format!("1 lines, continuing task {task}")
        );
        for (bad, message) in [
            (json!({"worker": "docs", "prompt": "x"}), INVALID),
            (
                json!({"local_profile": "rex-scratch", "prompt": "x"}),
                INVALID,
            ),
            (
                json!({"worker":"docs", "local_profile":"workspace", "prompt":"x"}),
                INVALID,
            ),
            (
                json!({"local_profile": "workspace", "prompt": "  "}),
                "empty",
            ),
            (
                json!({"local_profile": "workspace", "prompt": "x", "task": "nope"}),
                "session id",
            ),
            (
                json!({"local_profile": "workspace", "prompt": "x", "path": "src"}),
                INVALID,
            ),
            (json!({"prompt": "x"}), INVALID),
        ] {
            let error = prepare(&call("c", DELEGATE, bad.clone())).unwrap_err();
            assert!(error.contains(message), "{bad}: {error}");
        }
        assert_eq!(
            prepare(&call(
                "c",
                RUN_COMMAND,
                json!({"argv": ["true"], "local_profile": "workspace"})
            ))
            .unwrap_err(),
            INVALID,
            "delegate keys belong to delegate"
        );
    }

    #[test]
    fn command_forms_ignore_empty_placeholders_but_reject_real_ambiguity() {
        for args in [
            json!({"argv":["echo", "hello"], "skill":"", "script":"", "args":[]}),
            json!({"argv":["echo", "hello"], "skill":null, "script":null, "args":[]}),
        ] {
            let prepared = prepare(&call("c", RUN_COMMAND, args)).unwrap();
            assert!(matches!(prepared.arguments, Arguments::Command { .. }));
            assert_eq!(prepared.argv(), ["echo", "hello"]);
        }
        let prepared = prepare(&call(
            "c",
            RUN_COMMAND,
            json!({"argv":[], "skill":"repo/test", "script":"scripts/check", "args":["--verbose"]}),
        ))
        .unwrap();
        assert!(matches!(prepared.arguments, Arguments::SkillCommand { .. }));
        assert_eq!(prepared.argv(), ["repo/test", "scripts/check", "--verbose"]);
        for other in [
            json!({"skill":"repo/test", "script":"scripts/check"}),
            json!({"args":["hello"]}),
        ] {
            let mut args = other;
            args["argv"] = json!(["echo"]);
            assert_eq!(
                prepare(&call("c", RUN_COMMAND, args)),
                Err("use argv or skill/script/args, not both")
            );
        }
    }

    #[test]
    fn command_arguments_are_strict_and_rendered_for_the_prompt() {
        let ok = |args| prepare(&call("c", RUN_COMMAND, args)).unwrap();
        let prepared = ok(json!({"argv": ["cargo", "test", "--all-features"], "path": "crates/x"}));
        assert_eq!(prepared.target(), "crates/x");
        assert_eq!(prepared.grant_prefix(), "crates/x");
        assert_eq!(prepared.argv(), ["cargo", "test", "--all-features"]);
        assert_eq!(prepared.detail(), "cargo test --all-features");
        assert_eq!(
            ok(json!({"argv": ["sh", "-c", "echo 'a b'"], "timeout": 5000})).arguments,
            Arguments::Command {
                ssh: None,
                argv: vec!["sh".into(), "-c".into(), "echo 'a b'".into()],
                timeout_secs: run_command::MAX_TIMEOUT_SECS,
                diagnostics: None,
                structured_output: false,
                protocol_envelope: false,
                projected_read_paths: Vec::new(),
                projected_write_paths: Vec::new(),
            },
            "timeout is clamped"
        );
        assert_eq!(
            ok(json!({"argv": ["printf", "a b\tc"]})).detail(),
            "printf 'a b?c'",
            "whitespace quoted, control characters replaced"
        );
        assert_eq!(ok(json!({"argv": ["x"]})).detail(), "x");
        assert!(ok(json!({"argv": ["x".repeat(300)]}))
            .detail()
            .ends_with("..."));
        for (args, expected) in [
            (json!({}), INVALID),
            (json!({"argv": []}), "argv must have 1 to 64 elements"),
            (
                json!({"argv": [""]}),
                "argv tokens must be text without NUL and the program non-empty",
            ),
            (
                json!({"argv": ["a\u{0}b"]}),
                "argv tokens must be text without NUL and the program non-empty",
            ),
            (json!({"argv": ["x"], "timeout": 0}), INVALID),
            (json!({"argv": ["x"], "content": "y"}), INVALID),
            (
                json!({"argv": ["x"], "path": "../up"}),
                "path must be relative to the working directory, without `..`",
            ),
            (json!({"argv": "x"}), INVALID),
        ] {
            assert_eq!(
                prepare(&call("c", RUN_COMMAND, args.clone())),
                Err(expected),
                "{args}"
            );
        }
        assert_eq!(
            prepare(&call("c", READ_FILE, json!({"path": "a", "argv": ["x"]}))),
            Err(INVALID),
            "argv belongs to run_command only"
        );
    }

    #[cfg(unix)]
    #[test]
    fn commands_run_without_a_shell_with_a_scrubbed_environment_and_a_timeout() {
        let (root, workspace) = fixture("tools-command");
        fs::create_dir(root.join("sub")).unwrap();
        let run = |argv: &[&str], path: &str, timeout| {
            execute(
                &crate::tool_policy::AuthorizedCall::from_approve(
                    crate::tool_policy::Verdict::Approve {
                        rule_id: "test".into(),
                    },
                )
                .expect("test approval"),
                &PreparedCall {
                    tool: RUN_COMMAND,
                    path: path.into(),
                    arguments: Arguments::Command {
                        ssh: None,
                        argv: argv.iter().map(|t| t.to_string()).collect(),
                        timeout_secs: timeout,
                        diagnostics: None,
                        structured_output: false,
                        protocol_envelope: false,
                        projected_read_paths: Vec::new(),
                        projected_write_paths: Vec::new(),
                    },
                },
                &workspace,
                &crate::skills::Catalog::default(),
                &["AHI_TEST_TOOLCHAIN".to_string()],
                None,
                &NEVER,
                |_| {},
            )
            .map_err(|failure| failure.message)
        };
        std::env::set_var("AHI_TEST_SECRET_TOKEN", "leak");
        std::env::set_var("AHI_TEST_TOOLCHAIN", "kept");
        let both = run(
            &["sh", "-c", "printf out; printf err >&2; pwd; exit 3"],
            "sub",
            30,
        )
        .unwrap();
        let cwd = fs::canonicalize(root.join("sub")).unwrap();
        assert_eq!(
            both.content,
            format!("exit 3\n--- stdout\nout{}\n--- stderr\nerr", cwd.display()),
        );
        let report = both.command.unwrap();
        assert_eq!(report.exit_code, Some(3));
        assert!(report.env_names.contains(&"PATH".to_string()));
        assert!(report.env_names.contains(&"AHI_TEST_TOOLCHAIN".to_string()));
        assert!(!report
            .env_names
            .contains(&"AHI_TEST_SECRET_TOKEN".to_string()));
        let env = run(
            &[
                "sh",
                "-c",
                "echo ${AHI_TEST_SECRET_TOKEN:-scrubbed} $AHI_TOOL $PRE_COMMIT",
            ],
            "",
            30,
        )
        .unwrap();
        assert_eq!(env.content, "exit 0\n--- stdout\nscrubbed run_command");
        assert_eq!(
            run(&["true"], "", 30).unwrap().content,
            "exit 0 (no output)"
        );
        assert_eq!(
            run(&["ahi-no-such-program-xyz"], "", 30).err().as_deref(),
            Some("cannot start the program (not found or not executable)")
        );
        assert_eq!(
            run(&["sh", "-c", "sleep 5"], "", 1).err().as_deref(),
            Some("command timed out and was killed")
        );
        // A cancel kills the program and everything it started: the
        // grandchild holds stdout open, so a kill of the shell alone would
        // leave this call waiting for its 30 s.
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let cancelled = execute(
            &crate::tool_policy::AuthorizedCall::from_approve(
                crate::tool_policy::Verdict::Approve {
                    rule_id: "test".into(),
                },
            )
            .expect("test approval"),
            &PreparedCall {
                tool: RUN_COMMAND,
                path: String::new(),
                arguments: Arguments::Command {
                    ssh: None,
                    argv: vec!["sh".into(), "-c".into(), "sleep 30 & sleep 30".into()],
                    timeout_secs: 60,
                    diagnostics: None,
                    structured_output: false,
                    protocol_envelope: false,
                    projected_read_paths: Vec::new(),
                    projected_write_paths: Vec::new(),
                },
            },
            &workspace,
            &crate::skills::Catalog::default(),
            &[],
            None,
            &cancel,
            |_| {},
        )
        .err()
        .unwrap();
        assert_eq!(cancelled.message, run_command::CANCELLED);
        assert_eq!(cancelled.ran, Some(true));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let big = run(&["sh", "-c", "yes | head -c 100000"], "", 30).unwrap();
        assert!(
            big.content.contains("[stdout truncated at 32768 bytes]"),
            "{}",
            &big.content[..60]
        );
        assert!(big.content.len() < 34 * 1024);
        assert_eq!(
            run(&["true"], "state", 30).err().as_deref(),
            Some("path is inside ahi's own directories, which tools cannot read")
        );
        assert_eq!(
            run(&["true"], "missing", 30).err().as_deref(),
            Some("path does not exist or cannot be read")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn listing_is_sorted_and_capped() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-many");
        for n in 0..510 {
            fs::write(root.join(format!("f{n:03}")), "").unwrap();
        }
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join(".state")),
        )
        .unwrap();
        let listing = list_dir::run_with_options(&workspace, &root, ".", 1, false).unwrap();
        let lines: Vec<_> = listing.lines().collect();
        assert_eq!(lines.len(), 501);
        assert_eq!(lines[0], "f000");
        assert_eq!(lines[499], "f499");
        assert_eq!(lines[500], "[10 more entries not shown]");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_file_supports_multiple_disjoint_slices() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-slices");
        let body: String = (1..=30).map(|n| format!("row {n}\n")).collect();
        fs::write(root.join("big.txt"), &body).unwrap();
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join(".state")),
        )
        .unwrap();

        let prepared = prepare(&call(
            "s1",
            READ_FILE,
            json!({
                "path": "big.txt",
                "slices": [
                    {"offset": 2, "limit": 2},
                    {"offset": 25, "limit": 3}
                ]
            }),
        ))
        .unwrap();
        let out = run_text(&prepared, &workspace).unwrap();
        assert_eq!(
            out,
            "[lines 2-3 of 30]\n2 | row 2\n3 | row 3\n\n[lines 25-27 of 30]\n25 | row 25\n26 | row 26\n27 | row 27\n"
        );

        // Mutually exclusive with top-level offset/limit.
        assert!(prepare(&call(
            "s2",
            READ_FILE,
            json!({"path": "big.txt", "offset": 1, "slices": [{"offset": 2, "limit": 1}]}),
        ))
        .is_err());

        // Empty or >16 slices rejected.
        assert!(prepare(&call(
            "s3",
            READ_FILE,
            json!({"path": "big.txt", "slices": []})
        ))
        .is_err());
        let too_many: Vec<Value> = (1..=17).map(|i| json!({"offset": i, "limit": 1})).collect();
        assert!(prepare(&call(
            "s4",
            READ_FILE,
            json!({"path": "big.txt", "slices": too_many}),
        ))
        .is_err());

        // Past-EOF slice fails clearly.
        let past_eof = prepare(&call(
            "s5",
            READ_FILE,
            json!({"path": "big.txt", "slices": [{"offset": 31, "limit": 1}]}),
        ))
        .unwrap();
        assert!(run_text(&past_eof, &workspace).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_builtin_tool_has_explicit_schema_or_feature_fail_closed() {
        let all_names: Vec<String> = BuiltinTool::ALL
            .into_iter()
            .map(|t| t.as_str().to_owned())
            .collect();
        let advertised = schemas(
            &all_names,
            &[],
            &crate::tool_policy::CommandCatalog {
                argv: true,
                ssh_targets: vec![],
                scripts: std::collections::BTreeMap::new(),
            },
            None,
            false,
        );
        for builtin in BuiltinTool::ALL {
            let name = builtin.as_str();
            let schema = advertised
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| {
                    panic!("compiled-in BuiltinTool `{name}` missing from schemas()")
                });
            assert!(!schema.description.trim().is_empty(), "{name} description");
            assert_eq!(schema.parameters["type"], "object", "{name} schema object");
        }
    }

    #[cfg(unix)]
    #[test]
    fn pinned_command_sha256_enforces_exact_digest_and_refuses_tampering() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let (root, workspace) = fixture("tools-cmd-sha256");
        let scripts = root.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        let script = scripts.join("hello.sh");
        let body = b"#!/bin/sh\necho pinned-ok\n";
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut digest = String::with_capacity(64);
        for b in Sha256::digest(body) {
            use std::fmt::Write as _;
            let _ = write!(digest, "{b:02x}");
        }

        let prepared = prepare(&call(
            "pin-ok",
            RUN_COMMAND,
            json!({"argv": ["./scripts/hello.sh"]}),
        ))
        .unwrap();
        let auth = crate::tool_policy::AuthorizedCall::from_approve(
            crate::tool_policy::Verdict::Approve {
                rule_id: "pinned".into(),
            },
        )
        .unwrap();

        let ok = execute(
            &auth,
            &prepared,
            &workspace,
            &crate::skills::Catalog::default(),
            &[],
            Some(&digest),
            &NEVER,
            |_| {},
        )
        .unwrap();
        assert!(ok.content.contains("pinned-ok"), "{}", ok.content);

        // Tampering fails closed before spawn (ran == Some(false)).
        fs::write(&script, b"#!/bin/sh\necho tampered\n").unwrap();
        let err = execute(
            &auth,
            &prepared,
            &workspace,
            &crate::skills::Catalog::default(),
            &[],
            Some(&digest),
            &NEVER,
            |_| {},
        )
        .err()
        .expect("tampered executable must fail closed");
        assert_eq!(err.ran, Some(false));
        assert!(err.message.contains("SHA-256 mismatch"), "{}", err.message);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn list_dir_supports_depth_and_stats() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-list-depth");
        fs::create_dir_all(root.join("src/nested/deep")).unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(root.join(".gitignore"), "ignored_dir/\n").unwrap();
        fs::write(root.join("README.md"), "# Title\nline 2\nline 3\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(root.join("src/nested/mod.rs"), "pub fn b() {}\n").unwrap();
        fs::write(root.join("src/nested/deep/leaf.rs"), "pub fn c() {}\n").unwrap();
        fs::write(root.join("ignored_dir/skip.txt"), "secret\n").unwrap();

        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join(".state")),
        )
        .unwrap();

        // depth=1 with include_stats
        let d1 = prepare(&call(
            "ld1",
            LIST_DIR,
            json!({"path": ".", "depth": 1, "include_stats": true}),
        ))
        .unwrap();
        let out1 = run_text(&d1, &workspace).unwrap();
        assert!(out1.contains("README.md (3 lines, "), "got:\n{out1}");
        assert!(out1.contains("src/"));
        assert!(!out1.contains("src/lib.rs"));

        // depth=2 with include_stats honors .gitignore and caps depth
        let d2 = prepare(&call(
            "ld2",
            LIST_DIR,
            json!({"path": ".", "depth": 2, "include_stats": true}),
        ))
        .unwrap();
        let out2 = run_text(&d2, &workspace).unwrap();
        assert!(out2.contains("src/lib.rs (1 line, "), "got:\n{out2}");
        assert!(out2.contains("src/nested/"), "got:\n{out2}");
        assert!(
            !out2.contains("leaf.rs"),
            "depth=2 must not show depth-4 leaf"
        );
        assert!(
            !out2.contains("ignored_dir"),
            "depth>1 must honor .gitignore"
        );

        // Invalid depth rejected
        assert!(prepare(&call("ld-bad", LIST_DIR, json!({"depth": 0}))).is_err());
        assert!(prepare(&call("ld-bad2", LIST_DIR, json!({"depth": 5}))).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    fn init_git_repo_with_commits(root: &std::path::Path) -> git2::Repository {
        let repo = git2::Repository::init(root).unwrap();
        let sig = git2::Signature::now("Test Author", "test@example.com").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo-repo\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("README.md"),
            "# Demo Repo\n\n## Overview\n\nHello.\n",
        )
        .unwrap();
        fs::write(root.join("docs/SPEC.md"), "# Spec\n\n## Rules\n\nStrict.\n").unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub struct Engine;\n\npub fn run_engine() -> usize {\n    42\n}\n",
        )
        .unwrap();

        let commit_all = |repo: &git2::Repository, message: &str| {
            let mut idx = repo.index().unwrap();
            idx.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
                .unwrap();
            idx.write().unwrap();
            let tree_id = idx.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let parents: Vec<git2::Commit<'_>> = repo
                .head()
                .ok()
                .and_then(|h| h.peel_to_commit().ok())
                .into_iter()
                .collect();
            let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
            repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
                .unwrap()
        };

        commit_all(&repo, "initial commit");

        // Second commit touching only src/lib.rs
        fs::write(
            root.join("src/lib.rs"),
            "pub struct Engine;\n\npub fn run_engine() -> usize {\n    99\n}\n",
        )
        .unwrap();
        commit_all(&repo, "bump engine return value");
        repo
    }

    #[test]
    fn git_inspect_supports_multi_file_paths_diff_stat_show_file_history_and_blame() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-git-multi");
        let repo_dir = root.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let _repo = init_git_repo_with_commits(&repo_dir);
        // Modify README.md in working tree
        fs::write(
            repo_dir.join("README.md"),
            "# Demo Repo\n\n## Overview\n\nDirty working tree.\n",
        )
        .unwrap();

        let workspace = Workspace::open(
            &repo_dir,
            &crate::directories::Directories::single_root(root.join("state")),
        )
        .unwrap();

        // 1. file_history across multiple paths exposes every path to policy
        let fh = prepare(&call(
            "g-fh",
            GIT_INSPECT,
            json!({"operation": "file_history", "paths": ["README.md", "src/lib.rs"]}),
        ))
        .unwrap();
        assert_eq!(fh.policy_paths(), vec!["README.md", "src/lib.rs"]);
        let fh_out: Value = serde_json::from_str(&run_text(&fh, &workspace).unwrap()).unwrap();
        let files = fh_out["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "README.md");
        assert!(files[0]["status"].as_str().unwrap().contains("WT_MODIFIED"));
        assert_eq!(files[0]["recent_commit_count"], 1);
        assert_eq!(files[1]["path"], "src/lib.rs");
        assert_eq!(files[1]["status"], "CLEAN");
        assert_eq!(files[1]["recent_commit_count"], 2);
        assert_eq!(
            files[1]["last_commit"]["summary"],
            "bump engine return value"
        );

        // 2. diff with base=HEAD~1, target=HEAD, stat_only=true
        let diff_stat = prepare(&call(
            "g-diff",
            GIT_INSPECT,
            json!({
                "operation": "diff",
                "base": "HEAD~1",
                "target": "HEAD",
                "stat_only": true,
                "paths": ["src/lib.rs"]
            }),
        ))
        .unwrap();
        let diff_text = run_text(&diff_stat, &workspace).unwrap();
        assert!(diff_text.contains("src/lib.rs"), "got:\n{diff_text}");
        assert!(
            !diff_text.contains("@@ "),
            "stat_only must omit patch hunks"
        );

        // 3. show HEAD with stat_only=true
        let show = prepare(&call(
            "g-show",
            GIT_INSPECT,
            json!({"operation": "show", "rev": "HEAD", "stat_only": true}),
        ))
        .unwrap();
        let show_text = run_text(&show, &workspace).unwrap();
        assert!(show_text.contains("bump engine return value"));
        assert!(show_text.contains("src/lib.rs"));

        // 4. log with include_files=true filtered by paths[]
        let log = prepare(&call(
            "g-log",
            GIT_INSPECT,
            json!({
                "operation": "log",
                "paths": ["src/lib.rs"],
                "include_files": true,
                "count": 5
            }),
        ))
        .unwrap();
        let log_text = run_text(&log, &workspace).unwrap();
        assert!(log_text.contains("bump engine return value"));
        assert!(log_text.contains("  src/lib.rs"));

        // 5. blame on a line slice
        let blame = prepare(&call(
            "g-blame",
            GIT_INSPECT,
            json!({"operation": "blame", "path": "src/lib.rs", "start_line": 1, "end_line": 5}),
        ))
        .unwrap();
        let blame_text = run_text(&blame, &workspace).unwrap();
        assert!(blame_text.contains("Test Author"), "got:\n{blame_text}");
        assert!(
            blame_text.contains("bump engine return value"),
            "got:\n{blame_text}"
        );

        // Reject blame with >200 lines or path+paths conflict
        assert!(prepare(&call(
            "g-blame-big",
            GIT_INSPECT,
            json!({"operation": "blame", "path": "src/lib.rs", "start_line": 1, "end_line": 500}),
        ))
        .is_err());
        // Combining path + paths exposes every path to policy; target without base is rejected
        let combined = prepare(&call(
            "g-combined",
            GIT_INSPECT,
            json!({"operation": "status", "path": "README.md", "paths": ["src/lib.rs"]}),
        ))
        .unwrap();
        assert_eq!(combined.policy_paths(), vec!["README.md", "src/lib.rs"]);
        assert!(prepare(&call(
            "g-bad-diff",
            GIT_INSPECT,
            json!({"operation": "diff", "target": "HEAD"}),
        ))
        .is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn edit_files_is_transactional_supports_dry_run_and_records_auto_checkpoint() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-edit-files");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn alpha() -> i32 {\n    1\n}\n").unwrap();
        fs::write(root.join("src/b.rs"), "line 1\nline 2\nline 3\n").unwrap();
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join("state")),
        )
        .unwrap();

        // 1. Atomic rollback when the second edit fails: src/a.rs MUST remain unchanged.
        let failing = prepare(&call(
            "ef-fail",
            EDIT_FILES,
            json!({
                "edits": [
                    {"path": "src/a.rs", "old": "1", "new": "99"},
                    {"path": "src/b.rs", "old": "DOES_NOT_EXIST", "new": "x"}
                ]
            }),
        ))
        .unwrap();
        assert!(run_text(&failing, &workspace).is_err());
        assert_eq!(
            fs::read_to_string(root.join("src/a.rs")).unwrap(),
            "pub fn alpha() -> i32 {\n    1\n}\n",
            "failed edit_files transaction must not mutate earlier files"
        );

        // 2. Dry-run validates literal + line hunks + new file without modifying disk.
        let dry = prepare(&call(
            "ef-dry",
            EDIT_FILES,
            json!({
                "dry_run": true,
                "edits": [
                    {"path": "src/a.rs", "old": "1", "new": "42"},
                    {"path": "src/b.rs", "hunks": [{"start_line": 2, "new": "line TWO"}]},
                    {"path": "src/c.rs", "content": "pub const C: u8 = 7;\n"}
                ]
            }),
        ))
        .unwrap();
        assert_eq!(dry.policy_paths(), vec!["src/a.rs", "src/b.rs", "src/c.rs"]);
        let dry_out = run_text(&dry, &workspace).unwrap();
        assert!(dry_out.contains("dry-run ok: 3 files validated"));
        assert!(!root.join("src/c.rs").exists());

        // 3. Real commit writes all 3 files and records automatic undo checkpoint cp-1.
        let commit = prepare(&call(
            "ef-ok",
            EDIT_FILES,
            json!({
                "label": "refactor alpha",
                "edits": [
                    {"path": "src/a.rs", "old": "1", "new": "42"},
                    {"path": "src/b.rs", "hunks": [{"start_line": 2, "new": "line TWO"}]},
                    {"path": "src/c.rs", "content": "pub const C: u8 = 7;\n"}
                ]
            }),
        ))
        .unwrap();
        let out = run_text(&commit, &workspace).unwrap();
        assert!(out.contains("applied 3 file edits"));
        assert!(out.contains("undo checkpoint: cp-1"), "got:\n{out}");
        assert!(fs::read_to_string(root.join("src/a.rs"))
            .unwrap()
            .contains("42"));
        assert_eq!(
            fs::read_to_string(root.join("src/b.rs")).unwrap(),
            "line 1\nline TWO\nline 3\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/c.rs")).unwrap(),
            "pub const C: u8 = 7;\n"
        );

        // 4. workspace_checkpoint diff & restore undo all 3 files (and delete created src/c.rs).
        let diff_call = prepare(&call(
            "cp-diff",
            WORKSPACE_CHECKPOINT,
            json!({"operation": "diff", "id": "cp-1"}),
        ))
        .unwrap();
        let diff_out = run_text(&diff_call, &workspace).unwrap();
        assert!(diff_out.contains("=== src/a.rs ==="));
        assert!(diff_out.contains("=== src/c.rs ==="));

        let restore_call = prepare(&call(
            "cp-restore",
            WORKSPACE_CHECKPOINT,
            json!({"operation": "restore", "id": "cp-1"}),
        ))
        .unwrap();
        let restore_out = run_text(&restore_call, &workspace).unwrap();
        assert!(restore_out.contains("2 file(s) restored, 1 created file(s) removed"));
        assert_eq!(
            fs::read_to_string(root.join("src/a.rs")).unwrap(),
            "pub fn alpha() -> i32 {\n    1\n}\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/b.rs")).unwrap(),
            "line 1\nline 2\nline 3\n"
        );
        assert!(!root.join("src/c.rs").exists());

        // 5. Protected paths and duplicate paths are rejected upfront.
        assert!(prepare(&call(
            "ef-prot",
            EDIT_FILES,
            json!({"edits": [{"path": "ahi.modes.yaml", "content": "x", "overwrite": true}]})
        ))
        .is_err());
        assert!(prepare(&call(
            "ef-dup",
            EDIT_FILES,
            json!({"edits": [
                {"path": "src/a.rs", "old": "1", "new": "2"},
                {"path": "src/a.rs", "old": "2", "new": "3"}
            ]})
        ))
        .is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn git_inspect_impact_maps_dirty_files_to_crates_and_reverse_dependents() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-git-impact");
        let repo_dir = root.join("repo");
        fs::create_dir_all(repo_dir.join("crates/core/src")).unwrap();
        fs::create_dir_all(repo_dir.join("src")).unwrap();
        fs::write(
            repo_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\".\", \"crates/core\"]\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ncore = { path = \"crates/core\" }\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join("crates/core/Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join("crates/core/src/lib.rs"),
            "pub fn v() -> i32 { 1 }\n",
        )
        .unwrap();
        fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn run() -> i32 { core::v() }\n",
        )
        .unwrap();

        let repo = git2::Repository::init(&repo_dir).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        idx.write().unwrap();
        let tree_id = idx.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        // Dirty crates/core/src/lib.rs
        fs::write(
            repo_dir.join("crates/core/src/lib.rs"),
            "pub fn v() -> i32 { 2 }\n",
        )
        .unwrap();

        let workspace = Workspace::open(
            &repo_dir,
            &crate::directories::Directories::single_root(root.join("state")),
        )
        .unwrap();
        let impact = prepare(&call("imp1", GIT_INSPECT, json!({"operation": "impact"}))).unwrap();
        let out: Value = serde_json::from_str(&run_text(&impact, &workspace).unwrap()).unwrap();
        assert_eq!(out["direct_packages"], json!(["core"]));
        assert_eq!(out["transitive_dependents"], json!(["app"]));
        assert!(out["suggested_fast_checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "cargo test -p core --lib --locked"));

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn run_command_structured_output_inlines_workspace_context_lines() {
        let root = crate::fixture_directory::create_unique_fixture_directory("tools-struct-cmd");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/broken.rs"),
            "fn a() {}\nfn b() {}\nfn c() {\n    let x: u32 = \"bad\";\n}\nfn d() {}\n",
        )
        .unwrap();
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join("state")),
        )
        .unwrap();
        let prepared = prepare(&call(
            "sc1",
            RUN_COMMAND,
            json!({
                "argv": [
                    "sh",
                    "-c",
                    "printf 'error[E0308]: mismatched types\\n --> src/broken.rs:4:20\\n  = help: use an integer\\n' >&2; exit 101"
                ],
                "structured_output": true
            }),
        ))
        .unwrap();
        let out: Value = serde_json::from_str(&run_text(&prepared, &workspace).unwrap()).unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["exit_code"], 101);
        assert_eq!(out["parser"], "rustc");
        assert_eq!(out["diagnostics"][0]["code"], "E0308");
        assert_eq!(out["diagnostics"][0]["file"], "src/broken.rs");
        assert_eq!(out["diagnostics"][0]["line"], 4);
        let ctx = out["diagnostics"][0]["context"].as_array().unwrap();
        assert!(
            ctx.iter().any(|l| l
                .as_str()
                .unwrap()
                .contains(">   4 |     let x: u32 = \"bad\";")),
            "expected auto-inlined context line 4, got: {ctx:?}"
        );

        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod timing {
    //! `cargo test --lib tools::timing -- --ignored --nocapture` prints how
    //! long a walk and a search of this repository take.
    use super::helpers::walk;
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    #[test]
    #[ignore]
    fn walk_and_search_this_repository() {
        let root = std::env::var_os("AHI_TIMING_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let workspace = Workspace::open(
            &root,
            &crate::directories::Directories::single_root(root.join("target/ahi-timing-state")),
        )
        .unwrap();
        for round in 1..=3 {
            println!("round {round}");
            let started = Instant::now();
            let entries = walk::walk(&workspace, &root, "").unwrap();
            println!(
                "  walk: {} entries in {:?}",
                entries.len(),
                started.elapsed()
            );
            let started = Instant::now();
            let mut bytes = 0usize;
            let mut buffer = Vec::new();
            let mut path = PathBuf::new();
            for relative in entries.files() {
                buffer.clear();
                path.clear();
                path.push(workspace.root());
                for part in relative.split('/').filter(|part| !part.is_empty()) {
                    path.push(part);
                }
                if let Ok(mut file) = std::fs::File::open(&path) {
                    use std::io::Read;
                    let _ = file.read_to_end(&mut buffer);
                    bytes += buffer.len();
                }
            }
            println!(
                "  baseline open+read all files: {bytes} bytes in {:?}",
                started.elapsed()
            );
            let started = Instant::now();
            let (found, _) = find_files::run(&workspace, &root, "", "*.rs", 1000).unwrap();
            println!(
                "  find *.rs: {} lines in {:?}",
                found.lines().count(),
                started.elapsed()
            );
            let started = Instant::now();
            let query = search_files::Query {
                extract: None,
                cancel: &std::sync::atomic::AtomicBool::new(false),
                pattern: "fn main",
                literal: true,
                ignore_case: false,
                glob: None,
                compiled_glob: None,
                limit: 500,
                context: 0,
            };
            let (_, hits) = search_files::run(&workspace, &root, "", &query).unwrap();
            println!(
                "  search 'fn main': {} matches in {:?}",
                hits,
                started.elapsed()
            );
            let started = Instant::now();
            let query = search_files::Query {
                extract: None,
                cancel: &std::sync::atomic::AtomicBool::new(false),
                pattern: r"pub\s+fn\s+\w+",
                literal: false,
                ignore_case: false,
                glob: Some("*.rs"),
                compiled_glob: None,
                limit: 500,
                context: 0,
            };
            let (_, hits) = search_files::run(&workspace, &root, "", &query).unwrap();
            println!(
                "  search regex in *.rs: {} matches in {:?}",
                hits,
                started.elapsed()
            );
        }
    }

    #[test]
    fn raw_arguments_reject_drifted_unknown_fields_and_edit_files_caps_hunks() {
        let bad_skill = ToolCall {
            id: "1".into(),
            name: LOAD_SKILL.into(),
            arguments: serde_json::from_value(json!({
                "name": "repo/demo",
                "edits": [{"start_line": 1, "new": "x"}]
            }))
            .unwrap(),
        };
        assert!(prepare(&bad_skill).is_err());

        for (tool, body) in [
            (
                WRITE_FILE,
                json!({"path": "a.txt", "content": "hi", "name": "stray"}),
            ),
            (
                EDIT_FILE,
                json!({"path": "a.txt", "old": "a", "new": "b", "file": "stray"}),
            ),
            (
                EDIT_LINES,
                json!({"path": "a.txt", "edits": [{"start_line": 1, "new": "b"}], "name": "stray"}),
            ),
        ] {
            let call = ToolCall {
                id: "2".into(),
                name: tool.into(),
                arguments: serde_json::from_value(body).unwrap(),
            };
            assert!(
                prepare(&call).is_err(),
                "{tool} must reject stray skill fields"
            );
        }

        // Combined edit_files hunks payload across two files exceeding 8 MiB must fail.
        let five_mib = "a".repeat(5 * 1024 * 1024);
        let huge_batch = ToolCall {
            id: "3".into(),
            name: EDIT_FILES.into(),
            arguments: serde_json::from_value(json!({
                "edits": [
                    {"path": "a.txt", "hunks": [{"start_line": 1, "new": five_mib}]},
                    {"path": "b.txt", "hunks": [{"start_line": 1, "new": five_mib}]}
                ]
            }))
            .unwrap(),
        };
        assert!(prepare(&huge_batch).is_err());
    }
}

#[cfg(test)]
mod latency;
