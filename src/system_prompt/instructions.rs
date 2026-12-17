use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

const MAX_INSTRUCTION_BYTES: u64 = 64 * 1024;
const MAX_GITFILE_BYTES: u64 = 1024 * 1024;

pub(crate) struct Instructions {
    guidance: String,
}

pub(crate) struct DiscoveryPaths<'a> {
    pub(crate) directory: &'a Path,
    pub(crate) repository: &'a Path,
    pub(crate) operator_home: Option<&'a Path>,
}

impl<'a> DiscoveryPaths<'a> {
    pub(crate) fn discover(directory: &'a Path, operator_home: Option<&'a Path>) -> Result<Self> {
        Ok(Self {
            directory,
            repository: repository_root(directory)?,
            operator_home,
        })
    }
}

impl Instructions {
    pub(crate) fn load(paths: &DiscoveryPaths<'_>) -> Result<Self> {
        let mut text = String::new();
        if let Some(home) = paths.operator_home {
            append_file(&mut text, "Operator", &home.join(".agents/AGENTS.md"), true)?;
        }
        append_file(
            &mut text,
            "Repository",
            &paths.repository.join("AGENTS.md"),
            false,
        )?;
        Ok(Self { guidance: text })
    }

    pub(crate) fn for_turn(
        self,
        mode: &str,
        workspace: &Path,
        tools: &[&str],
        profile: &str,
    ) -> String {
        let mut instructions = format!(
            "{}\n\nMode: {}. Workspace: {}. ",
            super::CORE,
            serde_json::json!(mode),
            serde_json::json!(workspace.to_string_lossy())
        );
        super::append_tool_guidance(&mut instructions, tools);
        instructions.push_str(profile);
        if !self.guidance.is_empty() {
            instructions.push_str("\n\nWithin the core instructions and enforced policy, direct operator requests take precedence. For project matters, repository guidance takes precedence over operator defaults.\n");
            instructions.push_str(&self.guidance);
        }
        instructions
    }
}

fn repository_root(directory: &Path) -> Result<&Path> {
    let git_directory =
        match git2::Repository::discover_path(directory, std::iter::empty::<&Path>()) {
            Ok(path) => path
                .canonicalize()
                .map_err(|_| Error::policy("cannot resolve the Git metadata directory"))?,
            Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(directory),
            Err(_) => {
                return Err(Error::policy(
                    "cannot discover the repository instruction directory",
                ))
            }
        };
    worktree_root(directory, &git_directory)
}

fn worktree_root<'a>(directory: &'a Path, git_directory: &Path) -> Result<&'a Path> {
    for ancestor in directory.ancestors() {
        if ancestor == git_directory {
            return Ok(directory);
        }
        let marker = ancestor.join(".git");
        let Ok(metadata) = fs::metadata(&marker) else {
            continue;
        };
        let target = if metadata.is_dir() {
            marker.canonicalize().ok()
        } else if metadata.is_file() && metadata.len() <= MAX_GITFILE_BYTES {
            gitfile_target(&marker)
        } else {
            None
        };
        if target.as_deref() == Some(git_directory) {
            return Ok(ancestor);
        }
    }
    Err(Error::policy(
        "cannot locate the worktree for the discovered Git metadata directory",
    ))
}

fn gitfile_target(marker: &Path) -> Option<PathBuf> {
    let file = open_file(&marker.canonicalize().ok()?, marker).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut contents = Vec::new();
    file.take(MAX_GITFILE_BYTES + 1)
        .read_to_end(&mut contents)
        .ok()?;
    if contents.len() as u64 > MAX_GITFILE_BYTES {
        return None;
    }
    let target = contents.strip_prefix(b"gitdir:")?.trim_ascii();
    if target.is_empty() {
        return None;
    }
    #[cfg(unix)]
    let target = std::ffi::OsStr::from_bytes(target);
    #[cfg(not(unix))]
    let target = std::str::from_utf8(target).ok()?;
    marker.parent()?.join(target).canonicalize().ok()
}

