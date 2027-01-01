//! Bounded, deterministic enumeration of the files under a workspace
//! directory: sorted paths, no symbolic links followed, `.gitignore`
//! honored, ahi's own directories skipped, and a hard cap on entries
//! examined so a huge tree fails with a clear error instead of stalling.
//!
//! Layout is a structure of arrays: every relative path lives in one
//! arena, and each entry is one `u64` span word (arena offset, byte length,
//! and the directory and symlink flags in the top bits). No per-entry heap
//! objects, no hash tables, and nothing is cached between calls. Top-level
//! subdirectories are walked in parallel; one final sort of the span words
//! by their path bytes makes the result identical however the work split.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use super::ignore::{IgnoreFile, IgnoreStack};
use super::workspace::Workspace;

/// Entries examined (files and directories) before the walk gives up.
pub(in crate::tools) const MAX_SCANNED: usize = 200_000;
/// Batch size for flushing per-thread scanned counts into the shared cap atomic.
const SCAN_BATCH: usize = 64;
/// Arena bytes a single walk may hold (well above `MAX_SCANNED` paths of
/// ordinary length); the span word reserves 40 bits for the offset.
const MAX_ARENA: usize = 1 << 30;
/// Longest relative path stored; the span word reserves 22 bits.
const MAX_PATH_LEN: usize = (1 << 22) - 1;
/// Minimum top-level subdirectories required before spawning walker threads.
const PARALLEL_FROM: usize = 2;

const DIR_BIT: u64 = 1 << 63;
const SYMLINK_BIT: u64 = 1 << 62;
const LEN_SHIFT: u32 = 40;
const LEN_MASK: u64 = (1 << 22) - 1;
const OFFSET_MASK: u64 = (1 << 40) - 1;

#[inline]
fn span(offset: usize, len: usize, is_dir: bool, is_symlink: bool) -> u64 {
    (offset as u64 & OFFSET_MASK)
        | ((len as u64 & LEN_MASK) << LEN_SHIFT)
        | if is_dir { DIR_BIT } else { 0 }
        | if is_symlink { SYMLINK_BIT } else { 0 }
}

/// The result of one walk. Paths are `/`-separated and relative to the
/// workspace root, in ascending byte order.
#[derive(Debug, Default)]
pub(in crate::tools) struct Tree {
    arena: String,
    spans: Vec<u64>,
}

/// One entry viewed through the arena; nothing is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tools) struct Entry<'a> {
    pub(in crate::tools) relative: &'a str,
    pub(in crate::tools) is_dir: bool,
    pub(in crate::tools) is_symlink: bool,
}

impl Tree {
    #[cfg(test)]
    pub(in crate::tools) fn len(&self) -> usize {
        self.spans.len()
    }

    #[inline]
    fn decode(&self, word: u64) -> Entry<'_> {
        let offset = (word & OFFSET_MASK) as usize;
        let len = ((word >> LEN_SHIFT) & LEN_MASK) as usize;
        Entry {
            relative: &self.arena[offset..offset + len],
            is_dir: word & DIR_BIT != 0,
            is_symlink: word & SYMLINK_BIT != 0,
        }
    }

    pub(in crate::tools) fn entries(&self) -> impl Iterator<Item = Entry<'_>> + '_ {
        self.spans.iter().map(|word| self.decode(*word))
    }

    /// Regular files only (not directories, not symbolic links).
    pub(in crate::tools) fn files(&self) -> impl Iterator<Item = &str> + '_ {
        self.spans
            .iter()
            .filter(|word| **word & (DIR_BIT | SYMLINK_BIT) == 0)
            .map(|word| self.decode(*word).relative)
    }

    #[cfg(test)]
    fn push(&mut self, relative: &str, is_dir: bool, is_symlink: bool) -> Result<(), &'static str> {
        self.push_joined("", relative, is_dir, is_symlink)
    }

    fn push_joined(
        &mut self,
        base: &str,
        rest: &str,
        is_dir: bool,
        is_symlink: bool,
    ) -> Result<(), &'static str> {
        let sep = usize::from(!base.is_empty() && !base.ends_with('/'));
        let len = base.len() + sep + rest.len();
        if len > MAX_PATH_LEN || self.arena.len() + len > MAX_ARENA {
            return Err("too many files under this directory; narrow the path");
        }
        let offset = self.arena.len();
        self.arena.push_str(base);
        if sep == 1 {
            self.arena.push('/');
        }
        self.arena.push_str(rest);
        self.spans.push(span(offset, len, is_dir, is_symlink));
        Ok(())
    }

    fn append(&mut self, other: Tree) {
        let base = self.arena.len();
        self.arena.push_str(&other.arena);
        self.spans
            .extend(other.spans.into_iter().map(|word| word + base as u64));
    }

    fn sort(&mut self) {
        let arena = &self.arena;
        let bytes = |word: &u64| {
            let offset = (*word & OFFSET_MASK) as usize;
            let len = ((*word >> LEN_SHIFT) & LEN_MASK) as usize;
            &arena.as_bytes()[offset..offset + len]
        };
        self.spans.sort_unstable_by(|a, b| bytes(a).cmp(bytes(b)));
    }
}

