//! Closed catalog of compiled-in model tools, protected repository paths, and
//! built-in delegation selectors.

use super::{ActionKind, FILE_NAME, LEGACY_FILE_NAME, RETIRED_FILE_NAME};

/// Every compiled-in capability `ahi` can advertise to a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinTool {
    InspectBuildContext,
    InspectSource,
    InspectRepo,
    InspectSignal,
    InspectHardware,
    GitInspect,
    PlanScratch,
    ReadFile,
    ReadFiles,
    ReadPdf,
    ListDir,
    FindFiles,
    SearchFiles,
    SearchCode,
    PreviewReplacement,
    ApplyReplacement,
    LookupSymbol,
    EditFile,
    EditFiles,
    EditLines,
    WriteFile,
    WorkspaceCheckpoint,
    RunCommand,
    Delegate,
    LoadSkill,
}

impl BuiltinTool {
    /// All compiled-in tools in canonical advertisement order.
    pub const ALL: [Self; 25] = [
        Self::InspectBuildContext,
        Self::InspectSource,
        Self::InspectRepo,
        Self::InspectSignal,
        Self::InspectHardware,
        Self::GitInspect,
        Self::PlanScratch,
        Self::ReadFile,
        Self::ReadFiles,
        Self::ReadPdf,
        Self::ListDir,
        Self::FindFiles,
        Self::SearchFiles,
        Self::SearchCode,
        Self::PreviewReplacement,
        Self::ApplyReplacement,
        Self::LookupSymbol,
        Self::EditFile,
        Self::EditFiles,
        Self::EditLines,
        Self::WriteFile,
        Self::WorkspaceCheckpoint,
        Self::RunCommand,
        Self::Delegate,
        Self::LoadSkill,
    ];

