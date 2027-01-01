use std::cmp::Ordering;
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

/// Compare two paths as if directories had a trailing `/`, without allocating.
fn cmp_rendered_entry(a: (&str, bool), b: (&str, bool)) -> Ordering {
    let mut ai = a.0.bytes().chain(a.1.then_some(b'/'));
    let mut bi = b.0.bytes().chain(b.1.then_some(b'/'));
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (Some(x), Some(y)) => return x.cmp(&y),
            (None, None) => return a.1.cmp(&b.1),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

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

    let tree = walk::walk_depth(workspace, disk_path, rel_dir, Some(depth))?;
    let mut entries: Vec<(&str, bool)> = Vec::new();
    for entry in tree.entries() {
        let below = walk::below(entry.relative, rel_dir);
        let parts = below.split('/').filter(|p| !p.is_empty()).count();
        if parts == 0 || parts > depth {
            continue;
        }
        if entry.is_dir || !entry.is_symlink {
            entries.push((below, entry.is_dir));
        }
    }
    entries.sort_unstable_by(|&a, &b| cmp_rendered_entry(a, b));
    entries.dedup();

    let total = entries.len();
    let mut lines: Vec<String> = Vec::with_capacity(total.min(MAX_ENTRIES) + 1);
    let mut used_bytes = 0usize;
    let mut truncated_by_bytes = false;
    let mut stat_buf = Vec::new();

    for (below, is_dir) in entries.into_iter().take(MAX_ENTRIES) {
        let rendered = if is_dir {
            let mut s = String::with_capacity(below.len() + 1);
            s.push_str(below);
            s.push('/');
            s
        } else if include_stats {
            let full_path = disk_path.join(below);
            format_entry_with_stats(below, &full_path, &mut stat_buf)
        } else {
            below.to_owned()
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
        let raw_name = entry.file_name();
        let lossy = raw_name.to_string_lossy();
        // Names come from the filesystem; keep one entry per line.
        let mut name = if lossy.chars().any(char::is_control) {
            lossy.replace(|c: char| c.is_control(), "?")
        } else {
            lossy.into_owned()
        };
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

    let kept_len = entries.len();
    let mut names: Vec<String> = Vec::with_capacity(kept_len + usize::from(hidden > 0));
    let mut used_bytes = 0usize;
    let mut extra_hidden = 0usize;
    let mut stat_buf = Vec::new();
    for (idx, (name, stat_path)) in entries.into_iter().enumerate() {
        let rendered = match stat_path {
            Some(p) => format_entry_with_stats(&name, &p, &mut stat_buf),
            None => name,
        };
        if include_stats && used_bytes + rendered.len() + 64 > MAX_OUTPUT_BYTES {
            extra_hidden = kept_len - idx;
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

fn quick_file_stats(path: &Path, buf: &mut Vec<u8>) -> Option<(Option<usize>, u64)> {
    let meta = path.symlink_metadata().ok()?;
    let size = meta.len();
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Some((None, size));
    }
    if size == 0 {
        return Some((Some(0), 0));
    }
    if size > MAX_STAT_READ {
        return Some((None, size));
    }
    let file = std::fs::File::open(path).ok()?;
    buf.clear();
    buf.reserve(size as usize);
    file.take(MAX_STAT_READ + 1).read_to_end(buf).ok()?;
    if memchr::memchr(0, buf).is_some() {
        return Some((None, size));
    }
    let newlines = memchr::memchr_iter(b'\n', buf).count();
    let lines = if buf.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    };
    Some((Some(lines), size))
}

fn format_entry_with_stats(name: &str, disk_path: &Path, buf: &mut Vec<u8>) -> String {
    match quick_file_stats(disk_path, buf) {
        Some((Some(lines), size)) => {
            let unit = if lines == 1 { "line" } else { "lines" };
            format!("{name} ({lines} {unit}, {})", format_human_size(size))
        }
        Some((None, size)) => format!("{name} ({})", format_human_size(size)),
        None => name.to_owned(),
    }
}