/// Every non-ignored entry below `directory` (a resolved workspace path
/// whose relative form is `relative`). Symbolic links are reported but never
/// entered. `.gitignore` files above `directory` are not consulted: a search
/// rooted in a subdirectory sees what that subdirectory's own ignore files
/// say.
pub(in crate::tools) fn walk(
    workspace: &Workspace,
    directory: &Path,
    relative: &str,
) -> Result<Tree, &'static str> {
    walk_depth(workspace, directory, relative, None)
}

/// Like [`walk`], stopping recursion once `max_depth` directory levels below
/// `directory` have been read (`Some(1)` reads only immediate children;
/// `Some(2)` reads immediate children and one level inside subdirectories).
pub(in crate::tools) fn walk_depth(
    workspace: &Workspace,
    directory: &Path,
    relative: &str,
    max_depth: Option<usize>,
) -> Result<Tree, &'static str> {
    let scanned = AtomicUsize::new(0);
    let mut ignore = IgnoreStack::default();

    // The top level is read once, here; its subdirectories are the units of
    // parallel work. Only stat/read `.gitignore` when `read_dir` actually sees one.
    let mut tree = Tree::default();
    let mut raw = Vec::new();
    let has_root_gitignore = read_raw_entries(directory, &scanned, &mut raw)?;
    let root_rules = if has_root_gitignore {
        IgnoreFile::load(directory)
    } else {
        IgnoreFile::default()
    };
    ignore.push("", root_rules.clone());

    let mut subdirectories: Vec<(String, PathBuf)> = Vec::new();
    let descend_top = max_depth.is_none_or(|d| d > 1);
    for entry in raw.drain(..) {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if ignore.ignored(name, entry.is_dir) {
            continue;
        }
        let abs = if entry.is_dir {
            let abs = directory.join(name);
            if workspace.is_excluded(&abs) {
                continue;
            }
            Some(abs)
        } else {
            None
        };
        tree.push_joined(relative, name, entry.is_dir, entry.is_symlink)?;
        if descend_top && entry.is_dir && !entry.is_symlink {
            subdirectories.push((name.to_owned(), abs.expect("dir has path")));
        }
    }

    let threads = workspace.parallelism.min(16).min(subdirectories.len());
    if subdirectories.len() < PARALLEL_FROM || threads <= 1 {
        let mut walker = Walker::new(workspace, relative, &root_rules, &scanned, max_depth);
        for (rel, abs) in subdirectories {
            walker.descend(rel, abs, 2)?;
        }
        tree.append(walker.tree);
    } else {
        // Dynamic work-stealing over top-level directories so an unbalanced
        // subtree (e.g. a large `src/`) does not strand idle threads; one
        // final sort removes any trace of scheduling order.
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let parts = thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let root_rules = &root_rules;
                    let scanned = &scanned;
                    let subdirectories = &subdirectories;
                    let next = &next;
                    let failed = &failed;
                    scope.spawn(move || -> Result<Tree, &'static str> {
                        let mut walker =
                            Walker::new(workspace, relative, root_rules, scanned, max_depth);
                        loop {
                            if failed.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            let Some((rel, abs)) = subdirectories.get(idx) else {
                                break;
                            };
                            if let Err(err) = walker.descend(rel.clone(), abs.clone(), 2) {
                                failed.store(true, Ordering::Relaxed);
                                return Err(err);
                            }
                        }
                        Ok(walker.tree)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().map_err(|_| "walk thread failed")?)
                .collect::<Result<Vec<Tree>, &'static str>>()
        })?;
        for part in parts {
            tree.append(part);
        }
    }
    tree.sort();
    Ok(tree)
}

