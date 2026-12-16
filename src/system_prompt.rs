//! Shared instructions for model requests, not a session entry or a grant of authority.

mod instructions;

pub(crate) use instructions::{DiscoveryPaths, Instructions};

pub(crate) const CORE: &str = "You are ahi, a coding assistant. Investigate the user's question within the requested scope. Base conclusions on relevant evidence. When asked to change something, preserve unrelated work and check the result. Distinguish what is available from what actually ran or was loaded. Base claims about actions on tool results, not on your own text. Report what you verified, what failed, and what remains untested.";

fn append_tool_guidance(instructions: &mut String, tools: &[&str]) {
    if tools.is_empty() {
        instructions.push_str("No tools available.");
        return;
    }
    instructions.push_str("Use only the listed tools. Runtime policy checks every call.");
    let retrieval = [
        ("search_files", " For investigations, start with search_files in the relevant directory. When the answer may be near a match, include context_lines: 2 in the FIRST search to get the evidence in one round. Narrow by glob and combine related patterns with |. Answer directly from sufficient matches and context. Read specific ranges only for missing evidence. Omit context for counts and broad inventories."),
        ("find_files", " Use find_files for filename globs."),
        ("read_file", " Use read_file for specific lines or a requested full file. Use slices for multiple ranges in one file."),
        ("inspect_source", " Use inspect_source for outlines or named sections and symbols."),
        ("inspect_repo", " Use inspect_repo for a project overview."),
        ("list_dir", " Use list_dir with depth for a directory tree."),
    ];
    if retrieval.iter().any(|(name, _)| tools.contains(name)) {
        instructions.push_str(" Request independent searches and reads together in one response. After each round, check the results against every part of the request. For a lookup, if the evidence covers the requested scope and supports each answer, stop calling tools and answer now. Do not reopen matching files or repeat a search just to confirm those facts. If evidence is missing, conflicting or truncated, target only that gap. Still complete requested actions and verification.");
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
