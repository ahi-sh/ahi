//! Shared implementations used by the named builtin tool modules.

pub(super) mod analysis;

pub(super) mod glob;
mod ignore;
pub(super) mod walk;
mod workspace;

pub(crate) use workspace::Workspace;

pub(super) fn analysis_program(
    workspace_root: &std::path::Path,
    program: &str,
) -> Option<std::path::PathBuf> {
    let repository = crate::system_prompt::DiscoveryPaths::discover(workspace_root, None)
        .ok()?
        .repository;
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|dir| !dir.starts_with(repository))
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
            !target.starts_with(repository) && metadata.is_file()
        })
}
