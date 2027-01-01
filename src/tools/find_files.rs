//! `find_files`: paths under a directory whose name or path matches a glob.

use std::path::Path;

use super::helpers::{glob::Glob, walk, Workspace};

pub(super) const DEFAULT_LIMIT: usize = 200;
pub(super) const MAX_LIMIT: usize = 1000;

#[cfg(test)]
pub(super) fn run(
    workspace: &Workspace,
    directory: &Path,
    relative: &str,
    pattern: &str,
    limit: usize,
) -> Result<(String, usize), &'static str> {
    let glob = Glob::new(pattern).ok_or("invalid glob pattern")?;
    run_compiled(workspace, directory, relative, &glob, limit)
}

pub(super) fn run_compiled(
    workspace: &Workspace,
    directory: &Path,
    relative: &str,
    glob: &Glob,
    limit: usize,
) -> Result<(String, usize), &'static str> {
    if !directory.is_dir() {
        return Err("not a directory");
    }
    let limit = limit.clamp(1, MAX_LIMIT);
    let tree = walk::walk(workspace, directory, relative)?;
    let mut out = String::new();
    let mut shown = 0usize;
    let mut matched = 0usize;
    for entry in tree.entries() {
        // Match against the path below the searched directory, so a pattern
        // written for `src/` works the same from the root and from `src`.
        let below = walk::below(entry.relative, relative);
        if !glob.matches(below) {
            continue;
        }
        matched += 1;
        if shown < limit {
            if shown > 0 {
                out.push('\n');
            }
            out.push_str(entry.relative);
            if entry.is_symlink {
                out.push('@');
            } else if entry.is_dir {
                out.push('/');
            }
            shown += 1;
        }
    }
    if matched == 0 {
        return Ok(("[no matches]".to_string(), 0));
    }
    if matched > shown {
        out.push_str(&format!(
            "\n[{} more {} not shown; raise limit or narrow the pattern]",
            matched - shown,
            if matched - shown == 1 {
                "match"
            } else {
                "matches"
            }
        ));
    }
    Ok((out, shown))
}
