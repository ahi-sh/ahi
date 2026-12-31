//! Shared implementations used by the named builtin tool modules.

pub(super) mod glob;
mod ignore;
pub(super) mod walk;
mod workspace;

use std::path::{Path, PathBuf};

pub(super) use workspace::ReadCursor;
pub(crate) use workspace::Workspace;

pub(super) fn analysis_program(workspace_root: &Path, program: &str) -> Option<PathBuf> {
    analysis_program_outside(&[workspace_root], program)
}

pub(super) fn analysis_program_outside(directories: &[&Path], program: &str) -> Option<PathBuf> {
    let repositories = directories
        .iter()
        .map(|directory| {
            crate::system_prompt::DiscoveryPaths::discover(directory, None)
                .ok()
                .map(|paths| paths.repository)
        })
        .collect::<Option<Vec<_>>>()?;
    let outside = |path: &Path| repositories.iter().all(|root| !path.starts_with(root));
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute() && outside(dir))
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|dir| outside(dir))
        .map(|dir| dir.join(&name))
        .find(|candidate| {
            let Ok(target) = candidate.canonicalize() else {
                return false;
            };
            let Ok(metadata) = target.metadata() else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 == 0 {
                    return false;
                }
            }
            outside(&target) && metadata.is_file()
        })
}
