//! Shared instructions for model requests, not a session entry or a grant of authority.

mod instructions;

pub(crate) use instructions::{DiscoveryPaths, Instructions};

pub(crate) const CORE: &str = "You are ahi, a coding assistant. Stay in scope and base conclusions on evidence. Distinguish available resources from what tool results show ran or loaded. Preserve unrelated work. Verify changes and report failures or gaps. Follow the requested output format and order exactly. For answer-only requests, omit narration.";

fn append_tool_guidance(instructions: &mut String, tools: &[&str]) {
    if tools.is_empty() {
        instructions.push_str("No tools available.");
        return;
    }
    instructions.push_str("Use only the listed tools. Runtime policy checks every call.");
    let retrieval = [
        ("search_files", " Start content lookups with search_files. Add context_lines: 2 on the first search for nearby facts. Narrow by glob, combine patterns with | and omit context for counts."),
        ("find_files", " Use find_files for filename globs."),
        ("read_file", " Use read_file for source ranges and slices for disjoint ranges."),
        ("inspect_source", " Use inspect_source for outlines or named sections and symbols."),
        ("inspect_repo", " Use inspect_repo for a project overview."),
        ("list_dir", " Use list_dir with depth 2 for a small project tree."),
    ];
    if retrieval.iter().any(|(name, _)| tools.contains(name)) {
        instructions.push_str(" Batch independent lookups in one response. For behavior questions, trace the given input through branches, overrides and calculations. Check which values reach the output. Matching text alone is insufficient. Once each answer is supported, stop retrieving. Follow up only on missing, conflicting or truncated evidence. Complete requested actions and checks.");
    }
    let other = [
        ("read_pdf", " Use read_pdf for PDF pages."),
        ("git_inspect", " Use git_inspect for history and impact."),
        ("inspect_signal", " Use inspect_signal for signal analysis."),
        (
            "inspect_hardware",
            " Use inspect_hardware for hardware analysis.",
        ),
        (
            "edit_files",
            " Use edit_files for atomic changes across files.",
        ),
        (
            "workspace_checkpoint",
            " Use workspace_checkpoint for diffs and rollback.",
        ),
        (
            "preview_replacement",
            " Check pattern changes with preview_replacement.",
        ),
        (
            "apply_replacement",
            " Use apply_replacement for pattern edits.",
        ),
        (
            "run_command",
            " Use run_command with structured_output for build and test diagnostics.",
        ),
    ];
    for (name, advice) in retrieval.into_iter().chain(other) {
        if tools.contains(&name) {
            instructions.push_str(advice);
        }
    }
}
