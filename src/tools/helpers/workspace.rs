//! Shared workspace path rules and file-opening operations, not a sandbox.

#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Maximum ancestor directory descriptors kept open per [`ReadCursor`].
/// Caps descriptor use across parallel scanners (at most `16 * 6 = 96` FDs)
/// while still reusing shared prefixes on deep trees.
#[cfg(all(unix, any(not(target_os = "macos"), test)))]
const MAX_CURSOR_DEPTH: usize = 6;

/// A regular file and its size observed on the same open handle.
pub(in crate::tools) struct OpenedRead {
    pub(in crate::tools) file: std::fs::File,
    pub(in crate::tools) size: u64,
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExcludedRelation {
    /// No excluded ahi directory contains or lies inside `root`.
    Disjoint,
    /// `root` itself lies inside an excluded ahi directory; nothing may be read.
    WholeRoot,
    /// One or more excluded ahi directories lie inside `root`. Each entry stores
    /// the excluded directory's relative components under `root`; if any
    /// component is non-ASCII on a case-insensitive platform, `fallback_resolve`
    /// is set so `open_walked` delegates to `resolve()` for exact OS rules.
    InsideRoot {
        prefixes: Vec<Vec<String>>,
        fallback_resolve: bool,
    },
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
    #[cfg(unix)]
    root_fd: OwnedFd,
    /// ahi's own state (credentials, `models.json`, catalogs). Never readable,
    /// even when it lies inside the working directory.
    excluded: Vec<PathBuf>,
    #[cfg(unix)]
    excluded_relation: ExcludedRelation,
}

#[cfg(unix)]
fn dir_open_flags() -> rustix::fs::OFlags {
    use rustix::fs::OFlags;
    #[cfg(target_os = "linux")]
    {
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
    }
}

#[cfg(unix)]
fn open_dir_root(root: &Path) -> std::result::Result<OwnedFd, rustix::io::Errno> {
    use rustix::fs::{open, Mode};
    open(root, dir_open_flags(), Mode::empty())
}

#[cfg(all(unix, any(not(target_os = "macos"), test)))]
fn open_dir_component(
    parent: BorrowedFd<'_>,
    name: &str,
) -> std::result::Result<OwnedFd, rustix::io::Errno> {
    use rustix::fs::{openat, Mode};
    openat(parent, name, dir_open_flags(), Mode::empty())
}

#[cfg(all(unix, any(not(target_os = "macos"), test)))]
fn open_leaf_file(
    parent: BorrowedFd<'_>,
    name: &str,
) -> std::result::Result<std::fs::File, rustix::io::Errno> {
    use rustix::fs::{openat, Mode, OFlags};
    let fd = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

fn validate_relative_components(
    relative: &str,
) -> std::result::Result<(Option<&str>, &str), &'static str> {
    if relative.is_empty() || relative.contains('\0') {
        return Err("a relative file path is required");
    }
    let (parent, leaf) = match relative.rsplit_once('/') {
        Some((parent, leaf)) => (Some(parent), leaf),
        None => (None, relative),
    };
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        return Err("a relative file path is required");
    }
    if let Some(parent) = parent {
        for part in parent.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err("a relative file path is required");
            }
        }
    }
    Ok((parent, leaf))
}

#[cfg(unix)]
fn open_relative_from_root(
    root_fd: BorrowedFd<'_>,
    relative: &str,
) -> std::result::Result<std::fs::File, &'static str> {
    let (parent, leaf) = validate_relative_components(relative)?;
    #[cfg(target_os = "macos")]
    {
        let _ = (parent, leaf);
        use rustix::fs::{openat, Mode, OFlags};
        let fd = openat(
            root_fd,
            relative,
            OFlags::RDONLY | OFlags::NOFOLLOW_ANY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| "cannot read file")?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut current: Option<OwnedFd> = None;
        if let Some(parent) = parent {
            for part in parent.split('/') {
                let dir = current.as_ref().map_or(root_fd, AsFd::as_fd);
                let next = open_dir_component(dir, part).map_err(|_| "cannot read file")?;
                current = Some(next);
            }
        }
        let dir = current.as_ref().map_or(root_fd, AsFd::as_fd);
        open_leaf_file(dir, leaf).map_err(|_| "cannot read file")
    }
}