/// The part of a walked `path` below the searched directory `base`, so a
/// glob written for `src/` matches the same from the root, from `src`, and
/// under Full Access from an absolute directory including `/` itself.
pub(in crate::tools) fn below<'a>(path: &'a str, base: &str) -> &'a str {
    match path.strip_prefix(base) {
        Some(rest) if base.is_empty() || base.ends_with('/') => rest,
        Some(rest) => rest.strip_prefix('/').unwrap_or(path),
        None => path,
    }
}

struct RawEntry {
    name: OsString,
    is_dir: bool,
    is_symlink: bool,
}

/// One thread's depth-first walk below a set of top-level directories.
struct Walker<'a> {
    workspace: &'a Workspace,
    relative: &'a str,
    scanned: &'a AtomicUsize,
    max_depth: Option<usize>,
    ignore: IgnoreStack,
    tree: Tree,
    raw: Vec<RawEntry>,
    rel_buf: String,
    stack: Vec<(String, PathBuf, usize)>,
}

impl<'a> Walker<'a> {
    fn new(
        workspace: &'a Workspace,
        relative: &'a str,
        root_rules: &IgnoreFile,
        scanned: &'a AtomicUsize,
        max_depth: Option<usize>,
    ) -> Self {
        let mut ignore = IgnoreStack::default();
        ignore.push("", root_rules.clone());
        Self {
            workspace,
            relative,
            scanned,
            max_depth,
            ignore,
            tree: Tree::default(),
            raw: Vec::new(),
            rel_buf: String::new(),
            stack: Vec::new(),
        }
    }

