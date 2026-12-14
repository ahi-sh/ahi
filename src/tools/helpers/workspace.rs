//! Shared workspace path rules and file-opening operations, not a sandbox.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// A regular file and its size observed on the same open handle.
pub(in crate::tools) struct OpenedRead {
    pub(in crate::tools) file: std::fs::File,
    pub(in crate::tools) size: u64,
}

pub(crate) struct Workspace {
    pub(crate) scratch: crate::tools::Scratch,
    pub(crate) checkpoints: crate::tools::CheckpointStore,
    pub(crate) local_delegator: Option<std::sync::Arc<dyn crate::tools::delegate::LocalDelegator>>,
    pub(crate) parallelism: usize,
    pub(in crate::tools) cache: PathBuf,
    root: PathBuf,
    host_paths: bool,
    #[cfg(unix)]
    volume: std::sync::OnceLock<std::result::Result<Box<Self>, &'static str>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    read_root: ahi_unix::directory::Directory,
    /// ahi's own state (credentials, `models.json`, catalogs). Never readable,
    /// even when it lies inside the working directory.
    excluded: Vec<PathBuf>,
}

impl Workspace {
    pub(crate) fn open(directory: &Path, state: &crate::directories::Directories) -> Result<Self> {
        let root = directory
            .canonicalize()
            .map_err(|_| Error::new("cannot resolve the working directory for tools"))?;
        // Every ahi directory is off limits, whichever category it holds.
        let excluded = [&state.config, &state.data, &state.state, &state.cache]
            .into_iter()
            .filter_map(|dir| {
                let path = std::path::absolute(dir).ok()?;
                let (ancestor, base) = path.ancestors().find_map(|ancestor| {
                    ancestor
                        .canonicalize()
                        .ok()
                        .map(|resolved| (ancestor, resolved))
                })?;
                Some(base.join(path.strip_prefix(ancestor).ok()?))
            })
            .collect();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let read_root = ahi_unix::directory::Directory::open(&root)
            .map_err(|_| Error::new("cannot open the working directory for tools"))?;
        Ok(Self {
            scratch: Default::default(),
            checkpoints: Default::default(),
            local_delegator: None,
            parallelism: std::thread::available_parallelism().map_or(1, |count| count.get()),
            cache: state.cache.clone(),
            host_paths: false,
            #[cfg(unix)]
            volume: Default::default(),
            root,
            excluded,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            read_root,
        })
    }

    pub(crate) fn allow_host_paths(&mut self) {
        self.host_paths = true;
    }