#[cfg(unix)]
fn component_eq_platform(a: &str, b: &str) -> bool {
    if cfg!(target_os = "macos") {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[cfg(unix)]
fn path_starts_with_conservative(path: &Path, prefix: &Path) -> bool {
    if cfg!(not(target_os = "macos")) {
        return path.starts_with(prefix);
    }
    let mut p_iter = path.components();
    for pre in prefix.components() {
        let Some(cur) = p_iter.next() else {
            return false;
        };
        let (Some(a), Some(b)) = (cur.as_os_str().to_str(), pre.as_os_str().to_str()) else {
            // Non-UTF-8 component: be conservative and treat as overlapping.
            return true;
        };
        if a.is_ascii() && b.is_ascii() {
            if !a.eq_ignore_ascii_case(b) {
                return false;
            }
        } else if a.to_lowercase() != b.to_lowercase() {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn classify_excluded(root: &Path, excluded: &[PathBuf]) -> ExcludedRelation {
    if excluded
        .iter()
        .any(|dir| path_starts_with_conservative(root, dir))
    {
        return ExcludedRelation::WholeRoot;
    }
    let mut prefixes = Vec::new();
    let mut fallback_resolve = false;
    let root_count = root.components().count();
    for dir in excluded {
        if !path_starts_with_conservative(dir, root) {
            continue;
        }
        let mut rel = Vec::new();
        for comp in dir.components().skip(root_count) {
            match comp {
                std::path::Component::Normal(name) => match name.to_str() {
                    Some(text) => {
                        if cfg!(target_os = "macos") && !text.is_ascii() {
                            fallback_resolve = true;
                        }
                        rel.push(text.to_string());
                    }
                    None => {
                        fallback_resolve = true;
                    }
                },
                _ => {
                    fallback_resolve = true;
                }
            }
        }
        if rel.is_empty() {
            return ExcludedRelation::WholeRoot;
        }
        prefixes.push(rel);
    }
    if prefixes.is_empty() && !fallback_resolve {
        ExcludedRelation::Disjoint
    } else {
        ExcludedRelation::InsideRoot {
            prefixes,
            fallback_resolve,
        }
    }
}

impl Workspace {
    pub(crate) fn open(directory: &Path, state: &crate::directories::Directories) -> Result<Self> {
        let root = directory
            .canonicalize()
            .map_err(|_| Error::new("cannot resolve the working directory for tools"))?;
        // Every ahi directory is off limits, whichever category it holds.
        let excluded: Vec<PathBuf> = [&state.config, &state.data, &state.state, &state.cache]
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
        #[cfg(unix)]
        let excluded_relation = classify_excluded(&root, &excluded);
        #[cfg(unix)]
        let root_fd = open_dir_root(&root)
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
            #[cfg(unix)]
            excluded_relation,
            #[cfg(unix)]
            root_fd,
        })
    }

    pub(crate) fn allow_host_paths(&mut self) {
        self.host_paths = true;
    }

    /// Create a per-thread reader for sorted walked workspace paths.
    pub(in crate::tools) fn read_cursor(&self) -> ReadCursor<'_> {
        ReadCursor {
            workspace: self,
            #[cfg(all(unix, any(not(target_os = "macos"), test)))]
            stack: Vec::new(),
            #[cfg(all(unix, any(not(target_os = "macos"), test)))]
            volume_stack: Vec::new(),
            #[cfg(not(unix))]
            volume_cache: None,
        }
    }

    fn open_volume_workspace(&self, volume: &Path) -> std::result::Result<Box<Self>, &'static str> {
        let root = volume.canonicalize().map_err(|_| "cannot resolve volume")?;
        #[cfg(unix)]
        let excluded_relation = classify_excluded(&root, &self.excluded);
        Ok(Box::new(Self {
            #[cfg(unix)]
            volume: Default::default(),
            #[cfg(unix)]
            root_fd: open_dir_root(&root).map_err(|_| "cannot open volume")?,
            root,
            host_paths: false,
            excluded: self.excluded.clone(),
            #[cfg(unix)]
            excluded_relation,
            scratch: self.scratch.clone(),
            checkpoints: self.checkpoints.clone(),
            local_delegator: self.local_delegator.clone(),
            parallelism: self.parallelism,
            cache: self.cache.clone(),
        }))
    }

    /// Project an absolute operand onto an existing confined volume
    /// root. All opens, writes, walks and protected-directory checks below
    /// continue to consume ordinary relative paths.
    fn at_volume<T>(
        &self,
        path: &Path,
        op: impl FnOnce(&Self, &str) -> std::result::Result<T, &'static str>,
    ) -> std::result::Result<T, &'static str> {
        let (volume, relative) = self.split_volume(path)?;
        // Unix has one volume anchor. Keep its no-follow descriptor across the
        // whole turn, including parallel scans. Windows can name multiple drives.
        #[cfg(unix)]
        let view = self
            .volume
            .get_or_init(|| self.open_volume_workspace(volume))
            .as_ref()
            .map_err(|e| *e)?;
        #[cfg(not(unix))]
        let view = &self.open_volume_workspace(volume)?;
        op(view, &relative)
    }

    fn split_volume<'a>(
        &self,
        path: &'a Path,
    ) -> std::result::Result<(&'a Path, String), &'static str> {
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
        Ok((volume, relative))
    }

    /// Apply the shared path rules and open a regular file for reading.
    /// Metadata comes from the opened handle, not a separate pathname lookup.
    /// Unix platforms additionally refuse symlinks during component-wise opens;
    /// Windows retains pathname opening. Neither is a sandbox.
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
        #[cfg(unix)]
        let file = {
            let _ = path;
            open_relative_from_root(self.root_fd.as_fd(), relative)?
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
                .map_err(|_| "cannot read file")?
        };
        #[cfg(not(any(unix, windows)))]
        let file = std::fs::File::open(path).map_err(|_| "cannot read file")?;
        Self::finish_open_read(file)
    }

    fn finish_open_read(file: std::fs::File) -> std::result::Result<OpenedRead, &'static str> {
        let metadata = file.metadata().map_err(|_| "cannot read file metadata")?;
        if !metadata.is_file() {
            return Err("not a regular file");
        }
        Ok(OpenedRead {
            file,
            size: metadata.len(),
        })
    }

    #[cfg(unix)]
    fn check_walked_excluded(&self, relative: &str) -> std::result::Result<(), &'static str> {
        match &self.excluded_relation {
            ExcludedRelation::Disjoint => Ok(()),
            ExcludedRelation::WholeRoot => {
                Err("path is inside ahi's own directories, which tools cannot read")
            }
            ExcludedRelation::InsideRoot {
                prefixes,
                fallback_resolve,
            } => {
                if *fallback_resolve {
                    self.resolve(relative)?;
                    return Ok(());
                }
                for prefix in prefixes {
                    let mut parts = relative.split('/');
                    let mut matched = true;
                    for expected in prefix {
                        let Some(actual) = parts.next() else {
                            matched = false;
                            break;
                        };
                        if !component_eq_platform(actual, expected) {
                            matched = false;
                            break;
                        }
                    }
                    if matched {
                        return Err(
                            "path is inside ahi's own directories, which tools cannot read",
                        );
                    }
                }
                Ok(())
            }
        }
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

