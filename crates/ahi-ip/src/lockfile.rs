//! Deterministic SHA-256 lockfile (`ahi.ip.lock`) generation and verification.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::resolve::ResolvedGraph;
use crate::IpError;

/// Default lockfile filename written beside `ahi.ip.toml`.
pub const LOCKFILE_NAME: &str = "ahi.ip.lock";

/// Default upper bound for any manifest, lockfile, or source file read by `ahi-ip` (32 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// One locked core entry inside `ahi.ip.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedCore {
    pub name: String,
    pub version: String,
    pub source: String,
    pub manifest_sha256: String,
    /// Map of core-relative POSIX file path -> lowercase 64-char SHA-256 hex digest.
    pub files: BTreeMap<String, String>,
}

/// Complete `ahi.ip.lock` lockfile document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpLockfile {
    pub lock_version: u32,
    pub root_core: String,
    pub cores: Vec<LockedCore>,
}

/// One detected lockfile discrepancy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockDrift {
    pub core: String,
    pub file: Option<String>,
    pub reason: String,
}

/// Result of verifying a [`ResolvedGraph`] against an [`IpLockfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockVerifyReport {
    pub ok: bool,
    pub verified_cores: usize,
    pub verified_files: usize,
    pub drifts: Vec<LockDrift>,
}

