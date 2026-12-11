use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use super::helpers::{walk, Workspace};

pub(super) const MAX_ENTRIES: usize = 500;
pub(super) const MAX_DEPTH: usize = 4;
/// Entries examined before sorting, so a huge directory stays bounded.
const MAX_SCANNED: usize = 20_000;
/// Cap per-file line-counting read when `include_stats` is enabled.
const MAX_STAT_READ: u64 = 1024 * 1024;
/// Total output cap for deep/annotated directory listings.
const MAX_OUTPUT_BYTES: usize = super::search_files::MAX_OUTPUT_BYTES;

/// Directory listing supporting optional bounded `depth` (`1..=4`, honoring
/// `.gitignore` when `depth > 1`) and `include_stats` (file size & text line
/// counts).
pub(super) fn run_with_options(
    workspace: &Workspace,
    disk_path: &Path,
    rel_dir: &str,
    depth: usize,
    include_stats: bool,
) -> Result<String, &'static str> {
    let depth = depth.clamp(1, MAX_DEPTH);
    if depth == 1 {
        return run_depth_one(disk_path, include_stats);
    }
    let metadata = disk_path
        .metadata()
        .map_err(|_| "cannot read directory metadata")?;
    if !metadata.is_dir() {
        return Err("not a directory");
    }

    let tree = walk::walk(workspace, disk_path, rel_dir)?;
    let mut entries: BTreeSet<(String, bool)> = BTreeSet::new();
    for file in tree.files() {
        let below = walk::below(file, rel_dir);
        let parts: Vec<&str> = below.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        // Add ancestor directories up to `depth`.
        for d in 1..parts.len().min(depth) {
            let dir_entry = format!("{}/", parts[..d].join("/"));
            entries.insert((dir_entry, true));
        }
        if parts.len() <= depth {
            entries.insert((below.to_owned(), false));
        } else {
            // Directory at max depth has hidden children below it.
            let dir_entry = format!("{}/", parts[..depth].join("/"));
            entries.insert((dir_entry, true));
        }
    }

    let total = entries.len();
    let mut lines: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated_by_bytes = false;

    for (entry, is_dir) in entries.into_iter().take(MAX_ENTRIES) {
        let rendered = if !is_dir && include_stats {
            let full_path = disk_path.join(&entry);
            format_entry_with_stats(&entry, &full_path)
        } else {
            entry
        };
        if used_bytes + rendered.len() + 64 > MAX_OUTPUT_BYTES {
            truncated_by_bytes = true;
            break;
        }
        used_bytes += rendered.len() + 1;
        lines.push(rendered);
    }

    let hidden = total.saturating_sub(lines.len());
    if hidden > 0 || truncated_by_bytes {
        lines.push(format!("[{hidden} more entries not shown]"));
    }
    Ok(lines.join("\n"))
}

fn run_depth_one(path: &Path, include_stats: bool) -> Result<String, &'static str> {
    let metadata = path
        .metadata()
        .map_err(|_| "cannot read directory metadata")?;
    if !metadata.is_dir() {
        return Err("not a directory");
    }
    let mut entries: Vec<(String, Option<std::path::PathBuf>)> = Vec::new();
    let mut scanned = 0usize;
    for entry in std::fs::read_dir(path).map_err(|_| "cannot read directory")? {
        scanned += 1;
        if scanned > MAX_SCANNED {
            return Err("directory has too many entries to list");
        }
        let entry = entry.map_err(|_| "cannot read directory")?;
        let kind = entry.file_type().map_err(|_| "cannot read directory")?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        // Names come from the filesystem; keep one entry per line.
        name = name.replace(|c: char| c.is_control(), "?");
        let stat_path = if kind.is_symlink() {
            name.push('@');
            None
        } else if kind.is_dir() {
            name.push('/');
            None
        } else if include_stats {
            Some(entry.path())
        } else {
            None
        };
        entries.push((name, stat_path));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let hidden = entries.len().saturating_sub(MAX_ENTRIES);
    entries.truncate(MAX_ENTRIES);

    let mut names: Vec<String> = Vec::with_capacity(entries.len() + usize::from(hidden > 0));
    let mut used_bytes = 0usize;
    let mut extra_hidden = 0usize;
    for (idx, (name, stat_path)) in entries.iter().enumerate() {
        let rendered = match stat_path {
            Some(p) => format_entry_with_stats(name, p),
            None => name.clone(),
        };
        if include_stats && used_bytes + rendered.len() + 64 > MAX_OUTPUT_BYTES {
            extra_hidden = entries.len() - idx;
            break;
        }
        used_bytes += rendered.len() + 1;
        names.push(rendered);
    }
    let total_hidden = hidden + extra_hidden;
    if total_hidden > 0 {
        names.push(format!("[{total_hidden} more entries not shown]"));
    }
    Ok(names.join("\n"))
}

pub(super) fn format_human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(super) fn quick_file_line_count(path: &Path) -> Option<(usize, u64)> {
    let meta = path.symlink_metadata().ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if size == 0 {
        return Some((0, 0));
    }
    if size > MAX_STAT_READ {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_STAT_READ + 1).read_to_end(&mut bytes).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    let lines = if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    };
    Some((lines, size))
}

fn format_entry_with_stats(name: &str, disk_path: &Path) -> String {
    if let Some((lines, size)) = quick_file_line_count(disk_path) {
        let unit = if lines == 1 { "line" } else { "lines" };
        format!("{name} ({lines} {unit}, {})", format_human_size(size))
    } else if let Ok(meta) = disk_path.symlink_metadata() {
        format!("{name} ({})", format_human_size(meta.len()))
    } else {
        name.to_owned()
    }
}