/// Reusable per-thread reader for sorted walked workspace paths (e.g. `search_files`).
///
/// On macOS, opens walked paths relative to `root_fd` in a single `openat`
/// syscall with `O_NOFOLLOW_ANY | O_CLOEXEC | O_NONBLOCK`, refusing symlinks
/// at every component without opening intermediate directory descriptors.
///
/// On Linux and other Unix platforms, maintains a bounded stack of open
/// ancestor directory descriptors anchored at the workspace root (`O_PATH` on
/// Linux), opening every component with `O_NOFOLLOW | O_CLOEXEC` (plus
/// `O_NONBLOCK` on the leaf) and reusing matching ancestor descriptors across
/// sibling files.
///
/// Walked paths already come from `readdir` with exact on-disk casing; checking
/// excluded ahi state directories directly avoids a redundant per-file
/// `canonicalize()` while preserving symlink safety, confinement, FIFO
/// rejection, and regular-file validation.
/// On Windows, retains pathname canonicalization (`Workspace::open_read`) so
/// symlink/junction and exact-case checks remain enforced across ancestors
/// while reusing the resolved volume handle per drive across Full Access scans.
pub(in crate::tools) struct ReadCursor<'a> {
    workspace: &'a Workspace,
    #[cfg(all(unix, any(not(target_os = "macos"), test)))]
    stack: Vec<(String, OwnedFd)>,
    #[cfg(all(unix, any(not(target_os = "macos"), test)))]
    volume_stack: Vec<(String, OwnedFd)>,
    #[cfg(not(unix))]
    volume_cache: Option<(PathBuf, Box<Workspace>)>,
}

