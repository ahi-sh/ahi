//! Atomic, no-follow file creation and replacement shared across precommit fixers
//! and model file tools.

use std::io::Write;
use std::path::Path;

/// Write `bytes` to a sibling temporary file, fsync it, and rename it over
/// `path`, which must already be a regular file and not a symbolic link.
pub(crate) fn atomic_replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name")
    })?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(
        ".{}.ahi-tmp-{}-{nonce}",
        file_name.to_string_lossy(),
        std::process::id()
    );
    let tmp = parent.join(tmp_name);
    let result = (|| {
        let mut file = create_excl_nofollow(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::other("refusing to replace a symlink"));
        }
        if !meta.is_file() {
            return Err(std::io::Error::other("refusing to replace a non-file"));
        }
        replace_file(&tmp, path)?;
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Create `path`, which must not exist, write `bytes`, and fsync. Nothing is
/// followed: a symbolic link at `path` makes creation fail.
pub(crate) fn create_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = create_excl_nofollow(path)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

fn create_excl_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        if let Some(flag) = crate::util::nofollow::o_nofollow() {
            options.custom_flags(flag);
        }
        options.open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::rename(tmp, dest)
    }
    #[cfg(not(unix))]
    {
        let backup_name = format!(
            ".{}.ahi-bak-{}",
            dest.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_string()),
            std::process::id()
        );
        let backup = dest
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(backup_name);
        std::fs::rename(dest, &backup)?;
        if let Err(err) = std::fs::rename(tmp, dest) {
            let _ = std::fs::rename(&backup, dest);
            return Err(err);
        }
        let _ = std::fs::remove_file(&backup);
        Ok(())
    }
}