/// Compute lowercase hex SHA-256 digest of an in-memory byte slice.
pub(crate) fn sha256_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Read up to `max_bytes` from `path`, refusing files larger than `max_bytes`.
pub(crate) fn read_bounded_bytes(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>, IpError> {
    let file = File::open(path)
        .map_err(|e| IpError::new(format!("cannot read {label} `{}`: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| IpError::new(format!("cannot stat {label} `{}`: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(IpError::new(format!(
            "{label} `{}` is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(IpError::new(format!(
            "{label} `{}` exceeds maximum size limit ({max_bytes} bytes)",
            path.display()
        )));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| IpError::new(format!("cannot read {label} `{}`: {e}", path.display())))?;
    if buf.len() as u64 > max_bytes {
        return Err(IpError::new(format!(
            "{label} `{}` exceeds maximum size limit ({max_bytes} bytes)",
            path.display()
        )));
    }
    Ok(buf)
}

/// Read a bounded UTF-8 file up to `max_bytes`.
pub(crate) fn read_bounded_string(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<String, IpError> {
    let bytes = read_bounded_bytes(path, max_bytes, label)?;
    String::from_utf8(bytes).map_err(|e| {
        IpError::new(format!(
            "{label} `{}` is not valid UTF-8: {e}",
            path.display()
        ))
    })
}

/// Compute lowercase hex SHA-256 digest of a file on disk using streaming I/O
/// capped at `max_bytes`.
pub fn compute_file_sha256_bounded(path: &Path, max_bytes: u64) -> Result<String, IpError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let file = File::open(path)
        .map_err(|e| IpError::new(format!("cannot read `{}` for SHA-256: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| IpError::new(format!("cannot stat `{}` for SHA-256: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(IpError::new(format!(
            "`{}` is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(IpError::new(format!(
            "`{}` exceeds maximum size limit ({max_bytes} bytes)",
            path.display()
        )));
    }
    let mut hasher = Sha256::new();
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut chunk = [0u8; 8192];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut chunk).map_err(|e| {
            IpError::new(format!("cannot read `{}` for SHA-256: {e}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(IpError::new(format!(
                "`{}` exceeds maximum size limit ({max_bytes} bytes)",
                path.display()
            )));
        }
        hasher.update(&chunk[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// Compute lowercase hex SHA-256 digest of a file on disk (bounded at [`DEFAULT_MAX_FILE_BYTES`]).
pub fn compute_file_sha256(path: &Path) -> Result<String, IpError> {
    compute_file_sha256_bounded(path, DEFAULT_MAX_FILE_BYTES)
}

impl IpLockfile {
    /// Serialize to deterministic TOML text.
    pub fn to_toml_string(&self) -> Result<String, IpError> {
        let body = toml::to_string_pretty(self)
            .map_err(|e| IpError::new(format!("cannot serialize {LOCKFILE_NAME}: {e}")))?;
        Ok(format!(
            "# Automatically generated by `ahi ip lock`. Do not edit by hand.\n{body}"
        ))
    }

    /// Parse from TOML text.
    pub fn parse_str(text: &str) -> Result<Self, IpError> {
        let lock: Self = toml::from_str(text)
            .map_err(|e| IpError::new(format!("invalid {LOCKFILE_NAME}: {e}")))?;
        if lock.lock_version != 1 {
            return Err(IpError::new(format!(
                "unsupported {LOCKFILE_NAME} version {} (expected 1)",
                lock.lock_version
            )));
        }
        Ok(lock)
    }

    /// Load and parse a lockfile from disk, enforcing `max_bytes`.
    pub fn load_bounded(path: &Path, max_bytes: u64) -> Result<Self, IpError> {
        let text = read_bounded_string(path, max_bytes, "lockfile")?;
        Self::parse_str(&text)
    }

    /// Load and parse a lockfile from disk (bounded at [`DEFAULT_MAX_FILE_BYTES`]).
    pub fn load(path: &Path) -> Result<Self, IpError> {
        Self::load_bounded(path, DEFAULT_MAX_FILE_BYTES)
    }
}

/// Build a deterministic [`IpLockfile`] from a [`ResolvedGraph`].
pub fn generate_lockfile(graph: &ResolvedGraph) -> IpLockfile {
    let mut cores: Vec<LockedCore> = graph
        .cores
        .iter()
        .map(|c| {
            let mut files = BTreeMap::new();
            for f in &c.files {
                files.insert(f.core_rel_path.clone(), f.sha256.clone());
            }
            LockedCore {
                name: c.name.clone(),
                version: c.version.clone(),
                source: c.source_desc.clone(),
                manifest_sha256: c.manifest_sha256.clone(),
                files,
            }
        })
        .collect();
    cores.sort_by(|a, b| a.name.cmp(&b.name));
    IpLockfile {
        lock_version: 1,
        root_core: graph.root_core.clone(),
        cores,
    }
}

/// Verify that every resolved core, manifest hash, and file SHA-256 matches `lock`.
pub fn verify_lockfile(graph: &ResolvedGraph, lock: &IpLockfile) -> LockVerifyReport {
    let mut drifts = Vec::new();
    let mut verified_cores = 0usize;
    let mut verified_files = 0usize;

    let locked_map: BTreeMap<&str, &LockedCore> =
        lock.cores.iter().map(|c| (c.name.as_str(), c)).collect();
    let resolved_map: BTreeMap<&str, &crate::resolve::ResolvedCore> =
        graph.cores.iter().map(|c| (c.name.as_str(), c)).collect();

    if lock.root_core != graph.root_core {
        drifts.push(LockDrift {
            core: graph.root_core.clone(),
            file: None,
            reason: format!(
                "lockfile root_core `{}` does not match resolved root `{}`",
                lock.root_core, graph.root_core
            ),
        });
    }

    for (name, rcore) in &resolved_map {
        let Some(lcore) = locked_map.get(name) else {
            drifts.push(LockDrift {
                core: (*name).to_owned(),
                file: None,
                reason: "core is present in resolved graph but missing from lockfile".to_owned(),
            });
            continue;
        };
        verified_cores += 1;
        if lcore.version != rcore.version {
            drifts.push(LockDrift {
                core: (*name).to_owned(),
                file: None,
                reason: format!(
                    "version mismatch: locked `{}`, resolved `{}`",
                    lcore.version, rcore.version
                ),
            });
        }
        if lcore.manifest_sha256 != rcore.manifest_sha256 {
            drifts.push(LockDrift {
                core: (*name).to_owned(),
                file: Some(crate::manifest::MANIFEST_NAME.to_owned()),
                reason: "manifest SHA-256 changed since lockfile was generated".to_owned(),
            });
        }

        let mut actual_files = BTreeMap::new();
        for f in &rcore.files {
            actual_files.insert(f.core_rel_path.as_str(), f.sha256.as_str());
        }
        for (path, actual_sha) in &actual_files {
            match lcore.files.get(*path) {
                None => drifts.push(LockDrift {
                    core: (*name).to_owned(),
                    file: Some((*path).to_owned()),
                    reason: "file is present in resolved graph but not recorded in lockfile"
                        .to_owned(),
                }),
                Some(locked_sha) if locked_sha != actual_sha => drifts.push(LockDrift {
                    core: (*name).to_owned(),
                    file: Some((*path).to_owned()),
                    reason: format!(
                        "SHA-256 mismatch: locked `{}`, actual `{actual_sha}`",
                        &locked_sha[..locked_sha.len().min(12)]
                    ),
                }),
                Some(_) => {
                    verified_files += 1;
                }
            }
        }
        for path in lcore.files.keys() {
            if !actual_files.contains_key(path.as_str()) {
                drifts.push(LockDrift {
                    core: (*name).to_owned(),
                    file: Some(path.clone()),
                    reason: "locked file is missing from resolved core".to_owned(),
                });
            }
        }
    }

    for name in locked_map.keys() {
        if !resolved_map.contains_key(name) {
            drifts.push(LockDrift {
                core: (*name).to_owned(),
                file: None,
                reason: "core is recorded in lockfile but no longer in resolved graph".to_owned(),
            });
        }
    }

    LockVerifyReport {
        ok: drifts.is_empty(),
        verified_cores,
        verified_files,
        drifts,
    }
}