impl ReadCursor<'_> {
    pub(in crate::tools) fn open_walked(
        &mut self,
        relative: &str,
    ) -> std::result::Result<OpenedRead, &'static str> {
        #[cfg(target_os = "macos")]
        {
            if Path::new(relative).is_absolute() {
                return self
                    .workspace
                    .at_volume(Path::new(relative), open_walked_macos);
            }
            open_walked_macos(self.workspace, relative)
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if Path::new(relative).is_absolute() {
                let stack = &mut self.volume_stack;
                return self
                    .workspace
                    .at_volume(Path::new(relative), |volume, rel| {
                        open_walked_with_stack(volume, stack, rel)
                    });
            }
            open_walked_with_stack(self.workspace, &mut self.stack, relative)
        }
        #[cfg(not(unix))]
        {
            let path = Path::new(relative);
            if path.is_absolute() {
                let (volume, rel) = self.workspace.split_volume(path)?;
                let _ = validate_relative_components(&rel)?;
                let view = match &mut self.volume_cache {
                    Some((cached, view)) if cached.as_path() == volume => view,
                    slot => {
                        let view = self.workspace.open_volume_workspace(volume)?;
                        &slot.insert((volume.to_path_buf(), view)).1
                    }
                };
                return view.open_read(&rel);
            }
            let _ = validate_relative_components(relative)?;
            self.workspace.open_read(relative)
        }
    }

    /// Exercise the ancestor directory-FD stack path directly in tests even on
    /// macOS so the Linux/non-macOS implementation stays verified everywhere.
    #[cfg(all(test, unix))]
    pub(in crate::tools) fn open_walked_stacked(
        &mut self,
        relative: &str,
    ) -> std::result::Result<OpenedRead, &'static str> {
        if Path::new(relative).is_absolute() {
            let stack = &mut self.volume_stack;
            return self
                .workspace
                .at_volume(Path::new(relative), |volume, rel| {
                    open_walked_with_stack(volume, stack, rel)
                });
        }
        open_walked_with_stack(self.workspace, &mut self.stack, relative)
    }
}

#[cfg(target_os = "macos")]
fn open_walked_macos(
    workspace: &Workspace,
    relative: &str,
) -> std::result::Result<OpenedRead, &'static str> {
    let _ = validate_relative_components(relative)?;
    workspace.check_walked_excluded(relative)?;
    let file = open_relative_from_root(workspace.root_fd.as_fd(), relative)?;
    Workspace::finish_open_read(file)
}

#[cfg(all(unix, any(not(target_os = "macos"), test)))]
fn open_walked_with_stack(
    workspace: &Workspace,
    stack: &mut Vec<(String, OwnedFd)>,
    relative: &str,
) -> std::result::Result<OpenedRead, &'static str> {
    let (parent, leaf) = validate_relative_components(relative)?;
    workspace.check_walked_excluded(relative)?;
    let root_fd = workspace.root_fd.as_fd();
    let file = match parent {
        None => open_leaf_file(root_fd, leaf).map_err(|_| "cannot read file")?,
        Some(parent) => match try_open_with_stack(root_fd, stack, parent, leaf) {
            Ok(file) => file,
            Err((_, true)) => {
                // A cached ancestor may have been replaced or unlinked since it
                // was opened. Drop the cache and retry once from root_fd with
                // O_NOFOLLOW on every component.
                stack.clear();
                match try_open_with_stack(root_fd, stack, parent, leaf) {
                    Ok(file) => file,
                    Err(_) => {
                        stack.clear();
                        return Err("cannot read file");
                    }
                }
            }
            Err(_) => {
                stack.clear();
                return Err("cannot read file");
            }
        },
    };
    Workspace::finish_open_read(file)
}

#[cfg(all(unix, any(not(target_os = "macos"), test)))]
fn try_open_with_stack(
    root_fd: BorrowedFd<'_>,
    stack: &mut Vec<(String, OwnedFd)>,
    parent: &str,
    leaf: &str,
) -> std::result::Result<std::fs::File, (rustix::io::Errno, bool)> {
    let mut common = 0usize;
    for (idx, part) in parent.split('/').enumerate() {
        if idx == common && stack.get(idx).is_some_and(|(name, _)| name == part) {
            common += 1;
        } else {
            break;
        }
    }
    stack.truncate(common);
    let used_cache = common > 0;
    let mut extra: Option<OwnedFd> = None;
    for part in parent.split('/').skip(common) {
        let dir_fd = extra
            .as_ref()
            .or_else(|| stack.last().map(|(_, fd)| fd))
            .map_or(root_fd, AsFd::as_fd);
        let fd = open_dir_component(dir_fd, part).map_err(|err| (err, used_cache))?;
        if extra.is_none() && stack.len() < MAX_CURSOR_DEPTH {
            stack.push((part.to_owned(), fd));
        } else {
            extra = Some(fd);
        }
    }
    let parent_fd = extra
        .as_ref()
        .or_else(|| stack.last().map(|(_, fd)| fd))
        .map_or(root_fd, AsFd::as_fd);
    open_leaf_file(parent_fd, leaf).map_err(|err| (err, used_cache))
}