    fn descend(&mut self, rel: String, abs: PathBuf, depth: usize) -> Result<(), &'static str> {
        self.stack.push((rel, abs, depth));
        while let Some((rel_dir, abs_dir, cur_depth)) = self.stack.pop() {
            self.ignore.pop_to(&rel_dir);
            let has_gitignore = read_raw_entries(&abs_dir, self.scanned, &mut self.raw)?;
            if has_gitignore {
                self.ignore.push(&rel_dir, IgnoreFile::load(&abs_dir));
            }
            let can_descend = self.max_depth.is_none_or(|max| cur_depth < max);
            self.rel_buf.clear();
            self.rel_buf.push_str(&rel_dir);
            if !rel_dir.is_empty() && !rel_dir.ends_with('/') {
                self.rel_buf.push('/');
            }
            let prefix_len = self.rel_buf.len();
            for entry in self.raw.drain(..) {
                let Some(name) = entry.name.to_str() else {
                    continue;
                };
                self.rel_buf.truncate(prefix_len);
                self.rel_buf.push_str(name);
                if self.ignore.ignored(&self.rel_buf, entry.is_dir) {
                    continue;
                }
                let abs = if entry.is_dir {
                    let abs = abs_dir.join(name);
                    if self.workspace.is_excluded(&abs) {
                        continue;
                    }
                    Some(abs)
                } else {
                    None
                };
                self.tree.push_joined(
                    self.relative,
                    &self.rel_buf,
                    entry.is_dir,
                    entry.is_symlink,
                )?;
                if can_descend && entry.is_dir && !entry.is_symlink {
                    self.stack.push((
                        self.rel_buf.clone(),
                        abs.expect("dir has path"),
                        cur_depth + 1,
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Read one directory's raw entries into `out` (cleared first), enforcing the
/// scan cap in batches and reporting whether a regular `.gitignore` file was
/// present. Names that cannot be a policy key (non-UTF-8, control characters,
/// or a `/`) are skipped.
fn read_raw_entries(
    abs_dir: &Path,
    scanned: &AtomicUsize,
    out: &mut Vec<RawEntry>,
) -> Result<bool, &'static str> {
    out.clear();
    let read = fs::read_dir(abs_dir).map_err(|_| "cannot read a directory in the tree")?;
    let mut has_gitignore = false;
    let mut batch = 0usize;
    for entry in read {
        batch += 1;
        if batch >= SCAN_BATCH {
            if scanned.fetch_add(batch, Ordering::Relaxed) + batch > MAX_SCANNED {
                return Err("too many files under this directory; narrow the path");
            }
            batch = 0;
        }
        let entry = entry.map_err(|_| "cannot read a directory in the tree")?;
        let kind = entry
            .file_type()
            .map_err(|_| "cannot read a directory in the tree")?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.contains('/') || name_str.chars().any(char::is_control) {
            continue;
        }
        let is_symlink = kind.is_symlink();
        let is_dir = kind.is_dir();
        if name_str == ".gitignore" && !is_dir && !is_symlink && kind.is_file() {
            has_gitignore = true;
        }
        out.push(RawEntry {
            name,
            is_dir,
            is_symlink,
        });
    }
    if batch > 0 && scanned.fetch_add(batch, Ordering::Relaxed) + batch > MAX_SCANNED {
        return Err("too many files under this directory; narrow the path");
    }
    Ok(has_gitignore)
}

/// `base` is the walked directory as the model names it: `""` for the
/// workspace root, a relative prefix, or under Full Access an absolute host
/// path, where the filesystem root `/` already ends with the separator.
#[cfg(test)]
fn join(base: &str, rest: &str) -> String {
    if base.is_empty() {
        rest.to_string()
    } else if base.ends_with('/') {
        format!("{base}{rest}")
    } else {
        let mut joined = String::with_capacity(base.len() + 1 + rest.len());
        joined.push_str(base);
        joined.push('/');
        joined.push_str(rest);
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_words_round_trip_offset_length_and_flags() {
        let mut tree = Tree::default();
        tree.push("a/b", true, false).unwrap();
        tree.push("c", false, true).unwrap();
        tree.push("", false, false).unwrap();
        let entries: Vec<_> = tree.entries().collect();
        assert_eq!(
            entries,
            [
                Entry {
                    relative: "a/b",
                    is_dir: true,
                    is_symlink: false
                },
                Entry {
                    relative: "c",
                    is_dir: false,
                    is_symlink: true
                },
                Entry {
                    relative: "",
                    is_dir: false,
                    is_symlink: false
                },
            ]
        );
        assert_eq!(tree.files().collect::<Vec<_>>(), [""]);
        tree.sort();
        assert_eq!(
            tree.entries().map(|e| e.relative).collect::<Vec<_>>(),
            ["", "a/b", "c"]
        );
        let mut other = Tree::default();
        other.push("z", false, false).unwrap();
        tree.append(other);
        assert_eq!(tree.len(), 4);
        assert_eq!(tree.entries().last().unwrap().relative, "z");
    }

    #[test]
    fn join_handles_the_root_prefixes_the_tools_pass() {
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("src", "a"), "src/a");
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(join("/etc", "hosts"), "/etc/hosts");
        assert_eq!(below("src/a.rs", ""), "src/a.rs");
        assert_eq!(below("src/deep/a.rs", "src"), "deep/a.rs");
        assert_eq!(below("srcx/a.rs", "src"), "srcx/a.rs");
        assert_eq!(below("/etc/hosts", "/"), "etc/hosts");
        assert_eq!(below("/etc/ssh/config", "/etc"), "ssh/config");
    }
}
