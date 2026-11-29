//! Descriptor-relative, no-follow reads on macOS and Linux.
//!
//! This prevents symlink substitution during descendant opens. It is not a
//! sandbox: hard links, mount changes, and renaming an already-open directory
//! are outside this guarantee. The caller selects a trusted root and enforces
//! its own path-based exclusions.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rustix::fs::{open, openat, Mode, OFlags};

const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const DIRECTORY_FLAGS: OFlags = READ_FLAGS.union(OFlags::DIRECTORY);

#[cfg(test)]
mod tests;

/// An owned directory descriptor anchoring descendant reads.
#[derive(Debug)]
pub struct Directory(OwnedFd);

impl Directory {
    /// Open a trusted root. The final component must not be a symbolic link.
    /// Ancestors of this root must be established by the caller.
    pub fn open(root: &Path) -> io::Result<Self> {
        Ok(Self(open(root, DIRECTORY_FLAGS, Mode::empty())?))
    }

    /// Open a descendant for reading, refusing symlinks at every component.
    /// The caller must inspect metadata before reading; this can return a
    /// directory or another non-regular file.
    /// Absolute paths, parent traversal, empty paths and NULs are rejected.
    /// Nonblocking open prevents a substituted FIFO from hanging before fstat.
    pub fn open_file(&self, relative: &Path) -> io::Result<File> {
        let names: Vec<_> = relative
            .components()
            .map(|component| {
                let Component::Normal(name) = component else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected a relative descendant path",
                    ));
                };
                if name.as_bytes().contains(&0) {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
                }
                Ok(name)
            })
            .collect::<io::Result<_>>()?;
        let (file_name, ancestors) = names
            .split_last()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file path is empty"))?;
        let mut parent = None;
        for &name in ancestors {
            parent = Some(openat(
                parent.as_ref().unwrap_or(&self.0),
                name,
                DIRECTORY_FLAGS,
                Mode::empty(),
            )?);
        }
        Ok(openat(
            parent.as_ref().unwrap_or(&self.0),
            *file_name,
            READ_FLAGS | OFlags::NONBLOCK,
            Mode::empty(),
        )?
        .into())
    }
}