    /// Wire/policy names for every built-in tool, matching `ALL`.
    pub const NAMES: [&'static str; 25] = [
        Self::InspectBuildContext.as_str(),
        Self::InspectSource.as_str(),
        Self::InspectRepo.as_str(),
        Self::InspectSignal.as_str(),
        Self::InspectHardware.as_str(),
        Self::GitInspect.as_str(),
        Self::PlanScratch.as_str(),
        Self::ReadFile.as_str(),
        Self::ReadFiles.as_str(),
        Self::ReadPdf.as_str(),
        Self::ListDir.as_str(),
        Self::FindFiles.as_str(),
        Self::SearchFiles.as_str(),
        Self::SearchCode.as_str(),
        Self::PreviewReplacement.as_str(),
        Self::ApplyReplacement.as_str(),
        Self::LookupSymbol.as_str(),
        Self::EditFile.as_str(),
        Self::EditFiles.as_str(),
        Self::EditLines.as_str(),
        Self::WriteFile.as_str(),
        Self::WorkspaceCheckpoint.as_str(),
        Self::RunCommand.as_str(),
        Self::Delegate.as_str(),
        Self::LoadSkill.as_str(),
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InspectBuildContext => "inspect_build_context",
            Self::InspectSource => "inspect_source",
            Self::InspectRepo => "inspect_repo",
            Self::InspectSignal => "inspect_signal",
            Self::InspectHardware => "inspect_hardware",
            Self::GitInspect => "git_inspect",
            Self::PlanScratch => "plan_scratch",
            Self::ReadFile => "read_file",
            Self::ReadFiles => "read_files",
            Self::ReadPdf => "read_pdf",
            Self::ListDir => "list_dir",
            Self::FindFiles => "find_files",
            Self::SearchFiles => "search_files",
            Self::SearchCode => "search_code",
            Self::PreviewReplacement => "preview_replacement",
            Self::ApplyReplacement => "apply_replacement",
            Self::LookupSymbol => "lookup_symbol",
            Self::EditFile => "edit_file",
            Self::EditFiles => "edit_files",
            Self::EditLines => "edit_lines",
            Self::WriteFile => "write_file",
            Self::WorkspaceCheckpoint => "workspace_checkpoint",
            Self::RunCommand => "run_command",
            Self::Delegate => "delegate",
            Self::LoadSkill => "load_skill",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "inspect_build_context" => Some(Self::InspectBuildContext),
            "inspect_source" => Some(Self::InspectSource),
            "inspect_repo" => Some(Self::InspectRepo),
            "inspect_signal" => Some(Self::InspectSignal),
            "inspect_hardware" => Some(Self::InspectHardware),
            "git_inspect" => Some(Self::GitInspect),
            "plan_scratch" => Some(Self::PlanScratch),
            "read_file" => Some(Self::ReadFile),
            "read_files" => Some(Self::ReadFiles),
            "read_pdf" => Some(Self::ReadPdf),
            "list_dir" => Some(Self::ListDir),
            "find_files" => Some(Self::FindFiles),
            "search_files" => Some(Self::SearchFiles),
            "search_code" => Some(Self::SearchCode),
            "preview_replacement" => Some(Self::PreviewReplacement),
            "apply_replacement" => Some(Self::ApplyReplacement),
            "lookup_symbol" => Some(Self::LookupSymbol),
            "edit_file" => Some(Self::EditFile),
            "edit_files" => Some(Self::EditFiles),
            "edit_lines" => Some(Self::EditLines),
            "write_file" => Some(Self::WriteFile),
            "workspace_checkpoint" => Some(Self::WorkspaceCheckpoint),
            "run_command" => Some(Self::RunCommand),
            "delegate" => Some(Self::Delegate),
            "load_skill" => Some(Self::LoadSkill),
            _ => None,
        }
    }

    /// Whether this tool is permitted in Plan (`ExecutionMode::ReadOnly`) mode.
    pub const fn allowed_in_plan(self) -> bool {
        match self {
            Self::InspectBuildContext
            | Self::InspectSource
            | Self::InspectRepo
            | Self::InspectSignal
            | Self::InspectHardware
            | Self::GitInspect
            | Self::PlanScratch
            | Self::ReadFile
            | Self::ReadFiles
            | Self::ReadPdf
            | Self::ListDir
            | Self::FindFiles
            | Self::SearchFiles
            | Self::SearchCode
            | Self::PreviewReplacement
            | Self::LookupSymbol
            | Self::LoadSkill => true,
            Self::ApplyReplacement
            | Self::EditFile
            | Self::EditFiles
            | Self::EditLines
            | Self::WriteFile
            | Self::WorkspaceCheckpoint
            | Self::RunCommand
            | Self::Delegate => false,
        }
    }

    /// The `ActionKind` that governs this built-in tool in `Trusted` mode.
    pub const fn default_action(self) -> ActionKind {
        match self {
            Self::RunCommand => ActionKind::Command,
            Self::Delegate => ActionKind::Delegate,
            Self::ApplyReplacement
            | Self::EditFile
            | Self::EditFiles
            | Self::EditLines
            | Self::WriteFile
            | Self::WorkspaceCheckpoint => ActionKind::FileWrite,
            Self::LoadSkill => ActionKind::Skill,
            Self::InspectBuildContext
            | Self::InspectSource
            | Self::InspectRepo
            | Self::InspectSignal
            | Self::InspectHardware
            | Self::GitInspect
            | Self::PlanScratch
            | Self::ReadFile
            | Self::ReadFiles
            | Self::ReadPdf
            | Self::ListDir
            | Self::FindFiles
            | Self::SearchFiles
            | Self::SearchCode
            | Self::PreviewReplacement
            | Self::LookupSymbol => ActionKind::ToolCall,
        }
    }
}

/// Canonical wire-name array for all 25 built-in tools.
pub const BUILTIN: [&str; 25] = BuiltinTool::NAMES;

/// Files the model may never change, whatever `ahi.modes.yaml` / `ahi.tools.yaml`
/// says: agent instructions, policy and hook configs, `.gitignore`, and `.git`.
pub const PROTECTED: [&str; 9] = [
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
pub const LOCAL_DELEGATION_SELECTOR: &str = "local:rex-scratch";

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
            assert_eq!(
                crate::WRITE_TOOLS.contains(&tool.as_str()),
                tool.default_action() == ActionKind::FileWrite,
                "WRITE_TOOLS must stay in sync with BuiltinTool::default_action() for `{}`",
                tool.as_str()
            );
            let mutating = matches!(
                tool.default_action(),
                ActionKind::FileWrite | ActionKind::Command | ActionKind::Delegate
            );
            assert_eq!(
                tool.allowed_in_plan(),
                !mutating,
                "unexpected plan allowance for {}",
                tool.as_str()
            );
        }
    }
}
