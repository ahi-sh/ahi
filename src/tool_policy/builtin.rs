//! Closed catalog of compiled-in model tools, protected repository paths, and
//! built-in delegation selectors owned by `tool_policy`.
//!
//! Putting these definitions here keeps `tool_policy` free of back-edges into
//! `tools` or `delegation` and forces exhaustive compile-time classification
//! whenever a built-in tool is added or removed.

use super::{ActionKind, FILE_NAME, LEGACY_FILE_NAME, RETIRED_FILE_NAME};

/// Every compiled-in capability `ahi` can advertise to a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BuiltinTool {
    InspectBuildContext,
    InspectSource,
    GitInspect,
    PlanScratch,
    ReadFile,
    ListDir,
    FindFiles,
    SearchFiles,
    SearchCode,
    PreviewReplacement,
    LookupSymbol,
    EditFile,
    EditLines,
    WriteFile,
    RunCommand,
    Delegate,
    LoadSkill,
}

impl BuiltinTool {
    /// All compiled-in tools in canonical advertisement order.
    pub(crate) const ALL: [Self; 17] = [
        Self::InspectBuildContext,
        Self::InspectSource,
        Self::GitInspect,
        Self::PlanScratch,
        Self::ReadFile,
        Self::ListDir,
        Self::FindFiles,
        Self::SearchFiles,
        Self::SearchCode,
        Self::PreviewReplacement,
        Self::LookupSymbol,
        Self::EditFile,
        Self::EditLines,
        Self::WriteFile,
        Self::RunCommand,
        Self::Delegate,
        Self::LoadSkill,
    ];

    /// Wire/policy names for every built-in tool, matching `ALL`.
    pub(crate) const NAMES: [&'static str; 17] = [
        Self::InspectBuildContext.as_str(),
        Self::InspectSource.as_str(),
        Self::GitInspect.as_str(),
        Self::PlanScratch.as_str(),
        Self::ReadFile.as_str(),
        Self::ListDir.as_str(),
        Self::FindFiles.as_str(),
        Self::SearchFiles.as_str(),
        Self::SearchCode.as_str(),
        Self::PreviewReplacement.as_str(),
        Self::LookupSymbol.as_str(),
        Self::EditFile.as_str(),
        Self::EditLines.as_str(),
        Self::WriteFile.as_str(),
        Self::RunCommand.as_str(),
        Self::Delegate.as_str(),
        Self::LoadSkill.as_str(),
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InspectBuildContext => "inspect_build_context",
            Self::InspectSource => "inspect_source",
            Self::GitInspect => "git_inspect",
            Self::PlanScratch => "plan_scratch",
            Self::ReadFile => "read_file",
            Self::ListDir => "list_dir",
            Self::FindFiles => "find_files",
            Self::SearchFiles => "search_files",
            Self::SearchCode => "search_code",
            Self::PreviewReplacement => "preview_replacement",
            Self::LookupSymbol => "lookup_symbol",
            Self::EditFile => "edit_file",
            Self::EditLines => "edit_lines",
            Self::WriteFile => "write_file",
            Self::RunCommand => "run_command",
            Self::Delegate => "delegate",
            Self::LoadSkill => "load_skill",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "inspect_build_context" => Some(Self::InspectBuildContext),
            "inspect_source" => Some(Self::InspectSource),
            "git_inspect" => Some(Self::GitInspect),
            "plan_scratch" => Some(Self::PlanScratch),
            "read_file" => Some(Self::ReadFile),
            "list_dir" => Some(Self::ListDir),
            "find_files" => Some(Self::FindFiles),
            "search_files" => Some(Self::SearchFiles),
            "search_code" => Some(Self::SearchCode),
            "preview_replacement" => Some(Self::PreviewReplacement),
            "lookup_symbol" => Some(Self::LookupSymbol),
            "edit_file" => Some(Self::EditFile),
            "edit_lines" => Some(Self::EditLines),
            "write_file" => Some(Self::WriteFile),
            "run_command" => Some(Self::RunCommand),
            "delegate" => Some(Self::Delegate),
            "load_skill" => Some(Self::LoadSkill),
            _ => None,
        }
    }

    /// Whether this tool is permitted in Plan (`ExecutionMode::ReadOnly`) mode.
    pub(crate) const fn allowed_in_plan(self) -> bool {
        match self {
            Self::InspectBuildContext
            | Self::InspectSource
            | Self::GitInspect
            | Self::PlanScratch
            | Self::ReadFile
            | Self::ListDir
            | Self::FindFiles
            | Self::SearchFiles
            | Self::SearchCode
            | Self::PreviewReplacement
            | Self::LookupSymbol
            | Self::LoadSkill => true,
            Self::EditFile
            | Self::EditLines
            | Self::WriteFile
            | Self::RunCommand
            | Self::Delegate => false,
        }
    }

    /// The `ActionKind` that governs this built-in tool in `Trusted` mode.
    pub(crate) const fn default_action(self) -> ActionKind {
        match self {
            Self::RunCommand => ActionKind::Command,
            Self::Delegate => ActionKind::Delegate,
            Self::EditFile | Self::EditLines | Self::WriteFile => ActionKind::FileWrite,
            Self::LoadSkill => ActionKind::Skill,
            Self::InspectBuildContext
            | Self::InspectSource
            | Self::GitInspect
            | Self::PlanScratch
            | Self::ReadFile
            | Self::ListDir
            | Self::FindFiles
            | Self::SearchFiles
            | Self::SearchCode
            | Self::PreviewReplacement
            | Self::LookupSymbol => ActionKind::ToolCall,
        }
    }
}

/// Canonical wire-name array for all 17 built-in tools.
pub(crate) const BUILTIN: [&str; 17] = BuiltinTool::NAMES;

/// Files the model may never change, whatever `ahi.modes.yaml` / `ahi.tools.yaml`
/// says: agent instructions, policy and hook configs, `.gitignore`, and `.git`.
pub(crate) const PROTECTED: [&str; 9] = [
    "AGENTS.md",
    FILE_NAME,
    LEGACY_FILE_NAME,
    "ahi.hooks.yaml",
    "ahi.dev.yaml",
    RETIRED_FILE_NAME,
    "ahi.policy.yaml",
    ".pre-commit-config.yaml",
    ".gitignore",
];

/// Built-in selector for local scratch delegation (`rex-scratch` profile).
pub(crate) const LOCAL_DELEGATION_SELECTOR: &str = "local:rex-scratch";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_tool_round_trips_and_matches_names_table() {
        for (tool, name) in BuiltinTool::ALL.into_iter().zip(BUILTIN) {
            assert_eq!(tool.as_str(), name);
            assert_eq!(BuiltinTool::parse(name), Some(tool));
        }
        assert_eq!(BuiltinTool::parse("nonexistent_tool"), None);
    }

    #[test]
    fn plan_mode_never_allows_write_command_or_delegate_tools() {
        for tool in BuiltinTool::ALL {
            if matches!(
                tool.default_action(),
                ActionKind::FileWrite | ActionKind::Command | ActionKind::Delegate
            ) {
                assert!(
                    !tool.allowed_in_plan(),
                    "{} must never be allowed in Plan mode",
                    tool.as_str()
                );
            }
        }
    }
}