fn append_file(text: &mut String, scope: &str, path: &Path, operator: bool) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(invalid_file(path, "cannot inspect the file")),
    };
    if !operator && metadata.file_type().is_symlink() {
        return Err(invalid_file(
            path,
            "repository instruction file is a symbolic link",
        ));
    }
    if !metadata.is_file() && !metadata.file_type().is_symlink() {
        return Err(invalid_file(
            path,
            "instruction file must be a regular file",
        ));
    }
    let file = if operator {
        let resolved = path
            .canonicalize()
            .map_err(|_| invalid_file(path, "cannot resolve the operator instruction file"))?;
        if !fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file()) {
            return Err(invalid_file(
                path,
                "instruction file must be a regular file",
            ));
        }
        open_file(&resolved, path)?
    } else {
        open_file(path, path)?
    };
    let metadata = file
        .metadata()
        .map_err(|_| invalid_file(path, "cannot inspect the opened file"))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(invalid_file(
            path,
            "instruction file must be a regular file",
        ));
    }
    if metadata.len() > MAX_INSTRUCTION_BYTES {
        return Err(invalid_file(path, "instruction file exceeds 64 KiB"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_INSTRUCTION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid_file(path, "cannot read the file"))?;
    if bytes.len() as u64 > MAX_INSTRUCTION_BYTES {
        return Err(invalid_file(path, "instruction file exceeds 64 KiB"));
    }
    let contents = String::from_utf8(bytes)
        .map_err(|_| invalid_file(path, "instruction file is not UTF-8"))?;
    text.push_str(&format!(
        "\n{scope} AGENTS.md instructions from {}:\n\n{contents}\n",
        serde_json::json!(path.to_string_lossy())
    ));
    Ok(())
}

fn invalid_file(path: &Path, reason: &str) -> Error {
    Error::policy(format!("{}: {reason}", path.display()))
}

fn open_file(path: &Path, source: &Path) -> Result<fs::File> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let file = {
        let directory = path
            .parent()
            .ok_or_else(|| invalid_file(source, "missing instruction directory"))?;
        let name = path
            .file_name()
            .ok_or_else(|| invalid_file(source, "missing instruction file name"))?;
        ahi_unix::directory::Directory::open(directory)
            .and_then(|directory| directory.open_file(Path::new(name)))
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let file = fs::File::open(path);
    file.map_err(|_| invalid_file(source, "cannot open the instruction file"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_routing_guidance_follows_the_advertised_tools() {
        let tools = [
            "inspect_repo",
            "list_dir",
            "find_files",
            "search_files",
            "read_file",
            "inspect_source",
            "read_pdf",
            "git_inspect",
            "inspect_signal",
            "inspect_hardware",
            "edit_files",
            "workspace_checkpoint",
            "run_command",
            "preview_replacement",
            "apply_replacement",
        ];
        let with_tools = Instructions {
            guidance: String::new(),
        }
        .for_turn("Trusted", Path::new("/tmp/repo"), &tools, "");
        assert!(with_tools.starts_with(crate::system_prompt::CORE));
        for tool in tools {
            assert!(
                with_tools.contains(tool),
                "expected tool guidance to mention `{tool}`: {with_tools}"
            );
        }
        for detail in ["depth", "slices", "structured_output", "context_lines"] {
            assert!(with_tools.contains(detail));
        }

        let restricted = Instructions {
            guidance: String::new(),
        }
        .for_turn("Policy", Path::new("/tmp/repo"), &["read_file"], "");
        assert!(restricted.contains("slices"));
        assert!(!restricted.contains("read_files"));
        assert!(!restricted.contains("search_files"));

        let without_tools = Instructions {
            guidance: String::new(),
        }
        .for_turn("Plan", Path::new("/tmp/repo"), &[], "");
        assert!(without_tools.starts_with(crate::system_prompt::CORE));
        assert!(without_tools.contains("No tools available."));
        assert!(!without_tools.contains("inspect_repo"));
        assert!(!without_tools.contains("read_pdf"));
        assert!(!without_tools.contains("inspect_signal"));
    }
}