    /// Project an absolute operand onto an existing confined volume
    /// root. All opens, writes, walks and protected-directory checks below
    /// continue to consume ordinary relative paths.
    fn at_volume<T>(
        &self,
        path: &Path,
        op: impl FnOnce(&Self, &str) -> std::result::Result<T, &'static str>,
    ) -> std::result::Result<T, &'static str> {
        if !self.host_paths
            || !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("expected absolute path without parent traversal");
        }
        let volume = path.ancestors().last().ok_or("missing volume root")?;
        let relative = path
            .strip_prefix(volume)
            .map_err(|_| "invalid volume path")?
            .to_str()
            .ok_or("invalid UTF-8")?
            .replace(std::path::MAIN_SEPARATOR, "/");
        let open = || -> std::result::Result<Box<Self>, &'static str> {
            let root = volume.canonicalize().map_err(|_| "cannot resolve volume")?;
            Ok(Box::new(Self {
                #[cfg(unix)]
                volume: Default::default(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                read_root: ahi_unix::directory::Directory::open(&root)
                    .map_err(|_| "cannot open volume")?,
                root,
                host_paths: false,
                excluded: self.excluded.clone(),
                scratch: self.scratch.clone(),
                checkpoints: self.checkpoints.clone(),
                local_delegator: self.local_delegator.clone(),
                parallelism: self.parallelism,
                cache: self.cache.clone(),
            }))
        };
        // Unix has one volume anchor. Keep its no-follow descriptor across the
        // whole turn, including parallel scans. Windows can name multiple drives.
        #[cfg(unix)]
        let view = self.volume.get_or_init(open).as_ref().map_err(|e| *e)?;
        #[cfg(not(unix))]
        let view = &open()?;
        op(view, &relative)
    }

    /// Apply the shared path rules and open a regular file for reading.
    /// Metadata comes from the opened handle, not a separate pathname lookup.
    /// macOS/Linux additionally refuse symlinks during component-wise opens;
    /// other platforms retain pathname opening. Neither is a sandbox.
    pub(in crate::tools) fn open_read(
        &self,
        relative: &str,
    ) -> std::result::Result<OpenedRead, &'static str> {
        if Path::new(relative).is_absolute() {
            return self.at_volume(Path::new(relative), Self::open_read);
        }
        if relative.is_empty()
            || Path::new(relative)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            || relative.contains('\0')
        {
            return Err("a relative file path is required");
        }
        let path = self.resolve(relative)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let file = {
            let _ = path;
            self.read_root.open_file(Path::new(relative))
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            // Permit opening directories so the shared handle-based metadata
            // check below can report "not a regular file" on Windows too.
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let file = std::fs::File::open(path);
        let file = file.map_err(|_| "cannot read file")?;
        let metadata = file.metadata().map_err(|_| "cannot read file metadata")?;
        if !metadata.is_file() {
            return Err("not a regular file");
        }
        Ok(OpenedRead {
            file,
            size: metadata.len(),
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Whether a canonical-or-lexical absolute path lies in one of ahi's own
    /// directories. Used by the walk to prune without canonicalizing every
    /// entry; `resolve` remains the check before any read.
    pub(in crate::tools) fn overlaps_state(&self, relative: &str) -> bool {
        let target = self.root.join(relative);
        self.excluded
            .iter()
            .any(|dir| target.starts_with(dir) || dir.starts_with(&target))
    }

    pub(in crate::tools) fn is_excluded(&self, absolute: &Path) -> bool {
        self.excluded.iter().any(|dir| absolute.starts_with(dir))
    }

    /// Resolve a path for creation or replacement. The parent directory must
    /// resolve like any read path. Returns the on-disk path and whether a
    /// regular file is already there; a symbolic link or directory at the
    /// path is refused, so nothing is ever written through a link.
    pub(in crate::tools) fn resolve_for_write(
        &self,
        normalized: &str,
    ) -> std::result::Result<(PathBuf, bool), &'static str> {
        if Path::new(normalized).is_absolute() {
            return self.at_volume(Path::new(normalized), Self::resolve_for_write);
        }
        let (parent, name) = normalized
            .rsplit_once('/')
            .map_or(("", normalized), |(parent, name)| (parent, name));
        if name.is_empty() {
            return Err("a file path is required");
        }
        let directory = self.resolve(parent)?;
        if !directory.is_dir() {
            return Err("parent is not a directory");
        }
        let path = directory.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(_) => Ok((path, false)),
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Err("path is a symbolic link; writes never follow links")
            }
            Ok(metadata) if metadata.is_file() => {
                // Existing file: the full read-path check applies, so a
                // case variant of a real name is refused here too.
                self.resolve(normalized)?;
                Ok((path, true))
            }
            Ok(_) => Err("path is not a regular file"),
        }
    }

    /// Resolve a normalized relative path. The canonical result must equal the
    /// lexical join, so no symbolic link is followed, inside or outside, and a
    /// differently cased spelling of a real path (which `realpath` corrects on
    /// case-insensitive filesystems) is refused rather than matched by policy.
    /// This validates a pathname, not an open handle. File readers use
    /// `open_read`; operations needing a path keep their own opening semantics.
    /// A sandbox, not these checks, contains a hostile process.
    pub(in crate::tools) fn resolve(
        &self,
        normalized: &str,
    ) -> std::result::Result<PathBuf, &'static str> {
        if Path::new(normalized).is_absolute() {
            return self.at_volume(Path::new(normalized), Self::resolve);
        }
        // Push components one at a time: a Windows verbatim (`\\?\`) root
        // keeps a joined `/` literally, which would never match canonically.
        let mut joined = self.root.clone();
        for part in normalized.split('/').filter(|part| !part.is_empty()) {
            joined.push(part);
        }
        let canonical = joined
            .canonicalize()
            .map_err(|_| "path does not exist or cannot be read")?;
        if canonical != joined || !canonical.starts_with(&self.root) {
            return Err("path must be spelled exactly as on disk; symbolic links and case variants are refused");
        }
        if self.excluded.iter().any(|dir| canonical.starts_with(dir)) {
            return Err("path is inside ahi's own directories, which tools cannot read");
        }
        Ok(canonical)
    }
}
