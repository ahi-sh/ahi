use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::store::{io as failure, private_file, sync_dir};
use crate::StoreError;

fn writer() -> OpenOptions {
    let mut options = private_file();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_DELETE: u32 = 0x4;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    options.read(true);
    options
}

fn lock(_file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    return ahi_unix::try_lock_exclusive(_file);
    #[cfg(windows)]
    return Ok(true);
    #[cfg(not(any(unix, windows)))]
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "no exclusive writer support",
    ))
}

pub(super) fn check_path(_file: &File, path: &Path) -> Result<(), StoreError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|err| failure(path, "cannot inspect", err))?;
    if !metadata.is_file() {
        return Err(StoreError::Conflict(format!(
            "{} is not a regular session file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = _file
            .metadata()
            .map_err(|err| failure(path, "cannot stat", err))?;
        if (held.dev(), held.ino()) != (metadata.dev(), metadata.ino()) {
            return Err(StoreError::Conflict(format!(
                "{} was replaced during writer acquisition",
                path.display()
            )));
        }
    }
    Ok(())
}

pub(super) fn acquire(path: &Path) -> Result<File, StoreError> {
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        let metadata =
            fs::symlink_metadata(path).map_err(|err| failure(path, "cannot inspect", err))?;
        if !metadata.is_file() {
            return Err(StoreError::Conflict(format!(
                "{} is not a regular session file",
                path.display()
            )));
        }
        match writer().open(path) {
            Ok(file) => {
                if lock(&file).map_err(|err| failure(path, "cannot lock", err))? {
                    check_path(&file, path)?;
                    return Ok(file);
                }
            }
            #[cfg(windows)]
            Err(err) if err.raw_os_error() == Some(32) => {}
            Err(err) => return Err(failure(path, "cannot open", err)),
        }
        if Instant::now() >= deadline {
            return Err(StoreError::Conflict(format!(
                "{} is held by another process",
                path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) struct Staged {
    path: PathBuf,
    file: File,
}

impl Staged {
    pub fn new(destination: &Path, bytes: &[u8]) -> Result<Self, StoreError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut staged = loop {
            let name = format!(
                "stage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = destination.with_extension(name);
            match writer().create_new(true).open(&path) {
                Ok(file) => break Self { path, file },
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(failure(destination, "cannot stage", err)),
            }
        };
        if !lock(&staged.file).map_err(|err| failure(destination, "cannot lock", err))? {
            return Err(StoreError::Conflict(
                "staged session is already held".into(),
            ));
        }
        staged
            .file
            .write_all(bytes)
            .and_then(|()| staged.file.sync_all())
            .map_err(|err| failure(destination, "cannot stage", err))?;
        Ok(staged)
    }

    pub fn publish(&self, destination: &Path, replace: bool) -> Result<File, StoreError> {
        check_path(&self.file, &self.path)?;
        let writer = self
            .file
            .try_clone()
            .map_err(|err| failure(destination, "cannot retain writer", err))?;
        let publish = if replace {
            fs::rename(&self.path, destination)
        } else {
            fs::hard_link(&self.path, destination)
        };
        publish.map_err(|err| {
            if err.kind() == ErrorKind::AlreadyExists {
                StoreError::Conflict(format!("{} already exists", destination.display()))
            } else {
                failure(destination, "cannot publish", err)
            }
        })?;
        if let Some(dir) = destination.parent() {
            sync_dir(dir).map_err(|err| failure(dir, "cannot sync session directory", err))?;
        }
        Ok(writer)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
